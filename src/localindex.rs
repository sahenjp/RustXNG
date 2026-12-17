//! Local BM25 retrieval over crawled pages and imported Wikipedia articles.
//! Word tokens support space-separated text; character bigrams support CJK.

pub(crate) mod files;
pub mod maintenance;
mod mixed_script;
mod query;
pub mod schedule;
pub mod schema;
pub mod tokenizer;
pub mod vector;

use std::collections::HashSet;
use std::fs::File;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tantivy::collector::{DocSetCollector, TopDocs};
use tantivy::directory::MmapDirectory;
use tantivy::indexer::UserOperation;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, Occur, PhraseQuery, Query, QueryParser,
    RangeQuery, RegexQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption, Value};
use tantivy::{
    DocId, Index, IndexReader, IndexWriter, ReloadPolicy, Score, SegmentReader, TantivyDocument,
    Term, doc,
};

pub use maintenance::{BackupManifest, CompactReport, MigrateReport, RestoreReport, VerifyReport};
pub use schema::{IndexMeta, MIN_SCHEMA_VERSION, SCHEMA_VERSION};
pub use vector::VectorStore;

use schema::{
    Fields, FieldsV4, INDEXED_AT, build_schema, canonical_domain_key, domain_suffixes, url_words,
};

/// One page ready to be indexed.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub url: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub lang: &'a str,
    /// Short excerpt shown in result lists. Empty falls back to the start of
    /// the body.
    pub snippet: &'a str,
}

/// One search hit.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    /// BM25 score, optionally blended with the semantic score by the caller.
    pub score: f32,
    /// Cosine similarity between the query and this page, set by the caller
    /// that holds an embeddings endpoint. None when the hit was ranked by
    /// BM25 alone.
    pub semantic: Option<f32>,
}

/// Weight of a title match against a body match.
const TITLE_BOOST: f32 = 3.0;
/// Weight of a match in the words of the URL (host and path).
const URL_BOOST: f32 = 1.5;
/// Extra weight for pages that contain the whole query as a phrase.
const PHRASE_BOOST: f32 = 2.0;
/// Weight of a contiguous CJK term against its separate bigrams.
const CJK_PROXIMITY_BOOST: f32 = 0.5;
/// Longest stored snippet, in characters.
const SNIPPET_CHARS: usize = 300;
const MAX_INDEX_URL_BYTES: usize = 8192;
const MAX_QUERY_BYTES: usize = 16_384;
pub(crate) const MAX_SEARCH_WINDOW: usize = 10_000;
/// Memory shared by the indexing threads.
const WRITER_MEMORY_BYTES: usize = 256_000_000;
/// Largest share a freshly indexed page gains when recency matters.
const RECENCY_BOOST: f32 = 0.15;
/// Age at which half of the recency boost is gone.
const RECENCY_HALF_DAYS: f32 = 30.0;

/// An opened local index.
pub struct LocalIndex {
    path: PathBuf,
    index: Index,
    reader: IndexReader,
    fields: Fields,
    /// Present only for the process that writes the index. Compaction takes
    /// the writer out while it waits for running merges.
    writer: Option<Mutex<Option<IndexWriter>>>,
    vectors: Mutex<Option<vector::CachedVectors>>,
    _operation_lock: Option<File>,
}

/// Restrictions and preferences of one search.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions<'a> {
    /// Window of the ranking to return.
    pub range: std::ops::Range<usize>,
    pub include_domains: &'a [String],
    pub exclude_domains: &'a [String],
    /// Accept pages that hold only one of the content words.
    pub loose: bool,
    /// Slightly prefer pages indexed recently. Schema 3 ignores this.
    pub prefer_recent: bool,
    /// Only pages indexed at or after this time, in seconds since the Unix
    /// epoch. An error on schema 3, which cannot filter by time.
    pub indexed_after: Option<u64>,
}

/// True when the text contains Japanese or Chinese characters.
pub fn has_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

fn new_writer(index: &Index) -> Result<IndexWriter, String> {
    index
        .writer(WRITER_MEMORY_BYTES)
        .map_err(|error| format!("writer: {error}"))
}

