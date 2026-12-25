//! SigLIP2 (open_clip layout) inference in candle. Weight layout follows
//! open_clip's `open_clip_model.safetensors` (timm trunk), loaded as-is.

use anyhow::{anyhow, bail, Context, Result};
use candle_core::{D, DType, Device, IndexOp, Tensor};
use candle_nn::{self, Module, VarBuilder};
use std::path::{Path, PathBuf};

pub const SPECS: &[ModelSpec] = &[
    ModelSpec { name: "ViT-B-16-SigLIP2-256", label: "SigLIP2-B (较快·占用小)", dim: 768, heads: 12, layers: 12, image_size: 256 },
    ModelSpec { name: "ViT-L-16-SigLIP2-384", label: "SigLIP2-L (精度/速度均衡)", dim: 1024, heads: 16, layers: 24, image_size: 384 },
    ModelSpec { name: "ViT-SO400M-16-SigLIP2-384", label: "SigLIP2-SO400M (最强·较慢较大)", dim: 1152, heads: 16, layers: 27, image_size: 384 },
];

pub const DEFAULT_MODEL: &str = "ViT-B-16-SigLIP2-256";
pub const HF_REPO_PREFIX: &str = "timm/";
const CTX: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct ModelSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub dim: usize,
    pub heads: usize,
    pub layers: usize,
    pub image_size: usize,
}

pub fn spec(name: &str) -> Result<&'static ModelSpec> {
    SPECS.iter().find(|s| s.name == name).ok_or_else(|| anyhow!("未知模型：{name}"))
}

/// Where this model's files live on disk (first existing of the search order).
#[derive(Clone, Debug)]
pub struct ModelFiles {
    pub weights: PathBuf,
    pub tokenizer: PathBuf,
}

pub fn model_dirs(name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = std::env::var_os("IMGSEARCH_MODELS") {
        dirs.push(PathBuf::from(p).join(name));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(app_home(&home).join("models").join(name));
        let hf_repo = format!("models--{}{}", HF_REPO_PREFIX.replace('/', "--"), name);
        let snaps = home.join(".cache/huggingface/hub").join(hf_repo).join("snapshots");
        if let Ok(rd) = std::fs::read_dir(&snaps) {
            for e in rd.flatten() {
                dirs.push(e.path());
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe.parent().and_then(Path::parent).and_then(Path::parent) {
            dirs.push(p.join("models").join(name));
        }
    }
    dirs
}

/// Recommended place to download into.
pub fn download_dir(name: &str) -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("no home dir"))?;
    Ok(app_home(&home).join("models").join(name))
}

/// Data directory: $IMGSEARCH_HOME or ~/.imgsearch (same rule as the server).
fn app_home(home: &Path) -> PathBuf {
    std::env::var_os("IMGSEARCH_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".imgsearch"))
}

pub fn find_files(name: &str) -> Option<ModelFiles> {
    for d in model_dirs(name) {
        let w = d.join("open_clip_model.safetensors");
        let t = d.join("tokenizer.json");
        if is_big(&w) && t.is_file() {
            return Some(ModelFiles { weights: w, tokenizer: t });
        }
    }
    None
}

fn is_big(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.len() > 1_000_000).unwrap_or(false)
}

fn hf_endpoints() -> Vec<String> {
    let mut v: Vec<String> = std::env::var("HF_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .into_iter()
        .collect();
    for e in ["https://hf-mirror.com", "https://huggingface.co"] {
        if !v.iter().any(|x| x.trim_end_matches('/') == e) {
            v.push(e.to_string());
        }
    }
    v
}

/// Download weights + tokenizer into ~/.imgsearch/models/<name>/ (atomic per file).
pub fn download(name: &str, progress: &dyn Fn(&str)) -> Result<ModelFiles> {
    let dir = download_dir(name)?;
    std::fs::create_dir_all(&dir)?;
    for fname in ["open_clip_model.safetensors", "tokenizer.json"] {
        let dst = dir.join(fname);
        if is_big(&dst) || (fname == "tokenizer.json" && dst.is_file()) {
            continue;
        }
        let mut last_err = None;
        for ep in hf_endpoints() {
            let url = format!("{}/{}/resolve/main/{fname}", ep.trim_end_matches('/'), HF_REPO_PREFIX);
            progress(&format!("下载 {} ← {}", fname, ep));
            match fetch(&url, &dst) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => last_err = Some(format!("{ep}: {e}")),
            }
        }
        if let Some(e) = last_err {
            bail!("下载 {fname} 失败：{e}");
        }
    }
    find_files(name).ok_or_else(|| anyhow!("模型文件仍缺失：{}", dir.display()))
}

