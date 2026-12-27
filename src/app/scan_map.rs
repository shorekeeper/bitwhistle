//! Read-only Scan observation maps and full-row preview selection.
//! Maps consume the UI-owned retained Picture. Decoded pixels, observation quality, synchronization and outgoing source rasters stay as they are. Colour reconstruction remains the ordinary Picture::bitmap implementation.
//! Missing-luma view marks absent Y in red. Missing-colour view uses orange for absent Cb, cyan for absent Cr and red when both are absent. Missing Y stays dark because chroma alone cannot establish the displayed pixel.
//! Quality view uses the minimum admitted plane score of a complete display pixel. Monochrome requires Y; colour requires Y, Cb and Cr. Red to green describes that signal-fit score. Missing Y is dark red, and incomplete colour is gray.
//! A selected region consists of inclusive absolute image rows. Groups transmit complete rows, so horizontal pointer position only determines whether a drag starts inside the actual image. Active gestures clamp to image edges and may proceed outside the preview.
//! Drawing and interaction share aspect-preserving geometry with the existing Scan previews: eight physical pixels of inset and no source enlargement in stored pixels. Selection affects only diagnostic geometry and an explicitly requested outgoing group-index range.
//! Summary calculation and map rendering run only when the controller marks the received raster dirty. Ordinary drawing reads cached statistics and GPU textures. Per-frame work is limited to draw-list geometry.
//! Local repeat mapping uses the actual prepared Plan::bursts. Selected rows intersect complete prepared groups; first and last results are one-based inclusive operator bounds. The controller separately checks sampled-image identity before admitting a repeat from the receive preview.

use crate::config::ScanMode;
use crate::gui::Ui;
use crate::image::bmp::Bitmap;
use crate::platform::MouseButton;
use crate::render::{Color, DrawList, Rect};
use crate::scan::{phy::Plan, Picture};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Image,
    MissingLuma,
    MissingColour,
    Quality,
}

impl Mode {
    pub const KEYS: [&'static str; 4] = [
        "gui.s.scan_map_image",
        "gui.s.scan_map_luma",
        "gui.s.scan_map_colour",
        "gui.s.scan_map_quality",
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Image => 0,
            Self::MissingLuma => 1,
            Self::MissingColour => 2,
            Self::Quality => 3,
        }
    }

    pub fn from_index(index: usize) -> Self {
        match index {
            1 => Self::MissingLuma,
            2 => Self::MissingColour,
            3 => Self::Quality,
            _ => Self::Image,
        }
    }

    pub fn legend(self) -> &'static str {
        match self {
            Self::Image => "gui.s.scan_map_image_hint",
            Self::MissingLuma => "gui.s.scan_map_luma_hint",
            Self::MissingColour => "gui.s.scan_map_colour_hint",
            Self::Quality => "gui.s.scan_map_quality_hint",
        }
    }
}

/// Inclusive image-row selection and transient drag anchor.
/// Only the row span survives release. Pointer state is not retained across image replacement or explicit selection clearing.
#[derive(Default)]
pub(super) struct Rows {
    span: Option<(usize, usize)>,
    anchor: Option<usize>,
}

impl Rows {
    pub fn clear(&mut self) {
        self.span = None;
        self.anchor = None;
    }

    pub fn range(&self, height: usize) -> Option<(usize, usize)> {
        if height == 0 {
            return None;
        }
        self.span.map(|(first, last)| (
            first.min(height - 1),
            last.min(height - 1),
        ))
    }

    fn select(&mut self, first: usize, last: usize, height: usize) {
        if height == 0 {
            self.clear();
        } else {
            self.span = Some((
                first.min(last).min(height - 1),
                first.max(last).min(height - 1),
            ));
        }
    }

