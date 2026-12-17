//! Verification, compaction, backup, restore and migration of a local index.

use std::collections::{BTreeSet, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy::collector::Count;
use tantivy::directory::{
    Directory, DirectoryLock, INDEX_WRITER_LOCK, META_LOCK, ManagedDirectory, MmapDirectory,
};
use tantivy::indexer::{LogMergePolicy, NoMergePolicy};
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{Index, IndexWriter, ReloadPolicy, TantivyDocument, Term};

use crate::crawler::frontier::{FRONTIER_FILE, PriorityFrontier};

use super::files::{LimitedString, limited_string, open_checked, open_regular, read_bounded};
use super::schedule::SCHEDULE_FILE;
use super::schema::{Fields, INDEX_META_FILE, IndexMeta, SCHEMA_VERSION};
use super::vector::{VECTORS_FILE, VectorStore};
use super::{LocalIndex, Page, indexed_now, new_writer, tokenizer};

/// Lists the files of a backup with their checksums.
pub const BACKUP_MANIFEST_FILE: &str = "backup-manifest.json";
/// Per-URL crawl metadata kept inside the index directory.
pub const URL_META_FILE: &str = "url-meta.json";
/// Warning of a migration that had no full page text to index.
pub const BODY_REINDEXED_FROM_SNIPPET: &str = "body_reindexed_from_snippet";

const BACKUP_FORMAT_VERSION: u32 = 1;
const TANTIVY_META: &str = "meta.json";
const TANTIVY_MANAGED: &str = ".managed.json";
/// Optional files that belong to an index without being part of it.
const SIDECARS: [&str; 4] = [SCHEDULE_FILE, URL_META_FILE, VECTORS_FILE, FRONTIER_FILE];
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INDEX_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BACKUP_FILES: usize = 50_000;
const MAX_BACKUP_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Result of checking an index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    pub ok: bool,
    /// 0 when the schema could not be read.
    pub schema_version: u32,
    pub num_docs: u64,
    pub num_segments: usize,
    pub total_bytes: u64,
    pub checksum_ok: bool,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

/// Result of merging an index into one segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompactReport {
    pub segments_before: usize,
    pub segments_after: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// One file of a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFile {
    #[serde(deserialize_with = "limited_string::<_, 64>")]
    pub name: String,
    pub bytes: u64,
    #[serde(deserialize_with = "limited_string::<_, 64>")]
    pub sha256: String,
}

/// Content of a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
    pub schema_version: u32,
    pub num_docs: u64,
    pub total_bytes: u64,
    #[serde(deserialize_with = "bounded_list")]
    pub files: Vec<BackupFile>,
}

/// Result of restoring a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    pub schema_version: u32,
    pub num_docs: u64,
    pub files: usize,
    pub total_bytes: u64,
    /// The replaced directory, kept because it held more than an index.
    pub previous_dir: Option<PathBuf>,
}

/// Result of migrating an index to the current schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrateReport {
    /// False when the index already had the current schema.
    pub migrated: bool,
    pub from_version: u32,
    pub to_version: u32,
    pub num_docs: u64,
    /// The untouched original index.
    pub backup_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
}

impl LocalIndex {
    /// Check checksums, document counts and the files beside the index.
    ///
    /// Segment cleanup waits while the checksums are read.
    pub fn verify(&self) -> Result<VerifyReport, String> {
        Self::verify_dir(&self.path)
    }

    /// Like [`verify`](Self::verify), for an index that may not even open.
    ///
    /// Damage is reported; an error means there is no index to check.
    pub fn verify_dir(path: &Path) -> Result<VerifyReport, String> {
        match open_index(path)? {
            Ok(index) => Ok(verify_index(path, &index)),
            Err(error) => Ok(VerifyReport {
                total_bytes: directory_bytes(path)?,
                errors: vec![error],
                ..VerifyReport::default()
            }),
        }
    }

    /// Merge all segments into one and drop deleted documents for good.
    ///
    /// Commits pending changes first. On a read-only handle this takes the
    /// writer lock for the duration of the call.
    pub fn compact(&self) -> Result<CompactReport, String> {
        let Some(writer) = &self.writer else {
            let writer = Self::open_existing_writer(&self.path)?;
            if writer.index.schema() != self.index.schema() {
                return Err("the index schema changed; open the index again".to_string());
            }
            let report = writer.compact()?;
            self.reload()?;
            return Ok(report);
        };

        let mut slot = writer.lock().map_err(|_| "writer poisoned")?;
        validate_managed_file(&self.path)?;
        validate_managed_index(&self.index)?;
        let bytes_before = directory_bytes(&self.path)?;
        let mut current = slot.take().ok_or("index writer is closed")?;
        let committed = current.commit().map_err(|error| format!("commit: {error}"));
        // Background merges hold segments, so they must end first.
        let finished = current
            .wait_merging_threads()
            .map_err(|error| format!("finish merges: {error}"));
        let mut fresh = new_writer(&self.index)?;
        let merged = committed
            .and(finished)
            .and_then(|()| self.merge_all(&mut fresh));
        fresh.set_merge_policy(Box::new(LogMergePolicy::default()));
        *slot = Some(fresh);
        let segments_before = merged?;
        Ok(CompactReport {
            segments_before,
            segments_after: self.segment_count()?,
            bytes_before,
            bytes_after: directory_bytes(&self.path)?,
        })
    }

