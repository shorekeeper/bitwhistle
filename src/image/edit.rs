//! Bounded, non-destructive source-image composition.
//! A Recipe refers to one immutable source raster. Cropping uses half-open source-pixel coordinates. Rotation follows cropping, then reflections follow rotation. Photo tone adjustments precede independently coloured captions. The source and earlier completed compositions stay immutable.
//! Brightness is an additive display-channel offset. Contrast is a percentage adjustment around channel value 127.5, with multiplier 1 + contrast / 100. Grayscale uses the application's integer display-value luma approximation. These are display-RGB operations.
//! Up to four single-line captions use the existing TrueType parser and outline rasterizer. Caption size is measured in output image pixels, independent of GUI DPI. Positions describe caption centres as percentages of the canvas. Text is moved inside canvas bounds and reduced when its advance is too wide; a four-pixel minimum and clipping bound unusually small canvases.
//! A Composer belongs to the source worker. It lazily loads and retains one local font, outline-rasterizer storage and glyph coverage storage. Font changes replace the cache only after the new face has parsed successfully. All resources are CPU allocations.
//! Source and output dimensions are limited to 256 per side. History owners retain recipes. Caption coverage, backing rectangles and outlines are composited into an opaque RGBA result.

use crate::core::{Error, Result};
use crate::font::{raster::Rasterizer, system, ttf::Font};
use crate::image::bmp::Bitmap;

pub const MAX_LAYERS: usize = 4;
pub const MAX_TEXT_BYTES: usize = 256;
const MAX_SIDE: usize = 256;
const MAX_GLYPH_SIDE: usize = 512;

/// Half-open rectangle in the immutable source raster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

/// One independently positioned, single-line text overlay.
/// Colour is 0xRRGGBB. A backing rectangle is black at 70 percent opacity. Outline expands coverage by one output pixel and composites black beneath the foreground. Neither operation changes photo pixels outside its bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
    pub text: String,
    pub size: u32,
    pub x: u32,
    pub y: u32,
    pub color: u32,
    pub backing: bool,
    pub outline: bool,
}

impl Default for Caption {
    fn default() -> Self {
        Self {
            text: "CQ".to_string(),
            size: 18,
            x: 50,
            y: 90,
            color: 0xFFFFFF,
            backing: true,
            outline: false,
        }
    }
}

/// Complete composition description, owned independently of worker resources.
/// Rotation is a clockwise quarter-turn count in 0 through 3. Brightness uses channel units in -96 through 96; contrast uses percent in -75 through 100. Reflections refer to the rotated output's horizontal and vertical axes.
#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    pub crop: Crop,
    pub rotation: usize,
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub brightness: f32,
    pub contrast: f32,
    pub monochrome: bool,
    pub captions: Vec<Caption>,
}

impl Recipe {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            crop: Crop {
                left: 0,
                top: 0,
                right: width as u32,
                bottom: height as u32,
            },
            rotation: 0,
            mirror_x: false,
            mirror_y: false,
            brightness: 0.0,
            contrast: 0.0,
            monochrome: false,
            captions: Vec::new(),
        }
    }

    /// Validates the complete description before output allocation or mutation.
    pub fn validate(&self, source: &Bitmap) -> Result<()> {
        if source.width == 0 || source.height == 0
            || source.width > MAX_SIDE || source.height > MAX_SIDE
            || source.rgba.len() != source.width * source.height * 4
            || self.crop.left >= self.crop.right
            || self.crop.top >= self.crop.bottom
            || self.crop.right as usize > source.width
            || self.crop.bottom as usize > source.height
            || self.rotation > 3
            || !self.brightness.is_finite()
            || !(-96.0..=96.0).contains(&self.brightness)
            || !self.contrast.is_finite()
            || !(-75.0..=100.0).contains(&self.contrast)
            || self.captions.len() > MAX_LAYERS
        {
            return Err(Error::data("image composition is outside its bounds"));
        }

        for caption in &self.captions {
            if caption.text.len() > MAX_TEXT_BYTES
                || caption.text.chars().any(|ch| ch.is_control())
                || !(6..=64).contains(&caption.size)
                || caption.x > 100 || caption.y > 100
                || caption.color > 0xFFFFFF
            {
                return Err(Error::data(
                    "caption requires one line, at most 256 UTF-8 bytes and size 6..64",
                ));
            }
        }
        Ok(())
    }
}

