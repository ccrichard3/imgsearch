//! Library index: one flat f32 matrix per model + per-file metadata, stored in a
//! small binary file and kept in memory between searches (no per-search reload).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::io::{BufWriter, Write};
use walkdir::WalkDir;

pub const EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "tif", "tiff", "bmp", "gif", "webp", "psd", "psb", "heic", "heif",
    "avif", "ico", "jp2", "j2k", "tga", "dds", "dng", "cr2", "cr3", "nef", "arw", "raf",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub mtime: f64,
    pub size: u64,
}

#[derive(Clone)]
pub struct Store {
    pub dim: usize,
    pub entries: Vec<Entry>,
    pub mat: Vec<f32>, // n * dim
    key: HashMap<String, usize>,
}

const MAGIC: u32 = 0x4953_5258; // "ISRX"
const VERSION: u32 = 1;

impl Store {
    pub fn new(dim: usize) -> Self {
        Store { dim, entries: Vec::new(), mat: Vec::new(), key: HashMap::new() }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.key.get(path).map(|i| &self.entries[*i])
    }

    pub fn remove(&mut self, path: &str) -> Option<Entry> {
        // tombstone by swapping with the last row keeps the matrix compact
        let i = self.key.remove(path)?;
        let e = self.entries.swap_remove(i);
        let last = self.entries.len();
        if i != last {
            self.mat.copy_within(last * self.dim.., i * self.dim);
            *self.key.get_mut(&self.entries[i].path).unwrap() = i;
        }
        self.mat.truncate(last * self.dim);
        Some(e)
    }

    /// Insert or replace a vector for `path`.
    pub fn put(&mut self, entry: Entry, vec: &[f32]) -> Result<()> {
        if vec.len() != self.dim {
            anyhow::bail!("向量维度 {} != {}", vec.len(), self.dim);
        }
        match self.key.get(&entry.path) {
            Some(i) => {
                self.mat[*i * self.dim..(*i + 1) * self.dim].copy_from_slice(vec);
                self.entries[*i] = entry;
            }
            None => {
                self.key.insert(entry.path.clone(), self.entries.len());
                self.entries.push(entry);
                self.mat.extend_from_slice(vec);
            }
        }
        Ok(())
    }

