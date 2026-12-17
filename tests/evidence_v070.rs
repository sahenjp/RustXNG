//! Tests for the evidence grounding module (`src/evidence`, ROADMAP 7.2):
//! paragraph attribution, quote location/verification, source independence,
//! multi-source comparison and contradiction detection.

use std::collections::HashMap;

use rustxng::evidence::independence::{ClusterReason, registrable_domain};
use rustxng::evidence::{
    ConflictKind, ConsensusLevel, EvidenceBundle, MAX_DOCUMENT_CHARS, MAX_DOCUMENTS,
    MAX_PARAGRAPHS, SourceDocument, SourceTimestamps, VerificationStatus, build_evidence_bundle,
    compare_and_detect_conflicts, evaluate_independence, extract_paragraphs, locate_quotes,
    normalize_timestamp, verify_inline_citations, verify_quote,
};

fn doc(id: &str, url: &str, text: &str) -> SourceDocument {
    SourceDocument {
        id: id.to_string(),
        url: url.to_string(),
        canonical_url: None,
        title: format!("title of {id}"),
        text: text.to_string(),
        timestamps: SourceTimestamps::new(
            Some("2024-05-01T10:00:00+09:00".to_string()),
            None,
            "2024-06-01T00:00:00Z".to_string(),
        ),
        merged_sources: Vec::new(),
    }
}

fn timestamps_of(doc: &SourceDocument) -> HashMap<String, SourceTimestamps> {
    HashMap::from([(doc.id.clone(), doc.timestamps.clone())])
}

/// Slices `text` at char offsets, the convention used across the module.
fn slice_chars(text: &str, start: usize, end: usize) -> String {
    text.chars().skip(start).take(end - start).collect()
}

#[test]
fn timestamps_normalize_to_rfc3339_utc_with_raw_fallback() {
    assert_eq!(
        normalize_timestamp("2024-05-01T10:00:00+09:00"),
        "2024-05-01T01:00:00Z"
    );
    assert_eq!(
        normalize_timestamp("Wed, 01 May 2024 10:00:00 +0000"),
        "2024-05-01T10:00:00Z"
    );
    assert_eq!(normalize_timestamp("2024-05-01"), "2024-05-01T00:00:00Z");
    assert_eq!(normalize_timestamp("2024/05/01"), "2024-05-01T00:00:00Z");
    assert_eq!(normalize_timestamp("not a date"), "not a date");
    let ts = SourceTimestamps::new(
        Some("2024-05-01T10:00:00+09:00".to_string()),
        Some("2024-05-02".to_string()),
        "2024-06-01T00:00:00Z".to_string(),
    );
    assert_eq!(ts.published_at.as_deref(), Some("2024-05-01T01:00:00Z"));
    assert_eq!(ts.modified_at.as_deref(), Some("2024-05-02T00:00:00Z"));
    assert_eq!(ts.fetched_at, "2024-06-01T00:00:00Z");
}

#[test]
fn paragraphs_track_headings_and_char_offsets_round_trip_multibyte() {
    let text = "# Title\n\nIntro paragraph one.\n\n## Section A\n\nFirst line of A.\nSecond line of A.\n\n- item one\n- item two\n\n## Section B\n\n日本語の段落です。テストです。\n\n### Deep\n\n한국어 단락입니다. 테스트.\n";
    let doc = doc("s1", "https://example.com/a", text);
    let paragraphs = extract_paragraphs(&doc);
    assert_eq!(paragraphs.len(), 6);
    assert_eq!(paragraphs[0].heading_path, vec!["Title".to_string()]);
    assert_eq!(paragraphs[0].text, "Intro paragraph one.");
    assert_eq!(
        paragraphs[1].heading_path,
        vec!["Title".to_string(), "Section A".to_string()]
    );
    assert_eq!(paragraphs[1].text, "First line of A.\nSecond line of A.");
    assert_eq!(paragraphs[2].text, "- item one");
    assert_eq!(paragraphs[3].text, "- item two");
    assert_eq!(
        paragraphs[4].heading_path,
        vec!["Title".to_string(), "Section B".to_string()]
    );
    assert_eq!(paragraphs[4].text, "日本語の段落です。テストです。");
    assert_eq!(
        paragraphs[5].heading_path,
        vec![
            "Title".to_string(),
            "Section B".to_string(),
            "Deep".to_string()
        ]
    );
    assert_eq!(paragraphs[5].text, "한국어 단락입니다. 테스트.");
    for p in &paragraphs {
        // Char offsets must round-trip against the original text, even for
        // multi-byte Japanese/Korean content.
        assert_eq!(slice_chars(text, p.char_start, p.char_end), p.text);
        assert!(p.char_start < p.char_end);
        assert_eq!(p.paragraph_id, format!("s1:p{}", p.index));
        assert_eq!(p.fingerprint.len(), 16);
    }
    // Extraction is deterministic.
    assert_eq!(paragraphs, extract_paragraphs(&doc));
}