impl LocalIndex {
    /// Open the index for reading. Safe to call from any number of processes,
    /// including while a crawl is writing.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_inner(path, false, false)
    }

    /// Open the index for writing. Only one process may hold this at a time.
    pub fn open_for_write(path: &Path) -> Result<Self, String> {
        Self::open_inner(path, true, true)
    }

    fn open_existing_writer(path: &Path) -> Result<Self, String> {
        Self::open_inner(path, true, false)
    }

    fn open_inner(path: &Path, writable: bool, create: bool) -> Result<Self, String> {
        let path = maintenance::resolve(path)?;
        let path = path.as_path();
        let operation_lock = writable
            .then(|| maintenance::lock_operation(path))
            .transpose()?;
        // Only the writer creates the directory: a reader that finds nothing
        // must not litter the working tree with an empty index.
        if create {
            std::fs::create_dir_all(path).map_err(|error| format!("create {path:?}: {error}"))?;
        } else if !path.exists() {
            return Err(format!("no index at {path:?}"));
        }
        let directory =
            MmapDirectory::open(path).map_err(|error| format!("open {path:?}: {error}"))?;
        let exists = Index::exists(&directory)
            .map_err(|error| format!("inspect index at {path:?}: {error}"))?;
        maintenance::validate_managed_file(path)?;
        let index = if create && !exists {
            Index::create_in_dir(path, build_schema())
                .map_err(|error| format!("create index: {error}"))?
        } else {
            maintenance::read_commit_metadata(path)?;
            Index::open(directory).map_err(|error| format!("open index at {path:?}: {error}"))?
        };
        maintenance::validate_managed_index(&index)?;
        tokenizer::register(index.tokenizers())?;
        let fields = Fields::resolve(&index.schema()).map_err(|error| {
            format!("the index at {path:?} was {error}; rebuild it with `rustxng-index crawl`")
        })?;
        let meta = IndexMeta::load(path)?;
        if let Some(meta) = &meta {
            meta.check(fields.version())
                .map_err(|error| format!("open index at {path:?}: {error}"))?;
        }
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .map_err(|error| format!("reader: {error}"))?;
        let writer = writable.then(|| new_writer(&index)).transpose()?;
        // Also repairs an index whose creation stopped before this file.
        if writable && meta.is_none() && fields.v4.is_some() {
            IndexMeta::current(&index, indexed_now()).save(path)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            index,
            reader,
            fields,
            writer: writer.map(|writer| Mutex::new(Some(writer))),
            vectors: Mutex::new(None),
            _operation_lock: operation_lock,
        })
    }

    /// Schema version of the opened index.
    pub fn schema_version(&self) -> u32 {
        self.fields.version()
    }

    /// Number of indexed documents.
    pub fn document_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Whether this URL is already indexed (committed documents only).
    /// Lets a later crawl continue where the previous one stopped instead of
    /// indexing the same pages twice.
    pub fn has_url(&self, url: &str) -> bool {
        matches!(self.stored_document(url), Ok(Some(_)))
    }

    /// When this URL was indexed, in seconds since the Unix epoch.
    ///
    /// Lets a crawl skip pages that are already fresh instead of downloading
    /// them again (`--since`).
    pub fn indexed_at(&self, url: &str) -> Result<Option<u64>, String> {
        let Some(document) = self.stored_document(url)? else {
            return Ok(None);
        };
        Ok(document
            .get_first(self.fields.indexed_at)
            .and_then(|value| value.as_u64()))
    }

    /// Fingerprint of the indexed title and body, see
    /// [`content_hash`](schema::content_hash).
    ///
    /// None for an unknown URL and on schema 3.
    pub fn content_hash(&self, url: &str) -> Result<Option<u64>, String> {
        let Some(v4) = self.fields.v4 else {
            return Ok(None);
        };
        Ok(self.stored_document(url)?.and_then(|document| {
            document
                .get_first(v4.content_hash)
                .and_then(|value| value.as_u64())
        }))
    }

    /// Every indexed URL, sorted. Used by a crawl's deletion pass.
    pub fn urls(&self) -> Result<Vec<String>, String> {
        let searcher = self.reader.searcher();
        let addresses = searcher
            .search(&AllQuery, &DocSetCollector)
            .map_err(|error| format!("list documents: {error}"))?;
        let mut urls = Vec::with_capacity(addresses.len());
        for address in addresses {
            let document: TantivyDocument = searcher
                .doc(address)
                .map_err(|error| format!("doc: {error}"))?;
            let url = document
                .get_first(self.fields.url)
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            if !url.is_empty() {
                urls.push(url);
            }
        }
        urls.sort();
        Ok(urls)
    }

    /// The stored document of one URL, if the index holds it.
    fn stored_document(&self, url: &str) -> Result<Option<TantivyDocument>, String> {
        check_url_size(url)?;
        let searcher = self.reader.searcher();
        let query = TermQuery::new(
            Term::from_field_text(self.fields.url, url),
            IndexRecordOption::Basic,
        );
        let hits = searcher
            .search(&query, &TopDocs::with_limit(1).order_by_score())
            .map_err(|error| format!("find document: {error}"))?;
        let Some((_, address)) = hits.first() else {
            return Ok(None);
        };
        searcher
            .doc(*address)
            .map(Some)
            .map_err(|error| format!("doc: {error}"))
    }

    /// Replace this URL's page. Changes become visible after commit.
    pub fn add(&self, page: &Page<'_>) -> Result<(), String> {
        self.add_at(page, indexed_now())
    }

    /// Add a page with a given index time. Tests pin the stamp; production
    /// goes through [`add`](Self::add).
    fn add_at(&self, page: &Page<'_>, indexed_at: u64) -> Result<(), String> {
        check_url_size(page.url)?;
        let snippet = if page.snippet.is_empty() {
            crate::crawl::snippet(page.body, SNIPPET_CHARS)
        } else {
            page.snippet.to_string()
        };
        let mut document = doc!(
            self.fields.url_text => url_words(page.url),
            self.fields.snippet => snippet,
            self.fields.url => page.url.to_string(),
            self.fields.title => page.title.to_string(),
            self.fields.body => page.body.to_string(),
            self.fields.lang => page.lang.to_string(),
            self.fields.indexed_at => indexed_at,
        );
        // Schema 3 would index every letter pair of an English page, which
        // doubles the index for queries it can never answer.
        for (field, text) in [
            (self.fields.title_ja, page.title),
            (self.fields.body_ja, page.body),
        ] {
            if self.uses_bigrams(text) {
                document.add_text(field, text);
            }
        }
        if let Some(v4) = self.fields.v4 {
            for domain in domain_suffixes(page.url) {
                document.add_text(v4.domains, domain);
            }
            document.add_u64(v4.content_hash, schema::content_hash(page.title, page.body));
        }
        self.with_writer(|writer| {
            writer
                .run([
                    UserOperation::Delete(Term::from_field_text(self.fields.url, page.url)),
                    UserOperation::Add(document),
                ])
                .map_err(|error| format!("replace document: {error}"))
        })?;
        Ok(())
    }

    fn with_writer<T>(
        &self,
        operation: impl FnOnce(&mut IndexWriter) -> Result<T, String>,
    ) -> Result<T, String> {
        let writer = self.writer.as_ref().ok_or("index opened read-only")?;
        let mut writer = writer.lock().map_err(|_| "writer poisoned")?;
        operation(writer.as_mut().ok_or("index writer is closed")?)
    }

    /// Remove a URL, for example after a recrawl discovers `noindex`.
    pub fn remove(&self, url: &str) -> Result<(), String> {
        check_url_size(url)?;
        self.with_writer(|writer| {
            writer.delete_term(Term::from_field_text(self.fields.url, url));
            Ok(())
        })
    }

    /// Flush everything added so far and make it searchable.
    pub fn commit(&self) -> Result<(), String> {
        if self.writer.is_some() {
            self.with_writer(|writer| writer.commit().map_err(|error| format!("commit: {error}")))?;
        }
        self.reload()
    }

    /// Show the latest commit of any process and the current vectors.
    ///
    /// Fails when the index was replaced by one with another schema; it must
    /// be opened again then.
    pub fn reload(&self) -> Result<(), String> {
        let current = self
            .index
            .load_metas()
            .map_err(|error| format!("reload: {error}"))?;
        if current.schema != self.index.schema() {
            return Err("the index schema changed; open the index again".to_string());
        }
        *self.vectors.lock().map_err(|_| "vector cache poisoned")? = None;
        self.reader
            .reload()
            .map_err(|error| format!("reload: {error}"))
    }

    /// Add or replace one page and make it searchable at once.
    ///
    /// Every call commits; use [`add`](Self::add) for many pages.
    pub fn upsert_page(&self, page: &Page<'_>) -> Result<(), String> {
        self.add(page)?;
        self.commit()
    }

    /// Delete one page at once. Returns whether it was searchable before.
    pub fn delete_url(&self, url: &str) -> Result<bool, String> {
        let existed = self.stored_document(url)?.is_some();
        self.remove(url)?;
        self.commit()?;
        Ok(existed)
    }

    /// Rank the indexed pages for a query.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, String> {
        self.search_with(query, limit, false)
    }

    /// Like [`search`](Self::search), but a page needs only one of the content
    /// words, and the ranking decides. For a large general index (an
    /// encyclopedia), where almost every question has a page that holds only
    /// some of its words.
    pub fn search_loose(&self, query: &str, limit: usize) -> Result<Vec<Hit>, String> {
        self.search_with(query, limit, true)
    }

    fn search_with(&self, query: &str, limit: usize, loose: bool) -> Result<Vec<Hit>, String> {
        self.search_filtered(query, limit, &[], &[], loose)
    }

    /// Apply host restrictions before selecting the best `limit` documents.
    pub fn search_filtered(
        &self,
        query: &str,
        limit: usize,
        include_domains: &[String],
        exclude_domains: &[String],
        loose: bool,
    ) -> Result<Vec<Hit>, String> {
        self.search_range(query, 0..limit, include_domains, exclude_domains, loose)
    }

    /// Search a result window without counting filtered-out pages.
    pub fn search_range(
        &self,
        query: &str,
        range: std::ops::Range<usize>,
        include_domains: &[String],
        exclude_domains: &[String],
        loose: bool,
    ) -> Result<Vec<Hit>, String> {
        check_query_size(query)?;
        self.search_with_options(
            query,
            &SearchOptions {
                range,
                include_domains,
                exclude_domains,
                loose,
                prefer_recent: query::wants_recent(query),
                indexed_after: None,
            },
        )
    }

    /// Search with every available restriction and preference.
    pub fn search_with_options(
        &self,
        query: &str,
        options: &SearchOptions<'_>,
    ) -> Result<Vec<Hit>, String> {
        check_query_size(query)?;
        let range = &options.range;
        let (include_domains, exclude_domains) = (options.include_domains, options.exclude_domains);
        let limit = range.end.saturating_sub(range.start);
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if range.end > MAX_SEARCH_WINDOW {
            return Err("local search window exceeds 10000 results".to_string());
        }
        if include_domains.len().saturating_add(exclude_domains.len()) > 64
            || include_domains
                .iter()
                .chain(exclude_domains)
                .any(|domain| domain.len() > 2048)
        {
            return Err("local search domain filters exceed their size limit".to_string());
        }
        let words = if self.fields.v4.is_some() {
            query::query_terms(trimmed)?
        } else {
            content_words(trimmed)
        };
        if words.is_empty() {
            return Ok(Vec::new());
        }
        if words.len() > query::MAX_QUERY_TERMS
            || words.iter().any(|word| word.chars().count() > 256)
        {
            return Err("local search query has too many terms".to_string());
        }
        let needed = if options.loose {
            1
        } else {
            required_matches(words.len())
        };
        let cjk_query = has_cjk(trimmed);
        let terms = words
            .iter()
            .map(|word| self.word_query(word, cjk_query))
            .collect();
        let mut required: Vec<Box<dyn Query>> = vec![Box::new(
            BooleanQuery::union_with_minimum_required_clauses(terms, needed),
        )];
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        // URL terms have no positions; phrases only use title and body.
        if words.len() >= 2 {
            let mut parser =
                QueryParser::for_index(&self.index, vec![self.fields.title, self.fields.body]);
            parser.set_field_boost(self.fields.title, TITLE_BOOST);
            let literal = trimmed.replace('\\', "\\\\").replace('"', "\\\"");
            if let Ok(phrase) = parser.parse_query(&format!("\"{literal}\"")) {
                if cjk_query && self.fields.v4.is_none() {
                    // Schema 3 keeps mixed scripts in one plain token.
                    required.push(phrase);
                } else {
                    clauses.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(phrase, PHRASE_BOOST)),
                    ));
                }
            }
        }
        clauses.push((Occur::Must, Box::new(BooleanQuery::union(required))));
        if !include_domains.is_empty() {
            clauses.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(
                    self.domain_query(include_domains)?,
                    0.0,
                )),
            ));
        }
        if !exclude_domains.is_empty() {
            clauses.push((Occur::MustNot, self.domain_query(exclude_domains)?));
        }
        if let Some(after) = options.indexed_after {
            if self.fields.v4.is_none() {
                return Err(format!(
                    "filtering by index time needs schema {SCHEMA_VERSION}; migrate the index"
                ));
            }
            let recent = RangeQuery::new(
                Bound::Included(Term::from_field_u64(self.fields.indexed_at, after)),
                Bound::Unbounded,
            );
            clauses.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(Box::new(recent), 0.0)),
            ));
        }
        let query = BooleanQuery::new(clauses);
        let searcher = self.reader.searcher();
        let window = TopDocs::with_limit(limit).and_offset(range.start);
        let top = if options.prefer_recent && self.fields.v4.is_some() {
            searcher.search(&query, &window.tweak_score(recency_boost(indexed_now())))
        } else {
            searcher.search(&query, &window.order_by_score())
        }
        .map_err(|error| format!("search: {error}"))?;
        let mut hits = Vec::new();
        for (score, address) in top {
            let document: TantivyDocument = searcher
                .doc(address)
                .map_err(|error| format!("doc: {error}"))?;
            hits.push(self.hit(&document, score));
        }
        Ok(hits)
    }

    fn hit(&self, document: &TantivyDocument, score: f32) -> Hit {
        let text = |field: Field| {
            document
                .get_first(field)
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default()
        };
        Hit {
            url: text(self.fields.url),
            title: text(self.fields.title),
            snippet: text(self.fields.snippet),
            score,
            semantic: None,
        }
    }

    fn word_query(&self, word: &str, cjk_query: bool) -> Box<dyn Query> {
        let fields = [
            (self.fields.title, TITLE_BOOST),
            (self.fields.body, 1.0),
            (self.fields.url_text, URL_BOOST),
        ];
        if !self.uses_bigrams(word) || word.chars().count() < 2 {
            let plain = term_in_fields(word, &fields);
            if !cjk_query || has_cjk(word) || self.fields.v4.is_some() {
                return plain;
            }
            // Schema 3 retains words such as `Rustの所有権` as one token.
            let mixed = mixed_script::MixedScriptQuery::new(word, self.fields.title);
            let mut variants = vec![plain];
            let extra_cjk = "[\u{1100}-\u{11ff}\u{3130}-\u{318f}\u{ac00}-\u{d7a3}\u{f900}-\u{faff}\u{20000}-\u{2a6df}]";
            let literal = regex::escape(word);
            let pattern = format!("({extra_cjk}+{literal}({extra_cjk}.*)?|{literal}{extra_cjk}.*)");
            for (field, boost) in &fields[..2] {
                let query = mixed.for_field(*field);
                variants.push(Box::new(BoostQuery::new(Box::new(query), *boost)));
                if let Ok(query) = RegexQuery::from_pattern(&pattern, *field) {
                    variants.push(Box::new(BoostQuery::new(Box::new(query), *boost)));
                }
            }
            return Box::new(BooleanQuery::union(variants));
        }
        let sequence = query::bigrams(word);
        let mut grams: Vec<&String> = Vec::new();
        for gram in &sequence {
            if !grams.contains(&gram) {
                grams.push(gram);
            }
        }
        let needed = required_matches(grams.len());
        let fields = [
            (self.fields.title_ja, TITLE_BOOST),
            (self.fields.body_ja, 1.0),
        ];
        let terms = grams
            .iter()
            .map(|gram| term_in_fields(gram, &fields))
            .collect();
        let scattered: Box<dyn Query> = Box::new(
            BooleanQuery::union_with_minimum_required_clauses(terms, needed),
        );
        // The bigram positions of schema 3 cannot express a phrase.
        if self.fields.v4.is_none() || sequence.len() < 2 {
            return scattered;
        }
        // Unscaled, a long term would outweigh a rare exact word because it
        // scores once per bigram.
        let weight = query::word_count(word) as f32 / sequence.len() as f32;
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, Box::new(BoostQuery::new(scattered, weight)))];
        for (field, boost) in fields {
            let terms = sequence
                .iter()
                .map(|gram| Term::from_field_text(field, gram))
                .collect();
            clauses.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(PhraseQuery::new(terms)),
                    boost * weight * CJK_PROXIMITY_BOOST,
                )),
            ));
        }
        Box::new(BooleanQuery::new(clauses))
    }

    /// Whether the bigram fields hold text from this script.
    fn uses_bigrams(&self, text: &str) -> bool {
        if self.fields.v4.is_some() {
            tokenizer::has_bigrams(text)
        } else {
            has_cjk(text)
        }
    }

    fn domain_query(&self, domains: &[String]) -> Result<Box<dyn Query>, String> {
        let mut queries: Vec<Box<dyn Query>> = Vec::new();
        for domain in domains {
            let Some(domain) = canonical_domain_key(domain) else {
                continue;
            };
            let is_dns = matches!(domain, url::Host::Domain(_));
            let domain = domain.to_string();
            if let Some(FieldsV4 { domains, .. }) = self.fields.v4 {
                queries.push(Box::new(TermQuery::new(
                    Term::from_field_text(domains, &domain),
                    IndexRecordOption::Basic,
                )));
                continue;
            }
            let prefix = if is_dns { r"([^/@:]+\.)?" } else { "" };
            let dot = if is_dns { r"\.?" } else { "" };
            let pattern = format!(
                "https?://{prefix}{}{dot}(:[0-9]+)?([/?#].*)?",
                regex::escape(&domain),
            );
            let query = RegexQuery::from_pattern(&pattern, self.fields.url)
                .map_err(|error| format!("domain filter: {error}"))?;
            queries.push(Box::new(query));
        }
        Ok(Box::new(BooleanQuery::union(queries)))
    }
}

