//! Minimal PSD / PSB reader for the flattened ("image data") section.
//!
//! ImageIO reads PSD but not PSB (Photoshop's large-document variant), so the indexer
//! falls back to this reader. It streams with seek and never loads the whole file, which
//! matters because PSB files in real libraries are often several GB. Only the composite
//! image is decoded: layer data is skipped using the section length fields.

use anyhow::{anyhow, bail, Result};
use std::io::{Read, Seek, SeekFrom};

pub struct Merged {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>, // RGB8
}

fn u16be(r: &mut impl Read) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn u32be(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn u64be(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_be_bytes(b))
}

fn skip(r: &mut (impl Read + Seek), n: u64) -> Result<()> {
    r.seek(SeekFrom::Current(n as i64))?;
    Ok(())
}

/// Decode the composite image of a PSD (version 1) or PSB (version 2) stream.
pub fn decode_merged<R: Read + Seek>(r: &mut R) -> Result<Merged> {
    let mut sig = [0u8; 4];
    r.read_exact(&mut sig)?;
    if &sig != b"8BPS" {
        bail!("不是 PSD/PSB 文件");
    }
    let version = u16be(r)?;
    let psb = match version {
        1 => false,
        2 => true,
        v => bail!("不支持的 PSD 版本 {v}"),
    };
    skip(r, 6)?; // reserved
    let channels = u16be(r)? as usize;
    let height = u32be(r)? as usize;
    let width = u32be(r)? as usize;
    let depth = u16be(r)? as usize;
    let mode = u16be(r)?;
    if width == 0 || height == 0 || width > 200_000 || height > 200_000 {
        bail!("尺寸异常 {width}x{height}");
    }
    // 头部可以撒谎：先挡住离谱的尺寸，避免一次性分配几个 GB 的缓冲
    if (width as u64) * (height as u64) > 200_000_000 {
        bail!("尺寸过大 {width}x{height}（超过 2 亿像素）");
    }
    if depth != 8 && depth != 16 {
        bail!("不支持的位深 {depth}");
    }
    if !matches!(mode, 1 | 3) {
        bail!("不支持的颜色模式 {mode}（仅灰度/RGB）");
    }
    if channels == 0 || channels > 16 {
        bail!("通道数异常 {channels}");
    }

    // colour mode data, image resources
    let len = u32be(r)? as u64;
    skip(r, len)?;
    let len = u32be(r)? as u64;
    skip(r, len)?;
    // layer and mask information: 4-byte length in PSD, 8-byte in PSB
    let len = if psb { u64be(r)? } else { u32be(r)? as u64 };
    skip(r, len)?;

    let compression = u16be(r)?;
    let bytes_per_sample = depth / 8;
    let row_bytes = width * bytes_per_sample;
    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(channels);

    match compression {
        0 => {
            for _ in 0..channels {
                let mut plane = vec![0u8; row_bytes * height];
                r.read_exact(&mut plane)?;
                planes.push(plane);
            }
        }
        1 => {
            // RLE: per-row byte counts first (u16 in PSD, u32 in PSB)
            let mut counts = Vec::with_capacity(channels * height);
            for _ in 0..channels * height {
                counts.push(if psb { u32be(r)? as usize } else { u16be(r)? as usize });
            }
            let mut buf = Vec::new();
            for c in 0..channels {
                let mut plane = vec![0u8; row_bytes * height];
                for row in 0..height {
                    let n = counts[c * height + row];
                    buf.resize(n, 0);
                    r.read_exact(&mut buf)?;
                    unpack_bits(&buf, &mut plane[row * row_bytes..(row + 1) * row_bytes])?;
                }
                planes.push(plane);
            }
        }
        other => bail!("不支持的压缩方式 {other}（仅原始 / RLE）"),
    }

    let sample = |plane: &[u8], i: usize| -> u8 {
        if depth == 8 {
            plane[i]
        } else {
            plane[i * 2] // high byte of the 16-bit sample
        }
    };
    let mut data = vec![0u8; width * height * 3];
    for i in 0..width * height {
        let (r8, g8, b8) = match mode {
            1 => {
                let v = sample(&planes[0], i);
                (v, v, v)
            }
            _ => (
                sample(&planes[0], i),
                sample(&planes.get(1).ok_or_else(|| anyhow!("缺少 G 通道"))?, i),
                sample(&planes.get(2).ok_or_else(|| anyhow!("缺少 B 通道"))?, i),
            ),
        };
        let (mut r8, mut g8, mut b8) = (r8, g8, b8);
        if mode == 3 && channels >= 4 {
            // flatten the alpha channel over white
            let a = sample(&planes[3], i) as u32;
            r8 = ((r8 as u32 * a + 255 * (255 - a)) / 255) as u8;
            g8 = ((g8 as u32 * a + 255 * (255 - a)) / 255) as u8;
            b8 = ((b8 as u32 * a + 255 * (255 - a)) / 255) as u8;
        }
        data[i * 3] = r8;
        data[i * 3 + 1] = g8;
        data[i * 3 + 2] = b8;
    }
    Ok(Merged { w: width, h: height, data })
}

/// PackBits decompression into exactly `out.len()` bytes.
fn unpack_bits(src: &[u8], out: &mut [u8]) -> Result<()> {
    let mut i = 0;
    let mut o = 0;
    while i < src.len() && o < out.len() {
        let n = src[i] as i8;
        i += 1;
        if n >= 0 {
            let count = n as usize + 1;
            if i + count > src.len() || o + count > out.len() {
                bail!("RLE 数据越界");
            }
            out[o..o + count].copy_from_slice(&src[i..i + count]);
            i += count;
            o += count;
        } else if n != -128 {
            let count = (-n) as usize + 1;
            if i >= src.len() || o + count > out.len() {
                bail!("RLE 数据越界");
            }
            let v = src[i];
            i += 1;
            out[o..o + count].fill(v);
            o += count;
        }
    }
    if o != out.len() {
        bail!("RLE 解码长度不符（{} != {}）", o, out.len());
    }
    Ok(())
}

pub fn decode_file(path: &std::path::Path) -> Result<Merged> {
    let mut f = std::fs::File::open(path)?;
    decode_merged(&mut f)
}

pub fn decode_slice(bytes: &[u8]) -> Result<Merged> {
    let mut c = std::io::Cursor::new(bytes);
    decode_merged(&mut c)
}