#[test]
fn fenced_code_blocks_are_not_paragraphs() {
    let text = "Before.\n\n```\nlet x = 1;\n```\n\nAfter.";
    let paragraphs = extract_paragraphs(&doc("s", "https://e.com/", text));
    assert_eq!(paragraphs.len(), 2);
    assert_eq!(paragraphs[0].text, "Before.");
    assert_eq!(paragraphs[1].text, "After.");
}

#[test]
fn locate_quotes_picks_top_sentences_with_exact_offsets() {
    let text = "Rust is a systems programming language.\n\nThe latency of the runtime is very low for web services.\n\nUnrelated sentence about cooking pasta.";
    let doc = doc("s1", "https://example.com/rust", text);
    let paragraphs = extract_paragraphs(&doc);
    let quotes = locate_quotes("rust runtime latency", &paragraphs, &timestamps_of(&doc), 2);
    assert_eq!(quotes.len(), 2);
    // The latency sentence matches two of three query terms and wins.
    assert!(quotes[0].quote.contains("latency"));
    assert!(quotes[0].verified);
    assert!(quotes[0].score > quotes[1].score);
    assert!(quotes[0].matched_terms.contains(&"latency".to_string()));
    assert!(quotes[0].matched_terms.contains(&"runtime".to_string()));
    assert_eq!(quotes[0].timestamps, doc.timestamps);
    for q in &quotes {
        assert_eq!(slice_chars(text, q.char_start, q.char_end), q.quote);
        assert!(q.quote_id.starts_with("s1:p"));
    }
}

#[test]
fn locate_quotes_supports_japanese_and_korean() {
    let ja = doc(
        "ja1",
        "https://example.jp/",
        "東京は日本の首都です。\n\n大阪は日本の大きな都市です。",
    );
    let ja_paragraphs = extract_paragraphs(&ja);
    let ja_quotes = locate_quotes("日本の首都", &ja_paragraphs, &timestamps_of(&ja), 1);
    assert_eq!(ja_quotes.len(), 1);
    assert!(ja_quotes[0].quote.contains("首都"));
    assert_eq!(
        slice_chars(&ja.text, ja_quotes[0].char_start, ja_quotes[0].char_end),
        ja_quotes[0].quote
    );

    let ko = doc(
        "ko1",
        "https://example.kr/",
        "서울은 한국의 수도입니다.\n\n부산은 한국의 도시입니다.",
    );
    let ko_paragraphs = extract_paragraphs(&ko);
    let ko_quotes = locate_quotes("한국의 수도", &ko_paragraphs, &timestamps_of(&ko), 1);
    assert_eq!(ko_quotes.len(), 1);
    assert!(ko_quotes[0].quote.contains("수도"));
    assert_eq!(
        slice_chars(&ko.text, ko_quotes[0].char_start, ko_quotes[0].char_end),
        ko_quotes[0].quote
    );
}