    /// Returns true only when the selected absolute row span changes.
    /// Ui retains the capture owner. A press in the letterbox starts no row selection; that press stays inert for the rest of the gesture.
    pub fn interact(
        &mut self,
        ui: &mut Ui,
        tag: u32,
        width: usize,
        height: usize,
    ) -> bool {
        let Some(rect) = ui.custom_rect(tag) else {
            self.anchor = None;
            return false;
        };
        let image = preview_rect(rect, width, height);
        if image.is_empty() {
            self.anchor = None;
            return false;
        }

        let Some(drag) = ui.custom_drag(tag, MouseButton::Left) else {
            self.anchor = None;
            return false;
        };
        let x = rect.x + drag.x * rect.w;
        let y = rect.y + drag.y * rect.h;
        let row = pointer_row(y, image, height);

        if drag.started {
            self.anchor = if image.contains(x, y) { Some(row) } else { None };
        }
        let Some(anchor) = self.anchor else {
            return false;
        };

        let before = self.span;
        self.select(anchor, row, height);
        self.span != before
    }

    pub fn draw(
        &self,
        list: &mut DrawList,
        rect: Rect,
        width: usize,
        height: usize,
        color: Color,
    ) {
        let Some((first, last)) = self.range(height) else {
            return;
        };
        let image = preview_rect(rect, width, height);
        if image.is_empty() {
            return;
        }
        let top = image.y + image.h * first as f32 / height as f32;
        let bottom = image.y + image.h * (last + 1) as f32 / height as f32;
        let selected = Rect::new(image.x, top, image.w, bottom - top);

        list.push_clip(image);
        list.fill_rect(selected, color.with_alpha(0.12));
        list.stroke_rect(selected, 1.0, color);
        list.pop_clip();
    }
}

fn pointer_row(y: f32, image: Rect, height: usize) -> usize {
    let fraction = ((y - image.y) / image.h).clamp(0.0, 1.0);
    ((fraction * height as f32).floor() as usize).min(height - 1)
}

/// Aspect-preserving preview rectangle, in physical framebuffer pixels.
fn preview_rect(rect: Rect, width: usize, height: usize) -> Rect {
    let room = rect.inset(8.0);
    if room.is_empty() || width == 0 || height == 0 {
        return Rect::default();
    }
    let scale = (room.w / width as f32).min(room.h / height as f32);
    let w = width as f32 * scale;
    let h = height as f32 * scale;
    Rect::new(
        room.x + (room.w - w) * 0.5,
        room.y + (room.h - h) * 0.5,
        w, h,
    )
}

/// Quality of a display pixel whose required planes all arrived.
fn complete_quality(mode: ScanMode, quality: [Option<f64>; 3]) -> Option<f64> {
    let luma = quality[0]?;
    if mode == ScanMode::Mono {
        Some(luma)
    } else {
        Some(luma.min(quality[1]?).min(quality[2]?))
    }
}

fn dim_pixel(pixel: &[u8]) -> [u8; 3] {
    let gray = (
        77 * pixel[0] as u32 + 150 * pixel[1] as u32
            + 29 * pixel[2] as u32 + 128
    ) / 256;
    let shade = (gray / 3 + 16).min(255) as u8;
    [shade; 3]
}

/// Creates a diagnostic raster with the same dimensions as received pixels.
/// Image mode returns ordinary reconstruction. Other modes recolour a new allocation only; retained plane values and quality arrays are immutable.
pub(super) fn bitmap(picture: &Picture, mode: Mode) -> Bitmap {
    let mut bitmap = picture.bitmap();
    if mode == Mode::Image {
        return bitmap;
    }

    for y in 0..picture.height {
        for x in 0..picture.width {
            let offset = (y * picture.width + x) * 4;
            let quality = picture.observation_quality(x, y);
            let color = match mode {
                Mode::Image => unreachable!("image mode returned before mapping"),
                Mode::MissingLuma => {
                    if quality[0].is_none() {
                        [230, 55, 65]
                    } else {
                        dim_pixel(&bitmap.rgba[offset..offset + 4])
                    }
                }
                Mode::MissingColour => {
                    if quality[0].is_none() {
                        [30, 30, 35]
                    } else if picture.mode == ScanMode::Mono {
                        dim_pixel(&bitmap.rgba[offset..offset + 4])
                    } else {
                        match (quality[1].is_some(), quality[2].is_some()) {
                            (false, false) => [230, 55, 65],
                            (false, true) => [235, 150, 45],
                            (true, false) => [45, 185, 225],
                            (true, true) => dim_pixel(&bitmap.rgba[offset..offset + 4]),
                        }
                    }
                }
                Mode::Quality => {
                    if let Some(score) = complete_quality(picture.mode, quality) {
                        let amount = score.clamp(0.0, 1.0);
                        [
                            (230.0 * (1.0 - amount) + 25.0) as u8,
                            (40.0 + 180.0 * amount) as u8,
                            45,
                        ]
                    } else if quality[0].is_some() {
                        [85, 85, 95]
                    } else {
                        [95, 25, 35]
                    }
                }
            };
            bitmap.rgba[offset..offset + 3].copy_from_slice(&color);
        }
    }
    bitmap
}

