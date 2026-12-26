//! imgsearch · Rust edition. Local web service: image / text search over folders
//! using SigLIP2 embeddings. Everything stays on this machine.

mod image;
mod index;
mod model;
mod psd;

use anyhow::{anyhow, Context, Result};
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use index::{Entry, Failed, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

/// Logging that never panics: a closed stdout/stderr pipe must not kill a worker.
#[macro_export]
macro_rules! logline {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// Poison-safe lock accessors: one panicking thread must not cascade into the rest.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}
fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

const DEFAULT_PORT: u16 = 57860;
const AUTO_INDEX_THRESHOLD: usize = 100;
const DECODE_MAX_PX: usize = 1024;
const THUMB_MAX: usize = 512;
const BATCH: usize = 16;
const CHUNK: usize = 64;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(60);

struct Job {
    running: bool,
    pct: f32,
    msg: String,
}

struct App {
    dir: PathBuf,
    cfg: RwLock<Config>,
    model: Mutex<Option<Arc<model::Siglip>>>,
    model_name: RwLock<String>,
    store: RwLock<Arc<Store>>,
    job: Mutex<Job>,
    encoder: Mutex<Option<std::sync::mpsc::Sender<EncodeJob>>>,
    /// A forced reindex arrived while a job was running; run it when that job ends.
    queued_forced: AtomicBool,
}

type EncodeJob = (Vec<Vec<u8>>, std::sync::mpsc::Sender<Result<Vec<Vec<f32>>>>);

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Config {
    #[serde(default)]
    roots: Vec<String>,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    model: String,
    #[serde(flatten)]
    other: serde_json::Map<String, Value>,
}

fn mtime(m: &std::fs::Metadata) -> f64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        let dir = std::env::var_os("IMGSEARCH_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".imgsearch"));
        std::fs::create_dir_all(dir.join("thumbs")).ok();
        let cfg = load_config(&dir);
        let name = if model::find_files(&cfg.model).is_some() { cfg.model.clone() } else { model::DEFAULT_MODEL.to_string() };
        let dim = model::spec(&name).map(|s| s.dim).unwrap_or(768);
        let store = Store::load(&index_path(&dir, &name), dim).unwrap_or_else(|_| Store::new(dim));
        App {
            dir,
            model: Mutex::new(None),
            model_name: RwLock::new(name),
            store: RwLock::new(Arc::new(store)),
            cfg: RwLock::new(cfg),
            job: Mutex::new(Job { running: false, pct: 1.0, msg: "尚未索引。".into() }),
            encoder: Mutex::new(None),
            queued_forced: AtomicBool::new(false),
        }
    })
}

fn load_config(dir: &Path) -> Config {
    std::fs::read(dir.join("config.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .map(|mut c: Config| {
            if !(1024..=65535).contains(&c.port) {
                c.port = DEFAULT_PORT;
            }
            c
        })
        .unwrap_or(Config { roots: vec![], port: DEFAULT_PORT, model: model::DEFAULT_MODEL.into(), other: Default::default() })
}

