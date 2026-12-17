use std::fs;

use rustxng::crawl::{
    ChangeFreq, candidate_sitemap_urls, dir_size_bytes, html_sitemap_links, sitemap_locations,
};
use rustxng::crawler::adaptive::{AdaptivePolicy, StorageBudget, StorageVerdict};
use rustxng::crawler::frontier::{
    CrawlSource, FrontierEntry, MAX_CHECKPOINT_BYTES, PriorityFrontier, compute_priority,
};
use rustxng::crawler::metadata::{ChangeOutcome, URL_META_FILE, UrlMetaStore};
use rustxng::crawler::politeness::HostPoliteness;
use rustxng::localindex::schedule::{SCHEDULE_FILE, Schedule};
use scraper::Html;
use url::Url;

#[test]
fn sitemaps_parse_metadata_and_discover_candidates_in_order() {
    let xml = br#"<urlset xmlns:x="urn:extension">
        <url>
            <loc>https://example.test/one</loc>
            <lastmod>2025-02-01</lastmod><priority>1.5</priority><changefreq> weekly </changefreq>
            <x:item><x:priority>0.2</x:priority></x:item>
        </url>
        <url><loc>https://example.test/two</loc><priority>-1</priority></url>
        <url><loc>https://example.test/three</loc><priority>NaN</priority><changefreq>sometimes</changefreq></url>
    </urlset>"#;
    let (index, entries) = sitemap_locations(xml, 10).unwrap();
    assert!(!index);
    assert_eq!(entries[0].lastmod.as_deref(), Some("2025-02-01"));
    assert_eq!(entries[0].priority, Some(1.0));
    assert_eq!(entries[0].changefreq, Some(ChangeFreq::Weekly));
    assert_eq!(entries[1].lastmod, None);
    assert_eq!(entries[1].priority, Some(0.0));
    assert_eq!(entries[2].priority, None);
    assert_eq!(entries[2].changefreq, None);

    let seed = Url::parse("https://example.test:8443/docs/page?x=1").unwrap();
    let html = Html::parse_document(
        r#"<link rel="alternate SITEMAP" href="local.xml#top">
           <link rel="sitemap" href="/robots.xml">
           <link rel="sitemap" href="javascript:ignored">
           <link rel="sitemap" href=" ">
           <link rel="canonical" href="/unused.xml">"#,
    );
    let links = html_sitemap_links(&html, &seed);
    assert_eq!(
        links,
        [
            "https://example.test:8443/docs/local.xml",
            "https://example.test:8443/robots.xml",
        ]
    );
    let robots = vec!["/robots.xml?utm_source=x".into()];
    assert_eq!(
        candidate_sitemap_urls(&seed, &robots, &links),
        [
            "https://example.test:8443/robots.xml",
            "https://example.test:8443/docs/local.xml",
            "https://example.test:8443/sitemap.xml",
        ]
    );
    assert_eq!(
        candidate_sitemap_urls(&seed, &[], &[]),
        ["https://example.test:8443/sitemap.xml"]
    );
}

fn entry(url: &str, source: CrawlSource) -> FrontierEntry {
    FrontierEntry::new(url, 0, source, None, 0.0).unwrap()
}

#[test]
fn frontier_orders_entries_per_host_and_rotates_available_hosts() {
    let sitemap = |depth, priority, overdue, retries| {
        compute_priority(
            CrawlSource::Sitemap,
            depth,
            Some(priority),
            overdue,
            retries,
        )
    };
    assert!(sitemap(0, 0.8, 0.0, 0) > sitemap(0, 0.1, 0.0, 0));
    assert!(sitemap(0, 0.8, 1.0, 0) > sitemap(0, 0.8, 0.0, 0));
    assert!(sitemap(0, 0.8, 0.0, 0) > sitemap(1, 0.8, 0.0, 0));
    assert!(sitemap(0, 0.8, 0.0, 0) > sitemap(0, 0.8, 0.0, 1));

    let mut frontier = PriorityFrontier::new(4);
    for (url, source) in [
        ("https://a.test/link", CrawlSource::Link),
        ("https://a.test/sitemap", CrawlSource::Sitemap),
        ("https://a.test/seed#top", CrawlSource::Seed),
        ("https://b.test/link", CrawlSource::Link),
    ] {
        assert!(frontier.push(entry(url, source), 100));
    }
    let seed = frontier.pop_ready(100).unwrap();
    assert_eq!(seed.url, "https://a.test/seed");
    assert!(!frontier.push(entry("https://c.test/", CrawlSource::Seed), 100));
    assert!(frontier.mark_visited(&seed.url));
    assert!(!frontier.push(
        entry("https://a.test/seed?utm_source=x", CrawlSource::Link),
        100
    ));
    assert!(!frontier.push(entry("https://b.test/link#again", CrawlSource::Link), 100));
    assert_eq!(frontier.pop_ready(100).unwrap().host, "b.test");
    assert_eq!(
        frontier.pop_ready(100).unwrap().source,
        CrawlSource::Sitemap
    );
    assert_eq!(frontier.pop_ready(100).unwrap().source, CrawlSource::Link);
}

