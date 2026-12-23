//! Minimal DDS reader: the uncompressed 2D formats used as lookup tables by MagpieFX effects.

use anyhow::{Context, Result, bail};
use ash::vk;
use std::path::Path;

#[derive(Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub format: vk::Format,
    pub data: Vec<u8>,
}

/// Loads a texture referenced by `//!SOURCE`.
pub fn load(path: &Path) -> Result<Image> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.starts_with(b"DDS ") {
        return parse(&bytes).with_context(|| format!("loading {}", path.display()));
    }
    let img = image::load_from_memory(&bytes)
        .with_context(|| format!("decoding {}", path.display()))?
        .into_rgba8();
    Ok(Image {
        width: img.width(),
        height: img.height(),
        format: vk::Format::R8G8B8A8_UNORM,
        data: img.into_raw(),
    })
}

fn parse(b: &[u8]) -> Result<Image> {
    let u32_at = |o: usize| -> Result<u32> {
        let raw = b.get(o..o + 4).context("truncated header")?;
        Ok(u32::from_le_bytes(raw.try_into().unwrap()))
    };
    let (height, width) = (u32_at(12)?, u32_at(16)?);
    let (pf_flags, four_cc, bits) = (u32_at(80)?, u32_at(84)?, u32_at(88)?);
    const FOURCC: u32 = 4;
    let mut offset = 128;
    if pf_flags & FOURCC == 0 && bits == 24 {
        // No GPU samples 24-bit texels, so add an alpha channel. The channels are stored as BGR.
        let len = (width as usize) * (height as usize) * 3;
        let bgr = b.get(offset..offset + len).context("truncated pixel data")?;
        let data = bgr.as_chunks::<3>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
        return Ok(Image { width, height, format: vk::Format::R8G8B8A8_UNORM, data });
    }
    let (format, texel) = if pf_flags & FOURCC != 0 {
        match four_cc {
            111 => (vk::Format::R16_SFLOAT, 2),
            112 => (vk::Format::R16G16_SFLOAT, 4),
            113 => (vk::Format::R16G16B16A16_SFLOAT, 8),
            114 => (vk::Format::R32_SFLOAT, 4),
            115 => (vk::Format::R32G32_SFLOAT, 8),
            116 => (vk::Format::R32G32B32A32_SFLOAT, 16),
            cc if cc == u32::from_le_bytes(*b"DX10") => {
                offset = 148;
                match u32_at(128)? {
                    2 => (vk::Format::R32G32B32A32_SFLOAT, 16),
                    10 => (vk::Format::R16G16B16A16_SFLOAT, 8),
                    28 => (vk::Format::R8G8B8A8_UNORM, 4),
                    34 => (vk::Format::R16G16_SFLOAT, 4),
                    49 => (vk::Format::R8G8_UNORM, 2),
                    54 => (vk::Format::R16_SFLOAT, 2),
                    61 => (vk::Format::R8_UNORM, 1),
                    f => bail!("unsupported DXGI format {f}"),
                }
            }
            cc => bail!("unsupported FourCC {cc:#x}"),
        }
    } else {
        match bits {
            8 => (vk::Format::R8_UNORM, 1),
            16 => (vk::Format::R8G8_UNORM, 2),
            32 if u32_at(92)? == 0xff => (vk::Format::R8G8B8A8_UNORM, 4),
            32 => (vk::Format::B8G8R8A8_UNORM, 4),
            n => bail!("unsupported {n}-bit pixel format"),
        }
    };
    let len = (width as usize) * (height as usize) * texel;
    let data = b.get(offset..offset + len).context("truncated pixel data")?.to_vec();
    Ok(Image { width, height, format, data })
}
