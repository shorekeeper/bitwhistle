//! Bounds-checked uncompressed BMP decoding and canonical encoding.
//! Input supports BITMAPINFOHEADER, BITMAPV4HEADER and BITMAPV5HEADER with twenty-four or thirty-two bits per pixel, one plane and BI_RGB compression. Pixel triplets are BGR. The fourth byte in BI_RGB thirty-two-bit pixels is ignored and displayed alpha is opaque.
//! Positive height denotes bottom-up rows; negative height denotes top-down rows. File stride rounds row bits upward to a thirty-two-bit boundary. Padding bytes are skipped.
//! File and DIB fields are read with explicit little-endian byte conversions. Dimensions, offsets and products are checked before allocation.
//! Input dimensions are bounded to 4096 per side and four million pixels. Palette formats, RLE, bitfields, embedded JPEG/PNG, colour-profile conversion and OS/2 headers are not implemented. Unsupported formats fail explicitly.
//! Encoding emits a fifty-four-byte header and top-down BI_RGB BGR rows. Source alpha is discarded. Row padding is zero. The output contains no palette, profile, compression or application-specific metadata.

use crate::core::{Error, Result};

const MAX_SIDE: usize = 4096;
const MAX_PIXELS: usize = 4 * 1024 * 1024;

fn error(message: &str) -> Error {
    Error::data(message)
}

#[cfg(test)]
fn u16_at(bytes: &[u8], offset: usize) -> Result<u16> {
    let value = bytes.get(offset..offset + 2)
        .ok_or_else(|| error("BMP header ended early"))?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

#[cfg(test)]
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let value = bytes.get(offset..offset + 4)
        .ok_or_else(|| error("BMP header ended early"))?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn dimension_product(width: usize, height: usize) -> Result<usize> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err(error("BMP dimensions must be 1 through 4096"));
    }
    width.checked_mul(height)
        .filter(|pixels| *pixels <= MAX_PIXELS)
        .ok_or_else(|| error("BMP exceeds four million pixels"))
}

#[cfg(test)]
pub(super) struct Layout {
    pub width: usize,
    pub height: usize,
    pub bits: usize,
    pub stride: usize,
    pub offset: usize,
    pub pixel_end: usize,
    pub file_bytes: usize,
    pub top_down: bool,
}

#[cfg(test)]
impl Layout {
    /// Validates header geometry without requiring all pixel bytes.
    /// Progressive publication uses this distinction. Full decode separately verifies that the declared file and pixel ranges have arrived.
    pub fn read(bytes: &[u8]) -> Result<Self> {
        if bytes.get(..2) != Some(&b"BM"[..]) {
            return Err(error("file does not have a BMP signature"));
        }

        let file_bytes = u32_at(bytes, 2)? as usize;
        let offset = u32_at(bytes, 10)? as usize;
        let header_size = u32_at(bytes, 14)? as usize;
        if !matches!(header_size, 40 | 108 | 124) {
            return Err(error("unsupported BMP DIB header"));
        }
        let header_end = 14usize.checked_add(header_size)
            .ok_or_else(|| error("BMP header size overflow"))?;
        if bytes.len() < header_end {
            return Err(error("BMP DIB header is incomplete"));
        }

        let width_signed = u32_at(bytes, 18)? as i32;
        let height_signed = u32_at(bytes, 22)? as i32;
        if width_signed <= 0 || height_signed == 0 || height_signed == i32::MIN {
            return Err(error("BMP signed dimensions are invalid"));
        }
        let width = width_signed as usize;
        let height = height_signed.unsigned_abs() as usize;
        dimension_product(width, height)?;

        if u16_at(bytes, 26)? != 1 {
            return Err(error("BMP must contain one colour plane"));
        }
        let bits = u16_at(bytes, 28)? as usize;
        if !matches!(bits, 24 | 32) || u32_at(bytes, 30)? != 0 {
            return Err(error("BMP requires uncompressed 24-bit or 32-bit BI_RGB"));
        }

        let row_bits = width.checked_mul(bits)
            .ok_or_else(|| error("BMP row size overflow"))?;
        let stride = row_bits.checked_add(31)
            .map(|bits| (bits / 32) * 4)
            .ok_or_else(|| error("BMP stride overflow"))?;
        let pixel_bytes = stride.checked_mul(height)
            .ok_or_else(|| error("BMP pixel range overflow"))?;
        let pixel_end = offset.checked_add(pixel_bytes)
            .ok_or_else(|| error("BMP offset overflow"))?;

        if offset < header_end || file_bytes < pixel_end {
            return Err(error("BMP pixel offset or declared file size is invalid"));
        }
        let declared_pixels = u32_at(bytes, 34)? as usize;
        if declared_pixels != 0 && declared_pixels < pixel_bytes {
            return Err(error("BMP declared image size is too short"));
        }

        Ok(Self {
            width,
            height,
            bits,
            stride,
            offset,
            pixel_end,
            file_bytes,
            top_down: height_signed < 0,
        })
    }
}

/// Opaque top-down RGBA pixels with explicit dimensions.
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

impl Bitmap {
    #[cfg(test)]
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let layout = Layout::read(bytes)?;
        if bytes.len() < layout.file_bytes || bytes.len() < layout.pixel_end {
            return Err(error("BMP file or pixel data is truncated"));
        }

        let count = dimension_product(layout.width, layout.height)?;
        let mut rgba = vec![0u8; count * 4];
        let bytes_per_pixel = layout.bits / 8;

