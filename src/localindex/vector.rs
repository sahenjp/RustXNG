//! Optional embedding vectors kept next to a local index.
//!
//! Layout of the file, little-endian: magic, version, dimension and count,
//! then per entry the URL length, the URL and the normalized vector, and
//! finally the SHA-256 of everything before it.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::maintenance::write_atomic;
use super::{Hit, LocalIndex, MAX_SEARCH_WINDOW};

/// Vector file kept inside the index directory.
pub const VECTORS_FILE: &str = "vectors.bin";

const MAGIC: &[u8; 4] = b"RXV1";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 16;
const CHECKSUM_BYTES: usize = 32;
const MAX_DIMENSION: usize = 65_536;
/// Rank constant of reciprocal rank fusion.
const RRF_K: f32 = 60.0;
/// Fewest candidates taken from each ranking before fusion.
const MIN_CANDIDATES: usize = 50;

/// Embedding vectors by page URL, normalized to unit length.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VectorStore {
    dimension: usize,
    urls: Vec<String>,
    values: Vec<f32>,
}

impl VectorStore {
    /// Loads and verifies the vectors of an index; none when it has none.
    pub fn open(index_dir: &Path) -> Result<Option<Self>, String> {
        let path = index_dir.join(VECTORS_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {path:?}: {error}")),
        };
        Self::decode(&bytes)
            .map(Some)
            .map_err(|error| format!("{path:?}: {error}"))
    }

    /// Replaces the vectors of an index atomically.
    ///
    /// Vectors are normalized here. All must share one dimension, be finite
    /// and nonzero, and belong to distinct URLs.
    pub fn save_atomic(index_dir: &Path, entries: &[(String, Vec<f32>)]) -> Result<(), String> {
        let bytes = Self::encode(entries)?;
        write_atomic(&index_dir.join(VECTORS_FILE), &bytes)
    }

    fn encode(entries: &[(String, Vec<f32>)]) -> Result<Vec<u8>, String> {
        let dimension = entries.first().map_or(0, |(_, vector)| vector.len());
        if !entries.is_empty() && !(1..=MAX_DIMENSION).contains(&dimension) {
            return Err(format!("unsupported vector dimension {dimension}"));
        }
        let count = u32::try_from(entries.len()).map_err(|_| "too many vectors")?;
        let mut bytes = Vec::with_capacity(
            HEADER_BYTES + CHECKSUM_BYTES + entries.len() * (64 + 4 * dimension),
        );
        bytes.extend_from_slice(MAGIC);
        for value in [VERSION, dimension as u32, count] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut seen = HashSet::with_capacity(entries.len());
        for (url, vector) in entries {
            if !seen.insert(url.as_str()) {
                return Err(format!("duplicate vector for {url}"));
            }
            if vector.len() != dimension {
                return Err(format!(
                    "vector for {url} has dimension {}, expected {dimension}",
                    vector.len()
                ));
            }
            let vector = normalized(vector)
                .ok_or_else(|| format!("vector for {url} is zero or not finite"))?;
            let length = u32::try_from(url.len()).map_err(|_| "URL is too long")?;
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.extend_from_slice(url.as_bytes());
            for value in vector {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        let checksum = Sha256::digest(&bytes);
        bytes.extend_from_slice(&checksum);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < HEADER_BYTES + CHECKSUM_BYTES || !bytes.starts_with(MAGIC) {
            return Err("not a vector file".to_string());
        }
        let (content, checksum) = bytes.split_at(bytes.len() - CHECKSUM_BYTES);
        if Sha256::digest(content)[..] != *checksum {
            return Err("checksum mismatch".to_string());
        }
        let mut rest = &content[MAGIC.len()..];
        let version = take_u32(&mut rest)?;
        if version != VERSION {
            return Err(format!("unsupported vector file version {version}"));
        }
        let dimension = take_u32(&mut rest)? as usize;
        let count = take_u32(&mut rest)? as usize;
        if dimension > MAX_DIMENSION || (dimension == 0 && count > 0) {
            return Err(format!("unsupported vector dimension {dimension}"));
        }
        // A forged count must not size an allocation the file cannot fill.
        if count > rest.len() / (4 + 4 * dimension) {
            return Err("truncated vector file".to_string());
        }
        let mut urls = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(count * dimension);
        for _ in 0..count {
            let length = take_u32(&mut rest)? as usize;
            let url = std::str::from_utf8(take(&mut rest, length)?)
                .map_err(|_| "URL is not UTF-8".to_string())?;
            urls.push(url.to_string());
            let (components, _) = take(&mut rest, 4 * dimension)?.as_chunks();
            values.extend(components.iter().copied().map(f32::from_le_bytes));
        }
        if !rest.is_empty() {
            return Err("trailing data in vector file".to_string());
        }
        if values.iter().any(|value| !value.is_finite()) {
            return Err("vector is not finite".to_string());
        }
        Ok(Self {
            dimension,
            urls,
            values,
        })
    }

    pub fn len(&self) -> usize {
        self.urls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }

    /// Length every vector and every query must have; 0 for an empty store.
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.urls.iter().map(String::as_str)
    }

    /// Returns the `top_k` most similar URLs with their cosine similarity.
    ///
    /// A query that is zero, not finite or of another dimension matches nothing.
    pub fn search(&self, query_vec: &[f32], top_k: usize) -> Vec<(String, f32)> {
        if top_k == 0 || self.is_empty() || query_vec.len() != self.dimension {
            return Vec::new();
        }
        let Some(query) = normalized(query_vec) else {
            return Vec::new();
        };
        let mut scored: Vec<(usize, f32)> = self
            .values
            .chunks_exact(self.dimension)
            .map(|vector| dot(vector, &query))
            .enumerate()
            .collect();
        let order = |left: &(usize, f32), right: &(usize, f32)| -> Ordering {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| self.urls[left.0].cmp(&self.urls[right.0]))
        };
        if top_k < scored.len() {
            scored.select_nth_unstable_by(top_k, order);
            scored.truncate(top_k);
        }
        scored.sort_unstable_by(order);
        scored
            .into_iter()
            .map(|(entry, score)| (self.urls[entry].clone(), score))
            .collect()
    }
}