fn save_config(dir: &Path, cfg: &Config) -> Result<()> {
    let tmp = dir.join("config.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    std::fs::rename(&tmp, dir.join("config.json"))?;
    Ok(())
}

fn index_path(dir: &Path, model: &str) -> PathBuf {
    dir.join(format!("index__{model}.bin"))
}

impl App {
    fn model(&self) -> Result<Arc<model::Siglip>> {
        let mut g = lock(&self.model);
        if g.is_none() {
            let name = read(&self.model_name).clone();
            let files = match model::find_files(&name) {
                Some(f) => f,
                None => {
                    // Same behaviour as the Python edition: fetch once, then it is cached.
                    logline!("模型 {name} 不在本机，开始下载…");
                    model::download(&name, &|m| logline!("{m}"))?
                }
            };
            let t = std::time::Instant::now();
            let m = model::load(&name, &files, true).with_context(|| format!("加载模型 {name}"))?;
            logline!("model {name} loaded on {} in {:.1}s", m.device_label(), t.elapsed().as_secs_f32());
            *g = Some(Arc::new(m));
        }
        Ok(g.as_ref().unwrap().clone())
    }

    fn start_job(&'static self, min_new: usize) -> bool {
        {
            let mut j = lock(&self.job);
            if j.running {
                // 不要丢掉用户的「重建索引」：排到当前任务之后。
                if min_new == 0 {
                    self.queued_forced.store(true, Ordering::SeqCst);
                }
                return false;
            }
            j.running = true;
            j.pct = 0.0;
            j.msg = "正在索引…".into();
        }
        std::thread::spawn(move || {
            // A panic here must not leave the job stuck at "running" forever.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_index(min_new)));
            {
                let mut j = lock(&self.job);
                j.running = false;
                match r {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => j.msg = format!("索引出错：{e:#}"),
                    Err(p) => {
                        let why = p.downcast_ref::<&str>().map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "未知内部错误".into());
                        j.msg = format!("索引出错（内部错误）：{why}");
                    }
                }
            }
            if self.queued_forced.swap(false, Ordering::SeqCst) {
                self.start_job(0);
            }
        });
        true
    }

    fn set_msg(&self, pct: f32, msg: String) {
        let mut j = lock(&self.job);
        j.pct = pct.clamp(0.0, 1.0);
        j.msg = msg;
    }

    fn run_index(&self, min_new: usize) -> Result<()> {
        use rayon::prelude::*;
        let roots = read(&self.cfg).roots.clone();
        if roots.is_empty() {
            let mut j = lock(&self.job);
            j.msg = "未配置库文件夹：在「设置 → 库文件夹」里添加即可。".into();
            return Ok(());
        }
        let failed_path = self.dir.join("failed.json");
        let mut failed = Failed::load(&failed_path);
        let model_name = read(&self.model_name).clone();
        let ipath = index_path(&self.dir, &model_name);
        let snapshot = read(&self.store).clone();
        let pend = index::pending(&snapshot, &roots, &failed);
        drop(snapshot);
        let todo = pend.todo;
        let total = todo.len();
        let removed = pend.removed.len();
        if read(&self.cfg).roots != roots || read(&self.model_name).as_str() != model_name {
            return Ok(());
        }
        if removed > 0 {
            let current = read(&self.model_name);
            if *current != model_name { return Ok(()); }
            let mut w = write(&self.store);
            let s = Arc::make_mut(&mut *w);
            for p in pend.removed { s.remove(&p); }
            drop(w);
            read(&self.store).save(&ipath)?;
        }
        if let Some(live) = pend.live {
            let pruned = index::prune_thumbs(&self.dir.join("thumbs"), &live);
            if pruned > 0 { logline!("pruned {pruned} orphan thumbnails"); }
        } else {
            logline!("部分库目录不可用，已跳过索引和缩略图清理");
        }
        let msg = format!("扫描到 {} 张；已删除 {removed} 条；需处理 {total} 个新增/改动。", pend.total_files);
        logline!("{msg}");
        self.set_msg(if total == 0 { 1.0 } else { 0.0 }, msg);
        if total == 0 { return Ok(()); }
        if total < min_new {
            let m = format!("扫描到 {} 张；待索引 {total} 张（少于阈值 {min_new}，已跳过自动编码）。需要时点「重建索引」。", pend.total_files);
            let mut j = lock(&self.job);
            j.pct = 1.0;
            j.msg = m;
            return Ok(());
        }

        // 2) encode. Decoding runs on a small pool (I/O bound on network libraries),
        //    the model lock is taken per batch only, so searches get in between.
        let size = model::spec(&model_name)?.image_size;
        let threads = std::thread::available_parallelism().map(|n| n.get().min(6)).unwrap_or(4);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build()?;
        let t0 = std::time::Instant::now();
        // (path, entry, 256px model input, thumbnail JPEG bytes)
        let mut batch: Vec<(PathBuf, Entry, Vec<u8>, Vec<u8>)> = Vec::new();
        let mut done = 0usize;
        let mut bad = 0usize;
        let mut processed = 0usize;
        let mut last_save = 0usize;

        let flush = |batch: &mut Vec<(PathBuf, Entry, Vec<u8>, Vec<u8>)>, done: &mut usize, bad: &mut usize, failed: &mut Failed| -> Result<()> {
            if batch.is_empty() { return Ok(()); }
            let inputs = batch.iter_mut().map(|(_, _, input, _)| std::mem::take(input)).collect();
            let vecs = match self.encode_batch(inputs, ENCODE_TIMEOUT) {
                Ok(v) => v,
                Err(e) => {
                    *bad += batch.len();
                    for (p, e2, _, _) in batch.iter() {
                        failed.0.insert(p.to_string_lossy().to_string(), e2.clone());
                    }
                    batch.clear();
                    logline!("batch encode failed: {e:#}");
                    return Ok(());
                }
            };
            if vecs.len() != batch.len() { return Err(anyhow!("编码结果数量与图片数量不一致")); }
            let mut thumbs = Vec::with_capacity(batch.len());
            {
                let current = read(&self.model_name);
                if *current != model_name { return Ok(()); }
                let mut w = write(&self.store);
                let s = Arc::make_mut(&mut *w);
                for ((p, entry, _, thumb), v) in batch.drain(..).zip(vecs) {
                    s.put(entry, &v)?;
                    failed.0.remove(p.to_string_lossy().as_ref());
                    thumbs.push((p, thumb));
                    *done += 1;
                }
            }
            // Shared across models; don't block searches on filesystem writes.
            let dir = self.dir.join("thumbs");
            for (p, thumb) in thumbs {
                let _ = std::fs::write(index::thumb_path(&dir, &p.to_string_lossy()), thumb);
            }
            Ok(())
        };

        for chunk in todo.chunks(CHUNK) {
            // 索引期间切换了模型：当前任务的权重、输入尺寸和落盘路径都失效了，
            // 立刻收手，排队中的强制索引会为新模型重建。
            if read(&self.model_name).as_str() != model_name {
                logline!("模型已切换，中止当前索引");
                return Ok(());
            }
            // Decode, resize for the model and render the thumbnail all happen here,
            // in parallel; the main thread only runs the GPU encode and the store update.
            type Decoded = (PathBuf, Result<(Entry, Vec<u8>, Vec<u8>), Option<Entry>>);
            let decoded: Vec<Decoded> = pool.install(|| {
                chunk.par_iter().map(|p| -> Decoded {
                    let entry = std::fs::metadata(p).ok().map(|m| Entry {
                        path: p.to_string_lossy().to_string(),
                        mtime: mtime(&m),
                        size: m.len(),
                    });
                    let Some(e) = entry else { return (p.clone(), Err(None)) };
                    let im = match image::decode_with_timeout(p, DECODE_MAX_PX, image::DECODE_TIMEOUT) {
                        Ok(im) => im,
                        Err(_) => return (p.clone(), Err(Some(e))),
                    };
                    let input = match image::to_input(&im, size) {
                        Ok(v) => v,
                        Err(_) => return (p.clone(), Err(Some(e))),
                    };
                    let thumb = match image::jpeg_bytes(&im, THUMB_MAX) {
                        Ok(v) => v,
                        Err(_) => return (p.clone(), Err(Some(e))),
                    };
                    (p.clone(), Ok((e, input, thumb)))
                }).collect()
            });
            for (p, r) in decoded {
                processed += 1;
                match r {
                    Ok((e, input, thumb)) => batch.push((p, e, input, thumb)),
                    Err(e) => {
                        bad += 1;
                        if let Some(e) = e {
                            failed.0.insert(p.to_string_lossy().to_string(), e);
                        }
                    }
                }
                if batch.len() >= BATCH {
                    if read(&self.model_name).as_str() != model_name {
                        logline!("模型已切换，中止当前索引");
                        return Ok(());
                    }
                    flush(&mut batch, &mut done, &mut bad, &mut failed)?;
                    let el = t0.elapsed().as_secs_f32().max(0.001);
                    let rate = processed as f32 / el;
                    let eta = ((total - processed) as f32 / rate.max(0.01)) as u32;
                    self.set_msg(processed as f32 / total as f32,
                        format!("已处理 {processed}/{total}（成功 {done}，失败 {bad}）· {rate:.1} 张/秒 · 预计剩余 {eta} 秒"));
                    if processed - last_save >= 256 {
                        let current = read(&self.model_name);
                        if *current != model_name { return Ok(()); }
                        read(&self.store).save(&ipath)?;
                        last_save = processed;
                    }
                }
            }
        }
        if read(&self.model_name).as_str() != model_name {
            logline!("模型已切换，丢弃本次索引结果");
            return Ok(());
        }
        flush(&mut batch, &mut done, &mut bad, &mut failed)?;
        let current = read(&self.model_name);
        if *current != model_name { return Ok(()); }
        read(&self.store).save(&ipath)?;
        failed.save(&failed_path)?;
        let n = read(&self.store).len();
        let m = format!("索引完成：当前模型 [{model_name}] 库中共 {n} 张图（本次新增/更新 {done}，失败 {bad}，删除 {removed}）。");
        let mut j = lock(&self.job);
        j.pct = 1.0;
        j.msg = m;
        Ok(())
    }

    /// All GPU work happens on one long-lived encoder thread: creating a thread per batch
    /// makes Metal re-prepare its pipelines every time (measured ~6x slower on a cold
    /// machine). The reply channel keeps the timeout protection.
    fn encoder(&self) -> std::sync::mpsc::Sender<EncodeJob> {
        let mut g = lock(&self.encoder);
        if g.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<EncodeJob>();
            std::thread::spawn(move || {
                while let Ok((inputs, reply)) = rx.recv() {
                    let r = app().model().and_then(|m| m.encode_images(&inputs));
                    let _ = reply.send(r);
                }
            });
            *g = Some(tx);
        }
        g.clone().unwrap()
    }

    fn reset_encoder(&self) {
        *lock(&self.encoder) = None;
        *lock(&self.model) = None;
    }

    /// Encode a batch with a timeout. A wedged GPU call must not stall indexing; the
    /// encoder and the model are dropped so the next batch starts from a fresh one.
    fn encode_batch(&self, inputs: Vec<Vec<u8>>, timeout: Duration) -> Result<Vec<Vec<f32>>> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.encoder().send((inputs, reply_tx)).map_err(|_| anyhow!("编码线程不可用"))?;
        match reply_rx.recv_timeout(timeout) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                self.reset_encoder();
                Err(e)
            }
            Err(_) => {
                self.reset_encoder();
                Err(anyhow!("模型编码超时（{} 秒），已重置模型", timeout.as_secs()))
            }
        }
    }

    fn encode_query(&self, bytes: &[u8]) -> Result<Vec<f32>> {
        let im = image::decode_bytes_with_timeout(bytes, DECODE_MAX_PX, image::DECODE_TIMEOUT)?;
        let size = self.model()?.spec.image_size;
        let input = image::to_input(&im, size)?;
        Ok(self.encode_batch(vec![input], ENCODE_TIMEOUT)?.remove(0))
    }

    fn search(&self, q: &[f32], top_k: usize, min_sim: f64) -> Vec<Value> {
        let store = read(&self.store).clone();
        store.search(q, top_k).into_iter()
            .filter(|(_, s)| *s as f64 >= min_sim)
            .map(|(i, s)| {
                let p = &store.entries[i].path;
                let enc = urlenc(p);
                json!({"path": p, "name": Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                       "sim": (s as f64 * 10000.0).round() / 10000.0,
                       "thumb": format!("/thumb?path={enc}"), "file": format!("/file?path={enc}")})
            }).collect()
    }

    fn allowed(&self, p: &str) -> bool {
        let path = Path::new(p);
        let Ok(rp) = path.canonicalize() else { return false };
        let mut bases: Vec<PathBuf> = read(&self.cfg).roots.iter().map(PathBuf::from).collect();
        bases.push(self.dir.join("thumbs"));
        bases.iter().filter_map(|b| b.canonicalize().ok()).any(|b| rp.starts_with(&b))
    }
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn job_json(j: &Job) -> Value {
    json!({"running": j.running, "pct": j.pct, "msg": j.msg})
}

