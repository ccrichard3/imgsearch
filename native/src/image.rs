//! Image decoding and JPEG thumbnail writing.
//!
//! macOS uses ImageIO/CoreGraphics, so HEIC, AVIF, PSD and RAW files work. Other
//! platforms use the `image` crate (JPEG/PNG/GIF/WebP/TIFF/BMP/ICO); formats it
//! cannot read are recorded as failed files by the indexer.
//!
//! The resize below is shared by both backends and reproduces PIL's bicubic filter
//! (including its uint8 intermediate), so embeddings agree with the Python edition.

use anyhow::{Context, Result};
use std::path::Path;

pub struct Rgb {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

/// Decode a file. `max_px` is a hint for backends that can subsample while decoding.
pub fn decode(path: &Path, max_px: usize) -> Result<Rgb> {
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    // PSD/PSB go through the built-in streaming reader first: it never loads the whole
    // file (PSB files are often several GB), ImageIO cannot read PSB at all, and for PSD
    // its layer rendering differs noticeably from Photoshop's flattened image.
    if ext == "psd" || ext == "psb" {
        if let Ok(m) = crate::psd::decode_file(path) {
            return Ok(Rgb { w: m.w, h: m.h, data: m.data });
        }
    }
    match backend::decode_file(path, max_px) {
        Ok(im) => Ok(im),
        Err(e) => match crate::psd::decode_file(path) {
            Ok(m) => Ok(Rgb { w: m.w, h: m.h, data: m.data }),
            Err(_) => Err(e).with_context(|| format!("解码 {}", path.display())),
        },
    }
}

/// Decode in-memory image data (uploads).
pub fn decode_bytes(bytes: &[u8], max_px: usize) -> Result<Rgb> {
    match backend::decode_bytes(bytes, max_px) {
        Ok(im) => Ok(im),
        Err(e) => match crate::psd::decode_slice(bytes) {
            Ok(m) => Ok(Rgb { w: m.w, h: m.h, data: m.data }),
            Err(_) => Err(e),
        },
    }
}

/// Hard limit for one decode. The system decoder runs in C and cannot be interrupted,
/// so a malformed file (e.g. a TIFF claiming 314 bits per sample) would otherwise wedge
/// indexing forever.
pub const DECODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// Decode a file with a timeout. A timed-out decode leaves its thread blocked in the
/// system decoder; the caller records the file as failed so it is not retried.
pub fn decode_with_timeout(path: &Path, max_px: usize, timeout: std::time::Duration) -> Result<Rgb> {
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(decode(&p, max_px));
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("解码超时（{} 秒）", timeout.as_secs())),
    }
}

/// Same guard for in-memory data (uploaded query images).
pub fn decode_bytes_with_timeout(bytes: &[u8], max_px: usize, timeout: std::time::Duration) -> Result<Rgb> {
    let (tx, rx) = std::sync::mpsc::channel();
    let b = bytes.to_vec();
    std::thread::spawn(move || {
        let _ = tx.send(decode_bytes(&b, max_px));
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("解码超时（{} 秒）", timeout.as_secs())),
    }
}

/// Thumbnail size for a longest edge of `max_px` (never upscales).
pub fn thumb_size(src: &Rgb, max_px: usize) -> (usize, usize) {
    let scale = max_px as f64 / src.w.max(src.h) as f64;
    if scale < 1.0 {
        (((src.w as f64 * scale).round() as usize).max(1), ((src.h as f64 * scale).round() as usize).max(1))
    } else {
        (src.w, src.h)
    }
}

/// PIL-compatible bicubic resize (antialiased when downscaling).
pub fn resize_bicubic(src: &Rgb, tw: usize, th: usize) -> Rgb {
    if src.w == tw && src.h == th {
        return Rgb { w: tw, h: th, data: src.data.clone() };
    }
    let mid = separable(src, src.w, src.h, tw, th, true);
    separable(&mid, mid.w, mid.h, tw, th, false)
}

fn cubic(t: f64) -> f64 {
    // Keys cubic with a = -0.5 (PIL's BICUBIC)
    let a = -0.5;
    let t = t.abs();
    if t < 1.0 {
        ((a + 2.0) * t - (a + 3.0)) * t * t + 1.0
    } else if t < 2.0 {
        ((a * t - 5.0 * a) * t + 8.0 * a) * t - 4.0 * a
    } else {
        0.0
    }
}

fn weights(in_len: usize, out_len: usize) -> Vec<(usize, Vec<f32>)> {
    let scale = in_len as f64 / out_len as f64;
    let filterscale = scale.max(1.0);
    let support = 2.0 * filterscale;
    (0..out_len)
        .map(|o| {
            let center = (o as f64 + 0.5) * scale - 0.5;
            let start = (center - support).ceil().max(0.0) as isize;
            let end = (center + support).floor().min(in_len as f64 - 1.0) as isize;
            let mut ws = Vec::new();
            let mut sum = 0f64;
            for i in start..=end {
                let w = cubic((i as f64 - center) / filterscale);
                ws.push(w);
                sum += w;
            }
            let ws: Vec<f32> = ws.iter().map(|w| (w / sum) as f32).collect();
            (start.max(0) as usize, ws)
        })
        .collect()
}