#[test]
fn verify_quote_classifies_all_four_statuses() {
    let source = "The Latency is 12 ms, measured in 2024.";

    let exact = verify_quote("Latency is 12 ms", source);
    assert_eq!(exact.status, VerificationStatus::ExactMatch);
    assert_eq!(exact.similarity, 1.0);
    let (s, e) = (
        exact.matched_char_start.unwrap(),
        exact.matched_char_end.unwrap(),
    );
    assert_eq!(slice_chars(source, s, e), "Latency is 12 ms");

    let normalized = verify_quote("latency IS 12 ms", source);
    assert_eq!(normalized.status, VerificationStatus::NormalizedMatch);
    assert!(normalized.similarity >= 0.95 && normalized.similarity < 1.0);
    let (s, e) = (
        normalized.matched_char_start.unwrap(),
        normalized.matched_char_end.unwrap(),
    );
    assert_eq!(slice_chars(source, s, e), "Latency is 12 ms");

    let partial = verify_quote("latency measured today", source);
    assert_eq!(partial.status, VerificationStatus::PartialMatch);
    assert!(partial.similarity > 0.0 && partial.similarity < 0.95);
    assert!(partial.matched_char_start.is_none());

    let mismatch = verify_quote("completely unrelated words here", source);
    assert_eq!(mismatch.status, VerificationStatus::Mismatch);
    assert_eq!(mismatch.similarity, 0.0);
    assert!(mismatch.matched_char_end.is_none());
}

#[test]
fn inline_citations_are_checked_for_range_and_support() {
    let sources = vec![
        doc(
            "s1",
            "https://a.example.com/",
            "Rust latency is 12 ms for the runtime.",
        ),
        doc(
            "s2",
            "https://b.example.com/",
            "Cooking pasta takes 10 minutes.",
        ),
    ];
    let report = "Rust runtime latency is low [1]. Rust runtime latency is low [2]. See [9].";
    let checks = verify_inline_citations(report, &sources);
    assert_eq!(checks.len(), 3);

    assert_eq!(checks[0].citation, "[1]");
    assert!(checks[0].in_range);
    assert!(checks[0].supported);
    assert!(checks[0].matched_terms.contains(&"latency".to_string()));

    assert_eq!(checks[1].citation, "[2]");
    assert!(checks[1].in_range);
    assert!(!checks[1].supported);
    assert!(checks[1].matched_terms.is_empty());

    assert_eq!(checks[2].citation, "[9]");
    assert!(!checks[2].in_range);
    assert!(!checks[2].supported);
}

#[test]
fn registrable_domain_handles_two_part_public_suffixes() {
    assert_eq!(registrable_domain("en.example.com"), "example.com");
    assert_eq!(registrable_domain("www.example.com"), "example.com");
    assert_eq!(registrable_domain("news.example.co.jp"), "example.co.jp");
    assert_eq!(registrable_domain("blog.other.ac.uk"), "other.ac.uk");
    assert_eq!(registrable_domain("shop.example.com.au"), "example.com.au");
    assert_eq!(registrable_domain("a.b.example.org"), "example.org");
    assert_eq!(registrable_domain("example.co.jp"), "example.co.jp");
}

#[test]
fn independence_clusters_same_registrable_domain() {
    let docs = vec![
        doc("a", "https://en.example.com/x", "alpha body text"),
        doc("b", "https://www.example.com/y", "beta body text"),
        doc("c", "https://news.example.co.jp/1", "gamma body text"),
        doc("d", "https://blog.example.co.jp/2", "delta body text"),
        doc("e", "https://other.org/z", "epsilon body text"),
    ];
    let report = evaluate_independence(&docs);
    assert_eq!(report.total_sources, 5);
    assert_eq!(report.independent_clusters, 3);
    assert!((report.independence_ratio - 0.6).abs() < 1e-9);

    let ab = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"a".to_string()))
        .expect("cluster with a");
    assert_eq!(ab.member_source_ids, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(ab.reason, ClusterReason::SameDomain);
    assert_eq!(ab.canonical_host, "example.com");

    let cd = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"c".to_string()))
        .expect("cluster with c");
    assert_eq!(cd.canonical_host, "example.co.jp");
    assert_eq!(cd.reason, ClusterReason::SameDomain);

    let e = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"e".to_string()))
        .expect("cluster with e");
    assert_eq!(e.member_source_ids, vec!["e".to_string()]);
}