/// Reusable composition resources confined to their calling worker.
pub struct Composer {
    font: Option<Font>,
    font_path: Option<String>,
    raster: Rasterizer,
    glyph: Vec<u8>,
}

impl Default for Composer {
    fn default() -> Self {
        Self {
            font: None,
            font_path: None,
            raster: Rasterizer::new(),
            glyph: Vec::new(),
        }
    }
}

impl Composer {
    fn ensure_font(&mut self, path: &str) -> Result<()> {
        if self.font.is_some() && self.font_path.as_deref() == Some(path) {
            return Ok(());
        }

        let file = system::find_font(path, system::UI_CANDIDATES)
            .ok_or_else(|| Error::font("no caption font found"))?;
        let bytes = std::fs::read(&file)
            .map_err(|error| Error::font(format!("{}: {}", file.display(), error)))?;
        let font = Font::parse(bytes)?;
        self.font = Some(font);
        self.font_path = Some(path.to_string());
        Ok(())
    }

    /// Renders one validated recipe without altering the supplied source.
    /// Empty caption lists require no font discovery or outline decoding. Alpha is opaque because source loading already composites file alpha.
    pub fn render(
        &mut self,
        source: &Bitmap,
        recipe: &Recipe,
        font_path: &str,
    ) -> Result<Bitmap> {
        recipe.validate(source)?;
        let crop = recipe.crop;
        let cropped_width = (crop.right - crop.left) as usize;
        let cropped_height = (crop.bottom - crop.top) as usize;
        let (width, height) = if recipe.rotation % 2 == 0 {
            (cropped_width, cropped_height)
        } else {
            (cropped_height, cropped_width)
        };
        let mut bitmap = Bitmap {
            width,
            height,
            rgba: vec![0; width * height * 4],
        };
        let contrast = 1.0 + recipe.contrast as f64 / 100.0;
        let brightness = recipe.brightness as f64;

        for y in 0..cropped_height {
            for x in 0..cropped_width {
                let (mut dx, mut dy) = match recipe.rotation {
                    0 => (x, y),
                    1 => (cropped_height - 1 - y, x),
                    2 => (cropped_width - 1 - x, cropped_height - 1 - y),
                    3 => (y, cropped_width - 1 - x),
                    _ => unreachable!("validated quarter-turn count"),
                };
                if recipe.mirror_x {
                    dx = width - 1 - dx;
                }
                if recipe.mirror_y {
                    dy = height - 1 - dy;
                }

                let input = (
                    (crop.top as usize + y) * source.width
                        + crop.left as usize + x
                ) * 4;
                let output = (dy * width + dx) * 4;
                let mut rgb = [0u8; 3];
                for channel in 0..3 {
                    rgb[channel] = (
                        (source.rgba[input + channel] as f64 - 127.5) * contrast
                            + 127.5 + brightness
                    ).round().clamp(0.0, 255.0) as u8;
                }

                if recipe.monochrome {
                    let gray = (
                        77 * rgb[0] as u32 + 150 * rgb[1] as u32
                            + 29 * rgb[2] as u32 + 128
                    ) / 256;
                    rgb = [gray as u8; 3];
                }
                bitmap.rgba[output..output + 3].copy_from_slice(&rgb);
                bitmap.rgba[output + 3] = 255;
            }
        }

        if recipe.captions.iter().any(|caption| !caption.text.trim().is_empty()) {
            self.ensure_font(font_path)?;
            let font = self.font.as_ref().unwrap();
            for caption in &recipe.captions {
                paint_caption(
                    &mut bitmap, caption, font, &mut self.raster, &mut self.glyph,
                )?;
            }
        }
        Ok(bitmap)
    }
}

/// Snapped advance measurement matching the existing outline drawing rules.
fn text_width(font: &Font, text: &str, size: f32) -> f32 {
    let scale = size / font.units_per_em;
    let mut width = 0.0;
    let mut previous = 0u16;

    for ch in text.chars() {
        let glyph = font.glyph_index(ch);
        if previous != 0 {
            width += (font.kerning(previous, glyph) * scale).round();
        }
        width += (font.advance(glyph) * scale).round();
        previous = glyph;
    }
    width.max(0.0)
}

