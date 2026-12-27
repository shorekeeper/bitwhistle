//! Full-range grayscale and horizontally subsampled colour planes.
//! Luma retains one sample per displayed pixel. Cb and Cr each retain one rounded average per horizontal group of four pixels. Vertical resolution is unchanged. The final horizontal group may contain fewer than four pixels.
//! Conversion operates on stored display RGB values. Integer coefficients approximate full-range BT.601/JFIF colour differences: Y = (77R + 150G + 29B + 128) / 256, Cb = 128 + (-43R - 85G + 128B + 128) / 256, Cr = 128 + (128R - 107G - 21B + 128) / 256.
//! Signed chroma division uses an arithmetic shift. Results are clamped to eight-bit values. Reconstruction uses the corresponding full-range colour difference equations.
//! Subsampled colour is held across its four-pixel horizontal group. Sharp colour boundaries therefore have lower horizontal resolution than luma. The transmit preview shows this reconstructed sampled representation.
//! Each plane uses the existing brightness frequency range. Neutral chroma is represented by sample 128.
//! Monochrome identity retains Raster::identifier. Colour identity includes a separate domain prefix and all transmitted plane values. Image identity is independent of row grouping, wake duration and native audio sessions.

use crate::config::ScanMode;
use crate::image::bmp::Bitmap;

use super::{Raster, MAX_SIDE};

pub const CHROMA_DIVISOR: usize = 4;

pub fn chroma_width(width: usize) -> usize {
    width / CHROMA_DIVISOR + usize::from(width % CHROMA_DIVISOR != 0)
}

/// Component order within a colour row is luma, Cb, then Cr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Luma,
    Cb,
    Cr,
}

impl Component {
    /// BWS3 address codes are independent of display names and enum layout.
    pub(super) fn code(self) -> u8 {
        match self {
            Self::Luma => 0,
            Self::Cb => 1,
            Self::Cr => 2,
        }
    }

    pub(super) fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Luma),
            1 => Some(Self::Cb),
            2 => Some(Self::Cr),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Luma => "Y",
            Self::Cb => "Cb",
            Self::Cr => "Cr",
        }
    }

    pub fn next(self, mode: ScanMode) -> Option<Self> {
        if mode == ScanMode::Mono {
            return None;
        }
        match self {
            Self::Luma => Some(Self::Cb),
            Self::Cb => Some(Self::Cr),
            Self::Cr => None,
        }
    }

    pub fn width(self, full_width: usize) -> usize {
        match self {
            Self::Luma => full_width,
            Self::Cb | Self::Cr => chroma_width(full_width),
        }
    }
}

/// Reconstructs one opaque RGB value from full-range plane samples.
pub fn rgb(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let y = y as f64;
    let cb = cb as f64 - 128.0;
    let cr = cr as f64 - 128.0;
    let channel = |value: f64| value.round().clamp(0.0, 255.0) as u8;

    [
        channel(y + 1.402 * cr),
        channel(y - 0.344_136 * cb - 0.714_136 * cr),
        channel(y + 1.772 * cb),
        255,
    ]
}

/// Owned sampled image planes before waveform preparation.
pub struct Planes {
    pub luma: Raster,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
    pub chroma_width: usize,
}

impl Planes {
    pub fn new(bitmap: &Bitmap, mode: ScanMode) -> Self {
        assert!(bitmap.width > 0 && bitmap.height > 0);
        assert!(bitmap.width <= MAX_SIDE && bitmap.height <= MAX_SIDE);
        assert_eq!(bitmap.rgba.len(), bitmap.width * bitmap.height * 4);

        let luma = Raster::from_bitmap(bitmap);
        if mode == ScanMode::Mono {
            return Self {
                luma,
                cb: Vec::new(),
                cr: Vec::new(),
                chroma_width: 0,
            };
        }

        let width = chroma_width(bitmap.width);
        let mut cb = Vec::with_capacity(width * bitmap.height);
        let mut cr = Vec::with_capacity(width * bitmap.height);

        for y in 0..bitmap.height {
            for group in 0..width {
                let first = group * CHROMA_DIVISOR;
                let last = (first + CHROMA_DIVISOR).min(bitmap.width);
                let mut cb_sum = 0u32;
                let mut cr_sum = 0u32;

                for x in first..last {
                    let offset = (y * bitmap.width + x) * 4;
                    let r = bitmap.rgba[offset] as i32;
                    let g = bitmap.rgba[offset + 1] as i32;
                    let b = bitmap.rgba[offset + 2] as i32;
                    let cb_value = 128 + ((-43 * r - 85 * g + 128 * b + 128) >> 8);
                    let cr_value = 128 + ((128 * r - 107 * g - 21 * b + 128) >> 8);

                    cb_sum += cb_value.clamp(0, 255) as u32;
                    cr_sum += cr_value.clamp(0, 255) as u32;
                }

                let count = (last - first) as u32;
                cb.push(((cb_sum + count / 2) / count) as u8);
                cr.push(((cr_sum + count / 2) / count) as u8);
            }
        }

        Self { luma, cb, cr, chroma_width: width }
    }

