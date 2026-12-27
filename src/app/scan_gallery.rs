//! Session-local collection of opened and completed edited Scan rasters.
//! Entries share immutable pixel storage through Arc. Exact duplicate rasters reuse an entry, even when reached through another editor recipe. Hashes only accelerate lookup; dimensions and every RGBA byte establish equality.
//! At most 128 entries are retained. A full collection rejects another distinct raster and keeps earlier images. An operator can delete entries explicitly and retry a pending edit. Collection contents live in memory, reach disk through explicit export and are released when the application view is destroyed.
//! Each admitted raster contains at most 256-square opaque RGBA pixels, so retained collection raster storage is at most 32 MiB. Current editor sources and worker output may temporarily retain additional allocations.
//! Selecting Use image opens the completed raster as another immutable editor baseline. Its history starts empty. Previously admitted originals and edited versions remain available.
//! One preview uses the controller's existing source texture. Selection and navigation dirty that one texture.

use std::sync::Arc;

use crate::core::{Error, Result};
use crate::gui::layout::Style;
use crate::gui::{Frame, Ui};
use crate::image::bmp::Bitmap;
use crate::render::{Color, DrawList, Mode, Rect, TextureId};

use super::view::{FileAction, WindowActions};

const LIMIT: usize = 128;
const PREVIEW: u32 = 3104;

struct Entry {
    number: u64,
    hash: u64,
    bitmap: Arc<Bitmap>,
}

pub(super) struct Collection {
    pub open: bool,
    entries: Vec<Entry>,
    selected: usize,
    next_number: u64,
}

impl Collection {
    pub fn new() -> Self {
        Self {
            open: false,
            entries: Vec::new(),
            selected: 0,
            next_number: 0,
        }
    }

    /// Admits validated immutable rasters beside the existing ones.
    /// A rejected admission leaves selection, numbering and stored pixels unchanged. Opening and editing keep every collection entry.
    pub fn admit(&mut self, bitmap: Arc<Bitmap>) -> Result<()> {
        if bitmap.width == 0 || bitmap.height == 0
            || bitmap.width > 256 || bitmap.height > 256
            || bitmap.rgba.len() != bitmap.width * bitmap.height * 4
        {
            return Err(Error::data(crate::i18n::tr("gui.s.f35d1a7aed24be8ec61d")));
        }

        let hash = fingerprint(&bitmap);
        if let Some(index) = self.entries.iter().position(|entry| {
            entry.hash == hash
                && entry.bitmap.width == bitmap.width
                && entry.bitmap.height == bitmap.height
                && entry.bitmap.rgba == bitmap.rgba
        }) {
            self.selected = index;
            return Ok(());
        }
        if self.entries.len() == LIMIT {
            return Err(Error::data(
                crate::i18n::tr("gui.s.818d0f512c496f37f90c"),
            ));
        }

        self.next_number = self.next_number.wrapping_add(1).max(1);
        self.entries.push(Entry { number: self.next_number, hash, bitmap });
        self.selected = self.entries.len() - 1;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn source(&self) -> Option<Arc<Bitmap>> {
        self.entries.get(self.selected).map(|entry| entry.bitmap.clone())
    }

    pub fn preview(&self) -> Option<&Bitmap> {
        self.entries.get(self.selected).map(|entry| entry.bitmap.as_ref())
    }

    /// Returns preview dirtiness and an explicit source-selection request.
    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        actions: &mut WindowActions,
        unavailable: bool,
    ) -> (bool, Option<Arc<Bitmap>>) {
        let previous = self.selected;
        let mut dirty = false;
        let mut selected_source = None;
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.b2cd6a6b37a65a7e4b01",
            Style::column().width_px(frame.ui.m(320.0)).shrink(0.0),
        );
        frame.begin_scroll(
            "scan.collection.controls",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(320.0);

        if frame.button("gui.s.9874f2e9ab67adbbcc99") {
            self.open = false;
            dirty = true;
        }

        frame.readout("gui.s.46dcf9804a91bb3607e9", &format!("{} / {}", self.entries.len(), LIMIT));
        if !self.entries.is_empty() {
            let labels: Vec<String> = self.entries.iter().map(|entry| {
                {
                    let __i18n_argument_0 = &(entry.number);
                    let __i18n_argument_1 = &(entry.bitmap.width);
                    let __i18n_argument_2 = &(entry.bitmap.height);
                    crate::i18n::format("gui.f.2c21a4c9806250013829", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                    ])
                }
            }).collect();
            let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
            frame.combo("gui.s.6ba9ad476cf58f63807a", &mut self.selected, &labels);
            self.selected = self.selected.min(self.entries.len() - 1);

            frame.begin_disabled(unavailable);
            if frame.button("gui.s.72488c157991759dae4c") {
                selected_source = self.source();
                self.open = false;
                dirty = true;
            }
            if frame.button("gui.s.cb8183c73dcb88567420") {
                actions.file = Some(FileAction::SaveScanCollection);
            }
            if frame.button("gui.s.7460a160aeb0accf47fe") {
                self.entries.remove(self.selected);
                self.selected = self.selected.min(self.entries.len().saturating_sub(1));
                dirty = true;
            }
            frame.end_disabled();
        } else {
            frame.label_dim("gui.s.ba812dba9c4fb2851850");
        }