/// Cached summary for selected rows, or the whole picture without a selection.
/// Quality averages include complete display pixels only. Counts use full image resolution, so one chroma observation contributes to up to four display pixels exactly as it does during colour reconstruction.
pub(super) struct RegionSummary {
    pub first: usize,
    pub last: usize,
    pub total: usize,
    pub luma: usize,
    pub complete: usize,
    pub quality: Option<(f64, f64)>,
}

pub(super) fn summarize(picture: &Picture, rows: &Rows) -> RegionSummary {
    let (first, last) = rows.range(picture.height)
        .unwrap_or((0, picture.height - 1));
    let mut luma = 0usize;
    let mut complete = 0usize;
    let mut total_quality = 0.0f64;
    let mut minimum = 1.0f64;

    for y in first..=last {
        for x in 0..picture.width {
            let quality = picture.observation_quality(x, y);
            luma += usize::from(quality[0].is_some());
            if let Some(score) = complete_quality(picture.mode, quality) {
                complete += 1;
                total_quality += score;
                minimum = minimum.min(score);
            }
        }
    }
    RegionSummary {
        first,
        last,
        total: (last - first + 1) * picture.width,
        luma,
        complete,
        quality: (complete != 0).then(|| (
            total_quality / complete as f64, minimum,
        )),
    }
}

/// Maps selected rows to actual prepared groups, one-based and inclusive.
/// The entire intersecting groups are repeated, including unselected rows in their boundary groups. The result is an index pair.
pub(super) fn group_range(plan: &Plan, rows: &Rows) -> Option<(u32, u32)> {
    let (first, last) = rows.range(plan.image.height)?;
    let mut range = None;

    for (index, burst) in plan.bursts.iter().enumerate() {
        if burst.first_row <= last && burst.first_row + burst.rows > first {
            let group = index as u32 + 1;
            range = Some(match range {
                Some((first, _)) => (first, group),
                None => (group, group),
            });
        }
    }
    range
}