fn check_url_size(url: &str) -> Result<(), String> {
    if url.len() > MAX_INDEX_URL_BYTES {
        return Err(format!("index URL exceeds {MAX_INDEX_URL_BYTES} bytes"));
    }
    Ok(())
}

fn check_query_size(query: &str) -> Result<(), String> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(format!(
            "local search query exceeds {MAX_QUERY_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Scales scores by up to [`RECENCY_BOOST`], less the older a page is.
fn recency_boost(
    now: u64,
) -> impl Fn(&SegmentReader) -> Box<dyn Fn(DocId, Score) -> Score> + Send + Sync + 'static {
    move |segment| {
        let Ok(column) = segment.fast_fields().u64(INDEXED_AT) else {
            return Box::new(|_, score| score);
        };
        Box::new(move |document, score| {
            let indexed_at = column.first(document).unwrap_or_default();
            // Whole days keep repeated searches stable.
            let days = (now.saturating_sub(indexed_at) / 86_400) as f32;
            score * (1.0 + RECENCY_BOOST * RECENCY_HALF_DAYS / (RECENCY_HALF_DAYS + days))
        })
    }
}

/// Seconds since the Unix epoch, the index time stored per document.
fn indexed_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Words too common to say anything about the topic of a query.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "did", "do", "does", "for", "from", "has",
    "have", "how", "in", "is", "it", "its", "many", "most", "much", "of", "on", "or", "that",
    "the", "their", "there", "this", "to", "was", "were", "what", "when", "where", "which", "who",
    "whom", "whose", "why", "will", "with",
];