    fn segment_count(&self) -> Result<usize, String> {
        self.index
            .searchable_segment_ids()
            .map(|segments| segments.len())
            .map_err(|error| format!("list segments: {error}"))
    }

    fn merge_all(&self, writer: &mut IndexWriter) -> Result<usize, String> {
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let segments = self
            .index
            .searchable_segment_metas()
            .map_err(|error| format!("list segments: {error}"))?;
        if segments.len() > 1 || segments.iter().any(|segment| segment.has_deletes()) {
            let ids: Vec<_> = segments.iter().map(|segment| segment.id()).collect();
            writer
                .merge(&ids)
                .wait()
                .map_err(|error| format!("merge segments: {error}"))?;
        }
        let count = segments.len();
        writer
            .commit()
            .map_err(|error| format!("commit: {error}"))?;
        // Files stay alive while this handle or its reader refers to them.
        drop(segments);
        self.reload()?;
        writer
            .garbage_collect_files()
            .wait()
            .map_err(|error| format!("remove old segments: {error}"))?;
        Ok(count)
    }

    /// Copy the last commit and its sidecar files to a new directory.
    ///
    /// `dest` must be missing or empty and appears only once it is complete.
    /// Indexing may continue, but segment cleanup waits for the copy.
    pub fn backup(&self, dest: &Path) -> Result<BackupManifest, String> {
        let dest = resolve(dest)?;
        reject_overlap(&resolve(&self.path)?, &dest)?;
        if !is_missing_or_empty(&dest)? {
            return Err(format!("backup destination {dest:?} is not empty"));
        }
        let _operation_lock = lock_operation(&dest)?;
        let staging = Staging::create(&dest, "backup")?;
        let mut files = self.copy_commit(&staging.path)?;
        files.extend(copy_sidecars(&self.path, &staging.path)?);
        if let Some(file) = copy_optional(&self.path, &staging.path, INDEX_META_FILE)? {
            files.push(file);
        }
        files.sort_by(|left, right| left.name.cmp(&right.name));

        let report = Self::verify_dir(&staging.path)?;
        if !report.ok {
            return Err(format!(
                "the index is damaged: {}",
                report.errors.join("; ")
            ));
        }
        remove_locks(&staging.path);
        let manifest = BackupManifest {
            format_version: BACKUP_FORMAT_VERSION,
            created_at: indexed_now(),
            schema_version: report.schema_version,
            num_docs: report.num_docs,
            total_bytes: files.iter().map(|file| file.bytes).sum(),
            files,
        };
        validate_manifest(&manifest)?;
        let mut text = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("serialise backup manifest: {error}"))?;
        text.push(b'\n');
        if text.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("backup manifest exceeds its size limit".to_string());
        }
        write_atomic(&staging.path.join(BACKUP_MANIFEST_FILE), &text)?;
        staging.publish(&dest, None)?;
        Ok(manifest)
    }

    /// Copies the segments and Tantivy metadata of one commit.
    fn copy_commit(&self, dest: &Path) -> Result<Vec<BackupFile>, String> {
        let directory = self.index.directory();
        // Keeps every process from deleting the segments being copied.
        let _lock = lock_meta(directory)?;
        let (meta, segments) = self.read_commit()?;
        let mut files = Vec::new();
        let mut names = BTreeSet::from([TANTIVY_META.to_string()]);
        for path in segments.list_segment_files() {
            let name = path.to_string_lossy().into_owned();
            // Segments without deletions list a file that does not exist.
            if let Some(file) = copy_optional(&self.path, dest, &name)? {
                files.push(file);
                names.insert(name);
            }
        }
        files.push(write_hashed(dest, TANTIVY_META, &meta)?);
        let managed = serde_json::to_vec(&names)
            .map_err(|error| format!("serialise {TANTIVY_MANAGED}: {error}"))?;
        files.push(write_hashed(dest, TANTIVY_MANAGED, &managed)?);
        Ok(files)
    }

    /// The raw commit file with its parsed content.
    fn read_commit(&self) -> Result<(Vec<u8>, tantivy::IndexMeta), String> {
        let path = self.path.join(TANTIVY_META);
        let read = || {
            read_bounded(&path, MAX_INDEX_JSON_BYTES)
                .map_err(|error| format!("read {path:?}: {error}"))
        };
        let mut before = read()?;
        for _ in 0..100 {
            let segments = self
                .index
                .load_metas()
                .map_err(|error| format!("read commit: {error}"))?;
            // A commit between both reads would pair two different states.
            let after = read()?;
            if before == after {
                return Ok((before, segments));
            }
            before = after;
        }
        Err("the index is committing too often to be copied".to_string())
    }

    /// Replace `target_dir` with the index of a backup.
    ///
    /// Every file is checked against the manifest and the copy is verified
    /// before publication. An interrupted swap keeps the original at the
    /// sibling recovery path. Open readers must reopen after schema changes.
    pub fn restore(backup_dir: &Path, target_dir: &Path) -> Result<RestoreReport, String> {
        let backup = resolve(backup_dir)?;
        let target = resolve(target_dir)?;
        reject_overlap(&backup, &target)?;
        let manifest = read_manifest(&backup)?;
        let _operation_lock = lock_operation(&target)?;
        if !is_missing_or_empty(&target)? && !looks_like_index(&target) {
            return Err(format!("{target:?} is not empty and not an index"));
        }
        let staging = Staging::create(&target, "restore")?;
        for file in &manifest.files {
            let copied = copy_file(&backup, &staging.path, &file.name, Some(file.bytes))?;
            if copied != *file {
                return Err(format!(
                    "backup file {:?} does not match its checksum",
                    file.name
                ));
            }
        }
        validate_staged_files(&staging.path, &manifest)?;
        let report = Self::verify_dir(&staging.path)?;
        if !report.ok {
            return Err(format!(
                "the backup is damaged: {}",
                report.errors.join("; ")
            ));
        }
        if report.num_docs != manifest.num_docs || report.schema_version != manifest.schema_version
        {
            return Err("the backup does not match its manifest".to_string());
        }
        let mut previous_dir = None;
        if target.exists() {
            let lock = lock_writer(&target)?;
            let previous = unused_sibling(&target, "previous")?;
            staging.publish(&target, Some((&previous, lock)))?;
            if remove_old_index(&previous) {
                sync_parent(&previous)?;
            } else {
                previous_dir = Some(previous);
            }
        } else {
            staging.publish(&target, None)?;
        }
        Ok(RestoreReport {
            schema_version: report.schema_version,
            num_docs: report.num_docs,
            files: manifest.files.len(),
            total_bytes: manifest.total_bytes,
            previous_dir,
        })
    }

    /// Rebuild an index of an older schema with the current one.
    ///
    /// The original is kept beside the migrated index. Older schemas did not
    /// store the page text, so `body` only holds the stored snippet until the
    /// pages are crawled again.
    pub fn migrate(dir: &Path) -> Result<MigrateReport, String> {
        let source = resolve(dir)?;
        let _operation_lock = lock_operation(&source)?;
        let index = open_index(&source)??;
        let lock = lock_writer(&source)?;
        let fields = Fields::resolve(&index.schema())
            .map_err(|error| format!("the index at {source:?} was {error}"))?;
        let from_version = fields.version();
        if from_version == SCHEMA_VERSION {
            let num_docs = Self::open(&source)?.document_count();
            return Ok(MigrateReport {
                migrated: false,
                from_version,
                to_version: SCHEMA_VERSION,
                num_docs,
                backup_dir: None,
                warnings: Vec::new(),
            });
        }
        let before = verify_index(&source, &index);
        if !before.ok {
            return Err(format!(
                "the index is damaged: {}",
                before.errors.join("; ")
            ));
        }
        let staging = Staging::create(&source, "migrate")?;
        {
            let target = Self::open_for_write(&staging.path)?;
            copy_documents(&index, &fields, &target)?;
            target.compact()?;
            let now = indexed_now();
            let created_at = IndexMeta::load(&source)?.map_or(now, |meta| meta.created_at);
            let mut meta = IndexMeta::current(&target.index, created_at);
            meta.migrated_at = Some(now);
            meta.save(&staging.path)?;
        }
        copy_sidecars(&source, &staging.path)?;
        let after = Self::verify_dir(&staging.path)?;
        if !after.ok {
            return Err(format!(
                "the migrated index is damaged: {}",
                after.errors.join("; ")
            ));
        }
        if after.num_docs != before.num_docs {
            return Err(format!(
                "migration kept {} of {} documents",
                after.num_docs, before.num_docs
            ));
        }
        drop(index);
        let backup = unused_sibling(&source, &format!("v{from_version}-backup"))?;
        staging.publish(&source, Some((&backup, lock)))?;
        Ok(MigrateReport {
            migrated: true,
            from_version,
            to_version: SCHEMA_VERSION,
            num_docs: after.num_docs,
            backup_dir: Some(backup),
            warnings: vec![format!(
                "{BODY_REINDEXED_FROM_SNIPPET}: schema {from_version} did not store page text; \
                 crawl again to restore full-text matches"
            )],
        })
    }
}

