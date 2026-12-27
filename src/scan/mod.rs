//! Independent monochrome and quarter-width colour image scanning.
//! Continuous single-tone plane values follow protected group headers and component coordinates. Scan has its own framing, assembly and controller.
//! Content identity includes dimensions, pixel duration and transmitted plane samples. It is independent of grouping, wake duration and native audio sessions. Pictures belong to the UI and survive physical decoder resets.
//! Pixel validity and observation quality come from received signal fits. They are analog evidence scores. Each plane sample retains its best usable observation; equal-quality repeats keep the existing value. A better observation survives weaker and unusable repeats.
//! Missing luma uses a checker pattern. Missing chroma leaves received luma grayscale until both colour differences are available. Partial BMP export records that visible raster. Clearing reception is an operator action.

pub mod phy;
pub mod colour;
mod address;
mod coding;
mod short_fec;
pub(crate) mod control;
pub(crate) mod presets;
#[cfg(test)]
mod timing_tests;

#[cfg(test)]
mod speed_tests;

pub const MAX_SIDE: usize = 256;

use crate::core::{Error, Result};
use crate::image::bmp::Bitmap;

/// Bounded, top-down grayscale source.
pub struct Raster {
    pub width: usize,
    pub height: usize,
    pub gray: Vec<u8>,
}

impl Raster {
    pub fn from_bitmap(bitmap: &Bitmap) -> Self {
        let gray = bitmap.rgba.chunks_exact(4).map(|pixel| {
            (
                77 * pixel[0] as u32
                    + 150 * pixel[1] as u32
                    + 29 * pixel[2] as u32
                    + 128
            ) as u16 / 256
        }).map(|value| value as u8).collect();

        Self { width: bitmap.width, height: bitmap.height, gray }
    }