    pub fn row(&self, component: Component, y: usize) -> &[u8] {
        assert!(y < self.luma.height);
        match component {
            Component::Luma => {
                let first = y * self.luma.width;
                &self.luma.gray[first..first + self.luma.width]
            }
            Component::Cb => {
                let first = y * self.chroma_width;
                &self.cb[first..first + self.chroma_width]
            }
            Component::Cr => {
                let first = y * self.chroma_width;
                &self.cr[first..first + self.chroma_width]
            }
        }
    }

    /// Service timing is excluded from sampled-plane identity.
    /// Integer milliseconds retain the colour identity domain. Fractional intervals use a distinct prefix followed by microseconds.
    pub fn identifier(&self, pixel_us: u32) -> u64 {
        if self.cb.is_empty() {
            return self.luma.identifier(pixel_us);
        }

        let domain: &[u8] = if pixel_us % 1000 == 0 {
            b"BWS2-C4"
        } else {
            b"BWS5-C4-US"
        };
        let duration = if pixel_us % 1000 == 0 { pixel_us / 1000 } else { pixel_us };
        let mut hash = 0xCBF2_9CE4_8422_2325u64;
        for byte in domain.iter().copied()
            .chain((self.luma.width as u32).to_le_bytes())
            .chain((self.luma.height as u32).to_le_bytes())
            .chain(duration.to_le_bytes())
            .chain(self.luma.gray.iter().copied())
            .chain(self.cb.iter().copied())
            .chain(self.cr.iter().copied())
        {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash.max(1)
    }

    pub fn bitmap(&self) -> Bitmap {
        if self.cb.is_empty() {
            return self.luma.bitmap();
        }

        let mut rgba = Vec::with_capacity(self.luma.gray.len() * 4);
        for y in 0..self.luma.height {
            for x in 0..self.luma.width {
                let pixel = y * self.luma.width + x;
                let chroma = y * self.chroma_width + x / CHROMA_DIVISOR;
                rgba.extend_from_slice(&rgb(
                    self.luma.gray[pixel], self.cb[chroma], self.cr[chroma],
                ));
            }
        }

        Bitmap {
            width: self.luma.width,
            height: self.luma.height,
            rgba,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_colour_reconstructs_as_grayscale() {
        for value in [0, 17, 128, 211, 255] {
            assert_eq!(rgb(value, 128, 128), [value, value, value, 255]);
        }
    }

    #[test]
    fn partial_horizontal_group_has_one_chroma_sample() {
        let mut rgba = Vec::new();
        for _ in 0..5 {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let planes = Planes::new(
            &Bitmap { width: 5, height: 1, rgba },
            ScanMode::Colour,
        );

        assert_eq!(planes.chroma_width, 2);
        assert_eq!(planes.cb.len(), 2);
        assert_eq!(planes.cr.len(), 2);
        assert_eq!(planes.cb[0], planes.cb[1]);
        assert_eq!(planes.cr[0], planes.cr[1]);
        assert_eq!(planes.row(Component::Luma, 0).len(), 5);
        assert_eq!(planes.row(Component::Cb, 0).len(), 2);
    }

    #[test]
    fn monochrome_identity_keeps_the_existing_domain() {
        let bitmap = Bitmap {
            width: 2,
            height: 1,
            rgba: vec![10, 20, 30, 255, 40, 50, 60, 255],
        };
        let mono = Planes::new(&bitmap, ScanMode::Mono);
        let colour = Planes::new(&bitmap, ScanMode::Colour);

        assert_eq!(mono.identifier(2000), mono.luma.identifier(2000));
        assert_ne!(mono.identifier(2000), colour.identifier(2000));
        assert_ne!(colour.identifier(2000), colour.identifier(3000));
    }

    #[test]
    fn colour_conversion_preserves_constant_primary_regions() {
        for expected in [[255, 0, 0], [0, 255, 0], [0, 0, 255]] {
            let mut rgba = Vec::new();
            for _ in 0..8 {
                rgba.extend_from_slice(&[
                    expected[0], expected[1], expected[2], 255,
                ]);
            }
            let planes = Planes::new(
                &Bitmap { width: 8, height: 1, rgba },
                ScanMode::Colour,
            );
            let restored = planes.bitmap();

            for pixel in restored.rgba.chunks_exact(4) {
                for channel in 0..3 {
                    assert!(pixel[channel].abs_diff(expected[channel]) <= 2);
                }
            }
        }
    }
}