#[test]
fn independence_clusters_shared_canonical_and_merged_sources() {
    let mut d1 = doc("a", "https://site-a.com/page?x=1", "unique text one");
    d1.canonical_url = Some("https://cdn.example.com/story".to_string());
    let mut d2 = doc("b", "https://site-b.com/mirror", "different text two");
    d2.canonical_url = Some("https://cdn.example.com/story#frag".to_string());
    let mut d3 = doc("c", "https://site-c.com/orig", "third text here");
    d3.merged_sources = vec!["https://site-d.com/copy".to_string()];
    let d4 = doc("d", "https://site-d.com/copy", "fourth text here");
    let docs = vec![d1, d2, d3, d4];
    let report = evaluate_independence(&docs);
    assert_eq!(report.independent_clusters, 2);

    let ab = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"a".to_string()))
        .expect("cluster ab");
    assert_eq!(ab.member_source_ids.len(), 2);
    assert_eq!(ab.reason, ClusterReason::SharedCanonical);

    let cd = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"c".to_string()))
        .expect("cluster cd");
    assert_eq!(cd.member_source_ids.len(), 2);
    assert_eq!(cd.reason, ClusterReason::MergedSyndication);
}

#[test]
fn independence_detects_cross_domain_syndicated_reprint() {
    let body = "Wire service reports that the city council approved the new transit plan on Monday evening after a lengthy debate about funding and late night schedules.";
    let docs = vec![
        doc("a", "https://news-a.com/story", body),
        doc("b", "https://mirror-b.net/copy", body),
        doc(
            "c",
            "https://unrelated-c.org/other",
            "Completely different content about gardening, roses and compost heaps.",
        ),
    ];
    let report = evaluate_independence(&docs);
    assert_eq!(report.total_sources, 3);
    assert_eq!(report.independent_clusters, 2);
    let ab = report
        .clusters
        .iter()
        .find(|c| c.member_source_ids.contains(&"a".to_string()))
        .expect("cluster ab");
    assert_eq!(ab.member_source_ids.len(), 2);
    assert_eq!(ab.reason, ClusterReason::NearDuplicateContent);
}

fn compare(
    docs: &[SourceDocument],
) -> (
    Vec<rustxng::evidence::TopicComparison>,
    Vec<rustxng::evidence::EvidenceConflict>,
) {
    let mut paragraphs = Vec::new();
    for d in docs {
        paragraphs.extend(extract_paragraphs(d));
    }
    let independence = evaluate_independence(docs);
    compare_and_detect_conflicts(docs, &paragraphs, &independence)
}

#[test]
fn comparison_reports_strong_consensus_across_independent_sources() {
    let docs = vec![
        doc(
            "a",
            "https://a-news.com/x",
            "Rust is a systems programming language focused on safety.",
        ),
        doc(
            "b",
            "https://b-blog.org/y",
            "Rust is a systems programming language with great tooling.",
        ),
        doc(
            "c",
            "https://c-wiki.net/z",
            "Rust is a systems programming language used widely.",
        ),
    ];
    let (topics, conflicts) = compare(&docs);
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].consensus, ConsensusLevel::StrongConsensus);
    assert_eq!(topics[0].independent_support_count, 3);
    assert_eq!(topics[0].supporting_sources.len(), 3);
    assert!(topics[0].topic_terms.contains(&"rust".to_string()));
    assert!(topics[0].excerpts.len() >= 2);
    assert!(conflicts.is_empty());
}

#[test]
fn comparison_detects_numeric_discrepancy() {
    // Bodies differ beyond the conflicting sentence so the two sources stay
    // in different independence clusters.
    let docs = vec![
        doc(
            "a",
            "https://a-tech.com/latency",
            "The latency of product X is 12 ms under load. The product X documentation also covers installation steps for Linux servers.",
        ),
        doc(
            "b",
            "https://b-review.net/latency",
            "The latency of product X is 85 ms under load. Independent benchmarks of product X show similar trends across regions.",
        ),
    ];
    let (topics, conflicts) = compare(&docs);
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].consensus, ConsensusLevel::Conflicting);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].conflict_kind, ConflictKind::NumericDiscrepancy);
    assert!(conflicts[0].summary.contains("ms"));
    assert_ne!(
        conflicts[0].claim_a.source_id,
        conflicts[0].claim_b.source_id
    );
}