fn take<'a>(rest: &mut &'a [u8], length: usize) -> Result<&'a [u8], String> {
    let (head, tail) = rest
        .split_at_checked(length)
        .ok_or("truncated vector file")?;
    *rest = tail;
    Ok(head)
}

fn take_u32(rest: &mut &[u8]) -> Result<u32, String> {
    let bytes = take(rest, 4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// The vector at unit length; none when it has no direction.
fn normalized(vector: &[f32]) -> Option<Vec<f32>> {
    // f64 keeps the squares of large components finite.
    let norm = vector
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt();
    (norm.is_finite() && norm > 0.0).then(|| {
        vector
            .iter()
            .map(|&value| (f64::from(value) / norm) as f32)
            .collect()
    })
}

/// Dot product in independent lanes, which the compiler can vectorize.
fn dot(left: &[f32], right: &[f32]) -> f32 {
    const LANES: usize = 8;
    let mut sums = [0.0_f32; LANES];
    let (left, left_tail) = left.as_chunks::<LANES>();
    let (right, right_tail) = right.as_chunks::<LANES>();
    for (a, b) in left.iter().zip(right) {
        for lane in 0..LANES {
            sums[lane] += a[lane] * b[lane];
        }
    }
    let tail: f32 = left_tail.iter().zip(right_tail).map(|(a, b)| a * b).sum();
    sums.iter().sum::<f32>() + tail
}

/// Vectors loaded from a file with this modification time and size.
pub(super) struct CachedVectors {
    modified: Option<SystemTime>,
    bytes: u64,
    store: Arc<VectorStore>,
}

impl LocalIndex {
    /// The current vectors, reread only after the file was replaced.
    fn vectors(&self) -> Result<Option<Arc<VectorStore>>, String> {
        let mut cached = self.vectors.lock().map_err(|_| "vector cache poisoned")?;
        let path = self.path.join(VECTORS_FILE);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                *cached = None;
                return Ok(None);
            }
            Err(error) => return Err(format!("read {path:?}: {error}")),
        };
        let modified = metadata.modified().ok();
        let bytes = metadata.len();
        if let Some(current) = cached.as_ref()
            && current.modified == modified
            && current.bytes == bytes
        {
            return Ok(Some(Arc::clone(&current.store)));
        }
        let Some(store) = VectorStore::open(&self.path)?.map(Arc::new) else {
            return Ok(None);
        };
        *cached = Some(CachedVectors {
            modified,
            bytes,
            store: Arc::clone(&store),
        });
        Ok(Some(store))
    }

    /// Rank pages by BM25 and, when available, by embedding similarity.
    ///
    /// The rankings are joined by reciprocal rank fusion and `score` is the
    /// fused score. `alpha` is the weight of the vector ranking: 0 is BM25
    /// alone, 1 is vectors alone. Without a query vector or stored vectors this
    /// is [`search`](Self::search).
    pub fn search_hybrid_vector(
        &self,
        query: &str,
        query_vec: Option<&[f32]>,
        limit: usize,
        alpha: f32,
    ) -> Result<Vec<Hit>, String> {
        let Some(query_vec) = query_vec else {
            return self.search(query, limit);
        };
        if !(0.0..=1.0).contains(&alpha) {
            return Err(format!("vector weight {alpha} is not between 0 and 1"));
        }
        let Some(store) = self.vectors()?.filter(|store| !store.is_empty()) else {
            return self.search(query, limit);
        };
        if query_vec.len() != store.dimension() {
            return Err(format!(
                "query vector has dimension {}, the index uses {}",
                query_vec.len(),
                store.dimension()
            ));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        if limit > MAX_SEARCH_WINDOW {
            return Err(format!(
                "local search window exceeds {MAX_SEARCH_WINDOW} results"
            ));
        }
        let candidates = limit
            .saturating_mul(4)
            .clamp(MIN_CANDIDATES, MAX_SEARCH_WINDOW);
        let contribution = |weight: f32, rank: usize| weight / (RRF_K + rank as f32 + 1.0);

        let mut hits = self.search(query, candidates)?;
        let mut positions = HashMap::with_capacity(hits.len());
        for (rank, hit) in hits.iter_mut().enumerate() {
            hit.score = contribution(1.0 - alpha, rank);
            positions.insert(hit.url.clone(), rank);
        }
        for (rank, (url, similarity)) in store.search(query_vec, candidates).into_iter().enumerate()
        {
            let position = match positions.get(&url) {
                Some(&position) => position,
                None => {
                    // Vectors can outlive the page they were made for.
                    let Some(document) = self.stored_document(&url)? else {
                        continue;
                    };
                    hits.push(self.hit(&document, 0.0));
                    hits.len() - 1
                }
            };
            hits[position].score += contribution(alpha, rank);
            hits[position].semantic = Some(similarity);
        }
        hits.retain(|hit| hit.score > 0.0);
        hits.sort_by(|left, right| right.score.total_cmp(&left.score));
        hits.truncate(limit);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(String, Vec<f32>)> {
        vec![
            ("https://a.example/".to_string(), vec![3.0, 4.0, 0.0]),
            ("https://b.example/".to_string(), vec![0.0, 0.0, 2.0]),
        ]
    }

    #[test]
    fn a_valid_checksum_does_not_excuse_a_malformed_file() {
        let reseal = |content: &[u8]| {
            let mut bytes = content.to_vec();
            bytes.extend_from_slice(&Sha256::digest(content));
            bytes
        };
        let encoded = VectorStore::encode(&entries()).unwrap();
        let content = &encoded[..encoded.len() - CHECKSUM_BYTES];
        assert!(VectorStore::decode(&reseal(content)).is_ok());
        for end in HEADER_BYTES..content.len() {
            assert!(VectorStore::decode(&reseal(&content[..end])).is_err());
        }
        for (offset, value) in [(4, 2_u32), (8, u32::MAX), (8, 0), (12, u32::MAX), (12, 1)] {
            let mut forged = content.to_vec();
            forged[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(VectorStore::decode(&reseal(&forged)).is_err());
        }
    }

    #[test]
    fn dot_products_cover_every_component() {
        for length in [1, 7, 8, 9, 19] {
            let ones = vec![1.0; length];
            assert_eq!(dot(&ones, &ones), length as f32);
        }
    }

    #[test]
    fn unusable_vectors_are_rejected() {
        for vector in [vec![], vec![0.0, 0.0], vec![f32::NAN, 1.0]] {
            assert!(VectorStore::encode(&[("u".to_string(), vector)]).is_err());
        }
        let mut mixed = entries();
        mixed[1].1.pop();
        assert!(VectorStore::encode(&mixed).is_err());
        let mut duplicate = entries();
        duplicate[1].0 = duplicate[0].0.clone();
        assert!(VectorStore::encode(&duplicate).is_err());
    }
}
