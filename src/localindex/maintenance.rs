//! Verification, compaction, backup, restore and migration of a local index.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
const SIDECARS: [&str; 3] = [SCHEDULE_FILE, URL_META_FILE, VECTORS_FILE];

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
    pub name: String,
    pub bytes: u64,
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
        Ok(verify_index(&self.path, &self.index))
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
        let bytes_before = directory_bytes(&self.path)?;
        let segments_before = match &self.writer {
            Some(writer) => {
                let mut slot = writer.lock().map_err(|_| "writer poisoned")?;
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
                merged?
            }
            None => self.merge_all(&mut new_writer(&self.index)?)?,
        };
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
        if !is_missing_or_empty(&dest)? {
            return Err(format!("backup destination {dest:?} is not empty"));
        }
        if dest.starts_with(resolve(&self.path)?) {
            return Err("a backup cannot be stored inside its index".to_string());
        }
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
        let mut text = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("serialise backup manifest: {error}"))?;
        text.push(b'\n');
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
        let read = || std::fs::read(&path).map_err(|error| format!("read {path:?}: {error}"));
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
    /// before the swap; on failure the target stays as it was. Fails while
    /// another process writes to the target. Open readers must be reopened
    /// when the schema version changed.
    pub fn restore(backup_dir: &Path, target_dir: &Path) -> Result<RestoreReport, String> {
        let manifest = read_manifest(backup_dir)?;
        let target = resolve(target_dir)?;
        if !is_missing_or_empty(&target)? && !looks_like_index(&target) {
            return Err(format!("{target:?} is not empty and not an index"));
        }
        let staging = Staging::create(&target, "restore")?;
        for file in &manifest.files {
            let copied = copy_file(backup_dir, &staging.path, &file.name)?;
            if copied != *file {
                return Err(format!(
                    "backup file {:?} does not match its checksum",
                    file.name
                ));
            }
        }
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
            if holds_only_index_files(&previous) {
                // The restore already succeeded; leftovers are only garbage.
                if std::fs::remove_dir_all(&previous).is_err() {
                    previous_dir = Some(previous);
                }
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
        let index = open_index(&source)??;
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
        let lock = lock_writer(&source)?;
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
    Ok(match Index::open(directory) {
        Ok(index) => {
            tokenizer::register(index.tokenizers())?;
            Ok(index)
        }
        Err(error) => Err(format!("open index at {path:?}: {error}")),
    })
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
    let file = open_regular(&path)?;
    let manifest: BackupManifest = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|error| format!("parse {path:?}: {error}"))?;
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(format!(
            "unsupported backup format {}",
            manifest.format_version
        ));
    }
    let mut names = BTreeSet::new();
    for file in &manifest.files {
        if !is_plain_name(&file.name) {
            return Err(format!("unsafe file name in backup: {:?}", file.name));
        }
        // Compared without case because some file systems ignore it.
        if !names.insert(file.name.to_lowercase()) {
            return Err(format!("duplicate file in backup: {:?}", file.name));
        }
    }
    if !names.contains(TANTIVY_META) {
        return Err(format!("the backup has no {TANTIVY_META}"));
    }
    Ok(manifest)
}

/// Whether a manifest entry names a file directly inside the backup.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !is_lock(name)
        && name != BACKUP_MANIFEST_FILE
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
}

fn is_lock(name: &str) -> bool {
    name.starts_with(".tantivy-") && name.ends_with(".lock")
}

fn remove_locks(dir: &Path) {
    for lock in [&*INDEX_WRITER_LOCK, &*META_LOCK] {
        let _ = std::fs::remove_file(dir.join(&lock.filepath));
    }
}

/// Whether deleting this directory would lose nothing but an index.
fn holds_only_index_files(dir: &Path) -> bool {
    let is_segment_file = |name: &str| {
        name.split_once('.').is_some_and(|(id, _)| {
            id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    };
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && ([TANTIVY_META, TANTIVY_MANAGED, INDEX_META_FILE].contains(&&*name)
                        || SIDECARS.contains(&&*name)
                        || is_lock(&name)
                        || is_segment_file(&name))
            })
        })
    })
}