#[test]
fn retries_reserve_capacity_and_stop_at_the_attempt_limit() {
    let mut frontier = PriorityFrontier::new(1);
    let url = "https://a.test/";
    assert!(frontier.push(entry(url, CrawlSource::Seed), 100));
    let first = frontier.pop_ready(100).unwrap();
    assert!(frontier.requeue_retry(first.clone(), 100, 2, 5));
    assert!(!frontier.requeue_retry(first.clone(), 100, 2, 5));
    assert!(!frontier.push(entry("https://b.test/", CrawlSource::Seed), 100));
    assert_eq!(frontier.next_ready_at(), Some(105));
    assert!(frontier.pop_ready(104).is_none());

    let second = frontier.pop_ready(105).unwrap();
    assert_eq!(second.retries, 1);
    assert_eq!(second.not_before, 105);
    assert!(second.priority < first.priority);
    assert!(frontier.requeue_retry(second, 105, 2, 5));
    assert_eq!(frontier.next_ready_at(), Some(115));

    let third = frontier.pop_ready(115).unwrap();
    assert_eq!(third.retries, 2);
    assert!(!frontier.requeue_retry(third, 115, 2, 5));
    assert!(frontier.is_visited(url));
    assert!(frontier.is_empty());
    assert_eq!(frontier.stats().exhausted, 1);
}

#[test]
fn frontier_checkpoint_restores_ready_delayed_and_interrupted_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frontier.json");
    let mut frontier = PriorityFrontier::new(8);
    for url in [
        "https://a.test/1",
        "https://a.test/2",
        "https://a.test/3",
        "https://b.test/1",
        "https://b.test/2",
        "https://c.test/",
    ] {
        assert!(frontier.push(entry(url, CrawlSource::Seed), 0));
    }
    frontier.save_checkpoint(&path).unwrap();

    let visited = frontier.pop_ready(0).unwrap();
    assert_eq!(visited.url, "https://a.test/1");
    assert!(frontier.mark_visited(&visited.url));
    let retry = frontier.pop_ready(0).unwrap();
    assert_eq!(retry.url, "https://b.test/1");
    assert!(frontier.requeue_retry(retry, 0, 2, 10));
    let interrupted = frontier.pop_ready(0).unwrap();
    assert_eq!(interrupted.host, "c.test");
    frontier.save_checkpoint(&path).unwrap();
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let mut resumed = PriorityFrontier::load_checkpoint(&path).unwrap();
    assert_eq!(resumed.len(), 5);
    assert_eq!(resumed.stats(), frontier.stats());
    assert!(resumed.is_visited(&visited.url));
    assert_eq!(resumed.next_ready_at(), Some(10));
    assert!(!resumed.push(interrupted.clone(), 0));
    assert_eq!(resumed.pop_ready(9).unwrap().url, "https://a.test/2");
    assert_eq!(resumed.pop_ready(9).unwrap().url, "https://b.test/2");
    assert_eq!(resumed.pop_ready(9).unwrap(), interrupted);
    assert_eq!(resumed.pop_ready(9).unwrap().url, "https://a.test/3");
    assert!(resumed.pop_ready(9).is_none());
    let retry = resumed.pop_ready(10).unwrap();
    assert_eq!(retry.url, "https://b.test/1");
    assert_eq!(retry.retries, 1);
}