/// The distinct plain words of a query that carry meaning.
fn content_words(query: &str) -> Vec<String> {
    let mut separated = String::new();
    let mut previous_script = None;
    for ch in query.chars() {
        if ch.is_alphanumeric() {
            let cjk = is_cjk(ch);
            if previous_script.is_some_and(|previous| previous != cjk) {
                separated.push(' ');
            }
            separated.extend(ch.to_lowercase());
            previous_script = Some(cjk);
        } else {
            separated.push(' ');
            previous_script = None;
        }
    }
    let mut words = Vec::new();
    let mut seen = HashSet::new();
    for word in separated.split_whitespace() {
        if seen.insert(word) {
            words.push(word.to_string());
            if words.len() > query::MAX_QUERY_TERMS + STOP_WORDS.len() {
                break;
            }
        }
    }
    if words.len() > 1
        && words
            .iter()
            .any(|word| !STOP_WORDS.contains(&word.as_str()))
    {
        words.retain(|word| !STOP_WORDS.contains(&word.as_str()));
    }
    words
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x1100..=0x11ff | 0x3040..=0x30ff | 0x3130..=0x318f | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0x20000..=0x2a6df)
}

fn term_in_fields(term: &str, fields: &[(Field, f32)]) -> Box<dyn Query> {
    let queries = fields
        .iter()
        .map(|&(field, boost)| {
            let query = TermQuery::new(
                Term::from_field_text(field, term),
                IndexRecordOption::WithFreqs,
            );
            Box::new(BoostQuery::new(Box::new(query), boost)) as Box<dyn Query>
        })
        .collect();
    Box::new(BooleanQuery::union(queries))
}