fn fetch(url: &str, dst: &Path) -> Result<()> {
    let tmp = dst.with_extension("part");
    let mut resp = ureq::get(url).config().http_status_as_error(true).build().call().map_err(|e| anyhow!("{e}"))?;
    let mut buf: Vec<u8> = Vec::new();
    std::io::copy(&mut resp.body_mut().as_reader(), &mut buf)?;
    if buf.len() < 1000 || (buf.len() < 1_000_000 && dst.extension().map(|e| e == "safetensors").unwrap_or(false)) {
        bail!("响应过小（{} 字节），不是模型文件", buf.len());
    }
    std::fs::write(&tmp, &buf)?;
    std::fs::rename(&tmp, dst)?;
    Ok(())
}

struct Block {
    ln1: LayerNorm,
    qkv_w: Tensor,
    qkv_b: Tensor,
    proj_w: Tensor,
    proj_b: Tensor,
    ln2: LayerNorm,
    fc1_w: Tensor,
    fc1_b: Tensor,
    fc2_w: Tensor,
    fc2_b: Tensor,
}

impl Block {
    fn load(vb: &VarBuilder, prefix: &str) -> Result<Self> {
        let w = |n: &str| -> Result<Tensor> { Ok(vb.root().get_unchecked(n)?) };
        let attn = format!("{prefix}.attn");
        let mlp = format!("{prefix}.mlp");
        // vision uses "qkv", text uses "in_proj"/"out_proj"
        let (qkv_w, qkv_b, proj_w, proj_b) = if vb.contains_tensor(&format!("{attn}.qkv.weight")) {
            (w(&format!("{attn}.qkv.weight"))?, w(&format!("{attn}.qkv.bias"))?,
             w(&format!("{attn}.proj.weight"))?, w(&format!("{attn}.proj.bias"))?)
        } else {
            (w(&format!("{attn}.in_proj_weight"))?, w(&format!("{attn}.in_proj_bias"))?,
             w(&format!("{attn}.out_proj.weight"))?, w(&format!("{attn}.out_proj.bias"))?)
        };
        let ln = |n: &str| -> Result<LayerNorm> { Ok(LayerNorm::new(w(&format!("{prefix}.{n}.weight"))?, w(&format!("{prefix}.{n}.bias"))?, 1e-6)) };
        Ok(Block {
            ln1: ln(if prefix.contains("resblocks") { "ln_1" } else { "norm1" })?,
            qkv_w, qkv_b, proj_w, proj_b,
            ln2: ln(if prefix.contains("resblocks") { "ln_2" } else { "norm2" })?,
            fc1_w: w(&format!("{mlp}.{}.weight", if prefix.contains("resblocks") { "c_fc" } else { "fc1" }))?,
            fc1_b: w(&format!("{mlp}.{}.bias", if prefix.contains("resblocks") { "c_fc" } else { "fc1" }))?,
            fc2_w: w(&format!("{mlp}.{}.weight", if prefix.contains("resblocks") { "c_proj" } else { "fc2" }))?,
            fc2_b: w(&format!("{mlp}.{}.bias", if prefix.contains("resblocks") { "c_proj" } else { "fc2" }))?,
        })
    }