fn copy_documents(source: &Index, fields: &Fields, target: &LocalIndex) -> Result<(), String> {
    let reader = source
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(|error| format!("reader: {error}"))?;
    for segment in reader.searcher().segment_readers() {
        let store = segment
            .get_store_reader(1)
            .map_err(|error| format!("open document store: {error}"))?;
        for document in store.iter::<TantivyDocument>(segment.alive_bitset()) {
            let document = document.map_err(|error| format!("doc: {error}"))?;
            let text = |field| {
                document
                    .get_first(field)
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
            };
            let snippet = text(fields.snippet);
            let indexed_at = document
                .get_first(fields.indexed_at)
                .and_then(|value| value.as_u64())
                .unwrap_or_default();
            target.add_at(
                &Page {
                    url: text(fields.url),
                    title: text(fields.title),
                    body: snippet,
                    lang: text(fields.lang),
                    snippet,
                },
                indexed_at,
            )?;
        }
    }
    Ok(())
}

/// Opens the Tantivy index of a directory.
///
/// The outer error means there is no index, the inner one that it is damaged.
fn open_index(path: &Path) -> Result<Result<Index, String>, String> {
    if !path.is_dir() {
        return Err(format!("no index at {path:?}"));
    }
    let directory = MmapDirectory::open(path).map_err(|error| format!("open {path:?}: {error}"))?;
    if !Index::exists(&directory).map_err(|error| format!("inspect {path:?}: {error}"))? {
        return Err(format!("no index at {path:?}"));
    }
    Ok((|| {
        read_commit_metadata(path)?;
        validate_managed_file(path)?;
        let index =
            Index::open(directory).map_err(|error| format!("open index at {path:?}: {error}"))?;
        validate_managed_index(&index)?;
        tokenizer::register(index.tokenizers())?;
        Ok(index)
    })())
}