    pub fn bitmap(&self) -> Bitmap {
        let mut rgba = Vec::with_capacity(self.gray.len() * 4);
        for &value in &self.gray {
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
        Bitmap { width: self.width, height: self.height, rgba }
    }



    /// Stable identifier for sampled pixels and their interval in microseconds.
    /// Whole-millisecond values retain the existing identity byte domain. Fractional intervals use a separate prefix and the microsecond value. Group sizes, service-symbol speeds and repeated passes are excluded.
    pub fn identifier(&self, pixel_us: u32) -> u64 {
        let mut hash = 0xCBF2_9CE4_8422_2325u64;
        if pixel_us % 1000 != 0 {
            for &byte in b"BWS5-US" {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
            }
        }
        let duration = if pixel_us % 1000 == 0 { pixel_us / 1000 } else { pixel_us };
        for byte in (self.width as u32).to_le_bytes()
            .into_iter()
            .chain((self.height as u32).to_le_bytes())
            .chain(duration.to_le_bytes())
            .chain(self.gray.iter().copied())
        {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash.max(1)
    }
}

/// One retained receiver assembly.
/// Storage belongs to the UI, not the PCM decoder. Published rows therefore survive decoder resets.
pub struct Picture {
    pub id: u64,
    pub width: usize,
    pub height: usize,
    pub mode: crate::config::ScanMode,
    pub pixel_us: u32,
    gray: Vec<u8>,
    usable: Vec<bool>,
    cb: Vec<u8>,
    cr: Vec<u8>,
    cb_usable: Vec<bool>,
    cr_usable: Vec<bool>,
    /// Dimensionless signal-quality scores, zero before any usable observation. Each vector has the same indexing and length as its corresponding plane.
    gray_quality: Vec<f64>,
    cb_quality: Vec<f64>,
    cr_quality: Vec<f64>,
    /// Last observed, nonoverlapping group ranges in absolute image rows. This metadata is diagnostic only.
    groups: Vec<(usize, usize)>,
}

impl Picture {
    pub fn new(header: phy::Header) -> Self {
        assert!((1..=MAX_SIDE).contains(&header.width));
        assert!((1..=MAX_SIDE).contains(&header.height));
        let count = header.width * header.height;
        let chroma = if header.mode == crate::config::ScanMode::Colour {
            colour::chroma_width(header.width) * header.height
        } else {
            0
        };

        Self {
            id: header.id,
            width: header.width,
            height: header.height,
            mode: header.mode,
            pixel_us: header.pixel_us,
            gray: vec![0; count],
            usable: vec![false; count],
            cb: vec![128; chroma],
            cr: vec![128; chroma],
            cb_usable: vec![false; chroma],
            cr_usable: vec![false; chroma],
            gray_quality: vec![0.0; count],
            cb_quality: vec![0.0; chroma],
            cr_quality: vec![0.0; chroma],
            groups: vec![(header.first_row, header.rows)],
        }
    }

    /// Selects the best usable observation independently for each plane sample.
    /// A Row may publish only newly available pixels while its other entries remain unusable. Entire record validation precedes mutation, including quality bounds, so malformed metadata cannot partially alter a picture.
    /// Quality is dimensionless and lies in 0 through 1. A strictly higher score replaces an existing usable sample; ties retain it. The higher-scored estimate is kept whole. Luma and chroma have independent selection histories.
    pub fn merge(&mut self, row: &phy::Row) -> Result<()> {
        let group_end = row.header.first_row.checked_add(row.header.rows);
        if row.header.id != self.id
            || row.header.width != self.width
            || row.header.height != self.height
            || row.header.mode != self.mode
            || row.header.pixel_us != self.pixel_us
            || !(1..=64).contains(&row.header.rows)
            || row.y < row.header.first_row
            || group_end.map_or(true, |end| end > self.height || row.y >= end)
            || row.gray.len() != row.component.width(self.width)
            || row.usable.len() != row.gray.len()
            || row.confidence.len() != row.gray.len()
            || !row.quality.is_finite()
            || !(0.0..=1.0).contains(&row.quality)
            || row.confidence.iter().zip(&row.usable).any(|(&quality, &usable)| {
                !quality.is_finite() || !(0.0..=1.0).contains(&quality)
                    || (usable && quality == 0.0)
            })
            || (self.mode == crate::config::ScanMode::Mono
                && row.component != colour::Component::Luma)
        {
            return Err(Error::data("scan component differs from its retained picture"));
        }

        // Repeated images may use different grouping. The latest observed range replaces overlapping diagnostic ranges; retained pixels stay. Nonoverlapping, nonempty ranges keep this collection bounded by height.
        let group = (row.header.first_row, row.header.rows);
        if !self.groups.contains(&group) {
            let end = group.0 + group.1;
            self.groups.retain(|&(first, rows)| {
                first + rows <= group.0 || first >= end
            });
            self.groups.push(group);
            self.groups.sort_unstable_by_key(|group| group.0);
        }

        let width = row.gray.len();
        let start = row.y * width;
        let (values, usable, qualities) = match row.component {
            colour::Component::Luma => (
                &mut self.gray, &mut self.usable, &mut self.gray_quality,
            ),
            colour::Component::Cb => (
                &mut self.cb, &mut self.cb_usable, &mut self.cb_quality,
            ),
            colour::Component::Cr => (
                &mut self.cr, &mut self.cr_usable, &mut self.cr_quality,
            ),
        };

        for x in 0..width {
            let target = start + x;
            if row.usable[x]
                && (!usable[target] || row.confidence[x] > qualities[target])
            {
                values[target] = row.gray[x];
                qualities[target] = row.confidence[x];
                usable[target] = true;
            }
        }
        Ok(())
    }

    /// Returns retained Y/Cb/Cr quality at one full-resolution display pixel.
    /// None means the corresponding sample has not been admitted. Chroma uses the same horizontal group of four as colour reconstruction. Monochrome pictures return no chroma observations because none are transmitted. Values are signal-fit scores.
    pub fn observation_quality(&self, x: usize, y: usize) -> [Option<f64>; 3] {
        assert!(x < self.width && y < self.height);
        let pixel = y * self.width + x;
        let luma = self.usable[pixel].then_some(self.gray_quality[pixel]);
        if self.mode == crate::config::ScanMode::Mono {
            return [luma, None, None];
        }

        let chroma = y * colour::chroma_width(self.width)
            + x / colour::CHROMA_DIVISOR;
        [
            luma,
            self.cb_usable[chroma].then_some(self.cb_quality[chroma]),
            self.cr_usable[chroma].then_some(self.cr_quality[chroma]),
        ]
    }

    /// Group geometry observed in retained row publications.
    /// Ranges need not cover the entire image. They describe the latest nonoverlapping grouping evidence.
    pub fn group_ranges(&self) -> &[(usize, usize)] {
        &self.groups
    }

    /// Number of usable full-resolution luma pixels.
    pub fn pixels(&self) -> usize {
        self.usable.iter().filter(|value| **value).count()
    }

    /// Number of display pixels whose luma and both colour components arrived.
    pub fn colour_pixels(&self) -> usize {
        if self.mode == crate::config::ScanMode::Mono {
            return self.pixels();
        }

        let chroma_width = colour::chroma_width(self.width);
        let mut count = 0usize;
        for y in 0..self.height {
            for x in 0..self.width {
                let pixel = y * self.width + x;
                let chroma = y * chroma_width + x / colour::CHROMA_DIVISOR;
                count += usize::from(
                    self.usable[pixel]
                        && self.cb_usable[chroma]
                        && self.cr_usable[chroma],
                );
            }
        }
        count
    }

    /// A colour row is complete only when all three components are usable.
    pub fn complete_rows(&self) -> usize {
        let chroma_width = colour::chroma_width(self.width);
        let mut count = 0usize;

        for y in 0..self.height {
            let luma = &self.usable[y * self.width..(y + 1) * self.width];
            let complete = if self.mode == crate::config::ScanMode::Mono {
                luma.iter().all(|value| *value)
            } else {
                let first = y * chroma_width;
                let last = first + chroma_width;
                luma.iter().all(|value| *value)
                    && self.cb_usable[first..last].iter().all(|value| *value)
                    && self.cr_usable[first..last].iter().all(|value| *value)
            };
            count += usize::from(complete);
        }
        count
    }

    pub fn bitmap(&self) -> Bitmap {
        let chroma_width = colour::chroma_width(self.width);
        let mut rgba = Vec::with_capacity(self.width * self.height * 4);

        for y in 0..self.height {
            for x in 0..self.width {
                let pixel = y * self.width + x;
                if !self.usable[pixel] {
                    let shade = if (x / 4 + y / 4) % 2 == 0 { 28 } else { 40 };
                    rgba.extend_from_slice(&[shade, shade, shade, 255]);
                    continue;
                }

                let value = self.gray[pixel];
                if self.mode == crate::config::ScanMode::Colour {
                    let chroma = y * chroma_width + x / colour::CHROMA_DIVISOR;
                    if self.cb_usable[chroma] && self.cr_usable[chroma] {
                        rgba.extend_from_slice(&colour::rgb(
                            value, self.cb[chroma], self.cr[chroma],
                        ));
                        continue;
                    }
                }
                rgba.extend_from_slice(&[value, value, value, 255]);
            }
        }

        Bitmap { width: self.width, height: self.height, rgba }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> phy::Header {
        phy::Header {
            id: 7,
            width: 2,
            height: 2,
            first_row: 0,
            rows: 2,
            pixel_us: 2000,
            address_flags: None,
            mode: crate::config::ScanMode::Mono,
        }
    }

    #[test]
    fn unusable_repeat_does_not_erase_received_pixels() {
        let mut picture = Picture::new(header());
        picture.merge(&phy::Row {
            header: header(),
            y: 0,
            component: colour::Component::Luma,
            gray: vec![10, 20],
            usable: vec![true, true],
            confidence: vec![1.0, 1.0],
            quality: 1.0,
        }).unwrap();

        picture.merge(&phy::Row {
            header: header(),
            y: 0,
            component: colour::Component::Luma,
            gray: vec![0, 0],
            usable: vec![false, false],
            confidence: vec![0.0, 0.0],
            quality: 0.0,
        }).unwrap();

        assert_eq!(picture.pixels(), 2);
        assert_eq!(picture.complete_rows(), 1);
        assert_eq!(&picture.bitmap().rgba[..8], &[10, 10, 10, 255, 20, 20, 20, 255]);
    }

    #[test]
    fn weaker_and_equal_quality_repeats_keep_existing_pixels() {
        let mut picture = Picture::new(header());
        let mut row = phy::Row {
            header: header(),
            y: 0,
            component: colour::Component::Luma,
            gray: vec![10, 20],
            usable: vec![true, true],
            confidence: vec![0.9, 0.5],
            quality: 1.0,
        };
        picture.merge(&row).unwrap();

        row.gray = vec![100, 200];
        row.confidence = vec![0.8, 0.5];
        picture.merge(&row).unwrap();
        assert_eq!(&picture.gray[..2], &[10, 20]);

        row.confidence = vec![0.8, 0.7];
        picture.merge(&row).unwrap();
        assert_eq!(&picture.gray[..2], &[10, 200]);
        assert_eq!(&picture.gray_quality[..2], &[0.9, 0.7]);
    }

    #[test]
    fn invalid_quality_is_refused_before_any_pixel_changes() {
        let mut picture = Picture::new(header());
        let row = phy::Row {
            header: header(),
            y: 0,
            component: colour::Component::Luma,
            gray: vec![10, 20],
            usable: vec![true, true],
            confidence: vec![0.9, f64::NAN],
            quality: 1.0,
        };

        assert!(picture.merge(&row).is_err());
        assert_eq!(picture.pixels(), 0);
        assert_eq!(&picture.gray[..2], &[0, 0]);
    }

    #[test]
    fn chroma_quality_is_independent_of_luma_quality() {
        let colour_header = phy::Header {
            mode: crate::config::ScanMode::Colour,
            ..header()
        };
        let mut picture = Picture::new(colour_header);
        let mut row = phy::Row {
            header: colour_header,
            y: 0,
            component: colour::Component::Cb,
            gray: vec![90],
            usable: vec![true],
            confidence: vec![0.9],
            quality: 1.0,
        };
        picture.merge(&row).unwrap();

        row.gray[0] = 170;
        row.confidence[0] = 0.4;
        picture.merge(&row).unwrap();
        assert_eq!(picture.cb[0], 90);
        assert_eq!(picture.pixels(), 0);

        row.component = colour::Component::Cr;
        picture.merge(&row).unwrap();
        assert_eq!(picture.cr[0], 170);
        assert_eq!(picture.cb_quality[0], 0.9);
        assert_eq!(picture.cr_quality[0], 0.4);
    }

    #[test]
    fn source_identity_does_not_depend_on_native_session() {
        let raster = Raster { width: 2, height: 1, gray: vec![3, 5] };
        assert_eq!(raster.identifier(2000), raster.identifier(2000));
        assert_ne!(raster.identifier(2000), raster.identifier(3000));
    }
}