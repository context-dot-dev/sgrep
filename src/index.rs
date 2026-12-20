//! Query-independent chunks, postings and vectors, published atomically.
use crate::cache::{Cache, IndexCache};
use crate::{
    Args, CODE, Chunk, ModelChoice, Result, TEXT, candidates, chunk_files, embed,
    identifier_pattern, rank, source_files, source_root, term_counts,
};
use memmap2::Mmap;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// Every embedding the index makes goes through here, so tests can observe (and replace) it.
fn embed_texts(texts: Vec<String>, model: &crate::Model, assets: &Cache) -> Result<Vec<Vec<f32>>> {
    #[cfg(test)]
    if let Some(vectors) = tests::fake_embed(&texts) {
        return Ok(vectors);
    }
    embed(texts, model, assets)
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Stamp {
    path: std::path::PathBuf,
    digest: [u8; 32],
}

fn manifest(path: &Path) -> Result<Vec<Stamp>> {
    let (root, files) = source_files(path)?;
    files
        .into_par_iter()
        .map(|path| {
            let mut file = File::open(root.join(&path))?;
            let mut digest = Sha256::new();
            let mut buffer = [0; 65536];
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
            Ok(Stamp {
                path,
                digest: digest.finalize().into(),
            })
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    manifest: Vec<Stamp>,
    revision: String,
    tokenizer_sha256: String,
    weights_sha256: String,
    count: usize,
    total_length: usize,
    vectors: usize,
    chunks: usize,
    terms: usize,
    term_count: usize,
}

fn put(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u64).to_le_bytes());
}
fn number(data: &[u8], offset: usize) -> Result<usize> {
    let bytes = data
        .get(offset..offset.checked_add(8).ok_or("index overflow")?)
        .ok_or("truncated index")?;
    Ok(usize::try_from(u64::from_le_bytes(bytes.try_into()?))?)
}
fn record(data: &[u8], table: usize, i: usize) -> Result<&[u8]> {
    let at = table
        .checked_add(i.checked_mul(8).ok_or("index overflow")?)
        .ok_or("index overflow")?;
    let start = number(data, at)?;
    let end = number(data, at + 8)?;
    data.get(start..end)
        .ok_or_else(|| "invalid index record".into())
}
fn records(out: &mut Vec<u8>, rows: impl IntoIterator<Item = Vec<u8>>) -> usize {
    let rows: Vec<_> = rows.into_iter().collect();
    let table = out.len();
    let mut offset = table + (rows.len() + 1) * 8;
    for row in &rows {
        put(out, offset);
        offset += row.len();
    }
    put(out, offset);
    for row in rows {
        out.extend(row);
    }
    table
}

struct Index {
    map: Mmap,
    header: Header,
    start: usize,
}
impl Index {
    /// Opens a valid index of the right format and model. With `stamps`, also requires that it
    /// describes exactly those files; without, any manifest is accepted (to reuse its chunks).
    fn open(
        file: &Path,
        stamps: Option<&[Stamp]>,
        choice: ModelChoice,
        max_bytes: u64,
    ) -> Result<Self> {
        if !std::fs::symlink_metadata(file)?.is_file() {
            return Err("not a regular index file".into());
        }
        let file = File::open(file)?;
        if file.metadata()?.len() > max_bytes {
            return Err("index exceeds cache budget".into());
        }
        // Writers replace the cache atomically; mapped files are never modified in place.
        let map = unsafe { Mmap::map(&file)? };
        if map.get(..8) != Some(b"SGREPIX1") {
            return Err("invalid index magic".into());
        }
        let start = 16usize
            .checked_add(number(&map, 8)?)
            .ok_or("index overflow")?;
        let header: Header = serde_json::from_slice(map.get(16..start).ok_or("truncated index")?)?;
        if header.version != 4
            || stamps.is_some_and(|stamps| header.manifest != stamps)
            || (choice == ModelChoice::Code && header.revision != CODE.revision)
            || (choice == ModelChoice::Text && header.revision != TEXT.revision)
            || ![CODE.revision, TEXT.revision].contains(&header.revision.as_str())
        {
            return Err("stale index".into());
        }
        let model = if header.revision == CODE.revision {
            &CODE
        } else {
            &TEXT
        };
        if header.tokenizer_sha256 != model.tokenizer.sha256
            || header.weights_sha256 != model.weights.sha256
        {
            return Err("stale model in index".into());
        }
        let end = map.len().checked_sub(4).ok_or("truncated index")?;
        if start > end {
            return Err("truncated index".into());
        }
        let checksum = u32::from_le_bytes(map.get(end..).ok_or("truncated index")?.try_into()?);
        if crc32fast::hash(map.get(..end).ok_or("truncated index")?) != checksum {
            return Err("corrupt index".into());
        }
        let index = Self { map, header, start };
        let n = index.header.count;
        if n.checked_mul(256 * 4)
            .and_then(|len| index.header.vectors.checked_add(len))
            .is_none_or(|end| end > index.data().len())
        {
            return Err("invalid vector index".into());
        }
        file.set_modified(std::time::SystemTime::now())?;
        Ok(index)
    }
    fn data(&self) -> &[u8] {
        &self.map[self.start..self.map.len() - 4]
    }
    /// The stored embedding of chunk `i` (validated by `open`).
    fn vector(&self, i: usize) -> &[u8] {
        &self.data()[self.header.vectors + i * 256 * 4..][..256 * 4]
    }
    /// Stored chunks, parsed, with their term counts restored.
    fn stored_chunks(&self) -> Result<Vec<Chunk>> {
        (0..self.header.count)
            .into_par_iter()
            .map(|i| {
                let mut chunk: Chunk =
                    serde_json::from_slice(record(self.data(), self.header.chunks, i)?)?;
                chunk.counts = term_counts(&chunk.path, &chunk.content);
                Ok(chunk)
            })
            .collect()
    }
    fn lexical(&self, terms: &[String]) -> Result<Vec<f64>> {
        let h = &self.header;
        let data = self.data();
        let mut scores = vec![0.0; h.count];
        for term in terms {
            let mut low = 0;
            let mut high = h.term_count;
            while low < high {
                let mid = (low + high) / 2;
                let row = record(data, h.terms, mid)?;
                let len = number(row, 0)?;
                let word = row.get(8..8 + len).ok_or("invalid posting")?;
                match word.cmp(term.as_bytes()) {
                    std::cmp::Ordering::Less => low = mid + 1,
                    std::cmp::Ordering::Greater => high = mid,
                    std::cmp::Ordering::Equal => {
                        let postings = row.get(8 + len..).ok_or("invalid posting")?;
                        if postings.len() % 24 != 0 {
                            return Err("invalid posting size".into());
                        }
                        let df = (postings.len() / 24) as f64;
                        let idf = (1.0 + (h.count as f64 - df + 0.5) / (df + 0.5)).ln();
                        for posting in postings.chunks_exact(24) {
                            let id = number(posting, 0)?;
                            let count = number(posting, 8)? as f64;
                            let length = number(posting, 16)? as f64;
                            *scores.get_mut(id).ok_or("invalid posting id")? += idf * count * 2.5
                                / (count
                                    + 1.5
                                        * (0.25
                                            + 0.75 * length
                                                / (h.total_length as f64 / h.count.max(1) as f64)
                                                    .max(1.0)));
                        }
                        break;
                    }
                }
            }
        }
        Ok(scores)
    }
    fn search(&self, args: &Args, terms: &[String], assets: &Cache) -> Result<Vec<Chunk>> {
        let model = if self.header.revision == CODE.revision {
            &CODE
        } else {
            &TEXT
        };
        let query = embed_texts(vec![args.query.clone()], model, assets)?.remove(0);
        let lexical = self.lexical(terms)?;
        let vectors = &self.data()[self.header.vectors..][..self.header.count * 256 * 4];
        let similarities: Vec<f64> = vectors
            .chunks_exact(256 * 4)
            .map(|row| {
                row.chunks_exact(4)
                    .zip(&query)
                    .map(|(v, q)| f32::from_le_bytes(v.try_into().unwrap()) * q)
                    .sum::<f32>() as f64
            })
            .collect();
        if similarities.iter().any(|s| !s.is_finite()) {
            return Err("invalid index vector".into());
        }
        let mut exact = HashSet::new();
        if let Some((pattern, literals)) = identifier_pattern(&args.query)? {
            for i in 0..self.header.count {
                let row = record(self.data(), self.header.chunks, i)?;
                if literals
                    .iter()
                    .any(|literal| memchr::memmem::find(row, literal.as_bytes()).is_some())
                {
                    let chunk: Chunk = serde_json::from_slice(row)?;
                    if pattern.is_match(&chunk.content) {
                        exact.insert(i);
                    }
                }
            }
        }
        rank(
            args,
            self.header.count,
            &lexical,
            &similarities,
            Vec::new(),
            &exact,
            |i| {
                Ok(serde_json::from_slice(record(
                    self.data(),
                    self.header.chunks,
                    i,
                )?)?)
            },
        )
    }
}

/// Removes later duplicates of a (path, start, end) chunk, keeping `origin` aligned.
fn dedupe(chunks: &mut Vec<Chunk>, origin: &mut Vec<Option<usize>>) {
    let mut seen = HashSet::new();
    let mut keep = chunks
        .iter()
        .map(|c| seen.insert((c.path.clone(), c.start, c.end)));
    origin.retain(|_| keep.next().unwrap_or(false));
    let mut seen = HashSet::new();
    chunks.retain(|c| seen.insert((c.path.clone(), c.start, c.end)));
}

/// The chunks `candidates` would produce for `stamps`, taking those of files whose path and
/// digest match `previous` from it instead of re-reading them, in the same order.
/// Returns the chunks and, for reused ones, their position in `previous`; `None` when nothing
/// can be reused.
#[allow(clippy::type_complexity)]
fn carry(
    previous: &Index,
    path: &Path,
    stamps: &[Stamp],
    expected: &HashMap<PathBuf, [u8; 32]>,
) -> Result<Option<(Vec<Chunk>, Vec<Option<usize>>)>> {
    let old: HashMap<&Path, &[u8; 32]> = previous
        .header
        .manifest
        .iter()
        .map(|stamp| (stamp.path.as_path(), &stamp.digest))
        .collect();
    let unchanged: Vec<bool> = stamps
        .iter()
        .map(|stamp| old.get(stamp.path.as_path()) == Some(&&stamp.digest))
        .collect();
    // Chunks record the path as `candidates` writes it; two files sharing one would be
    // ambiguous (and deduplicated by a full build), so leave those corpora to a full build.
    let name = |path: &Path| {
        path.strip_prefix(".")
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    };
    let names: Vec<String> = stamps.iter().map(|stamp| name(&stamp.path)).collect();
    if !unchanged.contains(&true) || names.iter().collect::<HashSet<_>>().len() != names.len() {
        return Ok(None);
    }
    let changed: Vec<PathBuf> = stamps
        .iter()
        .zip(&unchanged)
        .filter(|(_, unchanged)| !**unchanged)
        .map(|(stamp, _)| stamp.path.clone())
        .collect();
    let mut stored: Vec<Option<Chunk>> = previous.stored_chunks()?.into_iter().map(Some).collect();
    let mut rows: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, chunk) in stored.iter().enumerate() {
        if let Some(chunk) = chunk {
            rows.entry(chunk.path.clone()).or_default().push(i);
        }
    }
    // New and changed files are chunked in manifest order, so they interleave with the rest.
    let mut fresh = chunk_files(source_root(path), &changed, Some(expected))?
        .into_iter()
        .peekable();
    let (mut chunks, mut origin) = (Vec::new(), Vec::new());
    for (name, unchanged) in names.iter().zip(&unchanged) {
        if *unchanged {
            for &i in rows.get(name).map(Vec::as_slice).unwrap_or_default() {
                chunks.push(stored[i].take().ok_or("duplicate stored chunk")?);
                origin.push(Some(i));
            }
        } else {
            while let Some(chunk) = fresh.next_if(|chunk| &chunk.path == name) {
                chunks.push(chunk);
                origin.push(None);
            }
        }
    }
    if fresh.next().is_some() {
        return Err("index chunks out of order".into());
    }
    Ok(Some((chunks, origin)))
}