fn verify_index(path: &Path, index: &Index) -> VerifyReport {
    let mut report = VerifyReport::default();
    match directory_bytes(path) {
        Ok(bytes) => report.total_bytes = bytes,
        Err(error) => report.errors.push(error),
    }
    let fields = match Fields::resolve(&index.schema()) {
        Ok(fields) => {
            report.schema_version = fields.version();
            Some(fields)
        }
        Err(error) => {
            report.errors.push(format!("the index was {error}"));
            None
        }
    };
    let committed_docs = check_segments(index, &mut report).unwrap_or_else(|error| {
        report.checksum_ok = false;
        report.errors.push(error);
        0
    });
    if fields.is_some() {
        match IndexMeta::load(path) {
            Ok(Some(meta)) => {
                if let Err(error) = meta.check(report.schema_version) {
                    report.errors.push(error);
                }
            }
            Ok(None) if report.schema_version == SCHEMA_VERSION => {
                report
                    .warnings
                    .push(format!("{INDEX_META_FILE} is missing"));
            }
            Ok(None) => report.warnings.push(format!(
                "schema {} can be migrated to {SCHEMA_VERSION}",
                report.schema_version
            )),
            Err(error) => report.errors.push(error),
        }
    }
    if let Err(error) = PriorityFrontier::load_checkpoint(&path.join(FRONTIER_FILE))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        report.errors.push(error.to_string());
    }
    let vectors = VectorStore::open(path).unwrap_or_else(|error| {
        report.errors.push(error);
        None
    });
    // Opening a damaged segment is not safe to attempt.
    if report.checksum_ok
        && let Some(fields) = &fields
        && let Err(error) = check_documents(index, fields, committed_docs, vectors, &mut report)
    {
        report.errors.push(error);
    }
    report.ok = report.checksum_ok && report.errors.is_empty();
    report
}