#[test]
fn comparison_detects_date_discrepancy() {
    let docs = vec![
        doc(
            "a",
            "https://a-history.com/x",
            "Product X was released in 2021. The product X team described the launch as a major milestone for the company.",
        ),
        doc(
            "b",
            "https://b-history.net/x",
            "Product X was released in 2024. Editors at the tech desk noted the product X announcement arrived late in the year.",
        ),
    ];
    let (_, conflicts) = compare(&docs);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].conflict_kind, ConflictKind::DateDiscrepancy);
    assert!(conflicts[0].summary.contains("2021"));
    assert!(conflicts[0].summary.contains("2024"));
}

#[test]
fn comparison_detects_polarity_conflict_in_english_and_japanese() {
    let en = vec![
        doc("a", "https://a-docs.com/x", "Product X supports feature Y."),
        doc(
            "b",
            "https://b-forum.net/x",
            "Product X does not support feature Y.",
        ),
    ];
    let (_, en_conflicts) = compare(&en);
    assert_eq!(en_conflicts.len(), 1);
    assert_eq!(
        en_conflicts[0].conflict_kind,
        ConflictKind::PolarityConflict
    );

    let ja = vec![
        doc("a", "https://a-ja.jp/x", "製品Xは機能Yに対応している。"),
        doc("b", "https://b-ja.jp/y", "製品Xは機能Yに非対応。"),
    ];
    let (_, ja_conflicts) = compare(&ja);
    assert_eq!(ja_conflicts.len(), 1);
    assert_eq!(
        ja_conflicts[0].conflict_kind,
        ConflictKind::PolarityConflict
    );
}

#[test]
fn comparison_single_source_and_no_false_conflicts_on_unrelated_topics() {
    let single = vec![doc(
        "a",
        "https://a.com/x",
        "Product X supports feature Y. Product X also supports feature Z.",
    )];
    let (topics, conflicts) = compare(&single);
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].consensus, ConsensusLevel::SingleSource);
    assert_eq!(topics[0].independent_support_count, 1);
    assert!(conflicts.is_empty());

    let unrelated = vec![
        doc(
            "a",
            "https://a-garden.com/x",
            "Tomatoes grow best in full sunlight with rich soil.",
        ),
        doc(
            "b",
            "https://b-space.net/y",
            "Mars orbits the sun every 687 Earth days.",
        ),
    ];
    let (topics, conflicts) = compare(&unrelated);
    assert!(topics.is_empty());
    assert!(conflicts.is_empty());
}

#[test]
fn evidence_bundle_serializes_round_trip_and_has_json_schema() {
    let docs = vec![
        doc(
            "a",
            "https://a-news.com/x",
            "# News\n\nRust latency is 12 ms for product X.",
        ),
        doc(
            "b",
            "https://b-blog.org/y",
            "Rust latency is 85 ms for product X.",
        ),
    ];
    let bundle = build_evidence_bundle("rust latency product", &docs, 5);
    assert_eq!(bundle.query, "rust latency product");
    assert!(!bundle.generated_at.is_empty());
    assert_eq!(bundle.sources.len(), 2);
    assert!(bundle.sources.iter().all(|s| s.independent));
    assert!(bundle.sources.iter().all(|s| s.paragraph_count == 1));
    assert_eq!(bundle.quotes.len(), 2);
    assert!(bundle.quotes.iter().all(|q| q.verified));
    assert_eq!(bundle.independence.total_sources, 2);
    assert_eq!(bundle.independence.independent_clusters, 2);
    assert_eq!(bundle.comparisons.len(), 1);
    assert!(
        bundle
            .conflicts
            .iter()
            .any(|c| c.conflict_kind == ConflictKind::NumericDiscrepancy)
    );

    let json = serde_json::to_string(&bundle).expect("serializes");
    let back: EvidenceBundle = serde_json::from_str(&json).expect("deserializes");
    assert_eq!(bundle, back);

    let schema = rmcp::schemars::schema_for!(EvidenceBundle);
    let schema_json = serde_json::to_value(&schema).expect("schema serializes");
    let properties = schema_json["properties"].as_object().expect("properties");
    for field in [
        "query",
        "sources",
        "quotes",
        "independence",
        "comparisons",
        "conflicts",
    ] {
        assert!(properties.contains_key(field), "schema missing {field}");
    }
    let defs = schema_json["$defs"].as_object().expect("$defs");
    for def in [
        "LocatedQuote",
        "IndependenceReport",
        "TopicComparison",
        "EvidenceConflict",
    ] {
        assert!(defs.contains_key(def), "schema missing def {def}");
    }
}

