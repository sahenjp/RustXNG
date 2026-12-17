//! Index schemas, document fields and the metadata file beside the index.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy::Index;
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions,
};

use super::maintenance::write_atomic;
use super::tokenizer::{CJK_V4, PLAIN_V4};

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
        let text = match std::fs::read(&path) {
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
        Ok(Self {
            url: field("url")?,
            title: field("title")?,
            body: field("body")?,
            title_ja: field("title_ja")?,
            body_ja: field("body_ja")?,
            lang: field("lang")?,
            url_text: field("url_text")?,
            snippet: field("snippet")?,
            indexed_at: field(INDEXED_AT)?,
            v4: match (field("domains"), field("content_hash")) {
                (Ok(domains), Ok(content_hash)) => Some(FieldsV4 {
                    domains,
                    content_hash,
                }),
                _ => None,
            },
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

/// Every domain suffix of a URL's host, shortest first.
pub(super) fn domain_suffixes(url: &str) -> Vec<String> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Vec::new();
    };
    match parsed.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            let mut suffixes: Vec<String> = host
                .rmatch_indices('.')
                .map(|(dot, _)| host[dot + 1..].to_string())
                .collect();
            suffixes.push(host.to_string());
            suffixes
        }
        // The parts of an address are not domains.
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
    fn content_hashes_separate_title_and_body() {
        assert_eq!(content_hash("a", "b"), content_hash("a", "b"));
        assert_ne!(content_hash("ab", "c"), content_hash("a", "bc"));
    }
}