    /// x: (B, N, D). `causal=false` for SigLIP text (no mask).
    fn forward(&self, x: &Tensor, heads: usize, gelu_tanh: bool) -> Result<Tensor> {
        let (b, n, d) = x.dims3()?;
        let h = self.ln1.forward(x)?;
        let qkv = lin(&h.flatten_to(1)?, &self.qkv_w, Some(&self.qkv_b))?;
        let dh = d / heads;
        let q = qkv.narrow(1, 0, d)?.reshape((b, n, heads, dh))?.transpose(1, 2)?.contiguous()?;
        let k = qkv.narrow(1, d, d)?.reshape((b, n, heads, dh))?.transpose(1, 2)?.contiguous()?;
        let v = qkv.narrow(1, 2 * d, d)?.reshape((b, n, heads, dh))?.transpose(1, 2)?.contiguous()?;
        let att = (q.matmul(&k.transpose(2, 3)?)? * (dh as f64).powf(-0.5))?;
        let att = candle_nn::ops::softmax_last_dim(&att)?;
        let out = att.matmul(&v)?.transpose(1, 2)?.reshape((b, n, d))?;
        let x = (x + lin(&out, &self.proj_w, Some(&self.proj_b))?)?;
        let h = self.ln2.forward(&x)?;
        let h = lin(&h, &self.fc1_w, Some(&self.fc1_b))?;
        let h = if gelu_tanh { h.gelu()? } else { gelu_erf(&h)? };
        let h = lin(&h, &self.fc2_w, Some(&self.fc2_b))?;
        let y = (x + h)?;
        Ok(y)
    }
}

struct Pool {
    latent: Tensor,
    q_w: Tensor,
    q_b: Tensor,
    kv_w: Tensor,
    kv_b: Tensor,
    proj_w: Tensor,
    proj_b: Tensor,
    norm: LayerNorm,
    fc1: (Tensor, Tensor),
    fc2: (Tensor, Tensor),
}

impl Pool {
    /// x: (B, N, D) -> (B, D). timm AttentionPoolLatent with a single latent token.
    fn forward(&self, x: &Tensor, heads: usize) -> Result<Tensor> {
        let (b, n, d) = x.dims3()?;
        let dh = d / heads;
        let q = lin(&self.latent, &self.q_w, Some(&self.q_b))?.reshape((1, heads, 1, dh))?;
        let kv = lin(&x.flatten_to(1)?, &self.kv_w, Some(&self.kv_b))?;
        let k = kv.narrow(1, 0, d)?.reshape((b, n, heads, dh))?.transpose(1, 2)?.contiguous()?;
        let v = kv.narrow(1, d, d)?.reshape((b, n, heads, dh))?.transpose(1, 2)?.contiguous()?;
        let q = q.repeat((b, 1, 1, 1))?;
        let att = (q.matmul(&k.transpose(2, 3)?)? * (dh as f64).powf(-0.5))?;
        let att = candle_nn::ops::softmax_last_dim(&att)?;
        let out = att.matmul(&v)?.transpose(1, 2)?.reshape((b, d))?;
        let out = lin(&out, &self.proj_w, Some(&self.proj_b))?;
        let h = self.norm.forward(&out)?;
        let h = gelu_erf(&lin(&h, &self.fc1.0, Some(&self.fc1.1))?)?;
        let out = (out + lin(&h, &self.fc2.0, Some(&self.fc2.1))?)?;
        Ok(out)
    }
}

/// Exact (erf) GELU, as torch's default nn.GELU.
fn gelu_erf(x: &Tensor) -> Result<Tensor> {
    let c = 1.0 / 2f64.sqrt();
    let g = x.affine(c, 0.0)?.erf()?.affine(0.5, 0.5)?;
    Ok((g * x)?)
}

fn lin(x: &Tensor, w: &Tensor, b: Option<&Tensor>) -> Result<Tensor> {
    if w.rank() != 2 {
        bail!("linear weight rank {} unsupported", w.rank());
    }
    let shape = x.shape();
    let flat = if x.rank() > 2 { x.flatten_to(1)? } else { x.clone() };
    let y = flat.matmul(&w.transpose(0, 1)?)?;
    let y = if x.rank() > 2 {
        let mut dims = shape.dims().to_vec();
        let n = dims.len();
        dims[n - 1] = w.dim(0)?;
        y.reshape(dims)?
    } else {
        y
    };
    match b {
        Some(b) => Ok(y.broadcast_add(b)?),
        None => Ok(y),
    }
}