#[test]
fn checkpoint_rejects_malformed_and_oversized_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frontier.json");
    fs::write(&path, b"{").unwrap();
    let error = PriorityFrontier::load_checkpoint(&path).unwrap_err();
    assert!(error.to_string().contains("invalid JSON"));

    let mut frontier = PriorityFrontier::new(1);
    assert!(frontier.push(entry("https://a.test/", CrawlSource::Seed), 0));
    frontier.save_checkpoint(&path).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    json["ready"][0]["host"] = "wrong.test".into();
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    let error = PriorityFrontier::load_checkpoint(&path).unwrap_err();
    assert!(error.to_string().contains("invalid pending URL or host"));

    fs::File::create(&path)
        .unwrap()
        .set_len(MAX_CHECKPOINT_BYTES + 1)
        .unwrap();
    let error = PriorityFrontier::load_checkpoint(&path).unwrap_err();
    assert!(error.to_string().contains("byte limit"));
}

#[test]
fn host_permits_enforce_concurrency_and_release_on_unwind() {
    let gate = HostPoliteness::new(2, 0);
    let first = gate.try_acquire("a.test", 0).unwrap();
    let second = gate.try_acquire("a.test", 0).unwrap();
    assert!(gate.try_acquire("a.test", 0).is_none());
    assert!(gate.try_acquire("b.test", 0).is_some());
    drop(second);

    let failure = std::panic::catch_unwind(|| {
        let _permit = gate.try_acquire("a.test", 0).unwrap();
        panic!("simulated fetch failure");
    });
    assert!(failure.is_err());
    let third = gate.try_acquire("a.test", 0).unwrap();
    assert!(gate.try_acquire("a.test", 0).is_none());
    drop((first, third));
    assert!(gate.is_host_available("a.test", 0));

    let defaults = HostPoliteness::default();
    let _permit = defaults.try_acquire("a.test", 0).unwrap();
    assert!(defaults.try_acquire("a.test", 0).is_none());
}

#[test]
fn host_pacing_and_backoff_leave_other_hosts_dispatchable() {
    let gate = HostPoliteness::new(2, 50);
    gate.set_crawl_delay("a.test", 200);
    let _permit = gate.try_acquire("a.test", 10).unwrap();
    assert_eq!(gate.earliest_wait_ms(110), Some(100));
    assert!(gate.try_acquire("a.test", 209).is_none());
    assert!(gate.try_acquire("a.test", 210).is_some());

    gate.back_off("a.test", 210, Some(3));
    assert_eq!(gate.earliest_wait_ms(210), Some(3_000));
    gate.back_off("a.test", 3_210, None);
    assert!(!gate.is_host_available("a.test", 5_209));
    assert!(gate.is_host_available("a.test", 5_210));
    gate.record_success("a.test", 5_210);
    gate.back_off("a.test", 5_210, None);
    assert_eq!(gate.wait_for_host_ms("a.test", 5_210), Some(1_000));

    let mut frontier = PriorityFrontier::new(2);
    for url in ["https://a.test/", "https://b.test/"] {
        assert!(frontier.push(entry(url, CrawlSource::Seed), 5));
    }
    let ready = frontier.pop_ready_matching(5, |host| gate.is_host_available(host, 5_210));
    assert_eq!(ready.unwrap().host, "b.test");
    assert!(
        frontier
            .pop_ready_matching(5, |host| gate.is_host_available(host, 5_900))
            .is_none()
    );
    assert_eq!(
        frontier
            .pop_ready_matching(6, |host| gate.is_host_available(host, 6_210))
            .unwrap()
            .host,
        "a.test"
    );
}