    pub fn search(&self, q: &[f32], top_k: usize) -> Vec<(usize, f32)> {
        if top_k == 0 { return Vec::new(); }
        let mut hits: Vec<(usize, f32)> = self.entries.iter().enumerate().map(|(i, _)| {
            let v = &self.mat[i * self.dim..(i + 1) * self.dim];
            let s = q.iter().zip(v).map(|(a, b)| a * b).sum::<f32>();
            (i, s)
        }).collect();
        // Break ties by row, just like a stable sort of the original matrix.
        let rank = |a: &(usize, f32), b: &(usize, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        if top_k < hits.len() {
            hits.select_nth_unstable_by(top_k, rank);
            hits.truncate(top_k);
        }
        hits.sort_unstable_by(rank);
        hits
    }

    pub fn load(path: &Path, dim: usize) -> Result<Store> {
        let bytes = std::fs::read(path).with_context(|| format!("读取索引 {}", path.display()))?;
        let (head, rest) = bytes.split_at_checked(16).ok_or_else(|| anyhow::anyhow!("索引文件过短"))?;
        let m = u32::from_le_bytes(head[0..4].try_into()?);
        let ver = u32::from_le_bytes(head[4..8].try_into()?);
        let d = u32::from_le_bytes(head[8..12].try_into()?) as usize;
        let n = u32::from_le_bytes(head[12..16].try_into()?) as usize;
        if m != MAGIC || ver != VERSION || d != dim {
            anyhow::bail!("索引格式/维度不匹配，需重建");
        }
        let (mb, rest) = rest.split_at_checked(n * d * 4).ok_or_else(|| anyhow::anyhow!("索引矩阵截断"))?;
        let mat: Vec<f32> = mb.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        let entries: Vec<Entry> = serde_json::from_slice(rest).context("索引元数据损坏")?;
        if entries.len() != n {
            anyhow::bail!("索引元数据与矩阵长度不一致");
        }
        let key = entries.iter().enumerate().map(|(i, e)| (e.path.clone(), i)).collect();
        Ok(Store { dim, entries, mat, key })
    }

    /// Atomic save: temp file + rename, so a crash never leaves a half-written index.
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        let mut out = BufWriter::with_capacity(64 * 1024, std::fs::File::create(&tmp)?);
        for word in [MAGIC, VERSION, self.dim as u32, self.entries.len() as u32] {
            out.write_all(&word.to_le_bytes())?;
        }
        for v in &self.mat {
            out.write_all(&v.to_le_bytes())?;
        }
        serde_json::to_writer(&mut out, &self.entries)?;
        out.flush()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Failed(pub HashMap<String, Entry>);

impl Failed {
    pub fn load(path: &Path) -> Failed {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

impl Entry {
    fn unchanged(&self, m: &std::fs::Metadata) -> bool {
        self.size == m.len() && (super::mtime(m) - self.mtime).abs() < 1e-6
    }
}

fn scan(roots: &[String]) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut complete = !roots.is_empty();
    for r in roots {
        let rp = Path::new(r);
        if !rp.is_dir() {
            complete = false;
            continue;
        }
        for e in WalkDir::new(rp).into_iter().filter_entry(|e| !e.file_name().to_str().map(|s| s.starts_with('.') && e.depth() > 0).unwrap_or(false)) {
            let Ok(e) = e else { complete = false; continue };
            if e.file_type().is_file() {
                let ok = e.path().extension().and_then(|x| x.to_str()).map(|x| EXTS.contains(&x.to_ascii_lowercase().as_str())).unwrap_or(false);
                if ok {
                    files.push(e.path().to_path_buf());
                }
            }
        }
    }
    (files, complete)
}

pub fn sha1hex(s: &str) -> String {
    format!("{:x}", Sha1::digest(s.as_bytes()))
}

pub fn thumb_path(dir: &Path, abspath: &str) -> PathBuf {
    let h = sha1hex(abspath);
    dir.join(format!("{h}.jpg"))
}

/// Drop thumbnails whose source is gone. Returns number removed.
pub fn prune_thumbs(dir: &Path, live: &HashSet<String>) -> usize {
    let mut keep: HashSet<String> = live.iter().map(|p| sha1hex(p)).collect();
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".jpg") && !keep.remove(name.trim_end_matches(".jpg")) {
                if std::fs::remove_file(e.path()).is_ok() {
                    n += 1;
                }
            }
        }
    }
    n
}

pub struct Pending {
    pub indexed: usize,
    pub total_files: usize,
    pub todo: Vec<PathBuf>,
    pub removed: Vec<String>,
    pub failed: usize,
    // None means an incomplete walk: never prune shared thumbnails in this case.
    pub live: Option<HashSet<String>>,
}