#[derive(Deserialize, Default)]
struct Q {
    path: Option<String>,
}

#[derive(Deserialize)]
struct TextQuery {
    query: String,
    #[serde(default = "d_k")]
    top_k: usize,
    #[serde(default)]
    min_sim: f64,
}
fn d_k() -> usize {
    24
}

#[derive(Deserialize)]
struct PathBody {
    path: String,
    #[serde(default = "d_add")]
    action: String,
}
fn d_add() -> String {
    "add".into()
}

#[derive(Deserialize)]
struct PortBody {
    port: u16,
}


/// Dev/parity tool: `imgsearch --embed out.json IMG...` (texts on stdin, one per line).
fn embed_tool(out: &str, imgs: &[String]) -> Result<()> {
    let name = std::env::var("IMGSEARCH_EMBED_MODEL").unwrap_or_else(|_| model::DEFAULT_MODEL.to_string());
    let name = name.as_str();
    let files = model::find_files(name).ok_or_else(|| anyhow!("model missing"))?;
    let m = model::load(name, &files, std::env::var("RS_CPU").is_err())?;
    logline!("model {name} dim {}", m.spec.dim);
    logline!("device {}", m.device_label());
    let mut images = Vec::new();
    let mut inputs = Vec::new();
    for p in imgs {
        let t0 = std::time::Instant::now();
        let im = image::decode_with_timeout(Path::new(p), 1024, image::DECODE_TIMEOUT)?;
        let t_dec = t0.elapsed();
        logline!("{:?} decode, {}x{} {}", t_dec, im.w, im.h, p.rsplit('/').next().unwrap_or(""));
        let inp = image::to_input(&im, m.spec.image_size)?;
        inputs.push(inp);
    }
    let t = std::time::Instant::now();
    let vecs = m.encode_images(&inputs)?;
    logline!("{} images in {:.2}s", imgs.len(), t.elapsed().as_secs_f32());
    for (p, v) in imgs.iter().zip(vecs) {
        images.push(json!({"path": p, "vec": v}));
    }
    let mut texts = Vec::new();
    let mut line = String::new();
    let mut stdin = std::io::stdin().lock();
    loop {
        line.clear();
        if std::io::BufRead::read_line(&mut stdin, &mut line)? == 0 {
            break;
        }
        let t = line.trim_end_matches('\n');
        if t.is_empty() {
            continue;
        }
        let ids = m.token_ids(t)?;
        let t0 = std::time::Instant::now();
        let v = m.encode_text(t)?;
        logline!("text in {:.3}s", t0.elapsed().as_secs_f32());
        texts.push(json!({"text": t, "ids": ids, "vec": v}));
    }
    std::fs::write(out, serde_json::to_vec(&json!({"images": images, "texts": texts}))?)?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && matches!(args[1].as_str(), "--help" | "-h" | "--version" | "-V") {
        println!("{}", USAGE);
        return;
    }
    if args.len() >= 3 && args[1] == "--embed" {
        if let Err(e) = embed_tool(&args[2], &args[3..]) {
            logline!("{e:#}");
            std::process::exit(1);
        }
        return;
    }
    let dir = std::env::var_os("IMGSEARCH_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".imgsearch"));
    let port = load_config(&dir).port;
    let a = app();
    // Loopback by default; IMGSEARCH_BIND=0.0.0.0 exposes the library to the LAN
    // (search/thumb/file only — everything that touches the OS stays loopback-only).
    let bind = std::env::var("IMGSEARCH_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr: SocketAddr = format!("{bind}:{port}").parse().unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], port)));
    // Second launch of the app: show the instance that already owns the port.
    if probe_existing(port) {
        logline!("imgsearch 已在运行：http://127.0.0.1:{port}");
        open_url(&format!("http://127.0.0.1:{port}"));
        return;
    }
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            logline!("端口 {port} 被占用或不可用：{e}。可在 ~/.imgsearch/config.json 改 port。");
            std::process::exit(1);
        }
    };
    logline!("imgsearch 启动中… http://127.0.0.1:{port}（监听 {bind}）");
    let _ = open_browser(port);

    let job = lock(&a.job);
    let was_idle = !job.running;
    drop(job);
    if was_idle {
        a.start_job(AUTO_INDEX_THRESHOLD);
    }

    let public = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/static/app.js", get(|| async { css(JS, "application/javascript") }))
        .route("/static/app.css", get(|| async { css(CSS, "text/css") }))
        .route("/static/tokens.css", get(|| async { css(TOKENS, "text/css") }))
        .route("/api/state", get(|_: State<&'static App>| async move { a_state() }))
        .route("/api/index/status", get(|| async move { Json(job_json(&lock(&app().job))) }))
        .route("/api/search/text", post(|Json(q): Json<TextQuery>| async move { a_search_text(q) }))
        .route("/api/search/image", post(|mut mp: Multipart| async move { a_search_image(&mut mp).await }))
        .route("/thumb", get(thumb_h))
        .route("/file", get(file_h));

    // Endpoints that change state or touch the OS are loopback-only.
    let local = Router::new()
        .route("/api/reindex", post(|| async move {
            let started = app().start_job(0);
            Json(json!({"ok": true, "queued": !started}))
        }))
        .route("/api/reveal", post(|Json(b): Json<PathBody>| async move { a_open(b.path, true) }))
        .route("/api/open", post(|Json(b): Json<PathBody>| async move { a_open(b.path, false) }))
        .route("/api/roots", post(|Json(b): Json<PathBody>| async move { a_roots(b) }))
        .route("/api/model", post(|Json(b): Json<Value>| async move { a_model(b) }))
        .route("/api/model/paths", get(|| async move { a_model_paths() }))
        .route("/api/model/reveal", post(|| async move { a_model_reveal() }))
        .route("/api/model/download", post(|| async move { a_model_download() }))
        .route("/api/port", post(|Json(b): Json<PortBody>| async move { a_port(b.port) }))
        .route("/api/retry-failed", post(|| async move { a_retry_failed() }))
        .route("/api/quit", post(|| async move {
            tokio::task::spawn_blocking(|| { std::thread::sleep(Duration::from_millis(200)); std::process::exit(0) });
            "quitting"
        }))
        .route_layer(axum::middleware::from_fn(loopback_only));

    let router = public.merge(local).layer(DefaultBodyLimit::max(64 * 1024 * 1024)).with_state(app());
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
}

const USAGE: &str = concat!(
    "imgsearch ", env!("CARGO_PKG_VERSION"), " — 本地以图搜图（Rust 版）\n",
    "\n用法：\n",
    "  imgsearch                      启动本地服务并打开浏览器\n",
    "  imgsearch --embed OUT IMG...   开发用：把图片向量写入 OUT（文字从 stdin 逐行读）\n",
    "  imgsearch --help | --version\n",
    "\n环境变量：\n",
    "  IMGSEARCH_HOME       数据目录（默认 ~/.imgsearch）\n",
    "  IMGSEARCH_MODELS     手动模型目录（优先级最高）\n",
    "  IMGSEARCH_BIND       监听地址（默认 127.0.0.1；局域网用 0.0.0.0）\n",
    "  IMGSEARCH_NO_BROWSER=1  启动时不打开浏览器\n",
    "  HF_ENDPOINT          模型下载镜像，例如 https://hf-mirror.com\n",
);

const INDEX_HTML: &str = include_str!("../../web/index.html");
const JS: &str = include_str!("../../web/app.js");
const CSS: &str = include_str!("../../web/app.css");
const TOKENS: &str = include_str!("../../web/tokens.css");

fn css(body: &'static str, ct: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ct)], body).into_response()
}

/// Reject non-loopback callers for state-changing / OS-level endpoints.
async fn loopback_only(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let ok = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip().is_loopback())
        .unwrap_or(false);
    if !ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

fn open_url(url: &str) {
    let _ = std::process::Command::new("open").arg(url).status();
}

fn open_browser(port: u16) -> Result<()> {
    if std::env::var("IMGSEARCH_NO_BROWSER").is_ok() {
        return Ok(());
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        open_url(&format!("http://127.0.0.1:{port}"));
    });
    Ok(())
}

/// Is another imgsearch already answering on this port?
fn probe_existing(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/index/status");
    match ureq::get(&url).config().timeout_global(Some(Duration::from_millis(800))).build().call() {
        Ok(mut r) => r.body_mut().read_to_string().map(|b| b.contains("\"running\"")).unwrap_or(false),
        Err(_) => false,
    }
}

fn a_state() -> Json<Value> {
    let a = app();
    let cfg = read(&a.cfg).clone();
    let name = read(&a.model_name).clone();
    let failed = Failed::load(&a.dir.join("failed.json"));
    let snapshot = read(&a.store).clone();
    let pend = index::pending(&snapshot, &cfg.roots, &failed);
    drop(snapshot);
    let choices: Vec<Value> = model::SPECS.iter().map(|s| json!({"label": s.label, "name": s.name, "ready": model::find_files(s.name).is_some()})).collect();
    let label = model::spec(&name).map(|s| s.label).unwrap_or("");
    Json(json!({
        "roots": cfg.roots,
        "model": {"key": name, "label": label, "choices": choices.iter().map(|c| c["label"].clone()).collect::<Vec<_>>(), "detail": choices},
        "port": cfg.port, "offline": true, "threshold": AUTO_INDEX_THRESHOLD,
        "pending": {"indexed": pend.indexed, "total_files": pend.total_files, "todo": pend.todo.len(), "removed": pend.removed.len(), "failed": pend.failed},
        "index": job_json(&lock(&a.job)),
        "formats": "JPG/PNG/TIF/BMP/GIF/WEBP · PSD · HEIC·HEIF·AVIF · RAW · PNG 等（系统 ImageIO 支持的格式）",
        "engine": {"runtime": "Rust", "device": lock(&a.model).as_ref().map(|m| m.device_label())},
    }))
}

fn search_response(a: &App, v: &[f32], top_k: usize, min_sim: f64) -> Json<Value> {
    let results = a.search(v, top_k, min_sim);
    let n = results.len();
    Json(json!({"ok": true, "msg": format!("共 {n} 条结果。"), "results": results, "total": n,
        "offline": true, "engine": {"runtime": "Rust", "device": lock(&a.model).as_ref().map(|m| m.device_label())}}))
}

fn a_search_text(q: TextQuery) -> Json<Value> {
    let a = app();
    let text = q.query.trim();
    if text.is_empty() {
        return Json(json!({"ok": false, "msg": "请输入描述文字。", "results": []}));
    }
    match a.model().and_then(|m| m.encode_text(text)) {
        Err(e) => Json(json!({"ok": false, "msg": format!("文本编码失败：{e:#}"), "results": []})),
        Ok(v) => search_response(a, &v, q.top_k, q.min_sim),
    }
}

async fn a_search_image(mp: &mut Multipart) -> Json<Value> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut top_k = 24usize;
    let mut min_sim = 0f64;
    while let Ok(Some(f)) = mp.next_field().await {
        match f.name() {
            Some("file") => bytes = f.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
            Some("top_k") => top_k = f.text().await.ok().and_then(|t| t.trim().parse().ok()).unwrap_or(24),
            Some("min_sim") => min_sim = f.text().await.ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0.0),
            _ => {}
        }
    }
    let a = app();
    if bytes.is_empty() {
        return Json(json!({"ok": false, "msg": "没有收到查询图片。", "results": []}));
    }
    let v = tokio::task::spawn_blocking(move || a.encode_query(&bytes)).await;
    match v {
        Ok(Ok(v)) => search_response(a, &v, top_k, min_sim),
        Ok(Err(e)) => Json(json!({"ok": false, "msg": format!("查询图片编码失败：{e:#}"), "results": []})),
        Err(e) => Json(json!({"ok": false, "msg": format!("查询失败：{e}"), "results": []})),
    }
}