/// Checks the files of the last commit and returns its document count.
fn check_segments(index: &Index, report: &mut VerifyReport) -> Result<u64, String> {
    let directory = index.directory();
    let _lock = lock_meta(directory)?;
    let metas = index
        .load_metas()
        .map_err(|error| format!("read commit: {error}"))?;
    report.num_segments = metas.segments.len();
    let mut damaged: BTreeSet<PathBuf> = index
        .validate_checksum()
        .map_err(|error| format!("validate checksums: {error}"))?
        .into_iter()
        .collect();
    // Tantivy only checks files it recorded as its own.
    let managed: HashSet<PathBuf> = directory.list_managed_files();
    for path in metas.list_segment_files() {
        if managed.contains(&path) || !directory.exists(&path).unwrap_or(false) {
            continue;
        }
        report
            .warnings
            .push(format!("{path:?} is missing from {TANTIVY_MANAGED}"));
        if !directory.validate_checksum(&path).unwrap_or(false) {
            damaged.insert(path);
        }
    }
    report.checksum_ok = damaged.is_empty();
    report.errors.extend(
        damaged
            .iter()
            .map(|path| format!("{path:?} does not match its checksum")),
    );
    Ok(count_documents(&metas))
}

fn count_documents(metas: &tantivy::IndexMeta) -> u64 {
    metas
        .segments
        .iter()
        .map(|segment| u64::from(segment.num_docs()))
        .sum()
}

fn check_documents(
    index: &Index,
    fields: &Fields,
    committed_docs: u64,
    vectors: Option<VectorStore>,
    report: &mut VerifyReport,
) -> Result<(), String> {
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(|error| format!("open segments: {error}"))?;
    let searcher = reader.searcher();
    report.num_docs = searcher.num_docs();
    if report.num_docs != committed_docs {
        // A commit may have landed between the two counts.
        let current = index
            .load_metas()
            .map_err(|error| format!("read commit: {error}"))?;
        if report.num_docs != count_documents(&current) {
            report.errors.push(format!(
                "{} documents are readable but the commit lists {committed_docs}",
                report.num_docs
            ));
        }
    }
    let mut orphans = 0_usize;
    for url in vectors.iter().flat_map(VectorStore::urls) {
        let query = TermQuery::new(
            Term::from_field_text(fields.url, url),
            IndexRecordOption::Basic,
        );
        let found = searcher
            .search(&query, &Count)
            .map_err(|error| format!("find document: {error}"))?;
        orphans += usize::from(found == 0);
    }
    if orphans > 0 {
        report
            .warnings
            .push(format!("{orphans} vectors belong to pages not indexed"));
    }
    Ok(())
}

fn lock_meta(directory: &ManagedDirectory) -> Result<DirectoryLock, String> {
    directory
        .acquire_lock(&META_LOCK)
        .map_err(|error| format!("lock index metadata: {error}"))
}

fn lock_writer(path: &Path) -> Result<DirectoryLock, String> {
    MmapDirectory::open(path)
        .map_err(|error| format!("open {path:?}: {error}"))?
        .acquire_lock(&INDEX_WRITER_LOCK)
        .map_err(|error| format!("another process writes to {path:?}: {error}"))
}

fn read_manifest(backup_dir: &Path) -> Result<BackupManifest, String> {
    let path = backup_dir.join(BACKUP_MANIFEST_FILE);
    let bytes = read_bounded(&path, MAX_MANIFEST_BYTES)
        .map_err(|error| format!("read {path:?}: {error}"))?;
    let manifest =
        serde_json::from_slice(&bytes).map_err(|error| format!("parse {path:?}: {error}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn bounded_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Visitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "a list of at most {MAX_BACKUP_FILES} files")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut items = Vec::new();
            while items.len() < MAX_BACKUP_FILES {
                match seq.next_element()? {
                    Some(item) => items.push(item),
                    None => return Ok(items),
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::invalid_length(
                    MAX_BACKUP_FILES + 1,
                    &self,
                ));
            }
            Ok(items)
        }
    }

    deserializer.deserialize_seq(Visitor(std::marker::PhantomData))
}

fn validate_manifest(manifest: &BackupManifest) -> Result<(), String> {
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(format!(
            "unsupported backup format {}",
            manifest.format_version
        ));
    }
    if manifest.files.len() > MAX_BACKUP_FILES {
        return Err("too many files in backup".to_string());
    }
    let mut names = HashSet::new();
    let mut total = 0_u64;
    for file in &manifest.files {
        if ![TANTIVY_META, TANTIVY_MANAGED, INDEX_META_FILE].contains(&file.name.as_str())
            && !SIDECARS.contains(&file.name.as_str())
            && !is_segment_file(&file.name)
        {
            return Err(format!("unsafe file name in backup: {:?}", file.name));
        }
        if !names.insert(file.name.to_ascii_lowercase()) {
            return Err(format!("duplicate file in backup: {:?}", file.name));
        }
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("invalid checksum for {:?}", file.name));
        }
        total = total
            .checked_add(file.bytes)
            .filter(|total| *total <= MAX_BACKUP_BYTES)
            .ok_or("backup exceeds the 4 GiB byte budget")?;
    }
    if !names.contains(TANTIVY_META) {
        return Err(format!("the backup has no {TANTIVY_META}"));
    }
    if total != manifest.total_bytes {
        return Err("backup size does not match its manifest".to_string());
    }
    Ok(())
}