pub fn pending(store: &Store, roots: &[String], failed: &Failed) -> Pending {
    let (current, mut complete) = scan(roots);
    let mut live = HashSet::with_capacity(current.len());
    let mut todo = Vec::new();
    for p in current {
        let path = p.to_string_lossy();
        if !live.insert(path.to_string()) { continue; } // nested library roots
        let indexed = store.get(&path);
        let failure = failed.0.get(path.as_ref());
        if indexed.is_some() || failure.is_some() {
            match std::fs::metadata(&p) {
                Ok(m) if indexed.is_some_and(|e| e.unchanged(&m)) || failure.is_some_and(|e| e.unchanged(&m)) => continue,
                Err(_) => { complete = false; continue; }
                _ => {}
            }
        }
        todo.push(p);
    }
    // Only stat absent candidates. A disconnected volume or permission error is
    // not evidence that its files have been deleted.
    let mut removed = Vec::new();
    if complete {
        for e in &store.entries {
            if live.contains(&e.path) { continue; }
            match Path::new(&e.path).try_exists() {
                Ok(false) => removed.push(e.path.clone()),
                Err(_) => { complete = false; break; }
                Ok(true) => {}
            }
        }
        complete &= roots.iter().all(|r| Path::new(r).is_dir());
        if !complete { removed.clear(); }
    }
    Pending { indexed: store.len(), total_files: live.len(), todo, removed,
              failed: failed.0.len(), live: complete.then_some(live) }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn entry(path: &str) -> Entry {
        Entry { path: path.into(), mtime: 0.0, size: 0 }
    }

    fn full_sort(s: &Store, q: &[f32], k: usize) -> Vec<(usize, f32)> {
        let mut hits: Vec<_> = s.entries.iter().enumerate().map(|(i, _)| {
            let v = &s.mat[i * s.dim..(i + 1) * s.dim];
            (i, q.iter().zip(v).map(|(a, b)| a * b).sum::<f32>())
        }).collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1));
        hits.truncate(k);
        hits
    }

    #[test]
    fn top_k_preserves_stable_ties_and_handles_limits() {
        let mut s = Store::new(2);
        assert!(s.search(&[1., 1.], 24).is_empty());
        for i in 0..200 {
            s.put(entry(&i.to_string()), &[(i % 13) as f32, (i % 5) as f32]).unwrap();
        }
        for k in [0, 1, 24, 199, 200, usize::MAX] {
            for q in [[1., -1.], [0., 0.], [0.25, 0.5]] {
                assert_eq!(s.search(&q, k), full_sort(&s, &q, k));
            }
        }
    }

    #[test]
    fn compact_rows_and_save_in_original_format() {
        let mut s = Store::new(2);
        for i in 0..3 { s.put(entry(&i.to_string()), &[i as f32, -1.]).unwrap(); }
        assert_eq!(s.remove("0").unwrap().path, "0");
        assert_eq!(s.mat, [2., -1., 1., -1.]);
        s.put(entry("2"), &[3., 4.]).unwrap();
        s.remove("1").unwrap();
        assert!(s.remove("1").is_none());
        let path = std::env::temp_dir().join(format!("imgsearch-save-{}.bin", std::process::id()));
        s.save(&path).unwrap();
        let mut expected: Vec<_> = [MAGIC, VERSION, 2, 1, 3f32.to_bits(), 4f32.to_bits()]
            .into_iter().flat_map(u32::to_le_bytes).collect();
        expected.extend(serde_json::to_vec(&s.entries).unwrap());
        assert_eq!(fs::read(&path).unwrap(), expected);
        let saved = Store::load(&path, 2).unwrap();
        assert_eq!(saved.mat, [3., 4.]);
        assert_eq!(saved.get("2").unwrap().path, "2");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn incomplete_scan_keeps_rows_and_thumbnails() {
        let root = std::env::temp_dir().join(format!("imgsearch-scan-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("pic.jpg");
        fs::write(&file, b"fixture").unwrap();
        let mut s = Store::new(1);
        s.put(entry(&root.join("gone.jpg").to_string_lossy()), &[1.]).unwrap();
        let mut roots = vec![root.to_string_lossy().into_owned(); 2];
        let mut failed = Failed::default();
        let p = pending(&s, &roots, &failed);
        assert_eq!(p.todo, [file.clone()]);
        assert_eq!(p.removed.len(), 1);
        assert_eq!(p.live.unwrap().len(), 1);
        let meta = fs::metadata(&file).unwrap();
        let e = Entry { path: file.to_string_lossy().into_owned(), mtime: crate::mtime(&meta), size: meta.len() };
        failed.0.insert(e.path.clone(), e);
        roots.push(root.join("offline").to_string_lossy().into_owned());
        let p = pending(&s, &roots, &failed);
        assert!(p.live.is_none() && p.removed.is_empty() && p.todo.is_empty());
        fs::write(&file, b"changed fixture").unwrap();
        assert_eq!(pending(&s, &roots, &failed).todo, [file]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "set IMGSEARCH_BENCH_INDEX to a local 768-dimensional index"]
    fn compare_top24() {
        use std::{hint::black_box, time::Instant};
        let path = std::env::var("IMGSEARCH_BENCH_INDEX").unwrap();
        let s = Store::load(Path::new(&path), 768).unwrap();
        let mut times = [Vec::new(), Vec::new()];
        for i in 0..110 {
            let start = (i * 37 % s.len()) * s.dim;
            let q = &s.mat[start..start + s.dim];
            let mut outputs = [Vec::new(), Vec::new()];
            for j in [i % 2, 1 - i % 2] {
                let t = Instant::now();
                outputs[j] = if j == 0 { full_sort(&s, black_box(q), 24) } else { s.search(black_box(q), 24) };
                if i >= 10 { times[j].push(t.elapsed().as_micros()); }
            }
            assert_eq!(outputs[0], outputs[1]);
        }
        for v in &mut times { v.sort_unstable(); }
        println!("{} rows, median of 100: full {} us, top24 {} us", s.len(), times[0][50], times[1][50]);
    }
}