struct LayerNorm {
    w: Tensor,
    b: Tensor,
    eps: f64,
}

impl LayerNorm {
    fn new(w: Tensor, b: Tensor, eps: f64) -> Self {
        Self { w, b, eps }
    }
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let m = x.mean_keepdim(D::Minus1)?;
        let d = x.broadcast_sub(&m)?;
        let v = d.powf(2.0)?.mean_keepdim(D::Minus1)?.affine(1.0, self.eps)?;
        let xn = d.broadcast_mul(&v.powf(-0.5)?)?;
        Ok(xn.broadcast_mul(&self.w)?.broadcast_add(&self.b)?)
    }
}

pub struct Siglip {
    pub spec: &'static ModelSpec,
    device: Device,
    patch_w: Tensor,
    patch_b: Tensor,
    v_pos: Tensor,
    v_blocks: Vec<Block>,
    v_norm: LayerNorm,
    pool: Pool,
    t_emb: Tensor,
    t_pos: Tensor,
    t_blocks: Vec<Block>,
    t_norm: LayerNorm,
    t_proj_w: Tensor,
    t_proj_b: Tensor,
    tokenizer: tokenizers::Tokenizer,
}

pub fn load(name: &str, files: &ModelFiles, prefer_metal: bool) -> Result<Siglip> {
    let spec = spec(name)?;
    let device = if prefer_metal {
        Device::new_metal(0).unwrap_or(Device::Cpu)
    } else {
        Device::Cpu
    };
    let vb = unsafe { VarBuilder::from_mmaped_safetensors(&[&files.weights], DType::F32, &device) }
        .with_context(|| format!("读取权重 {}", files.weights.display()))?;
    let t = |k: &str| -> Result<Tensor> { Ok(vb.root().get_unchecked(k)?) };
    let pair = |k: &str| -> Result<(Tensor, Tensor)> { Ok((t(&format!("{k}.weight"))?, t(&format!("{k}.bias"))?)) };

    // Depths come from the checkpoint itself, so a spec typo cannot silently truncate a tower.
    let keys = header_keys(&files.weights)?;
    let v_layers = count_blocks(&keys, "visual.trunk.blocks.");
    let t_layers = count_blocks(&keys, "text.transformer.resblocks.");
    if v_layers == 0 || t_layers == 0 {
        bail!("权重文件缺少 transformer 层：{}", files.weights.display());
    }
    if v_layers != spec.layers || t_layers != spec.layers {
        crate::logline!("note: {name} depth from weights vision={v_layers} text={t_layers} (spec {})", spec.layers);
    }
    let v_blocks = (0..v_layers).map(|i| Block::load(&vb, &format!("visual.trunk.blocks.{i}"))).collect::<Result<Vec<_>>>()?;
    let t_blocks = (0..t_layers).map(|i| Block::load(&vb, &format!("text.transformer.resblocks.{i}"))).collect::<Result<Vec<_>>>()?;
    let (nw, nb) = pair("visual.trunk.attn_pool.norm")?;
    let (fc1w, fc1b) = pair("visual.trunk.attn_pool.mlp.fc1")?;
    let (fc2w, fc2b) = pair("visual.trunk.attn_pool.mlp.fc2")?;

    let tokenizer = tokenizers::Tokenizer::from_file(&files.tokenizer)
        .map_err(|e| anyhow!("读取 tokenizer {}：{e}", files.tokenizer.display()))?;
    let mut tokenizer = tokenizer;
    tokenizer.with_truncation(Some(tokenizers::TruncationParams {
        max_length: CTX,
        strategy: tokenizers::TruncationStrategy::LongestFirst,
        stride: 0,
        direction: tokenizers::TruncationDirection::Right,
    })).map_err(|e| anyhow!("tokenizer truncation: {e}"))?;

    let (vnw, vnb) = pair("visual.trunk.norm")?;
    let (tnw, tnb) = pair("text.ln_final")?;
    Ok(Siglip {
        spec,
        device,
        patch_w: t("visual.trunk.patch_embed.proj.weight")?,
        patch_b: t("visual.trunk.patch_embed.proj.bias")?,
        v_pos: t("visual.trunk.pos_embed")?,
        v_blocks,
        v_norm: LayerNorm::new(vnw, vnb, 1e-6),
        pool: Pool {
            latent: t("visual.trunk.attn_pool.latent")?,
            q_w: t("visual.trunk.attn_pool.q.weight")?, q_b: t("visual.trunk.attn_pool.q.bias")?,
            kv_w: t("visual.trunk.attn_pool.kv.weight")?, kv_b: t("visual.trunk.attn_pool.kv.bias")?,
            proj_w: t("visual.trunk.attn_pool.proj.weight")?, proj_b: t("visual.trunk.attn_pool.proj.bias")?,
            norm: LayerNorm::new(nw, nb, 1e-6),
            fc1: (fc1w, fc1b),
            fc2: (fc2w, fc2b),
        },
        t_emb: t("text.token_embedding.weight")?,
        t_pos: t("text.positional_embedding")?,
        t_blocks,
        t_norm: LayerNorm::new(tnw, tnb, 1e-6),
        t_proj_w: t("text.text_projection.weight")?,
        t_proj_b: t("text.text_projection.bias")?,
        tokenizer,
    })
}