fn is_segment_file(name: &str) -> bool {
    if name.len() > 64 {
        return false;
    }
    let Some((id, component)) = name.split_once('.') else {
        return false;
    };
    id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && (matches!(
            component,
            "store" | "term" | "idx" | "pos" | "fast" | "fieldnorm" | "hotcache" | "del"
        ) || component.strip_suffix(".del").is_some_and(|stamp| {
            stamp.parse::<u64>().is_ok() && stamp.bytes().all(|byte| byte.is_ascii_digit())
        }))
}

fn is_managed_file(name: &str) -> bool {
    name == TANTIVY_META
        || is_segment_file(name)
        || name
            .strip_suffix(".temp")
            .is_some_and(|name| name.ends_with(".store") && is_segment_file(name))
}

#[derive(Deserialize)]
struct ManagedFiles(#[serde(deserialize_with = "bounded_list")] Vec<LimitedString<64>>);

fn read_managed(path: &Path) -> Result<Vec<String>, String> {
    let file = path.join(TANTIVY_MANAGED);
    let bytes = match read_bounded(&file, MAX_INDEX_JSON_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read {file:?}: {error}")),
    };
    let ManagedFiles(names) =
        serde_json::from_slice(&bytes).map_err(|error| format!("parse {file:?}: {error}"))?;
    if names.iter().any(|name| !is_managed_file(&name.0)) {
        return Err(format!("unsafe file name in {TANTIVY_MANAGED}"));
    }
    Ok(names.into_iter().map(|name| name.0).collect())
}

pub(super) fn validate_managed_file(path: &Path) -> Result<(), String> {
    read_managed(path).map(|_| ())
}

pub(super) fn validate_managed_index(index: &Index) -> Result<(), String> {
    if index
        .directory()
        .list_managed_files()
        .iter()
        .any(|path| !path.to_str().is_some_and(is_managed_file))
    {
        return Err(format!("unsafe file name in {TANTIVY_MANAGED}"));
    }
    Ok(())
}

pub(super) fn read_commit_metadata(dir: &Path) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Deletes {
        num_deleted_docs: u32,
        #[serde(rename = "opstamp")]
        _opstamp: u64,
    }

    #[derive(Deserialize)]
    struct Segment {
        #[serde(rename = "segment_id")]
        _segment_id: tantivy::index::SegmentId,
        max_doc: u32,
        deletes: Option<Deletes>,
    }

    #[derive(Deserialize)]
    struct Commit {
        #[serde(deserialize_with = "bounded_list")]
        segments: Vec<Segment>,
        #[serde(rename = "schema")]
        _schema: tantivy::schema::Schema,
        #[serde(rename = "opstamp")]
        _opstamp: u64,
        #[serde(default)]
        persisted_custom_extensions: Vec<String>,
    }

    let path = dir.join(TANTIVY_META);
    let bytes = read_bounded(&path, MAX_INDEX_JSON_BYTES)
        .map_err(|error| format!("read {path:?}: {error}"))?;
    let commit: Commit =
        serde_json::from_slice(&bytes).map_err(|error| format!("parse {path:?}: {error}"))?;
    if commit.segments.iter().any(|segment| {
        segment
            .deletes
            .as_ref()
            .is_some_and(|deletes| deletes.num_deleted_docs > segment.max_doc)
    }) {
        return Err(format!("invalid document counts in {path:?}"));
    }
    if !commit.persisted_custom_extensions.is_empty() {
        return Err("custom Tantivy segment extensions are unsupported".to_string());
    }
    Ok(())
}

fn validate_staged_files(dir: &Path, manifest: &BackupManifest) -> Result<(), String> {
    validate_managed_file(dir)?;
    let committed = open_index(dir)??
        .load_metas()
        .map_err(|error| format!("read staged commit: {error}"))?
        .list_segment_files();
    let names: HashSet<&str> = manifest
        .files
        .iter()
        .map(|file| file.name.as_str())
        .collect();
    if names
        .iter()
        .any(|name| is_segment_file(name) && !committed.contains(Path::new(name)))
    {
        return Err("backup contains files outside the committed segments".to_string());
    }
    for name in read_managed(dir)? {
        if !names.contains(name.as_str())
            || (name != TANTIVY_META && !committed.contains(Path::new(&name)))
        {
            return Err(format!("uncommitted file in {TANTIVY_MANAGED}"));
        }
    }
    // Only commit files verified against the manifest can enter the GC list.
    let managed: BTreeSet<_> = names
        .into_iter()
        .filter(|name| *name == TANTIVY_META || committed.contains(Path::new(name)))
        .collect();
    let bytes =
        serde_json::to_vec(&managed).map_err(|error| format!("encode managed files: {error}"))?;
    write_atomic(&dir.join(TANTIVY_MANAGED), &bytes)
}