/// Recognizes an index even after it lost its commit file.
fn looks_like_index(dir: &Path) -> bool {
    [TANTIVY_META, TANTIVY_MANAGED, INDEX_META_FILE]
        .iter()
        .any(|name| dir.join(name).is_file())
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
        _ => copy_file(source, dest, name).map(Some),
    }
}

/// Opens a file, refusing links and anything else that is not a plain file.
fn open_regular(path: &Path) -> Result<File, String> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| format!("read {path:?}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{path:?} is not a regular file"));
    }
    File::open(path).map_err(|error| format!("read {path:?}: {error}"))
}

/// Copies one file and describes the bytes that were written.
fn copy_file(source: &Path, dest: &Path, name: &str) -> Result<BackupFile, String> {
    let from = source.join(name);
    let to = dest.join(name);
    let mut reader = open_regular(&from)?;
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
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(|error| format!("write {to:?}: {error}"))?;
        bytes += read as u64;
    }
    writer
        .sync_all()
        .map_err(|error| format!("write {to:?}: {error}"))?;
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

/// Distinguishes temporary names within this process.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

fn temporary_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed)
    )
}

/// Writes a file so that readers see the old or the new content, never a mix.
pub(super) fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", temporary_suffix()));
    let temporary = path.with_file_name(name);
    let write = || -> std::io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("write {path:?}: {error}")
    })?;
    sync_parent(path);
    Ok(())
}

/// Makes a rename durable where directories can be synced.
fn sync_parent(path: &Path) {
    if cfg!(unix)
        && let Some(parent) = path.parent()
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
}

/// The real location of a directory that may not exist yet.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    let resolved = if path.exists() {
        path.canonicalize()
    } else {
        std::path::absolute(path).and_then(|path| match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if parent.exists() => Ok(parent.canonicalize()?.join(name)),
            _ => Ok(path),
        })
    };
    resolved.map_err(|error| format!("resolve {path:?}: {error}"))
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

/// A directory under construction, removed unless it is published.
struct Staging {
    path: PathBuf,
}

impl Staging {
    fn create(target: &Path, label: &str) -> Result<Self, String> {
        let path = sibling(target, &format!("{label}-{}", temporary_suffix()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create {parent:?}: {error}"))?;
        }
        std::fs::create_dir(&path).map_err(|error| format!("create {path:?}: {error}"))?;
        let staging = Self { path };
        if let Ok(metadata) = std::fs::metadata(target) {
            std::fs::set_permissions(&staging.path, metadata.permissions())
                .map_err(|error| format!("prepare {:?}: {error}", staging.path))?;
        }
        Ok(staging)
    }

    /// Moves the directory to `target`.
    ///
    /// `previous` names where an existing target goes, with the writer lock
    /// held on it. A failed swap moves it back.
    fn publish(
        self,
        target: &Path,
        previous: Option<(&Path, DirectoryLock)>,
    ) -> Result<(), String> {
        let Some((previous, lock)) = previous else {
            if target.exists() {
                // Only an empty directory can be removed this way.
                std::fs::remove_dir(target)
                    .map_err(|error| format!("replace {target:?}: {error}"))?;
            }
            std::fs::rename(&self.path, target)
                .map_err(|error| format!("create {target:?}: {error}"))?;
            sync_parent(target);
            return Ok(());
        };
        // Windows cannot rename a directory that holds an open file.
        let _lock = (!cfg!(windows)).then_some(lock);
        std::fs::rename(target, previous)
            .map_err(|error| format!("set {target:?} aside: {error}"))?;
        if let Err(error) = std::fs::rename(&self.path, target) {
            return Err(match std::fs::rename(previous, target) {
                Ok(()) => format!("replace {target:?}: {error}"),
                Err(rollback) => format!(
                    "replace {target:?}: {error}; the original is at {previous:?}: {rollback}"
                ),
            });
        }
        sync_parent(target);
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // After publishing, nothing is left at this path.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