pub fn normalize(v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 { v.iter().map(|x| x / n).collect() } else { v }
}

impl Siglip {
    pub fn device_label(&self) -> &'static str {
        if self.device.is_metal() { "Metal" } else { "CPU" }
    }

    /// imgs: RGB8 buffers of (image_size x image_size). Returns L2-normalized embeddings.
    pub fn encode_images(&self, imgs: &[Vec<u8>]) -> Result<Vec<Vec<f32>>> {
        if imgs.is_empty() {
            return Ok(vec![]);
        }
        let s = self.spec.image_size;
        let n = imgs.len();
        let mut planar = vec![0f32; n * 3 * s * s];
        for (i, im) in imgs.iter().enumerate() {
            if im.len() != 3 * s * s {
                bail!("image buffer has wrong size");
            }
            for p in 0..s * s {
                for c in 0..3 {
                    planar[i * 3 * s * s + c * s * s + p] = (im[p * 3 + c] as f32 / 255.0 - 0.5) / 0.5;
                }
            }
        }
        let x = Tensor::from_vec(planar, (n, 3, s, s), &self.device)?;
                let x = candle_nn::Conv2d::new(self.patch_w.clone(), Some(self.patch_b.clone()), candle_nn::Conv2dConfig { stride: 16, padding: 0, dilation: 1, groups: 1, ..Default::default() }).forward(&x)?;
        let d = x.dim(1)?;
        let x = x.flatten_from(2)?.transpose(1, 2)?; // (B, N, D)
        let x = x.broadcast_add(&self.v_pos)?;
        let mut x = x;
        for blk in &self.v_blocks {
            x = blk.forward(&x, self.spec.heads, false)?;
        }
        x = self.v_norm.forward(&x)?;
        let out = self.pool.forward(&x, self.spec.heads)?; // (B, D)
        let out = out.to_device(&Device::Cpu)?;
        let flat = out.flatten_all()?.to_vec1::<f32>()?;
        Ok(flat.chunks(d).map(|c| normalize(c.to_vec())).collect())
    }

    /// open_clip `canonicalize` cleaning: basic_clean (html unescape twice, NFC,
    /// full-width folding) then lowercase, ASCII punctuation stripped, whitespace
    /// collapsed. ftfy's mojibake repair is not replicated (rare in search queries).
    fn clean(text: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        let t = html_unescape(&html_unescape(text));
        let t: String = t.nfc().map(fold_width).collect();
        let t = t.replace('_', " ");
        let t: String = t.chars().filter(|c| !is_ascii_punct(*c)).collect();
        let t = t.to_lowercase();
        t.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    pub fn encode_text(&self, text: &str) -> Result<Vec<f32>> {
        let ids = self.token_ids(text)?;
        // open_clip TextTransformer: pool_type "last" with eos_id None pools the final position.
        let eos_pos = CTX - 1;
        let tokens = Tensor::from_vec(ids.iter().map(|t| *t as u32).collect::<Vec<_>>(), (1, CTX), &self.device)?;
        let x = self.t_emb.index_select(&tokens.flatten_all()?, 0)?.reshape((1, CTX, self.spec.dim))?;
        let x = x.broadcast_add(&self.t_pos)?;
        let mut x = x;
        for blk in &self.t_blocks {
            x = blk.forward(&x, self.spec.heads, true)?;
        }
        let x = self.t_norm.forward(&x)?;
        let pooled = x.i((0, eos_pos))?.unsqueeze(0)?;
        let out = lin(&pooled, &self.t_proj_w, Some(&self.t_proj_b))?;
        let v = out.flatten_all()?.to_vec1::<f32>()?;
        Ok(normalize(v))
    }

    /// Token ids, padded to CTX with pad id 0. Exposed for parity tests.
    pub fn token_ids(&self, text: &str) -> Result<Vec<u64>> {
        let enc = self.tokenizer.encode(Siglip::clean(text), true).map_err(|e| anyhow!("{e}"))?;
        let mut ids = enc.get_ids().iter().map(|t| *t as u64).collect::<Vec<_>>();
        if ids.len() > CTX {
            ids.truncate(CTX);
        }
        ids.resize(CTX, 0);
        Ok(ids)
    }
}