fn remove_locks(dir: &Path) {
    for lock in [&*INDEX_WRITER_LOCK, &*META_LOCK] {
        let _ = std::fs::remove_file(dir.join(&lock.filepath));
    }
}

fn remove_old_index(dir: &Path) -> bool {
    let known_file = |entry: std::fs::DirEntry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        let known = [TANTIVY_META, TANTIVY_MANAGED, INDEX_META_FILE].contains(&name)
            || SIDECARS.contains(&name)
            || [&*INDEX_WRITER_LOCK, &*META_LOCK]
                .iter()
                .any(|lock| lock.filepath == Path::new(name))
            || is_segment_file(name);
        (known && entry.file_type().ok()?.is_file()).then(|| entry.path())
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let Some(files) = entries
        .map(|entry| known_file(entry.ok()?))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    for file in files {
        if std::fs::remove_file(file).is_err() {
            return false;
        }
    }
    std::fs::remove_dir(dir).is_ok()
}

fn looks_like_index(dir: &Path) -> bool {
    read_commit_metadata(dir).is_ok()
}

fn is_missing_or_empty(path: &Path) -> Result<bool, String> {
    match std::fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!("read {path:?}: {error}")),
    }
}

/// Total size of the files directly inside a directory.
fn directory_bytes(path: &Path) -> Result<u64, String> {
    let entries = std::fs::read_dir(path).map_err(|error| format!("read {path:?}: {error}"))?;
    let mut total = 0;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {path:?}: {error}"))?;
        // A concurrent commit may remove files during the walk.
        if let Ok(metadata) = entry.metadata()
            && metadata.is_file()
        {
            total += metadata.len();
        }
    }
    Ok(total)
}

fn copy_sidecars(source: &Path, dest: &Path) -> Result<Vec<BackupFile>, String> {
    let mut files = Vec::new();
    for name in SIDECARS {
        files.extend(copy_optional(source, dest, name)?);
    }
    Ok(files)
}