#[test]
fn metadata_keeps_validators_on_304_and_detects_body_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = UrlMetaStore::load(dir.path()).unwrap();
    let policy = AdaptivePolicy::default();
    let url = "https://a.test/";
    let modified = "Sat, 01 Feb 2025 00:00:00 GMT";
    assert!(store.is_due(url, 0));
    assert_eq!(
        store.record_check(url, 0, 0, None, None, true, None, &policy),
        ChangeOutcome::Unchanged304
    );
    assert!(store.get(url).is_none());
    assert_eq!(
        store.record_check(
            url,
            100,
            42,
            Some("\"v1\"".into()),
            Some(modified.into()),
            false,
            Some(ChangeFreq::Hourly),
            &policy
        ),
        ChangeOutcome::FirstSeen
    );
    let first = store.get(url).unwrap().clone();
    assert_eq!(first.estimated_interval_secs, 3_600);
    assert!(!store.is_due(url, first.next_recrawl_at - 1));
    assert!(store.is_due(url, first.next_recrawl_at));
    assert_eq!(store.overdue_ratio(url, first.next_recrawl_at + 7_200), 2.0);
    store.save(dir.path()).unwrap();

    assert_eq!(
        store.record_check(
            url,
            first.next_recrawl_at,
            0,
            None,
            None,
            true,
            None,
            &policy
        ),
        ChangeOutcome::Unchanged304
    );
    assert_eq!(
        store.conditional_headers(url),
        (Some("\"v1\""), Some(modified))
    );
    let second = store.get(url).unwrap().clone();
    assert_eq!(second.content_hash, 42);
    assert_eq!(second.last_changed, first.last_changed);
    assert_eq!(second.estimated_interval_secs, 5_400);
    assert_eq!(
        store.record_check(
            url,
            second.next_recrawl_at,
            42,
            Some("\"v2\"".into()),
            None,
            false,
            None,
            &policy
        ),
        ChangeOutcome::UnchangedHash
    );
    assert_eq!(store.conditional_headers(url), (Some("\"v2\""), None));
    let third = store.get(url).unwrap().clone();
    assert_eq!(third.unchanged_streak, 2);
    assert_eq!(third.estimated_interval_secs, 8_100);
    assert_eq!(
        store.record_check(
            url,
            third.next_recrawl_at,
            43,
            None,
            None,
            false,
            None,
            &policy
        ),
        ChangeOutcome::Changed
    );
    let fourth = store.get(url).unwrap();
    assert_eq!(fourth.estimated_interval_secs, 6_075);
    assert_eq!(fourth.unchanged_streak, 0);
    assert_eq!(fourth.check_count, 4);
    assert_eq!(fourth.change_count, 1);
    assert_eq!(fourth.last_changed, third.next_recrawl_at);
    assert_eq!(fourth.content_hash, 43);

    store.save(dir.path()).unwrap();
    assert!(dir.path().join(URL_META_FILE).is_file());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(UrlMetaStore::load(dir.path()).unwrap(), store);
}

#[test]
fn storage_quota_counts_regular_files_and_ranks_stale_urls() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("nested")).unwrap();
    fs::write(dir.path().join("nested/page"), [0; 70]).unwrap();
    fs::write(dir.path().join("index"), [0; 20]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();

    let budget = StorageBudget {
        max_bytes: Some(100),
        warn_ratio: 0.8,
    };
    assert_eq!(dir_size_bytes(dir.path()).unwrap(), 90);
    assert_eq!(budget.check(79), StorageVerdict::Ok);
    assert_eq!(budget.check(90), StorageVerdict::NearLimit);
    assert_eq!(budget.check(100), StorageVerdict::NearLimit);
    assert_eq!(budget.check(101), StorageVerdict::Exceeded { over_by: 1 });

    let mut store = UrlMetaStore::default();
    let policy = AdaptivePolicy::default();
    for (url, now, hash) in [
        ("https://a.test/stale", 1, 10),
        ("https://a.test/recent", 2, 10),
        ("https://a.test/active", 1, 10),
        ("https://a.test/active", 2, 11),
    ] {
        store.record_check(url, now, hash, None, None, false, None, &policy);
    }
    assert_eq!(
        budget.select_eviction_candidates(&store, 2),
        ["https://a.test/stale", "https://a.test/recent"]
    );
}

#[test]
fn adaptive_schedule_loads_legacy_state_and_persists_new_intervals() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(SCHEDULE_FILE),
        r#"{"version":1,"sites":{"example":{"interval_seconds":100,"last_success":50,"next_due":150}}}"#,
    ).unwrap();
    let mut schedule = Schedule::load(dir.path()).unwrap();
    let state = schedule.plan_site("example", 100, 100);
    assert_eq!(state.next_due, 150);
    assert_eq!(state.adaptive_interval_secs, None);
    assert_eq!(state.last_change_rate, None);
    state.record_adaptive_success(200, 100, 0, 10);
    assert_eq!(state.adaptive_interval_secs, Some(400));
    assert_eq!(state.next_due, 600);
    state.record_adaptive_success(600, 100, 10, 10);
    assert_eq!(state.adaptive_interval_secs, Some(50));
    assert_eq!(state.last_change_rate, Some(1.0));
    assert_eq!(state.next_due, 650);
    state.record_adaptive_success(650, 100, 0, 0);
    assert_eq!(state.next_due, 700);
    schedule.save(dir.path()).unwrap();
    assert_eq!(Schedule::load(dir.path()).unwrap(), schedule);
}