async fn thumb_h(Query(q): Query<Q>) -> Response {
    a_file(q.path, true)
}

async fn file_h(Query(q): Query<Q>) -> Response {
    a_file(q.path, false)
}

fn a_file(path: Option<String>, thumb: bool) -> Response {
    let Some(p) = path else { return StatusCode::BAD_REQUEST.into_response() };
    let a = app();
    if !a.allowed(&p) || !Path::new(&p).is_file() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if thumb {
        let tp = index::thumb_path(&a.dir.join("thumbs"), &p);
        if !tp.is_file() {
            match image::decode_with_timeout(Path::new(&p), 2048, image::DECODE_TIMEOUT)
                .and_then(|im| image::write_jpeg(&im, THUMB_MAX, &tp))
            {
                Ok(()) => return serve(&tp),
                Err(e) => logline!("thumb for {p}: {e:#}"),
            }
        } else {
            return serve(&tp);
        }
    }
    serve(Path::new(&p))
}

fn serve(p: &Path) -> Response {
    match std::fs::read(p) {
        Ok(b) => {
            let ct = match p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
                Some("jpg") | Some("jpeg") => "image/jpeg",
                Some("png") => "image/png",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "application/octet-stream",
            };
            ([(header::CONTENT_TYPE, ct)], b).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn a_open(path: String, reveal: bool) -> Json<Value> {
    if !Path::new(&path).exists() {
        return Json(json!({"ok": false, "msg": format!("文件不存在：{path}")}));
    }
    let ok = if reveal {
        std::process::Command::new("open").arg("-R").arg(&path).status().map(|s| s.success()).unwrap_or(false)
    } else {
        std::process::Command::new("open").arg(&path).status().map(|s| s.success()).unwrap_or(false)
    };
    Json(json!({"ok": ok, "msg": if ok { format!("已在访达中显示：\n{path}") } else { "系统没有可用的文件管理器。".into() }}))
}

fn a_roots(b: PathBody) -> Json<Value> {
    let a = app();
    let mut cfg = read(&a.cfg).clone();
    if b.action == "remove" {
        let path = b.path.trim().trim_end_matches('/');
        let target = cfg.roots.iter().position(|r| r == path || r.ends_with(&format!("/{path}")) || Path::new(r).file_name().map(|n| n == path).unwrap_or(false));
        let Some(i) = target else { return Json(json!({"ok": false, "msg": "未找到匹配的文件夹（可粘贴完整路径）。", "roots": cfg.roots})) };
        let t = cfg.roots.remove(i);
        if let Err(e) = save_config(&a.dir, &cfg) {
            return Json(json!({"ok": false, "msg": format!("保存配置失败：{e}")}));
        }
        *write(&a.cfg) = cfg.clone();
        a.start_job(0);
        return Json(json!({"ok": true, "msg": format!("已移除：{t}"), "roots": cfg.roots}));
    }
    let mut p = PathBuf::from(b.path.trim());
    let note = if p.is_file() { let n = "（拖入的是文件，已取其所在目录）"; p = p.parent().unwrap().to_path_buf(); n } else { "" };
    let Ok(ap) = p.canonicalize() else { return Json(json!({"ok": false, "msg": format!("路径不存在或不是文件夹：{}", p.display()), "roots": cfg.roots})) };
    let ap = ap.to_string_lossy().to_string();
    if cfg.roots.contains(&ap) {
        return Json(json!({"ok": false, "msg": format!("该文件夹已在列表中：{ap}"), "roots": cfg.roots}));
    }
    cfg.roots.push(ap.clone());
    if let Err(e) = save_config(&a.dir, &cfg) {
        return Json(json!({"ok": false, "msg": format!("保存配置失败：{e}")}));
    }
    *write(&a.cfg) = cfg.clone();
    a.start_job(0);
    Json(json!({"ok": true, "msg": format!("已添加：{ap}{note}\n已开始后台索引。"), "roots": cfg.roots}))
}

static DOWNLOADING: AtomicBool = AtomicBool::new(false);

fn a_model(b: Value) -> Json<Value> {
    let label = b.get("label").and_then(|v| v.as_str()).unwrap_or("");
    let Some(spec) = model::SPECS.iter().find(|s| s.label == label) else { return Json(json!({"ok": false, "msg": "未知模型"})) };
    if model::find_files(spec.name).is_none() {
        return Json(json!({"ok": false, "msg": "该模型权重不在本机，点「下载」后再切换。"}));
    }
    switch_model(spec.name);
    Json(json!({"ok": true, "msg": format!("已切换到 {label}，正在后台为该模型更新索引。"), "model": {"key": spec.name, "label": label}}))
}

fn switch_model(name: &str) {
    let a = app();
    let dim = model::spec(name).map(|s| s.dim).unwrap_or(768);
    {
        let mut model = lock(&a.model);
        let mut current = write(&a.model_name);
        *model = None;
        *current = name.to_string();
        *write(&a.store) = Arc::new(Store::load(&index_path(&a.dir, name), dim).unwrap_or_else(|_| Store::new(dim)));
    }
    let mut cfg = read(&a.cfg).clone();
    cfg.model = name.to_string();
    let _ = save_config(&a.dir, &cfg);
    *write(&a.cfg) = cfg;
    a.start_job(0);
}

fn a_model_download() -> Json<Value> {
    if DOWNLOADING.swap(true, Ordering::SeqCst) {
        return Json(json!({"ok": false, "msg": "已有下载在进行。"}));
    }
    std::thread::spawn(move || {
        for spec in model::SPECS {
            if model::find_files(spec.name).is_none() {
                let _ = model::download(spec.name, &|m| logline!("{m}"));
            }
        }
        DOWNLOADING.store(false, Ordering::SeqCst);
    });
    Json(json!({"ok": true, "msg": "已在后台下载缺失的模型（各 0.7–1.8 GB），下载完可在模型菜单里切换。"}))
}

fn a_model_paths() -> Json<Value> {
    let a = app();
    let name = read(&a.model_name).clone();
    let dirs: Vec<String> = model::model_dirs(&name).iter().map(|d| d.to_string_lossy().to_string()).collect();
    let active = model::find_files(&name).map(|f| f.weights.to_string_lossy().to_string());
    let hf_cache = std::env::var("HOME").ok().map(|h| format!("{h}/.cache/huggingface/hub"));
    let kind = match &active {
        None => "absent",
        Some(p) if hf_cache.as_deref().map(|c| p.starts_with(c)).unwrap_or(false) => "hf-cache",
        Some(_) => "manual",
    };
    Json(json!({"os": "macOS", "model_name": name, "active": active, "active_kind": kind,
                "manual_dir": model::download_dir(&name).ok().map(|p| p.to_string_lossy().to_string()),
                "hf_cache": hf_cache, "candidates": dirs}))
}

fn a_model_reveal() -> Json<Value> {
    let a = app();
    let name = read(&a.model_name).clone();
    let target = model::find_files(&name)
        .and_then(|f| f.weights.parent().map(|p| p.to_path_buf()))
        .or_else(|| model::download_dir(&name).ok());
    let Some(target) = target else { return Json(json!({"ok": false, "msg": "无法确定模型目录。"})) };
    let _ = std::fs::create_dir_all(&target);
    let ok = std::process::Command::new("open").arg(&target).status().map(|s| s.success()).unwrap_or(false);
    Json(json!({"ok": ok, "path": target.to_string_lossy(),
                "msg": if ok { format!("已打开：{}", target.display()) } else { format!("无法打开。路径：\n{}", target.display()) }}))
}

fn a_port(port: u16) -> Json<Value> {
    let a = app();
    if !(1024..=65535).contains(&port) {
        return Json(json!({"ok": false, "msg": "端口需在 1024–65535 之间。"}));
    }
    let mut cfg = read(&a.cfg).clone();
    cfg.port = port;
    *write(&a.cfg) = cfg.clone();
    let _ = save_config(&a.dir, &cfg);
    Json(json!({"ok": true, "msg": format!("端口已保存为 {port}。下次启动生效。")}))
}

fn a_retry_failed() -> Json<Value> {
    let a = app();
    let p = a.dir.join("failed.json");
    let n = Failed::load(&p).0.len();
    let _ = std::fs::remove_file(&p);
    a.start_job(0);
    Json(json!({"ok": true, "msg": format!("已清除 {n} 条失败记录并重新尝试。")}))
}
