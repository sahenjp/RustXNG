//! Index schemas, document fields and the metadata file beside the index.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy::Index;
use tantivy::schema::{
    FAST, Field, FieldType, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing,
    TextOptions,
};

use super::files::read_bounded;
use super::maintenance::write_atomic;
use super::tokenizer::{BIGRAM_V3, CJK_V4, PLAIN_V4};

/// Schema version of newly created indexes.
///
/// 3 added `indexed_at`. 4 added `domains` and `content_hash`, made
/// `indexed_at` a fast field and switched to the script-aware tokenizers.
pub const SCHEMA_VERSION: u32 = 4;
/// Oldest schema version that can still be read and written.
pub const MIN_SCHEMA_VERSION: u32 = 3;
/// Bumped whenever the tokenizers of the current schema change their output.
pub const TOKENIZER_VERSION: u32 = 4;
/// Metadata file kept inside the index directory.
pub const INDEX_META_FILE: &str = "index-meta.json";
/// Seconds since the Unix epoch when a document was written.
pub(super) const INDEXED_AT: &str = "indexed_at";

/// Facts about an index that Tantivy does not record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexMeta {
    pub schema_version: u32,
    pub tokenizer_version: u32,
    /// Compression of the document store.
    pub compression: String,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
    /// Seconds since the Unix epoch; none when the index was never migrated.
    #[serde(default)]
    pub migrated_at: Option<u64>,
}

impl IndexMeta {
    pub(super) fn current(index: &Index, created_at: u64) -> Self {
        let compression = serde_json::to_value(index.settings().docstore_compression)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default();
        Self {
            schema_version: SCHEMA_VERSION,
            tokenizer_version: TOKENIZER_VERSION,
            compression,
            created_at,
            migrated_at: None,
        }
    }

    /// Reads the metadata file; none when the index has no such file.
    pub fn load(index_dir: &Path) -> Result<Option<Self>, String> {
        let path = index_dir.join(INDEX_META_FILE);
        let text = match read_bounded(&path, 64 * 1024) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {path:?}: {error}")),
        };
        serde_json::from_slice(&text)
            .map(Some)
            .map_err(|error| format!("parse {path:?}: {error}"))
    }

    pub(super) fn save(&self, index_dir: &Path) -> Result<(), String> {
        let mut text = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("serialise index metadata: {error}"))?;
        text.push(b'\n');
        write_atomic(&index_dir.join(INDEX_META_FILE), &text)
    }

    /// Checks that this file describes the index it was found with.
    pub(super) fn check(&self, schema_version: u32) -> Result<(), String> {
        if self.schema_version != schema_version {
            return Err(format!(
                "{INDEX_META_FILE} names schema {} but the index has schema {schema_version}",
                self.schema_version
            ));
        }
        if schema_version == SCHEMA_VERSION && self.tokenizer_version != TOKENIZER_VERSION {
            return Err(format!(
                "the index uses tokenizer version {}, this build supports {TOKENIZER_VERSION}",
                self.tokenizer_version
            ));
        }
        Ok(())
    }
}

/// Fields of the schema, kept together so the searcher can address them.
pub(super) struct Fields {
    pub(super) url: Field,
    pub(super) title: Field,
    pub(super) body: Field,
    pub(super) title_ja: Field,
    pub(super) body_ja: Field,
    pub(super) lang: Field,
    pub(super) url_text: Field,
    pub(super) snippet: Field,
    pub(super) indexed_at: Field,
    /// None on an index with schema 3.
    pub(super) v4: Option<FieldsV4>,
}

/// Fields that only exist since schema 4.
#[derive(Clone, Copy)]
pub(super) struct FieldsV4 {
    pub(super) domains: Field,
    pub(super) content_hash: Field,
}