#[test]
fn polarity_handles_multibyte_terms_outside_the_negation_window() {
    let docs = [
        doc(
            "a",
            "https://a-docs.com/x",
            "東京 widget feature not available.",
        ),
        doc("b", "https://b-forum.net/x", "Widget feature available."),
    ];
    let (topics, conflicts) = compare(&docs);
    assert_eq!(topics.len(), 1);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].conflict_kind, ConflictKind::PolarityConflict);
    assert!(conflicts[0].summary.contains("available"));
    assert!(!conflicts[0].summary.contains("negates [\"widget"));

    // Japanese markers look backwards too, across mixed-width text.
    let docs = [
        doc(
            "a",
            "https://a-docs.com/x",
            "🎉東京のwidget featureは非対応です。",
        ),
        doc(
            "b",
            "https://b-forum.net/x",
            "現在、東京のwidget featureは全ての利用者が使えます。",
        ),
    ];
    let (_, conflicts) = compare(&docs);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].conflict_kind, ConflictKind::PolarityConflict);
}

#[test]
fn comparison_survives_degenerate_text_and_numbers() {
    let huge = "9".repeat(450);
    let texts = [
        String::new(),
        "   \r\n\t".to_string(),
        "Widget speed is NaN ms and Inf gb, or -inf percent.".to_string(),
        format!("Widget speed is {huge} ms."),
        format!("Widget speed is {huge}.{huge} ms."),
        "Widget speed is ,,, 1,,2,,3 ms ... 1.2.3.4.5 % $ ¥".to_string(),
        "Widget speed is １２３ ms, ٣٤ gb, 0.000 kb, 00012 ms.".to_string(),
        "\u{0}\u{feff}İ🎉👩‍👩‍👧 widget speed not ".to_string(),
    ];
    let docs: Vec<_> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| doc(&format!("d{i}"), &format!("https://site-{i}.com/"), text))
        .collect();
    compare(&docs);
    build_evidence_bundle("widget speed", &docs, 10);
    assert_eq!(compare(&[]), (Vec::new(), Vec::new()));
}

/// Conflict kinds between two one-sentence claims on different sites.
fn conflict_kinds(a: &str, b: &str) -> Vec<ConflictKind> {
    let docs = [
        doc("a", "https://a-docs.com/x", a),
        doc("b", "https://b-forum.net/x", b),
    ];
    let (topics, conflicts) = compare(&docs);
    assert_eq!(topics.len(), 1, "{a:?} and {b:?} must share a topic");
    conflicts.into_iter().map(|c| c.conflict_kind).collect()
}

#[test]
fn numbers_compare_by_exact_value() {
    let numeric = vec![ConflictKind::NumericDiscrepancy];
    assert_eq!(
        conflict_kinds(
            "Widget startup latency is 1.5 ms.",
            "Widget startup latency was measured as 1.7 ms."
        ),
        numeric
    );
    // These differ only beyond `f64` precision.
    assert_eq!(
        conflict_kinds(
            "Widget storage capacity is 90071992547409921 gb.",
            "Widget storage capacity was listed as 90071992547409923 gb."
        ),
        numeric
    );
    assert!(
        conflict_kinds(
            "Widget storage capacity is 1,234.50 gb.",
            "Widget storage capacity was listed as 1234.5 gb."
        )
        .is_empty()
    );
    // Long numbers do not contain years.
    assert_eq!(
        conflict_kinds(
            "Widget user count is 200000 km.",
            "Widget user count was listed as 201000 km."
        ),
        numeric
    );
}

