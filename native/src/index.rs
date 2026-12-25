//! Library index: one flat f32 matrix per model + per-file metadata, stored in a
//! small binary file and kept in memory between searches (no per-search reload).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
        let i = *self.key.get(path)?;
        let last = self.entries.len() - 1;
        let e = self.entries[i].clone();
        if i != last {
            let moved = self.entries[last].path.clone();
            self.entries.swap(i, last);
            let src = self.mat[last * self.dim..(last + 1) * self.dim].to_vec();
            self.mat[i * self.dim..(i + 1) * self.dim].copy_from_slice(&src);
            self.key.insert(moved, i);
        }
        self.entries.pop();
        self.mat.truncate(self.entries.len() * self.dim);
        self.key.remove(path);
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
        let mut hits: Vec<(usize, f32)> = self.entries.iter().enumerate().map(|(i, _)| {
            let v = &self.mat[i * self.dim..(i + 1) * self.dim];
            let s = q.iter().zip(v).map(|(a, b)| a * b).sum::<f32>();
            (i, s)
        }).collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1));
        hits.truncate(top_k);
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
        let mut out = Vec::with_capacity(16 + self.mat.len() * 4);
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(self.dim as u32).to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for v in &self.mat {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&serde_json::to_vec(&self.entries)?);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &out)?;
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
    /// Unchanged since the recorded failure → skip.
    pub fn skip(&self, path: &Path) -> bool {
        match (self.0.get(path.to_string_lossy().as_ref()), std::fs::metadata(path)) {
            (Some(e), Ok(m)) => (m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0) - e.mtime).abs() < 1e-6 && m.len() == e.size,
            _ => false,
        }
    }
}

pub fn scan(roots: &[String]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for r in roots {
        let rp = Path::new(r);
        if !rp.is_dir() {
            continue;
        }
        for e in WalkDir::new(rp).into_iter().filter_entry(|e| !e.file_name().to_str().map(|s| s.starts_with('.') && e.depth() > 0).unwrap_or(false)) {
            let Ok(e) = e else { continue };
            if e.file_type().is_file() {
                let ok = e.path().extension().and_then(|x| x.to_str()).map(|x| EXTS.contains(&x.to_ascii_lowercase().as_str())).unwrap_or(false);
                if ok {
                    files.push(e.path().to_path_buf());
                }
            }
        }
    }
    files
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
    pub todo: usize,
    pub removed: usize,
    pub failed: usize,
}

/// Cheap scan (no model): what needs (re)encoding and what vanished.
pub fn pending(store: &Arc<Store>, roots: &[String], failed: &Failed) -> (Pending, Vec<PathBuf>) {
    let current = scan(roots);
    let cur: HashSet<String> = current.iter().map(|p| p.to_string_lossy().to_string()).collect();
    let removed = store.entries.iter().filter(|e| !cur.contains(&e.path)).count();
    let mut todo = Vec::new();
    let n_current = current.len();
    for p in &current {
        if let (Some(e), Ok(m)) = (store.get(&p.to_string_lossy()), std::fs::metadata(&p)) {
            if (m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0) - e.mtime).abs() < 1e-6 && m.len() == e.size {
                continue;
            }
        }
        if failed.skip(&p) {
            continue;
        }
        todo.push(p.to_path_buf());
    }
    let pend = Pending {
        indexed: store.len(),
        total_files: n_current,
        todo: todo.len(),
        removed,
        failed: failed.0.len(),
    };
    (pend, todo)
}