fn separable(src: &Rgb, sw: usize, sh: usize, tw: usize, th: usize, horizontal: bool) -> Rgb {
    let (in_len, out_len, other_in) = if horizontal { (sw, tw, sh) } else { (sh, th, sw) };
    let ws = weights(in_len, out_len);
    let mut data = vec![0f32; out_len * other_in * 3];
    for (oo, (start, w)) in ws.iter().enumerate() {
        for oi in 0..other_in {
            // row-major in both passes: horizontal -> (other_in rows, out_len cols);
            // vertical -> (out_len rows, other_in cols)
            let at = if horizontal { oi * out_len + oo } else { oo * other_in + oi };
            let d = &mut data[at * 3..][..3];
            for (k, wk) in w.iter().enumerate() {
                let i = start + k;
                let s = if horizontal {
                    &src.data[(oi * sw + i) * 3..][..3]
                } else {
                    &src.data[(i * sw + oi) * 3..][..3]
                };
                for c in 0..3 {
                    d[c] += wk * s[c] as f32;
                }
            }
        }
    }
    let (w, h) = if horizontal { (tw, sh) } else { (tw, th) };
    Rgb { w, h, data: data.iter().map(|v| v.round().clamp(0.0, 255.0) as u8).collect() }
}

/// Convert a decoded image to the bytes expected by the encoder (interleaved RGB).
pub fn to_input(src: &Rgb, size: usize) -> Result<Vec<u8>> {
    if src.w == 0 || src.h == 0 {
        anyhow::bail!("空图");
    }
    Ok(resize_bicubic(src, size, size).data)
}

#[cfg(all(target_os = "macos", not(feature = "imagecrate")))]
mod backend {
    use super::{thumb_size, Rgb};
    use anyhow::{anyhow, Result};
    use objc2_core_foundation::*;
    use objc2_core_graphics::*;
    use objc2_image_io::*;
    use std::path::Path;