fn blend(bitmap: &mut Bitmap, pixel: usize, rgb: [u8; 3], coverage: u8) {
    let amount = coverage as u32;
    let offset = pixel * 4;
    for channel in 0..3 {
        bitmap.rgba[offset + channel] = (
            bitmap.rgba[offset + channel] as u32 * (255 - amount)
                + rgb[channel] as u32 * amount + 127
        ).checked_div(255).unwrap() as u8;
    }
}

/// Rasterizes into a canvas-sized coverage mask before compositing one layer.
/// Finite glyph boxes are capped independently of canvas dimensions. Coverage clips to the canvas; negative bearings never become unsigned indices. Backing bounds come from actual nonzero glyph coverage, not text advances.
fn paint_caption(
    bitmap: &mut Bitmap,
    caption: &Caption,
    font: &Font,
    raster: &mut Rasterizer,
    glyph_pixels: &mut Vec<u8>,
) -> Result<()> {
    if caption.text.trim().is_empty() {
        return Ok(());
    }

    let mut size = caption.size as f32;
    let room = bitmap.width.saturating_sub(2) as f32;
    while size > 4.0 && text_width(font, &caption.text, size) > room {
        size -= 1.0;
    }
    let scale = size / font.units_per_em;
    let width = text_width(font, &caption.text, size);
    let ascent = font.ascender * scale;
    let height = ((font.ascender - font.descender) * scale).ceil().max(1.0);
    let center_x = bitmap.width as f32 * caption.x as f32 / 100.0;
    let center_y = bitmap.height as f32 * caption.y as f32 / 100.0;
    let mut pen = (center_x - width * 0.5)
        .clamp(0.0, (bitmap.width as f32 - width).max(0.0)).round();
    let top = (center_y - height * 0.5)
        .clamp(0.0, (bitmap.height as f32 - height).max(0.0)).round();
    let baseline = top + ascent;

    let mut gamma = [0u8; 256];
    for (index, value) in gamma.iter_mut().enumerate() {
        *value = index as u8;
    }
    let mut mask = vec![0u8; bitmap.width * bitmap.height];
    let mut previous = 0u16;

    for ch in caption.text.chars() {
        let glyph = font.glyph_index(ch);
        if previous != 0 {
            pen += (font.kerning(previous, glyph) * scale).round();
        }

        if let Some(outline) = font.outline(glyph) {
            let x0 = (outline.x_min * scale).floor();
            let y1 = (outline.y_max * scale).ceil();
            let glyph_width = (outline.x_max * scale).ceil() - x0 + 1.0;
            let glyph_height = y1 - (outline.y_min * scale).floor() + 1.0;

            if !glyph_width.is_finite() || !glyph_height.is_finite()
                || glyph_width > MAX_GLYPH_SIDE as f32
                || glyph_height > MAX_GLYPH_SIDE as f32
            {
                return Err(Error::font("caption glyph exceeds raster bounds"));
            }
            if glyph_width > 0.0 && glyph_height > 0.0 {
                let w = glyph_width as usize;
                let h = glyph_height as usize;
                raster.begin(w, h);
                raster.fill(&outline, scale, x0, y1);
                raster.finish(&gamma, glyph_pixels);

                let left = (pen + x0).round() as isize;
                let top = (baseline - y1).round() as isize;
                for y in 0..h {
                    let dy = top + y as isize;
                    if dy < 0 || dy >= bitmap.height as isize {
                        continue;
                    }
                    for x in 0..w {
                        let dx = left + x as isize;
                        if dx < 0 || dx >= bitmap.width as isize {
                            continue;
                        }
                        let target = dy as usize * bitmap.width + dx as usize;
                        mask[target] = mask[target].max(glyph_pixels[y * w + x]);
                    }
                }
            }
        }
        pen += (font.advance(glyph) * scale).round();
        previous = glyph;
    }

    let mut bounds = [bitmap.width, bitmap.height, 0usize, 0usize];
    for (index, &coverage) in mask.iter().enumerate() {
        if coverage != 0 {
            let x = index % bitmap.width;
            let y = index / bitmap.width;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x + 1);
            bounds[3] = bounds[3].max(y + 1);
        }
    }
    if bounds[0] >= bounds[2] {
        return Ok(());
    }

    if caption.backing {
        let left = bounds[0].saturating_sub(2);
        let top = bounds[1].saturating_sub(2);
        let right = (bounds[2] + 2).min(bitmap.width);
        let bottom = (bounds[3] + 2).min(bitmap.height);
        for y in top..bottom {
            for x in left..right {
                blend(bitmap, y * bitmap.width + x, [0; 3], 179);
            }
        }
    }

    if caption.outline {
        for y in 0..bitmap.height {
            for x in 0..bitmap.width {
                let mut coverage = 0u8;
                for dy in y.saturating_sub(1)..=(y + 1).min(bitmap.height - 1) {
                    for dx in x.saturating_sub(1)..=(x + 1).min(bitmap.width - 1) {
                        coverage = coverage.max(mask[dy * bitmap.width + dx]);
                    }
                }
                if coverage != 0 {
                    blend(bitmap, y * bitmap.width + x, [0; 3], coverage);
                }
            }
        }
    }

    let color = [
        (caption.color >> 16) as u8,
        (caption.color >> 8) as u8,
        caption.color as u8,
    ];
    for (pixel, coverage) in mask.into_iter().enumerate() {
        if coverage != 0 {
            blend(bitmap, pixel, color, coverage);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Bitmap {
        let mut rgba = Vec::new();
        for value in 1..=6u8 {
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
        Bitmap { width: 3, height: 2, rgba }
    }

    fn values(bitmap: &Bitmap) -> Vec<u8> {
        bitmap.rgba.chunks_exact(4).map(|pixel| pixel[0]).collect()
    }

    #[test]
    fn identity_preserves_pixels_and_source_ownership() {
        let source = source();
        let recipe = Recipe::new(3, 2);
        let result = Composer::default().render(&source, &recipe, "").unwrap();

        assert_eq!(result.rgba, source.rgba);
        assert_ne!(result.rgba.as_ptr(), source.rgba.as_ptr());
    }

    #[test]
    fn clockwise_rotation_and_output_reflection_use_explicit_axes() {
        let source = source();
        let mut recipe = Recipe::new(3, 2);
        recipe.rotation = 1;
        let mut composer = Composer::default();

        let result = composer.render(&source, &recipe, "").unwrap();
        assert_eq!((result.width, result.height), (2, 3));
        assert_eq!(values(&result), vec![4, 1, 5, 2, 6, 3]);

        recipe.mirror_x = true;
        assert_eq!(
            values(&composer.render(&source, &recipe, "").unwrap()),
            vec![1, 4, 2, 5, 3, 6],
        );
    }

    #[test]
    fn crop_uses_half_open_source_coordinates() {
        let source = source();
        let mut recipe = Recipe::new(3, 2);
        recipe.crop.left = 1;
        recipe.crop.bottom = 1;

        let result = Composer::default().render(&source, &recipe, "").unwrap();
        assert_eq!((result.width, result.height), (2, 1));
        assert_eq!(values(&result), vec![2, 3]);
        assert_eq!(values(&source), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn invalid_recipe_is_rejected_before_composition() {
        let source = source();
        let mut recipe = Recipe::new(3, 2);
        recipe.crop.right = 0;
        assert!(Composer::default().render(&source, &recipe, "").is_err());

        recipe = Recipe::new(3, 2);
        recipe.brightness = f32::NAN;
        assert!(Composer::default().render(&source, &recipe, "").is_err());

        recipe = Recipe::new(3, 2);
        recipe.captions.push(Caption {
            text: "x".repeat(MAX_TEXT_BYTES + 1),
            ..Caption::default()
        });
        assert!(Composer::default().render(&source, &recipe, "").is_err());
    }

    #[test]
    fn captions_render_without_native_drawing_and_leave_source_unchanged() {
        let source = Bitmap {
            width: 64, height: 32,
            rgba: [80, 100, 120, 255].repeat(64 * 32),
        };
        let mut recipe = Recipe::new(64, 32);
        recipe.captions.push(Caption {
            text: "CQ TEST".to_string(),
            size: 12,
            ..Caption::default()
        });

        let result = Composer::default().render(&source, &recipe, "").unwrap();
        assert_ne!(result.rgba, source.rgba);
        assert!(result.rgba.chunks_exact(4).any(|pixel| pixel[0] > 200));
        assert!(source.rgba.chunks_exact(4).all(|pixel| {
            pixel == [80, 100, 120, 255]
        }));
        assert!(result.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }
}