        frame.hint("gui.s.5f5831349d7c4248201c");
        frame.end_scroll();
        frame.end_panel();

        frame.begin_panel(
            "gui.s.45cb6d7e6b01e79e166d",
            Style::column().grow(1.0).shrink(1.0),
        );
        frame.custom(PREVIEW, Style::column().grow(1.0).shrink(1.0));
        frame.end_panel();
        frame.end();

        (dirty || previous != self.selected, selected_source)
    }

    pub fn draw(&self, ui: &Ui, list: &mut DrawList, texture: Option<TextureId>) {
        let Some(rect) = ui.custom_rect(PREVIEW) else {
            return;
        };
        list.fill_rect(rect, Color::rgb(10, 10, 12));
        let (Some(bitmap), Some(texture)) = (self.preview(), texture) else {
            return;
        };
        let available = rect.inset(8.0);
        if available.is_empty() {
            return;
        }
        let scale = (available.w / bitmap.width as f32)
            .min(available.h / bitmap.height as f32);
        let width = bitmap.width as f32 * scale;
        let height = bitmap.height as f32 * scale;
        let destination = Rect::new(
            available.x + (available.w - width) * 0.5,
            available.y + (available.h - height) * 0.5,
            width, height,
        );

        list.push_clip(rect);
        list.image(
            destination, texture, [0.0, 0.0],
            [bitmap.width as f32 / 256.0, bitmap.height as f32 / 256.0],
            Color::rgb(255, 255, 255), Mode::Rgba,
        );
        list.pop_clip();
    }
}

fn fingerprint(bitmap: &Bitmap) -> u64 {
    let mut value = 0xCBF2_9CE4_8422_2325u64;
    for byte in (bitmap.width as u32).to_le_bytes().into_iter()
        .chain((bitmap.height as u32).to_le_bytes())
        .chain(bitmap.rgba.iter().copied())
    {
        value ^= byte as u64;
        value = value.wrapping_mul(0x0000_0100_0000_01B3);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(value: u8) -> Arc<Bitmap> {
        Arc::new(Bitmap { width: 1, height: 1, rgba: vec![value, 0, 0, 255] })
    }

    #[test]
    fn exact_duplicates_reuse_the_retained_allocation() {
        let mut collection = Collection::new();
        let original = image(7);
        collection.admit(original.clone()).unwrap();
        collection.admit(image(7)).unwrap();

        assert_eq!(collection.len(), 1);
        assert!(Arc::ptr_eq(&collection.source().unwrap(), &original));
    }

    #[test]
    fn admitting_an_edit_does_not_replace_its_original() {
        let mut collection = Collection::new();
        collection.admit(image(7)).unwrap();
        collection.admit(image(9)).unwrap();

        assert_eq!(collection.entries[0].bitmap.rgba[0], 7);
        assert_eq!(collection.entries[1].bitmap.rgba[0], 9);
    }

    #[test]
    fn capacity_pressure_does_not_evict_previous_images() {
        let mut collection = Collection::new();
        for value in 0..LIMIT {
            collection.admit(image(value as u8)).unwrap();
        }

        assert!(collection.admit(image(200)).is_err());
        assert_eq!(collection.len(), LIMIT);
        assert_eq!(collection.entries[0].bitmap.rgba[0], 0);
        assert_eq!(collection.entries[LIMIT - 1].bitmap.rgba[0], 127);

        collection.entries.remove(0);
        collection.admit(image(200)).unwrap();
        assert_eq!(collection.source().unwrap().rgba[0], 200);
    }
}