    // Not bound by objc2-core-graphics 0.3; declared directly.
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGBitmapContextCreate(
            data: *mut std::ffi::c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            colorspace: *const CGColorSpace,
            bitmap_info: u32,
        ) -> Option<CFRetained<CGContext>>;
        fn CGBitmapContextCreateImage(ctx: &CGContext) -> Option<CFRetained<CGImage>>;
    }

    pub fn decode_file(path: &Path, max_px: usize) -> Result<Rgb> {
        let bytes = std::fs::read(path)?;
        decode_bytes(&bytes, max_px)
    }

    pub fn decode_bytes(bytes: &[u8], max_px: usize) -> Result<Rgb> {
        if bytes.is_empty() {
            return Err(anyhow!("空文件"));
        }
        let cfdata = CFData::from_bytes(bytes);
        let src = unsafe { CGImageSource::with_data(&cfdata, None) }.ok_or_else(|| anyhow!("不是可识别的图片"))?;
        // Ask ImageIO for a subsampled copy: far less memory and time than a full decode,
        // and it applies the EXIF orientation. Fall back to a full decode if it refuses.
        let img = match thumb_options(max_px) {
            Some(opts) => {
                let opts: &CFDictionary = unsafe { std::mem::transmute::<&CFDictionary<CFString, CFType>, &CFDictionary>(&opts) };
                match unsafe { src.thumbnail_at_index(0, Some(opts)) } {
                    Some(i) => i,
                    None => unsafe { src.image_at_index(0, None) }.ok_or_else(|| anyhow!("图片解码失败"))?,
                }
            }
            None => unsafe { src.image_at_index(0, None) }.ok_or_else(|| anyhow!("图片解码失败"))?,
        };
        let w = CGImage::width(Some(&img));
        let h = CGImage::height(Some(&img));
        if w == 0 || h == 0 {
            return Err(anyhow!("图片尺寸为 0"));
        }
        let bytes_per_row = w * 4;
        let mut buf = vec![0u8; bytes_per_row * h];
        let cs = CGColorSpace::new_device_rgb().ok_or_else(|| anyhow!("RGB 色彩空间不可用"))?;
        let info = CGImageAlphaInfo::PremultipliedLast.0 | 0x4000;
        let ctx = unsafe { CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, bytes_per_row, &*cs, info) }
            .ok_or_else(|| anyhow!("创建位图上下文失败"))?;
        CGContext::draw_image(Some(&ctx), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)), Some(&img));
        drop(ctx);
        // un-premultiply so transparent pixels keep their stored colour
        for px in buf.chunks_exact_mut(4) {
            let a = px[3];
            if a != 255 && a != 0 {
                for c in &mut px[..3] {
                    *c = (*c as u16 * 255 / a as u16).min(255) as u8;
                }
            }
        }
        let mut rgb = Vec::with_capacity(w * h * 3);
        rgb.extend(buf.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]));
        Ok(Rgb { w, h, data: rgb })
    }

    /// Thumbnail options: always create one, honour EXIF orientation, cap the long edge.
    fn thumb_options(max_px: usize) -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
        if max_px == 0 {
            return None;
        }
        let max = CFNumber::new_cgfloat(max_px as CGFloat);
        let keys: [&CFString; 3] = unsafe {
            [
                kCGImageSourceCreateThumbnailFromImageAlways,
                kCGImageSourceCreateThumbnailWithTransform,
                kCGImageSourceThumbnailMaxPixelSize,
            ]
        };
        let always: &CFType = CFBoolean::new(true);
        let transform: &CFType = CFBoolean::new(true);
        let size: &CFType = &max;
        let vals: [&CFType; 3] = [always, transform, size];
        Some(CFDictionary::from_slices(&keys, &vals))
    }

    pub fn jpeg_bytes(src: &Rgb, max_px: usize) -> Result<Vec<u8>> {
        let (tw, th) = thumb_size(src, max_px);
        let img = super::resize_bicubic(src, tw, th);
        let bytes_per_row = tw * 4;
        let mut buf = vec![0u8; bytes_per_row * th];
        for (p, px) in buf.chunks_exact_mut(4).zip(img.data.chunks_exact(3)) {
            p[..3].copy_from_slice(px);
            p[3] = 255;
        }
        let cs = CGColorSpace::new_device_rgb().ok_or_else(|| anyhow!("RGB 色彩空间不可用"))?;
        let info = CGImageAlphaInfo::PremultipliedLast.0 | 0x4000;
        let ctx = unsafe { CGBitmapContextCreate(buf.as_mut_ptr().cast(), tw, th, 8, bytes_per_row, &*cs, info) }
            .ok_or_else(|| anyhow!("创建位图上下文失败"))?;
        let cg = unsafe { CGBitmapContextCreateImage(&ctx) }.ok_or_else(|| anyhow!("生成缩略图失败"))?;
        let out = CFMutableData::new(None, 0).ok_or_else(|| anyhow!("分配输出缓冲失败"))?;
        let ty = CFString::from_str("public.jpeg");
        let dest = unsafe { CGImageDestination::with_data(&out, &ty, 1, None) }.ok_or_else(|| anyhow!("创建 JPEG 编码器失败"))?;
        unsafe { dest.add_image(&cg, None) };
        if !unsafe { dest.finalize() } {
            return Err(anyhow!("JPEG 编码失败"));
        }
        Ok(out.to_vec())
    }

    pub fn write_jpeg(src: &Rgb, max_px: usize, dst: &Path) -> Result<()> {
        super::write_atomic(dst, &jpeg_bytes(src, max_px)?)
    }
}

#[cfg(any(not(target_os = "macos"), feature = "imagecrate"))]
mod backend {
    use super::{thumb_size, Rgb};
    use anyhow::{anyhow, Result};
    use std::path::Path;

    pub fn decode_file(path: &Path, max_px: usize) -> Result<Rgb> {
        let bytes = std::fs::read(path)?;
        decode_bytes(&bytes, max_px)
    }

    pub fn decode_bytes(bytes: &[u8], _max_px: usize) -> Result<Rgb> {
        if bytes.is_empty() {
            return Err(anyhow!("空文件"));
        }
        let im = ::image::load_from_memory(bytes).map_err(|e| anyhow!("图片解码失败：{e}"))?.to_rgb8();
        let (w, h) = im.dimensions();
        if w == 0 || h == 0 {
            return Err(anyhow!("图片尺寸为 0"));
        }
        Ok(Rgb { w: w as usize, h: h as usize, data: im.into_raw() })
    }

    pub fn jpeg_bytes(src: &Rgb, max_px: usize) -> Result<Vec<u8>> {
        let (tw, th) = thumb_size(src, max_px);
        let img = super::resize_bicubic(src, tw, th);
        let mut out = std::io::Cursor::new(Vec::new());
        let enc = ::image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
        ::image::ImageEncoder::write_image(enc, &img.data, tw as u32, th as u32, ::image::ExtendedColorType::Rgb8)
            .map_err(|e| anyhow!("JPEG 编码失败：{e}"))?;
        Ok(out.into_inner())
    }

    pub fn write_jpeg(src: &Rgb, max_px: usize, dst: &Path) -> Result<()> {
        super::write_atomic(dst, &jpeg_bytes(src, max_px)?)
    }
}

pub use backend::{jpeg_bytes, write_jpeg};

fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = dst.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dst)?;
    Ok(())
}