impl Fields {
    pub(super) fn resolve(schema: &Schema) -> Result<Self, String> {
        let field = |name: &str| {
            schema.get_field(name).map_err(|_| {
                format!("built by an older version (schema < {MIN_SCHEMA_VERSION}, no `{name}`)")
            })
        };
        let v4 = match (
            schema.get_field("domains"),
            schema.get_field("content_hash"),
        ) {
            (Ok(domains), Ok(content_hash)) => Some(FieldsV4 {
                domains,
                content_hash,
            }),
            (Err(_), Err(_)) => None,
            _ => return Err("built with an incomplete schema 4".to_string()),
        };
        let (plain, cjk) = if v4.is_some() {
            (PLAIN_V4, CJK_V4)
        } else {
            ("default", BIGRAM_V3)
        };
        let text = |name, stored, indexing: Option<(&str, IndexRecordOption)>| {
            let field = field(name)?;
            let entry = schema.get_field_entry(field);
            let matches = match entry.field_type() {
                FieldType::Str(options) => match (options.get_indexing_options(), indexing) {
                    (Some(actual), Some((tokenizer, record))) => {
                        actual.tokenizer() == tokenizer && actual.index_option() >= record
                    }
                    (None, None) => true,
                    _ => false,
                },
                _ => false,
            };
            if !matches || (stored && !entry.is_stored()) {
                return Err(format!("built with incompatible field `{name}`"));
            }
            Ok(field)
        };
        let numeric = |name, indexed, fast| {
            let field = field(name)?;
            let entry = schema.get_field_entry(field);
            if !matches!(entry.field_type(), FieldType::U64(_))
                || !entry.is_stored()
                || (indexed && !entry.is_indexed())
                || (fast && !entry.is_fast())
            {
                return Err(format!("built with incompatible field `{name}`"));
            }
            Ok(field)
        };
        let raw = Some(("raw", IndexRecordOption::Basic));
        let plain_positions = Some((plain, IndexRecordOption::WithFreqsAndPositions));
        let cjk_positions = Some((cjk, IndexRecordOption::WithFreqsAndPositions));
        if v4.is_some() {
            text("domains", false, raw)?;
            numeric("content_hash", false, true)?;
        }
        Ok(Self {
            url: text("url", true, raw)?,
            title: text("title", true, plain_positions)?,
            body: text("body", false, plain_positions)?,
            title_ja: text("title_ja", false, cjk_positions)?,
            body_ja: text("body_ja", false, cjk_positions)?,
            lang: text("lang", true, raw)?,
            url_text: text(
                "url_text",
                false,
                Some((plain, IndexRecordOption::WithFreqs)),
            )?,
            snippet: text("snippet", true, None)?,
            indexed_at: numeric(INDEXED_AT, v4.is_some(), v4.is_some())?,
            v4,
        })
    }

    pub(super) fn version(&self) -> u32 {
        if self.v4.is_some() {
            SCHEMA_VERSION
        } else {
            MIN_SCHEMA_VERSION
        }
    }
}

/// Builds the current schema.
///
/// New fields go last: a reader opened before a migration keeps addressing
/// segments by the field numbers of the old schema.
pub(super) fn build_schema() -> Schema {
    let text = |tokenizer: &str, option| {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenizer)
                .set_index_option(option),
        )
    };
    let plain = text(PLAIN_V4, IndexRecordOption::WithFreqsAndPositions);
    let cjk = text(CJK_V4, IndexRecordOption::WithFreqsAndPositions);
    let mut builder = Schema::builder();
    builder.add_text_field("url", STRING | STORED);
    builder.add_text_field("title", plain.clone() | STORED);
    builder.add_text_field("body", plain);
    builder.add_text_field("title_ja", cjk.clone());
    builder.add_text_field("body_ja", cjk);
    builder.add_text_field("lang", STRING | STORED);
    // The words of the host and path, so navigational queries ("tokio
    // tutorial") match pages whose URL says so.
    builder.add_text_field("url_text", text(PLAIN_V4, IndexRecordOption::WithFreqs));
    builder.add_text_field("snippet", STORED);
    builder.add_u64_field(INDEXED_AT, INDEXED | FAST | STORED);
    builder.add_text_field("domains", STRING);
    builder.add_u64_field("content_hash", FAST | STORED);
    builder.build()
}

/// The host and path of a URL as plain words ("docs.rs/tokio/latest" becomes
/// "docs rs tokio latest"); the tokenizer splits on punctuation.
pub(super) fn url_words(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => format!(
            "{} {}",
            parsed.host_str().unwrap_or(""),
            parsed.path().replace(['/', '-', '_', '.'], " ")
        ),
        Err(_) => url.to_string(),
    }
}