fn build(
    args: &Args,
    path: &Path,
    stamps: Vec<Stamp>,
    file: &Path,
    assets: &Cache,
    cache: &IndexCache,
    previous: Option<&Index>,
) -> Result<Option<Index>> {
    let expected: HashMap<PathBuf, [u8; 32]> = stamps
        .iter()
        .map(|stamp| (stamp.path.clone(), stamp.digest))
        .collect();
    // Chunks of files whose path and content are unchanged come from the previous index (with
    // their stored vectors); `origin[i]` is that chunk's position there, `None` for new ones.
    let (mut chunks, mut origin) = match previous
        .map(|previous| carry(previous, path, &stamps, &expected))
        .transpose()?
        .flatten()
    {
        Some(carried) => carried,
        None => {
            let chunks = candidates(path, Some(&expected))?;
            let origin = vec![None; chunks.len()];
            (chunks, origin)
        }
    };
    dedupe(&mut chunks, &mut origin);
    if chunks.iter().fold(0u64, |n, c| {
        n.saturating_add(c.content.len() as u64)
            .saturating_add(256 * 4)
    }) > cache.max_bytes
    {
        return Ok(None);
    }
    let prose = chunks.iter().all(|c| crate::is_prose(&c.path));
    let model = if args.model == ModelChoice::Text || (args.model == ModelChoice::Auto && prose) {
        &TEXT
    } else {
        &CODE
    };
    let previous = previous.filter(|previous| previous.header.revision == model.revision);
    if previous.is_none() && origin.iter().any(Option::is_some) {
        // Stored vectors came from another model: start over with every file.
        chunks = candidates(path, Some(&expected))?;
        origin = vec![None; chunks.len()];
        dedupe(&mut chunks, &mut origin);
    }
    let mut vectors = if origin.iter().all(Option::is_some) {
        Vec::new()
    } else {
        embed_texts(
            chunks
                .iter()
                .zip(&origin)
                .filter(|(_, origin)| origin.is_none())
                .map(|(c, _)| format!("{}\n{}", c.path, c.content))
                .collect(),
            model,
            assets,
        )?
    }
    .into_iter();
    let mut data = Vec::new();
    for origin in &origin {
        match (origin, previous) {
            (Some(i), Some(previous)) => data.extend_from_slice(previous.vector(*i)),
            _ => {
                for value in vectors.next().ok_or("missing embedding")? {
                    data.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
    let mut postings: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    let mut total = 0usize;
    for (i, chunk) in chunks.iter().enumerate() {
        let length = chunk.counts.values().sum::<usize>();
        total += length;
        for (term, count) in &chunk.counts {
            let row = postings.entry(term).or_default();
            put(row, i);
            put(row, *count);
            put(row, length);
        }
    }
    let chunk_table = records(
        &mut data,
        chunks
            .iter()
            .map(serde_json::to_vec)
            .collect::<std::result::Result<Vec<_>, _>>()?,
    );
    let term_count = postings.len();
    let terms = records(
        &mut data,
        postings.into_iter().map(|(term, posting)| {
            let mut row = Vec::new();
            put(&mut row, term.len());
            row.extend_from_slice(term.as_bytes());
            row.extend(posting);
            row
        }),
    );
    // Do not publish a snapshot if files changed during construction.
    if manifest(path)? != stamps {
        return Err("source changed while building index; retry search".into());
    }
    let header = Header {
        version: 4,
        manifest: stamps,
        revision: model.revision.into(),
        tokenizer_sha256: model.tokenizer.sha256.into(),
        weights_sha256: model.weights.sha256.into(),
        count: chunks.len(),
        total_length: total,
        vectors: 0,
        chunks: chunk_table,
        terms,
        term_count,
    };
    let header_bytes = serde_json::to_vec(&header)?;
    let mut bytes = b"SGREPIX1".to_vec();
    put(&mut bytes, header_bytes.len());
    bytes.extend(header_bytes);
    bytes.extend(data);
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    if bytes.len() as u64 > cache.max_bytes {
        return Ok(None);
    }
    let _lock = cache.maintain(Some((file, bytes.len() as u64)))?;
    let mut temporary = tempfile::Builder::new()
        .prefix("sgrep-index-")
        .suffix(".tmp")
        .tempfile_in(&cache.directory)?;
    temporary.write_all(&bytes)?;
    temporary.persist(file)?;
    Ok(Some(Index::open(
        file,
        Some(&header.manifest),
        args.model,
        cache.max_bytes,
    )?))
}

pub fn search(
    args: &Args,
    path: &Path,
    terms: &[String],
    assets: &Cache,
) -> Result<Option<Vec<Chunk>>> {
    let Some(cache) = IndexCache::new(args.cache_dir.as_deref())? else {
        return Ok(None);
    };
    let mut identity = Sha256::new();
    identity.update(path.as_os_str().as_encoded_bytes());
    identity.update([args.model as u8]);
    let name: String = identity
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let file = cache.directory.join(format!("index-{name}.bin"));
    let stamps = manifest(path)?;
    let loaded = {
        let _lock = match cache.maintain(None) {
            Ok(lock) => lock,
            Err(error) => {
                eprintln!("sgrep: could not use search cache: {error}");
                return Ok(None);
            }
        };
        if args.refresh_cache {
            None
        } else {
            Index::open(&file, None, args.model, cache.max_bytes).ok()
        }
    };
    // A valid index of other file contents is not searched, but its chunks and vectors for the
    // files that did not change are reused by `build`.
    let (index, previous) = match loaded {
        Some(index) if index.header.manifest == stamps => (Some(index), None),
        other => (None, other),
    };
    if stamps.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if let Some(index) = index {
        let results = if index.header.count == 0 {
            Ok(Vec::new())
        } else {
            index.search(args, terms, assets)
        };
        if let Ok(results) = results {
            return Ok((manifest(path)? == stamps).then_some(results));
        }
    }
    match build(args, path, stamps, &file, assets, &cache, previous.as_ref()) {
        Ok(Some(index)) => {
            if index.header.count == 0 {
                return Ok(Some(Vec::new()));
            }
            let results = index.search(args, terms, assets)?;
            Ok((manifest(path)? == index.header.manifest).then_some(results))
        }
        Ok(None) => Ok(None),
        Err(error) => {
            eprintln!("sgrep: could not save search index: {error}");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::cell::RefCell;

    thread_local! {
        /// Texts handed to the embedder on this thread; `None` means use the real model.
        static EMBEDDED: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    /// Deterministic stand-in for the static embedding model: a normalised sum of one
    /// pseudo-random 256-wide vector per word, so equal text gives equal vectors and shared
    /// words give similar ones. Records every text it is asked to embed.
    pub(super) fn fake_embed(texts: &[String]) -> Option<Vec<Vec<f32>>> {
        EMBEDDED.with(|log| {
            let mut log = log.borrow_mut();
            let log = log.as_mut()?;
            log.extend(texts.iter().cloned());
            Some(
                texts
                    .iter()
                    .map(|text| {
                        let mut vector = vec![0f32; 256];
                        for word in crate::words(text) {
                            let mut state = word.bytes().fold(0xcbf29ce484222325u64, |h, b| {
                                (h ^ b as u64).wrapping_mul(0x100000001b3)
                            });
                            for x in vector.iter_mut() {
                                state ^= state << 13;
                                state ^= state >> 7;
                                state ^= state << 17;
                                *x += (state % 2001) as f32 / 1000.0 - 1.0;
                            }
                        }
                        let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt() + 1e-32;
                        vector.iter().map(|x| x / norm).collect()
                    })
                    .collect(),
            )
        })
    }

    /// One CLI-equivalent search; returns the results and the chunk texts that were embedded
    /// (the query itself is excluded).
    fn run(cache: &Path, root: &Path, query: &str, refresh: bool) -> (Vec<Chunk>, Vec<String>) {
        EMBEDDED.with(|log| *log.borrow_mut() = Some(Vec::new()));
        let cache_dir = cache.to_str().unwrap();
        let root = root.canonicalize().unwrap();
        let mut argv = vec![
            "sgrep",
            "--cache-dir",
            cache_dir,
            "--json",
            "--explain",
            "-n",
            "50",
        ];
        if refresh {
            argv.push("--refresh-cache");
        }
        argv.push(query);
        argv.push(root.to_str().unwrap());
        let args = Args::parse_from(argv);
        let mut terms = crate::words(query);
        terms.sort();
        terms.dedup();
        let assets = Cache::new(None, false).unwrap();
        let results = search(&args, &root, &terms, &assets)
            .unwrap()
            .expect("index should be used");
        let embedded = EMBEDDED.with(|log| log.borrow_mut().take().unwrap());
        (
            results,
            embedded.into_iter().filter(|text| text != query).collect(),
        )
    }

    fn paragraph(topic: &str, n: usize) -> String {
        (0..n)
            .map(|i| {
                format!(
                    "Section {i} about {topic}. The {topic} procedure number {i} describes how operators handle {topic} \
                     incidents, who is paged, and which dashboards to read first. "
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Eight prose files; `big.md` splits into several chunks.
    fn corpus() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, topic, n) in [
            ("alpha.md", "billing", 3),
            ("beta.md", "deployment", 3),
            ("gamma.md", "databases", 3),
            ("delta.md", "shipping", 3),
            ("epsilon.md", "monitoring", 3),
            ("zeta.md", "onboarding", 3),
            ("eta.txt", "security", 3),
            ("big.md", "rollback", 40),
        ] {
            std::fs::write(dir.path().join(name), paragraph(topic, n)).unwrap();
        }
        dir
    }

    fn assert_same(a: &[Chunk], b: &[Chunk]) {
        assert!(!a.is_empty());
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert_eq!(
                (&x.path, x.start, x.end, &x.content),
                (&y.path, y.start, y.end, &y.content)
            );
            let (sx, sy) = (x.scores.as_ref().unwrap(), y.scores.as_ref().unwrap());
            for (u, v) in [
                (sx.bm25, sy.bm25),
                (sx.semantic, sy.semantic),
                (sx.bm25_relative, sy.bm25_relative),
                (sx.semantic_relative, sy.semantic_relative),
                (sx.fused, sy.fused),
            ] {
                assert!(
                    (u - v).abs() < 1e-9,
                    "score drift {u} vs {v} for {}:{}",
                    x.path,
                    x.start
                );
            }
            assert_eq!(sx.exact_identifier, sy.exact_identifier);
        }
    }

    /// Full rebuild of the current state in an empty cache: the reference answer.
    fn reference(root: &Path, query: &str) -> (Vec<Chunk>, Vec<String>) {
        let cache = tempfile::tempdir().unwrap();
        run(cache.path(), root, query, false)
    }

    #[test]
    fn unchanged_corpus_embeds_nothing() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let (first, cold) = run(cache.path(), root.path(), "rollback procedure", false);
        assert!(cold.len() > 8);
        let (second, warm) = run(cache.path(), root.path(), "rollback procedure", false);
        assert!(warm.is_empty());
        assert_same(&first, &second);
    }

    #[test]
    fn changed_file_is_the_only_one_embedded_and_results_match_a_full_rebuild() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let query = "zebrafish migration";
        let (_, cold) = run(cache.path(), root.path(), query, false);
        std::fs::write(
            root.path().join("beta.md"),
            format!(
                "{}\nZebrafish migration notes live here.\n",
                paragraph("deployment", 3)
            ),
        )
        .unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), query, false);
        assert!(!embedded.is_empty());
        assert!(embedded.len() < cold.len());
        assert!(
            embedded.iter().all(|text| text.starts_with("beta.md\n")),
            "{embedded:?}"
        );
        assert_eq!(incremental[0].path, "beta.md");
        let (full, all) = reference(root.path(), query);
        assert_eq!(all.len(), cold.len());
        assert_same(&incremental, &full);
        // The merged index is itself current: the next search embeds nothing.
        let (again, none) = run(cache.path(), root.path(), query, false);
        assert!(none.is_empty());
        assert_same(&again, &full);
    }

    #[test]
    fn a_file_that_shrinks_or_grows_keeps_every_other_file_intact() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        run(cache.path(), root.path(), "rollback", false);
        std::fs::write(root.path().join("big.md"), paragraph("rollback", 2)).unwrap();
        std::fs::write(root.path().join("alpha.md"), paragraph("billing", 60)).unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), "rollback billing", false);
        assert!(
            embedded
                .iter()
                .all(|t| t.starts_with("big.md\n") || t.starts_with("alpha.md\n"))
        );
        let (full, _) = reference(root.path(), "rollback billing");
        assert_same(&incremental, &full);
    }

    #[test]
    fn a_removed_file_disappears() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let query = "shipping incidents";
        let (before, _) = run(cache.path(), root.path(), query, false);
        assert!(before.iter().any(|c| c.path == "delta.md"));
        std::fs::remove_file(root.path().join("delta.md")).unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), query, false);
        assert!(embedded.is_empty(), "nothing needs embedding: {embedded:?}");
        assert!(incremental.iter().all(|c| c.path != "delta.md"));
        let (full, _) = reference(root.path(), query);
        assert_same(&incremental, &full);
    }

    #[test]
    fn an_added_file_appears() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let query = "kubernetes autoscaling";
        run(cache.path(), root.path(), query, false);
        std::fs::write(
            root.path().join("aaa-new.md"),
            "Kubernetes autoscaling is configured per cluster.\n",
        )
        .unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), query, false);
        assert!(!embedded.is_empty());
        assert!(
            embedded.iter().all(|text| text.starts_with("aaa-new.md\n")),
            "{embedded:?}"
        );
        assert_eq!(incremental[0].path, "aaa-new.md");
        let (full, _) = reference(root.path(), query);
        assert_same(&incremental, &full);
    }

    #[test]
    fn refresh_cache_still_rebuilds_everything() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let (_, cold) = run(cache.path(), root.path(), "rollback", false);
        let (refreshed, again) = run(cache.path(), root.path(), "rollback", true);
        assert_eq!(again.len(), cold.len());
        let (plain, _) = reference(root.path(), "rollback");
        assert_same(&refreshed, &plain);
        // ... also when a single file changed: refresh does not reuse the stale index.
        std::fs::write(root.path().join("zeta.md"), paragraph("onboarding", 4)).unwrap();
        let (_, forced) = run(cache.path(), root.path(), "rollback", true);
        let (_, all) = reference(root.path(), "rollback");
        assert_eq!(forced.len(), all.len());
    }

    #[test]
    fn adding_code_to_a_prose_corpus_switches_model_and_rebuilds_everything() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let (_, cold) = run(cache.path(), root.path(), "rollback", false);
        std::fs::write(
            root.path().join("run.py"),
            "def rollback():\n    return 1\n",
        )
        .unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), "rollback", false);
        assert_eq!(embedded.len(), cold.len() + 1);
        let (full, _) = reference(root.path(), "rollback");
        assert_same(&incremental, &full);
    }

    #[test]
    fn a_corrupt_previous_index_falls_back_to_a_full_rebuild() {
        let (root, cache) = (corpus(), tempfile::tempdir().unwrap());
        let (_, cold) = run(cache.path(), root.path(), "rollback", false);
        for entry in std::fs::read_dir(cache.path().join("index")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "bin") {
                let mut bytes = std::fs::read(&path).unwrap();
                let at = bytes.len() / 2;
                bytes[at] ^= 0xff;
                std::fs::write(&path, bytes).unwrap();
            }
        }
        std::fs::write(root.path().join("zeta.md"), paragraph("onboarding", 4)).unwrap();
        let (incremental, embedded) = run(cache.path(), root.path(), "rollback", false);
        let (full, all) = reference(root.path(), "rollback");
        assert!(all.len() >= cold.len());
        assert_eq!(embedded.len(), all.len());
        assert_same(&incremental, &full);
    }
}