#[test]
fn large_sources_do_not_crowd_out_others_or_flood_conflicts() {
    let flood: String = (0..3_000)
        .map(|i| format!("Widget latency is {i} ms in run {i}.\n\n"))
        .collect();
    let docs = [
        doc("a", "https://a-docs.com/x", &flood),
        doc(
            "b",
            "https://b-forum.net/x",
            "Widget latency is 999999 ms in production.",
        ),
    ];
    let (topics, conflicts) = compare(&docs);
    assert_eq!(topics[0].supporting_sources, ["a", "b"]);
    assert_eq!(topics[0].consensus, ConsensusLevel::Conflicting);
    assert!(!conflicts.is_empty() && conflicts.len() <= 50);

    // Repeating one sentence does not use up the claim budget.
    let repeated = format!(
        "{}Gadget battery lasts 10 時間.",
        "Widget latency is 5 ms today. ".repeat(5_000)
    );
    let docs = [
        doc("a", "https://a-docs.com/x", &repeated),
        doc(
            "b",
            "https://b-forum.net/x",
            "The gadget battery lasts 20 時間.",
        ),
    ];
    let (_, conflicts) = compare(&docs);
    assert_eq!(conflicts.len(), 1);
}

#[test]
fn oversized_inputs_are_bounded() {
    // One unbroken paragraph with a very large number of sentences.
    let dense = doc("dense", "https://dense.com/", &"a b. ".repeat(200_000));
    let paragraphs = extract_paragraphs(&dense);
    assert_eq!(paragraphs.len(), 1);
    assert!(paragraphs[0].char_end <= MAX_DOCUMENT_CHARS);
    locate_quotes("b", &paragraphs, &HashMap::new(), 5);

    // Many paragraphs below a huge heading, with a multibyte cut-off.
    let text = format!(
        "# {}\n\n{}",
        "見".repeat(50_000),
        "段落。\n\n".repeat(200_000)
    );
    let many = doc("many", "https://many.com/", &text);
    let paragraphs = extract_paragraphs(&many);
    assert_eq!(paragraphs.len(), MAX_PARAGRAPHS);
    assert!(paragraphs[0].heading_path[0].chars().count() <= 200);
    let last = paragraphs.last().unwrap();
    assert_eq!(
        slice_chars(&many.text, last.char_start, last.char_end),
        last.text
    );

    // More documents than the pairwise analysis accepts.
    let docs: Vec<_> = (0..MAX_DOCUMENTS + 50)
        .map(|i| {
            let text = format!("Widget {i} ships today. ").repeat(500);
            doc(&format!("d{i}"), &format!("https://site-{i}.com/"), &text)
        })
        .collect();
    assert_eq!(evaluate_independence(&docs).total_sources, MAX_DOCUMENTS);
    let bundle = build_evidence_bundle("widget ships", &docs, 5);
    assert_eq!(bundle.sources.len(), MAX_DOCUMENTS);
    assert_eq!(bundle.quotes.len(), 5);
}

#[test]
fn registrable_domain_normalizes_host_spellings() {
    assert_eq!(registrable_domain("WWW.Example.COM."), "example.com");
    assert_eq!(registrable_domain("news.example.co.jp."), "example.co.jp");
    assert_eq!(registrable_domain("www.日本語.jp"), "xn--wgv71a119e.jp");
    assert_eq!(
        registrable_domain("www.XN--WGV71A119E.jp"),
        "xn--wgv71a119e.jp"
    );
    assert_eq!(registrable_domain("192.0.2.10"), "192.0.2.10");
    assert_eq!(registrable_domain("[2001:DB8:0:0::1]"), "2001:db8::1");
    assert_eq!(registrable_domain("2001:db8::1"), "2001:db8::1");
    assert_eq!(registrable_domain("::ffff:192.0.2.10"), "192.0.2.10");
    assert_eq!(registrable_domain(""), "");
}

/// Member ids of each cluster for one document per URL, with unrelated texts.
fn clusters_of(urls: &[&str]) -> Vec<Vec<String>> {
    let docs: Vec<_> = urls
        .iter()
        .enumerate()
        .map(|(i, url)| {
            let text = char::from(b'a' + i as u8).to_string().repeat(20);
            doc(&format!("d{i}"), url, &text)
        })
        .collect();
    evaluate_independence(&docs)
        .clusters
        .into_iter()
        .map(|cluster| cluster.member_source_ids)
        .collect()
}