pub(super) fn canonical_domain_key(input: &str) -> Option<url::Host<String>> {
    let input = input.trim();
    let parsed = if input.contains("://") {
        url::Url::parse(input).ok()?
    } else {
        url::Url::parse(&format!("https://{input}")).ok()?
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    match parsed.host()? {
        url::Host::Domain(host) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host.len() > 253
                || host
                    .split('.')
                    .any(|label| label.is_empty() || label.len() > 63)
                || host.split('.').count() > 16
            {
                return None;
            }
            Some(url::Host::Domain(
                host.strip_prefix("www.").unwrap_or(&host).to_owned(),
            ))
        }
        url::Host::Ipv4(address) => Some(url::Host::Ipv4(address)),
        url::Host::Ipv6(address) => Some(url::Host::Ipv6(address)),
    }
}

/// Returns domain suffixes shortest first.
pub(super) fn domain_suffixes(url: &str) -> Vec<String> {
    if !url.contains("://") {
        return Vec::new();
    }
    match canonical_domain_key(url) {
        Some(url::Host::Domain(host)) => {
            let mut suffixes: Vec<String> = host
                .rmatch_indices('.')
                .map(|(dot, _)| host[dot + 1..].to_string())
                .collect();
            suffixes.push(host);
            suffixes
        }
        Some(address) => vec![address.to_string()],
        None => Vec::new(),
    }
}

/// Fingerprint of a page's text, stable across versions and platforms.
pub fn content_hash(title: &str, body: &str) -> u64 {
    let mut hasher = Sha256::new();
    // The length keeps text from moving between title and body unnoticed.
    hasher.update((title.len() as u64).to_le_bytes());
    hasher.update(title.as_bytes());
    hasher.update(body.as_bytes());
    let digest = hasher.finalize();
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_expand_to_their_domain_suffixes() {
        assert_eq!(
            domain_suffixes("https://doc.rust-lang.org/std/"),
            ["org", "rust-lang.org", "doc.rust-lang.org"]
        );
        assert_eq!(domain_suffixes("http://localhost:8080/"), ["localhost"]);
        assert_eq!(domain_suffixes("http://127.0.0.1/a"), ["127.0.0.1"]);
        assert_eq!(
            domain_suffixes("https://user@example.com./"),
            ["com", "example.com"]
        );
        assert!(domain_suffixes("not a url").is_empty());
    }

    #[test]
    fn dns_suffixes_reject_hosts_beyond_the_label_and_length_limits() {
        let many = format!("https://{}test/", "a.".repeat(5000));
        let too_many = format!("https://{}test/", "a.".repeat(16));
        let long_label = format!("https://{}.example/", "a".repeat(64));
        let long_host = format!("https://{}a/", format!("{}.", "a".repeat(63)).repeat(4));
        for url in [many, too_many, long_label, long_host] {
            assert!(domain_suffixes(&url).is_empty());
        }
    }

    #[test]
    fn schema_resolution_rejects_missing_and_incompatible_v4_fields() {
        let current = build_schema();
        let fields = serde_json::to_value(current)
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        for (name, remove) in [
            ("domains", true),
            ("content_hash", true),
            ("url", false),
            ("indexed_at", false),
            ("domains", false),
            ("content_hash", false),
        ] {
            let mut changed = fields.clone();
            let position = changed
                .iter()
                .position(|field| field["name"] == name)
                .unwrap();
            if remove {
                changed.remove(position);
            } else {
                let wrong_type = if changed[position]["type"] == "text" {
                    "indexed_at"
                } else {
                    "url"
                };
                let wrong = fields
                    .iter()
                    .find(|field| field["name"] == wrong_type)
                    .unwrap();
                changed[position] = wrong.clone();
                changed[position]["name"] = name.into();
            }
            let schema: Schema = serde_json::from_value(changed.into()).unwrap();
            assert!(Fields::resolve(&schema).is_err(), "{name}");
        }
    }

    #[test]
    fn content_hashes_separate_title_and_body() {
        assert_eq!(content_hash("a", "b"), content_hash("a", "b"));
        assert_ne!(content_hash("ab", "c"), content_hash("a", "bc"));
    }
}