fn copy_optional(source: &Path, dest: &Path, name: &str) -> Result<Option<BackupFile>, String> {
    match std::fs::symlink_metadata(source.join(name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => copy_file(source, dest, name, None).map(Some),
    }
}

fn copy_file(
    source: &Path,
    dest: &Path,
    name: &str,
    declared: Option<u64>,
) -> Result<BackupFile, String> {
    let from = source.join(name);
    let to = dest.join(name);
    let reader = open_regular(&from).map_err(|error| format!("read {from:?}: {error}"))?;
    let actual = reader
        .metadata()
        .map_err(|error| format!("stat {from:?}: {error}"))?
        .len();
    let expected = declared.unwrap_or(actual);
    if actual != expected || expected > MAX_BACKUP_BYTES {
        return Err(format!(
            "backup file {name:?} does not match its checksum size"
        ));
    }
    let mut reader = reader.take(expected + 1);
    let mut writer = File::create_new(&to).map_err(|error| format!("create {to:?}: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut bytes = 0;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("read {from:?}: {error}"))?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        if bytes > expected {
            break;
        }
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(|error| format!("write {to:?}: {error}"))?;
    }
    if bytes != expected {
        return Err(format!("backup file {name:?} changed size during copy"));
    }
    writer
        .sync_all()
        .map_err(|error| format!("sync {to:?}: {error}"))?;
    Ok(BackupFile {
        name: name.to_string(),
        bytes,
        sha256: hex(&hasher.finalize()),
    })
}

fn write_hashed(dest: &Path, name: &str, content: &[u8]) -> Result<BackupFile, String> {
    write_atomic(&dest.join(name), content)?;
    Ok(BackupFile {
        name: name.to_string(),
        bytes: content.len() as u64,
        sha256: hex(&Sha256::digest(content)),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(parent_dir(path))?;
        file.write_all(content)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    };
    write().map_err(|error| format!("write {path:?}: {error}"))?;
    sync_parent(path)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("sync {path:?}: {error}"))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_parent(path: &Path) -> Result<(), String> {
    sync_directory(parent_dir(path))
}

pub(super) fn resolve(path: &Path) -> Result<PathBuf, String> {
    let resolve_inner = || -> std::io::Result<PathBuf> {
        let mut resolved = PathBuf::new();
        for component in std::path::absolute(path)?.components() {
            match component {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => {
                    resolved.push(name);
                    match resolved.symlink_metadata() {
                        Ok(_) => resolved = resolved.canonicalize()?,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                other => resolved.push(other),
            }
        }
        Ok(resolved)
    };
    resolve_inner().map_err(|error| format!("resolve {path:?}: {error}"))
}

fn reject_overlap(source: &Path, destination: &Path) -> Result<(), String> {
    if source.starts_with(destination) || destination.starts_with(source) {
        return Err("source and destination directories overlap".to_string());
    }
    Ok(())
}

pub(super) fn lock_operation(path: &Path) -> Result<File, String> {
    let parent = parent_dir(path);
    std::fs::create_dir_all(parent).map_err(|error| format!("create {parent:?}: {error}"))?;
    let lock = sibling(path, "rxng-op.lock")?;
    let file = open_checked(
        &lock,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
    .map_err(|error| format!("open operation lock {lock:?}: {error}"))?;
    file.try_lock()
        .map_err(|error| format!("lock index writer {path:?}: {error}"))?;
    let recovery = sibling(path, "rxng-recovery")?;
    match recovery.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(file),
        Err(error) => Err(format!("inspect {recovery:?}: {error}")),
        Ok(_) => Err(format!(
            "an interrupted index replacement left the original at {recovery:?}"
        )),
    }
}

/// A path beside `path`, so that both can be swapped by renaming.
fn sibling(path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let mut name = path
        .file_name()
        .ok_or_else(|| format!("{path:?} has no name"))?
        .to_os_string();
    name.push(format!(".{suffix}"));
    Ok(path.with_file_name(name))
}

fn unused_sibling(path: &Path, label: &str) -> Result<PathBuf, String> {
    let first = sibling(path, label)?;
    if std::fs::symlink_metadata(&first).is_err() {
        return Ok(first);
    }
    for number in 2..10_000 {
        let candidate = sibling(path, &format!("{label}-{number}"))?;
        if std::fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(format!("too many copies of {path:?}"))
}

struct Staging {
    path: PathBuf,
    _temporary: tempfile::TempDir,
}

impl Staging {
    fn create(target: &Path, label: &str) -> Result<Self, String> {
        let parent = parent_dir(target);
        std::fs::create_dir_all(parent).map_err(|error| format!("create {parent:?}: {error}"))?;
        let temporary = tempfile::Builder::new()
            .prefix(label)
            .tempdir_in(parent)
            .map_err(|error| format!("stage beside {target:?}: {error}"))?;
        let path = temporary.path().join("index");
        std::fs::create_dir(&path).map_err(|error| format!("create {path:?}: {error}"))?;
        if let Ok(metadata) = std::fs::metadata(target) {
            std::fs::set_permissions(&path, metadata.permissions())
                .map_err(|error| format!("prepare {path:?}: {error}"))?;
        }
        Ok(Self {
            path,
            _temporary: temporary,
        })
    }

    fn publish(
        self,
        target: &Path,
        previous: Option<(&Path, DirectoryLock)>,
    ) -> Result<(), String> {
        sync_directory(&self.path)?;
        let Some((previous, lock)) = previous else {
            #[cfg(windows)]
            if target.exists() {
                std::fs::remove_dir(target)
                    .map_err(|error| format!("replace {target:?}: {error}"))?;
            }
            std::fs::rename(&self.path, target)
                .map_err(|error| format!("create {target:?}: {error}"))?;
            return sync_parent(target);
        };
        // The stable operation lock stays held across both renames.
        let _lock = (!cfg!(windows)).then_some(lock);
        let recovery = sibling(target, "rxng-recovery")?;
        std::fs::rename(target, &recovery)
            .map_err(|error| format!("set {target:?} aside: {error}"))?;
        sync_parent(target).map_err(|error| format!("{error}; original at {recovery:?}"))?;
        if let Err(error) = std::fs::rename(&self.path, target) {
            std::fs::rename(&recovery, target).map_err(|rollback| {
                format!("replace {target:?}: {error}; original at {recovery:?}: {rollback}")
            })?;
            sync_parent(target)?;
            return Err(format!("replace {target:?}: {error}"));
        }
        sync_parent(target).map_err(|error| format!("{error}; original at {recovery:?}"))?;
        std::fs::rename(&recovery, previous).map_err(|error| {
            format!("keep original at {previous:?}: {error}; original at {recovery:?}")
        })?;
        sync_parent(previous).map_err(|error| format!("{error}; original at {previous:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_file_validation_rejects_traversal_and_unexpected_paths() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "../sentinel.txt",
            "/meta.json",
            "dir\\meta.json",
            ".",
            "0123456789abcdef0123456789abcdef.pdf",
        ] {
            let bytes = serde_json::to_vec(&[name]).unwrap();
            std::fs::write(dir.path().join(TANTIVY_MANAGED), bytes).unwrap();
            assert!(validate_managed_file(dir.path()).is_err(), "{name}");
        }
    }
}