/// How many of `count` content words a page has to contain: all of one or two,
/// then about three out of five.
fn required_matches(count: usize) -> usize {
    match count {
        0 | 1 => count,
        2 => 2,
        _ => (count * 3).div_ceil(5),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::schema::{STORED, STRING, Schema};
    use tempfile::TempDir;

    fn temp_index() -> (TempDir, LocalIndex) {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        (dir, index)
    }

    #[test]
    fn a_reader_does_not_create_the_directory() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("index-data");
        assert!(
            LocalIndex::open(&missing).is_err(),
            "a missing index is an error"
        );
        assert!(!missing.exists(), "the reader must not create it");
        // The writer creates it on demand.
        let index = LocalIndex::open_for_write(&missing).unwrap();
        index.commit().unwrap();
        assert!(missing.exists());
    }

    #[test]
    fn korean_particles_are_searchable_by_bigrams() {
        let (_dir, index) = temp_index();
        index
            .add(&Page {
                url: "https://example.com/korean",
                title: "러스트",
                body: "러스트 기반의 메타 검색엔진은 빠릅니다 Rust검색엔진",
                lang: "ko",
                snippet: "",
            })
            .unwrap();
        index.commit().unwrap();
        for query in ["검색엔진", "메타 검색", "Rust검색엔진", "Rust 검색엔진"] {
            assert_eq!(
                index.search(query, 5).unwrap()[0].url,
                "https://example.com/korean"
            );
        }
    }

    #[test]
    fn indexes_and_finds_english_pages() {
        let (_dir, index) = temp_index();
        index
            .add(&Page {
                url: "https://tokio.rs/tokio/tutorial",
                title: "Tutorial",
                body: "async runtime for rust with tasks and futures",
                lang: "en",
                snippet: "",
            })
            .unwrap();
        index
            .add(&Page {
                url: "https://example.com/other",
                title: "Other",
                body: "nothing to do with the query",
                lang: "en",
                snippet: "",
            })
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.document_count(), 2);
        let hits = index.search("async runtime rust", 5).unwrap();
        assert_eq!(hits[0].url, "https://tokio.rs/tokio/tutorial");
    }

    #[test]
    fn a_long_question_does_not_match_pages_that_share_only_common_words() {
        let (_dir, index) = temp_index();
        for (url, title, body) in [
            (
                "https://docs.example/rust-book",
                "Ownership in Rust",
                "the rules of ownership and borrowing decide how memory is moved",
            ),
            (
                "https://docs.example/unrelated",
                "Unrelated page",
                "this is the page of the most common words that were in the year",
            ),
        ] {
            index
                .add(&Page {
                    url,
                    title,
                    body,
                    lang: "en",
                    snippet: "",
                })
                .unwrap();
        }
        index.commit().unwrap();
        let off_topic = index
            .search(
                "Who holds the all-time record for the most wins in the album of the year category?",
                10,
            )
            .unwrap();
        assert!(
            off_topic.is_empty(),
            "common words alone must not match: {off_topic:?}"
        );
        let on_topic = index
            .search("what are the rules of ownership and borrowing in rust", 10)
            .unwrap();
        assert_eq!(on_topic[0].url, "https://docs.example/rust-book");
        assert_eq!(required_matches(5), 3);
        assert_eq!(
            content_words("The Rust, the rust!"),
            vec!["rust".to_string()]
        );
    }

    #[test]
    fn loose_search_finds_a_page_that_holds_only_some_of_the_words() {
        let (_dir, index) = temp_index();
        index
            .add(&Page {
                url: "https://en.wikipedia.org/wiki/Grammy_Award_for_Album_of_the_Year",
                title: "Grammy Award for Album of the Year",
                body: "The award goes to the artists whose album won; Taylor Swift holds the record.",
                lang: "en",
                snippet: "",
            })
            .unwrap();
        index.commit().unwrap();
        let question = "Which artist has the record for most Grammy wins in album of the year, and which engineer";
        assert!(index.search(question, 5).unwrap().is_empty());
        let loose = index.search_loose(question, 5).unwrap();
        assert_eq!(loose.len(), 1);
        assert!(loose[0].url.ends_with("Album_of_the_Year"));
    }

    #[test]
    fn indexes_and_finds_japanese_pages() {
        let (_dir, index) = temp_index();
        index
            .add(&Page {
                url: "https://www.gsi.go.jp/",
                title: "国土地理院",
                body: "地図と測量の情報を提供しています",
                lang: "ja",
                snippet: "",
            })
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("国土地理院 地図", 5).unwrap();
        assert_eq!(hits[0].url, "https://www.gsi.go.jp/");
    }

    fn page<'a>(url: &'a str, title: &'a str, body: &'a str) -> Page<'a> {
        Page {
            url,
            title,
            body,
            lang: "en",
            snippet: "",
        }
    }

    #[test]
    fn a_title_match_beats_a_body_mention() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://a.example/body",
                "Unrelated notes",
                "we sometimes talk about tantivy indexing in passing",
            ))
            .unwrap();
        index
            .add(&page(
                "https://b.example/title",
                "Tantivy indexing guide",
                "a guide",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("tantivy indexing", 5).unwrap();
        assert_eq!(hits[0].url, "https://b.example/title");
    }

    #[test]
    fn the_words_of_the_url_count() {
        let (_dir, index) = temp_index();
        index
            .add(&page("https://example.com/misc", "Page", "generic text"))
            .unwrap();
        index
            .add(&page(
                "https://docs.rs/serde-json/latest",
                "Page",
                "generic text",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("serde json", 5).unwrap();
        assert_eq!(hits[0].url, "https://docs.rs/serde-json/latest");
    }

    #[test]
    fn the_whole_phrase_outranks_scattered_words() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://a.example/scattered",
                "Notes",
                "dict is a type. the get of other things. method names vary",
            ))
            .unwrap();
        index
            .add(&page(
                "https://b.example/phrase",
                "Notes",
                "use the dict get method to read a key safely",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("dict get method", 5).unwrap();
        assert_eq!(hits[0].url, "https://b.example/phrase");
    }

    #[test]
    fn a_title_made_only_of_stop_words_remains_searchable() {
        let (_dir, index) = temp_index();
        index
            .add(&page("https://example.com/band", "The Who", "Band history"))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("The Who", 5).unwrap();
        assert_eq!(hits[0].url, "https://example.com/band");
    }

    #[test]
    fn hits_carry_a_snippet_from_the_body() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://example.com/p",
                "Title",
                "The quick brown fox jumps over the lazy dog.",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("quick fox", 5).unwrap();
        assert!(hits[0].snippet.starts_with("The quick brown fox"));
    }

    #[test]
    fn an_index_from_an_older_schema_is_reported_clearly() {
        let dir = TempDir::new().unwrap();
        let mut builder = Schema::builder();
        builder.add_text_field("url", STRING | STORED);
        Index::create_in_dir(dir.path(), builder.build()).unwrap();
        let error = LocalIndex::open(dir.path()).err().expect("must fail");
        assert!(error.contains("older version"), "{error}");
    }

    #[test]
    fn documents_record_when_they_were_indexed_and_can_be_listed() {
        let (_dir, index) = temp_index();
        index
            .add_at(
                &page("https://b.example/two", "Two", "second"),
                1_700_000_200,
            )
            .unwrap();
        index
            .add_at(
                &page("https://a.example/one", "One", "first"),
                1_700_000_100,
            )
            .unwrap();
        index.commit().unwrap();
        assert_eq!(
            index.indexed_at("https://a.example/one").unwrap(),
            Some(1_700_000_100)
        );
        assert_eq!(index.indexed_at("https://missing.example/").unwrap(), None);
        assert_eq!(
            index.urls().unwrap(),
            vec![
                "https://a.example/one".to_string(),
                "https://b.example/two".to_string()
            ]
        );

        // The normal write path stamps the document with the current time.
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        index
            .add(&page("https://c.example/now", "Now", "recent"))
            .unwrap();
        index.commit().unwrap();
        let stamped = index.indexed_at("https://c.example/now").unwrap().unwrap();
        assert!(stamped >= before, "{stamped} < {before}");
        assert_eq!(index.urls().unwrap().len(), 3);
    }

    #[test]
    fn opening_an_empty_or_corrupt_index_never_repairs_it_implicitly() {
        let dir = TempDir::new().unwrap();
        assert!(LocalIndex::open(dir.path()).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let metadata = dir.path().join("meta.json");
        std::fs::write(&metadata, "broken metadata").unwrap();
        assert!(LocalIndex::open(dir.path()).is_err());
        assert!(LocalIndex::open_for_write(dir.path()).is_err());
        assert_eq!(
            std::fs::read_to_string(metadata).unwrap(),
            "broken metadata"
        );
    }

    #[test]
    fn recrawls_replace_a_url_and_noindex_removes_it() {
        let (_dir, index) = temp_index();
        let url = "https://docs.example/page";
        index.add(&page(url, "Obsolete", "obsolete text")).unwrap();
        index.add(&page(url, "Current", "current text")).unwrap();
        index.commit().unwrap();
        assert_eq!(index.document_count(), 1);
        assert!(index.search("obsolete", 10).unwrap().is_empty());
        assert_eq!(index.search("current", 10).unwrap()[0].title, "Current");

        index.add(&page(url, "Updated", "updated text")).unwrap();
        index.commit().unwrap();
        assert_eq!(index.document_count(), 1);
        assert!(index.search("current", 10).unwrap().is_empty());
        assert!(index.has_url(url));
        index.remove(url).unwrap();
        index.commit().unwrap();
        assert!(!index.has_url(url));
        assert_eq!(index.document_count(), 0);
    }

    #[test]
    fn technical_punctuation_is_text_not_query_syntax() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://docs.example/arc",
                "Shared ownership",
                "std::sync::Arc reference counting",
            ))
            .unwrap();
        index
            .add(&page(
                "https://docs.example/literal",
                "Syntax",
                "title:secret is a literal field selector",
            ))
            .unwrap();
        index
            .add(&page(
                "https://docs.example/other",
                "secret",
                "unrelated information",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("std::sync::Arc", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].url.ends_with("/arc"));
        let hits = index.search("title:secret", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].url.ends_with("/literal"));
        assert!(index.search("ownership", 0).unwrap().is_empty());
    }

    #[test]
    fn mixed_language_queries_require_both_topics() {
        let (_dir, index) = temp_index();
        for (url, title, body) in [
            (
                "https://docs.example/rust",
                "Rust のメモリ管理",
                "所有権と借用",
            ),
            (
                "https://docs.example/ram",
                "メモリ メモリ メモリ",
                "ハードウェアの仕様",
            ),
            (
                "https://docs.example/python",
                "Python のメモリ管理",
                "オブジェクトの寿命",
            ),
        ] {
            index.add(&page(url, title, body)).unwrap();
        }
        index.commit().unwrap();
        let hits = index.search("Rust メモリ管理", 10).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].url.ends_with("/rust"));
    }

    #[test]
    fn mixed_scripts_without_spaces_still_match_existing_indexes() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://docs.example/rust",
                "Rustの所有権",
                "借用の規則",
            ))
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.search("Rustの所有権", 10).unwrap().len(), 1);
        assert_eq!(index.search("Rust 所有権", 10).unwrap().len(), 1);
        assert!(index.search("Python 所有権", 10).unwrap().is_empty());
        assert!(
            index
                .search_range("規則", 10_000..10_001, &[], &[], false)
                .is_err()
        );
        assert!(index.search(&"語".repeat(257), 10).is_err());
        assert!(
            index
                .search_filtered("Rust", 10, &vec!["example.org".into(); 65], &[], false)
                .is_err()
        );
    }

    #[test]
    fn cjk_matches_need_more_than_one_shared_bigram() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://docs.example/forecast",
                "東京の気象予報",
                "降水確率の解説",
            ))
            .unwrap();
        index
            .add(&page(
                "https://docs.example/map",
                "東京 東京 東京",
                "鉄道路線と地図",
            ))
            .unwrap();
        index
            .add(&page(
                "https://docs.example/news",
                "気象情報",
                "大阪のニュース",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("東京 気象予報", 10).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].url.ends_with("/forecast"));
    }

    #[test]
    fn phrase_boost_uses_positions_without_url_field_errors() {
        let (_dir, index) = temp_index();
        index
            .add(&page(
                "https://a.example/scattered",
                "Notes",
                "alpha filler beta",
            ))
            .unwrap();
        index
            .add(&page(
                "https://b.example/phrase",
                "Notes",
                "alpha beta filler",
            ))
            .unwrap();
        index.commit().unwrap();
        let hits = index.search("alpha beta", 10).unwrap();
        assert!(hits[0].url.ends_with("/phrase"), "{hits:?}");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn host_filters_are_applied_before_top_k() {
        let (_dir, index) = temp_index();
        for n in 0..25 {
            index
                .add(&page(
                    &format!("https://noise.example/{n}"),
                    "Actor mailbox",
                    "actor mailbox",
                ))
                .unwrap();
        }
        let target = "https://docs.target.example/guide";
        index
            .add(&page(
                target,
                "Guide",
                "an actor uses a mailbox to receive messages",
            ))
            .unwrap();
        index
            .add(&page(
                "https://target.example.evil.test/guide",
                "Actor mailbox",
                "actor mailbox",
            ))
            .unwrap();
        index.commit().unwrap();
        assert!(
            !index
                .search("actor mailbox", 20)
                .unwrap()
                .iter()
                .any(|hit| hit.url == target)
        );
        let hits = index
            .search_filtered(
                "actor mailbox",
                1,
                &["https://www.target.example/".into()],
                &[],
                false,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, target);
        assert!(
            index
                .search_filtered(
                    "actor mailbox",
                    10,
                    &["target.example".into()],
                    &["docs.target.example".into()],
                    false,
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            index
                .search_filtered("actor mailbox", 10, &["".into()], &[], false)
                .unwrap()
                .is_empty()
        );
        let first = index
            .search_filtered("actor mailbox", 5, &[], &[], false)
            .unwrap();
        let next = index
            .search_range("actor mailbox", 5..10, &[], &[], false)
            .unwrap();
        assert_eq!(next.len(), 5);
        assert!(
            next.iter()
                .all(|hit| !first.iter().any(|previous| previous.url == hit.url))
        );
    }
}