#[test]
fn restored_ready_entries_wait_through_clock_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frontier.json");
    let mut frontier = PriorityFrontier::new(2);
    let mut retry = entry("https://a.test/retry", CrawlSource::Seed);
    retry.not_before = 50;
    assert!(frontier.push(retry.clone(), 50));
    assert!(frontier.push(entry("https://a.test/due", CrawlSource::Seed), 0));
    frontier.save_checkpoint(&path).unwrap();

    let mut restored = PriorityFrontier::load_checkpoint(&path).unwrap();
    assert_eq!(restored.pop_ready(49).unwrap().url, "https://a.test/due");
    assert!(restored.pop_ready(49).is_none());
    assert_eq!(restored.next_ready_at(), Some(50));
    assert_eq!(restored.pop_ready(50).unwrap(), retry);
}

#[test]
fn politeness_canonicalizes_every_host_state_lookup() {
    let gate = HostPoliteness::new(1, 0);
    gate.set_crawl_delay("EXAMPLE.COM.", 10);
    let permit = gate.try_acquire("example.com", 0).unwrap();
    assert!(!gate.is_host_available("EXAMPLE.COM", 10));
    assert_eq!(gate.wait_for_host_ms("example.com.", 10), None);
    drop(permit);
    assert_eq!(gate.wait_for_host_ms("EXAMPLE.COM", 0), Some(10));

    gate.back_off("EXAMPLE.COM", 10, None);
    assert!(!gate.is_host_available("example.com.", 1009));
    gate.record_success("example.com.", 1010);
    gate.back_off("example.com", 1010, None);
    assert_eq!(gate.wait_for_host_ms("EXAMPLE.COM.", 1010), Some(1000));
}

#[test]
fn sitemaps_bound_bytes_depth_and_fields() {
    let too_large = vec![b' '; 16 * 1024 * 1024 + 1];
    assert!(
        sitemap_locations(&too_large, 10)
            .unwrap_err()
            .contains("16 MiB")
    );
    let deep = format!(
        "<urlset><url><loc>{}x{}</loc></url></urlset>",
        "<x>".repeat(64),
        "</x>".repeat(64)
    );
    assert!(
        sitemap_locations(deep.as_bytes(), 10)
            .unwrap_err()
            .contains("nesting")
    );
    let field = format!(
        "<urlset><url><loc>https://example.test/</loc><lastmod>{}</lastmod></url></urlset>",
        "x".repeat(8193)
    );
    let (_, entries) = sitemap_locations(field.as_bytes(), 10).unwrap();
    assert_eq!(entries[0].lastmod, None);
}

#[cfg(unix)]
#[test]
fn crawler_state_loaders_refuse_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::write(&state, "{}").unwrap();
    for name in ["url-meta.json", "frontier.json"] {
        std::os::unix::fs::symlink(&state, dir.path().join(name)).unwrap();
    }
    assert!(
        UrlMetaStore::load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("not a regular file")
    );
    assert!(
        PriorityFrontier::load_checkpoint(&dir.path().join("frontier.json"))
            .unwrap_err()
            .to_string()
            .contains("not a regular file")
    );
}

#[test]
fn url_metadata_caps_bytes_and_strings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("url-meta.json");
    fs::File::create(&path)
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    assert!(
        UrlMetaStore::load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("byte limit")
    );

    let url = "https://example.test/";
    let mut store = UrlMetaStore::default();
    store.record_check(
        url,
        0,
        1,
        None,
        None,
        false,
        None,
        &AdaptivePolicy::default(),
    );
    let mut json = serde_json::to_value(&store).unwrap();
    json["entries"][url]["etag"] = "a".repeat(8193).into();
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(
        UrlMetaStore::load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("string exceeds")
    );
}