#[test]
fn independence_parses_hosts_as_urls() {
    assert_eq!(
        clusters_of(&[
            "http://[2001:db8::1]/a",
            "http://[2001:DB8:0::1]:8080/b",
            "http://[2001:db8::2]/c",
        ]),
        [vec!["d0", "d1"], vec!["d2"]]
    );
    assert_eq!(
        clusters_of(&[
            "https://EXAMPLE.com/a",
            "https://user:pw@www.example.com.:8443/b",
            "https://example.com.evil.test/c",
        ]),
        [vec!["d0", "d1"], vec!["d2"]]
    );
    assert_eq!(
        clusters_of(&["https://日本語.jp/a", "https://www.xn--wgv71a119e.jp/b"]),
        [vec!["d0", "d1"]]
    );
}

#[test]
fn independence_ignores_empty_and_partial_references() {
    // Missing URLs are not evidence that two sources are the same.
    assert_eq!(clusters_of(&["", "", "not a url"]).len(), 3);

    let mut a = doc("1", "https://site-a.com/story", "aaaaaaaa");
    let mut b = doc("2", "https://site-b.com/item", "bbbbbbbb");
    a.canonical_url = Some(String::new());
    b.canonical_url = Some(" ".to_string());
    assert_eq!(
        evaluate_independence(&[a.clone(), b.clone()]).independent_clusters,
        2
    );

    // Equal relative canonicals on different hosts are different pages.
    a.canonical_url = Some("/story".to_string());
    b.canonical_url = Some("/story".to_string());
    assert_eq!(
        evaluate_independence(&[a.clone(), b.clone()]).independent_clusters,
        2
    );

    // A short id or a URL prefix inside an entry is not a reference.
    a.merged_sources = vec!["Top 2 | https://elsewhere.org/2".to_string()];
    b.url = "https://elsewhere.org".to_string();
    b.canonical_url = None;
    assert_eq!(
        evaluate_independence(&[a.clone(), b.clone()]).independent_clusters,
        2
    );
    b.url = "https://elsewhere.org/2#top".to_string();
    let report = evaluate_independence(&[a, b]);
    assert_eq!(report.independent_clusters, 1);
    assert_eq!(report.clusters[0].reason, ClusterReason::MergedSyndication);
}

#[test]
fn verify_quote_rejects_blank_quotes() {
    for quote in ["", " ", "\r\n\t", "\u{3000}", "\u{200b}\u{feff}", "\u{0}"] {
        for source in ["", "some \r\n\t\u{3000}\u{200b}\u{feff}\u{0} text"] {
            let result = verify_quote(quote, source);
            assert_eq!(result.status, VerificationStatus::Mismatch, "{quote:?}");
            assert_eq!(result.similarity, 0.0);
            assert_eq!(result.matched_char_start, None);
            assert_eq!(result.matched_char_end, None);
        }
    }
}

#[test]
fn verify_quote_spans_are_exact_for_multibyte_and_crlf_text() {
    let source = "🎉 見出し\r\n東京は、日本の\r\n首都です。İstanbul 👩‍👩‍👧 end";
    for (quote, status, matched) in [
        (
            "見出し\r\n東京",
            VerificationStatus::ExactMatch,
            "見出し\r\n東京",
        ),
        ("👩‍👩‍👧", VerificationStatus::ExactMatch, "👩‍👩‍👧"),
        (
            "東京は日本の\n首都",
            VerificationStatus::NormalizedMatch,
            "東京は、日本の\r\n首都",
        ),
        (
            "です İSTANBUL",
            VerificationStatus::NormalizedMatch,
            "です。İstanbul",
        ),
    ] {
        let result = verify_quote(quote, source);
        assert_eq!(result.status, status, "{quote:?}");
        let start = result.matched_char_start.unwrap();
        let end = result.matched_char_end.unwrap();
        assert_eq!(slice_chars(source, start, end), matched);
    }
}