        for y in 0..layout.height {
            let source_y = if layout.top_down { y } else { layout.height - 1 - y };
            let row = layout.offset + source_y * layout.stride;
            for x in 0..layout.width {
                let source = row + x * bytes_per_pixel;
                let target = (y * layout.width + x) * 4;
                rgba[target..target + 4].copy_from_slice(&[
                    bytes[source + 2],
                    bytes[source + 1],
                    bytes[source],
                    255,
                ]);
            }
        }

        Ok(Self { width: layout.width, height: layout.height, rgba })
    }

    /// Reduces the longest side without enlarging small sources.
    /// Integer source rectangles partition the raster. Each output colour is the rounded mean of its rectangle, reducing aliasing during downsampling. At most the existing source pixel count is visited.
    pub fn thumbnail(&self, maximum: usize) -> Self {
        assert!(maximum > 0);
        assert_eq!(self.rgba.len(), self.width * self.height * 4);

        let longest = self.width.max(self.height);
        if longest <= maximum {
            return Self {
                width: self.width,
                height: self.height,
                rgba: self.rgba.clone(),
            };
        }

        let width = (self.width * maximum / longest).max(1);
        let height = (self.height * maximum / longest).max(1);
        let mut rgba = vec![0u8; width * height * 4];

        for y in 0..height {
            let first_y = y * self.height / height;
            let last_y = (y + 1) * self.height / height;
            for x in 0..width {
                let first_x = x * self.width / width;
                let last_x = (x + 1) * self.width / width;
                let mut sum = [0u64; 3];
                let count = (last_y - first_y) * (last_x - first_x);

                for source_y in first_y..last_y {
                    for source_x in first_x..last_x {
                        let source = (source_y * self.width + source_x) * 4;
                        for channel in 0..3 {
                            sum[channel] += self.rgba[source + channel] as u64;
                        }
                    }
                }

                let target = (y * width + x) * 4;
                for channel in 0..3 {
                    rgba[target + channel] =
                        ((sum[channel] + count as u64 / 2) / count as u64) as u8;
                }
                rgba[target + 3] = 255;
            }
        }
        Self { width, height, rgba }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let pixels = dimension_product(self.width, self.height)?;
        if self.rgba.len() != pixels * 4 {
            return Err(error("RGBA raster length differs from its dimensions"));
        }

        let stride = (self.width * 3 + 3) & !3;
        let pixel_bytes = stride.checked_mul(self.height)
            .ok_or_else(|| error("BMP output size overflow"))?;
        let length = 54usize.checked_add(pixel_bytes)
            .filter(|length| *length <= u32::MAX as usize)
            .ok_or_else(|| error("BMP output exceeds its file size field"))?;
        let mut bytes = vec![0u8; length];

        bytes[..2].copy_from_slice(b"BM");
        bytes[2..6].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&(self.width as i32).to_le_bytes());
        bytes[22..26].copy_from_slice(&(-(self.height as i32)).to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
        bytes[34..38].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

        for y in 0..self.height {
            for x in 0..self.width {
                let source = (y * self.width + x) * 4;
                let target = 54 + y * stride + x * 3;
                bytes[target..target + 3].copy_from_slice(&[
                    self.rgba[source + 2],
                    self.rgba[source + 1],
                    self.rgba[source],
                ]);
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Bitmap {
        Bitmap {
            width: 1,
            height: 2,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        }
    }

    #[test]
    fn top_down_file_round_trips_with_padded_rows() {
        let bitmap = sample();
        let bytes = bitmap.encode().unwrap();
        let decoded = Bitmap::decode(&bytes).unwrap();

        assert_eq!(bytes.len(), 62);
        assert_eq!(bytes[57], 0);
        assert_eq!(bytes[61], 0);
        assert_eq!(decoded.rgba, bitmap.rgba);
    }

    #[test]
    fn positive_height_reverses_file_rows() {
        let mut bytes = sample().encode().unwrap();
        bytes[22..26].copy_from_slice(&2i32.to_le_bytes());

        let decoded = Bitmap::decode(&bytes).unwrap();
        assert_eq!(decoded.rgba, vec![0, 255, 0, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn thirty_two_bit_bi_rgb_ignores_the_reserved_fourth_byte() {
        let mut bytes = sample().encode().unwrap();
        bytes[28..30].copy_from_slice(&32u16.to_le_bytes());
        bytes[57] = 0;
        bytes[61] = 17;

        assert_eq!(Bitmap::decode(&bytes).unwrap().rgba, sample().rgba);
    }

    #[test]
    fn malformed_layouts_and_truncated_pixels_are_refused() {
        let bytes = sample().encode().unwrap();
        assert!(Bitmap::decode(&bytes[..61]).is_err());

        let mut invalid = bytes.clone();
        invalid[10..14].copy_from_slice(&20u32.to_le_bytes());
        assert!(Bitmap::decode(&invalid).is_err());

        invalid = bytes.clone();
        invalid[22..26].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(Bitmap::decode(&invalid).is_err());

        invalid = bytes;
        invalid[30..34].copy_from_slice(&1u32.to_le_bytes());
        assert!(Bitmap::decode(&invalid).is_err());
    }

    #[test]
    fn area_thumbnail_retains_constant_colours() {
        let mut rgba = Vec::new();
        for _ in 0..128 * 32 {
            rgba.extend_from_slice(&[12, 34, 56, 255]);
        }
        let bitmap = Bitmap { width: 128, height: 32, rgba };
        let thumbnail = bitmap.thumbnail(64);

        assert_eq!((thumbnail.width, thumbnail.height), (64, 16));
        assert!(thumbnail.rgba.chunks_exact(4).all(|pixel| {
            pixel == [12, 34, 56, 255]
        }));
    }
}