/// Draws the boundaries of known full-row groups.
pub(super) fn draw_groups(
    list: &mut DrawList,
    rect: Rect,
    width: usize,
    height: usize,
    groups: impl IntoIterator<Item = (usize, usize)>,
    color: Color,
) {
    let image = preview_rect(rect, width, height);
    if image.is_empty() {
        return;
    }

    list.push_clip(image);
    for (first, rows) in groups {
        if rows == 0 || first >= height {
            continue;
        }
        let last = first.saturating_add(rows).min(height);
        for boundary in [first, last] {
            let y = image.y + image.h * boundary as f32 / height as f32;
            list.hline(
                image.x, image.right(), y, 1.0, color.with_alpha(0.5),
            );
        }
    }
    list.pop_clip();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::config::ScanSettings;
    use crate::scan::{colour::Component, phy::{self, Header, Row}};

    fn header() -> Header {
        Header {
            id: 17,
            width: 8,
            height: 4,
            first_row: 0,
            rows: 2,
            pixel_us: 2000,
            mode: ScanMode::Colour,
            address_flags: None,
        }
    }

    fn luma(picture: &mut Picture) {
        picture.merge(&Row {
            header: header(),
            y: 0,
            component: Component::Luma,
            gray: vec![100; 8],
            usable: vec![true; 8],
            confidence: vec![0.9; 8],
            quality: 1.0,
        }).unwrap();
    }

    #[test]
    fn diagnostic_mapping_does_not_modify_received_pixels() {
        let mut picture = Picture::new(header());
        luma(&mut picture);
        let before = picture.bitmap().rgba;

        let mapped = bitmap(&picture, Mode::MissingColour);
        assert_eq!(&mapped.rgba[..3], &[230, 55, 65]);
        assert_eq!(picture.bitmap().rgba, before);
        assert_eq!(picture.pixels(), 8);
        assert_eq!(picture.colour_pixels(), 0);
    }

    #[test]
    fn incomplete_colour_has_no_complete_pixel_quality() {
        let mut picture = Picture::new(header());
        luma(&mut picture);
        let summary = summarize(&picture, &Rows::default());

        assert_eq!(summary.total, 32);
        assert_eq!(summary.luma, 8);
        assert_eq!(summary.complete, 0);
        assert_eq!(summary.quality, None);

        let mapped = bitmap(&picture, Mode::Quality);
        assert_eq!(&mapped.rgba[..3], &[85, 85, 95]);
    }

    #[test]
    fn complete_colour_quality_uses_the_weakest_retained_plane() {
        let mut picture = Picture::new(header());
        luma(&mut picture);
        for (component, quality) in [(Component::Cb, 0.8), (Component::Cr, 0.6)] {
            picture.merge(&Row {
                header: header(),
                y: 0,
                component,
                gray: vec![128; 2],
                usable: vec![true; 2],
                confidence: vec![quality; 2],
                quality: 1.0,
            }).unwrap();
        }

        let mut rows = Rows::default();
        rows.select(0, 0, 4);
        let summary = summarize(&picture, &rows);
        assert_eq!(summary.total, 8);
        assert_eq!(summary.complete, 8);

        let (mean, minimum) = summary.quality.unwrap();
        assert!((mean - 0.6).abs() < 1e-12);
        assert_eq!(minimum, 0.6);
    }

    #[test]
    fn selection_intersects_actual_prepared_groups() {
        let plan = phy::prepare_source(
            Arc::new(Bitmap {
                width: 8,
                height: 8,
                rgba: [80, 120, 160, 255].repeat(64),
            }),
            ScanSettings {
                maximum_side: 8,
                rows_per_burst: 2,
                wake_ms: 0,
                ..ScanSettings::default()
            },
        ).unwrap();

        let mut rows = Rows::default();
        rows.select(5, 1, 8);
        assert_eq!(rows.range(8), Some((1, 5)));
        assert_eq!(group_range(&plan, &rows), Some((1, 3)));

        rows.select(7, 7, 8);
        assert_eq!(group_range(&plan, &rows), Some((4, 4)));
        rows.clear();
        assert_eq!(group_range(&plan, &rows), None);
    }

    #[test]
    fn missing_colour_map_distinguishes_the_absent_component() {
        let mut picture = Picture::new(header());
        luma(&mut picture);
        picture.merge(&Row {
            header: header(),
            y: 0,
            component: Component::Cb,
            gray: vec![128; 2],
            usable: vec![true; 2],
            confidence: vec![0.8; 2],
            quality: 1.0,
        }).unwrap();

        let mapped = bitmap(&picture, Mode::MissingColour);
        assert_eq!(&mapped.rgba[..3], &[45, 185, 225]);
    }

    #[test]
    fn group_regrouping_preserves_pixels_and_bounds_metadata() {
        let mut picture = Picture::new(header());
        luma(&mut picture);
        assert_eq!(picture.group_ranges(), &[(0, 2)]);

        picture.merge(&Row {
            header: Header { first_row: 1, rows: 3, ..header() },
            y: 1,
            component: Component::Luma,
            gray: vec![110; 8],
            usable: vec![true; 8],
            confidence: vec![0.8; 8],
            quality: 1.0,
        }).unwrap();

        assert_eq!(picture.group_ranges(), &[(1, 3)]);
        assert_eq!(picture.pixels(), 16);
        assert_eq!(picture.bitmap().rgba[0], 100);
    }
}