/// ftfy `fix_character_width`: full-width ASCII variants and the ideographic space
/// become their half-width forms.
fn fold_width(c: char) -> char {
    match c {
        '\u{3000}' => ' ',
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        _ => c,
    }
}

/// Decode the HTML entities that matter for search text (named + numeric).
fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let b: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != '&' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        // entity text runs until ';' (or until something that cannot be part of it)
        let end = b[i + 1..]
            .iter()
            .position(|c| *c == ';' || *c == '&' || *c == ' ' || *c == '\n')
            .map(|p| i + 1 + p)
            .unwrap_or(b.len());
        let closed = end < b.len() && b[end] == ';';
        let ent: String = b[i + 1..end].iter().collect();
        let rep = match ent.as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match rep {
            Some(c) if closed => {
                out.push(c);
                i = end + 1;
            }
            _ => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

/// Tensor names in a safetensors file (header only, no tensor data read).
fn header_keys(path: &Path) -> Result<Vec<String>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut len = [0u8; 8];
    f.read_exact(&mut len)?;
    let n = u64::from_le_bytes(len) as usize;
    if n == 0 || n > 64 * 1024 * 1024 {
        bail!("safetensors 头部长度异常：{n}");
    }
    let mut buf = vec![0u8; n];
    f.read_exact(&mut buf)?;
    let v: serde_json::Value = serde_json::from_slice(&buf)?;
    Ok(v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default())
}

/// Number of `prefix<N>.` groups in the key list.
fn count_blocks(keys: &[String], prefix: &str) -> usize {
    let mut max = None;
    for k in keys {
        if let Some(rest) = k.strip_prefix(prefix) {
            if let Some((num, _)) = rest.split_once('.') {
                if let Ok(i) = num.parse::<usize>() {
                    max = Some(max.map_or(i, |m: usize| m.max(i)));
                }
            }
        }
    }
    max.map_or(0, |m| m + 1)
}

fn is_ascii_punct(c: char) -> bool {
    matches!(c, '!' | '"' | '#' | '$' | '%' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | '-' | '.' | '/' | ':' | ';' | '<' | '=' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '`' | '{' | '|' | '}' | '~')
}

mod dirs {
    pub fn home_dir() -> Option<std::path::PathBuf> {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    }
}
