//! Scan source-editor state, bounded recipe history and canvas gestures.
//! The immutable opened source remains separate from the completed composition. Controls edit a recipe; the Scan worker renders its preview. At most one editor job is outstanding. Changes made during that job are coalesced into a later request, and obsolete completions cannot replace the current image.
//! Undo and redo retain at most thirty-two recipes each. A canvas drag records one history entry on release. Rendering is deferred during that gesture; the canvas shows its crop or text-position indicator immediately as draw-list geometry.
//! Crop mode displays the immutable source and selects a new rectangle in its pixel coordinates. Text mode displays the completed composition and places the selected caption by its normalized canvas centre. Letterbox margins are excluded when starting either gesture; an active gesture clamps to the image.
//! One remembered caption layout survives opening another source during this Editor's lifetime. It is session-local. Applying it is an ordinary undoable recipe edit.
//! Completed compositions belong to the Scan source. Editing and saving are CPU and file operations. Scan admission waits until the current recipe has rendered.

use std::sync::Arc;

use crate::core::Result;
#[cfg(test)]
use crate::core::Error;
use crate::gui::layout::Style;
use crate::gui::{Frame, Ui};
use crate::image::bmp::Bitmap;
use crate::image::edit::{Caption, Crop, Recipe, MAX_LAYERS};
use crate::platform::MouseButton;
use crate::render::{Color, DrawList, Mode, Rect, TextureId};

use super::view::{FileAction, WindowActions};

const PREVIEW: u32 = 3103;
const HISTORY: usize = 32;

/// Owned request snapshot. Only CPU data leaves the editor's window-thread owner.
pub(super) struct Request {
    pub revision: u64,
    pub source: Arc<Bitmap>,
    pub recipe: Recipe,
    pub font_path: String,
}

struct Gesture {
    before: Recipe,
    anchor: [f32; 2],
    tool: usize,
}

pub(super) struct Editor {
    pub open: bool,
    original: Option<Arc<Bitmap>>,
    displayed: Option<Arc<Bitmap>>,
    recipe: Recipe,
    undo: Vec<Recipe>,
    redo: Vec<Recipe>,
    template: Option<Vec<Caption>>,
    selected: usize,
    tool: usize,
    gesture: Option<Gesture>,
    revision: u64,
    published: u64,
    attempted: u64,
    pending: Option<u64>,
    font_path: String,
    error: Option<String>,
}

impl Editor {
    pub fn new() -> Self {
        Self {
            open: false,
            original: None,
            displayed: None,
            recipe: Recipe::new(1, 1),
            undo: Vec::new(),
            redo: Vec::new(),
            template: None,
            selected: 0,
            tool: 0,
            gesture: None,
            revision: 0,
            published: 0,
            attempted: 0,
            pending: None,
            font_path: String::new(),
            error: None,
        }
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1).max(1);
        self.error = None;
    }

    /// Establishes another immutable source and clears source-specific history.
    /// Remembered captions are applied on request. An old queued composition is invalidated by its revision and cannot overwrite the newly opened file.
    pub fn load(&mut self, source: Arc<Bitmap>) {
        self.recipe = Recipe::new(source.width, source.height);
        self.original = Some(source.clone());
        self.displayed = Some(source);
        self.undo.clear();
        self.redo.clear();
        self.selected = 0;
        self.tool = 0;
        self.gesture = None;
        self.pending = None;
        self.changed();
        self.published = self.revision;
        self.attempted = self.revision;
    }

    pub fn set_font_path(&mut self, path: &str) {
        if self.font_path != path {
            self.font_path = path.to_string();
            if self.original.is_some()
                && self.recipe.captions.iter().any(|caption| {
                    !caption.text.trim().is_empty()
                })
            {
                self.changed();
            }
        }
    }

    /// Collection admission is attempted only for a current render completion. Obsolete work leaves the collection untouched.
    pub fn current_completion(&self, revision: u64) -> bool {
        self.pending == Some(revision) && self.revision == revision
    }

    pub fn ready(&self) -> bool {
        self.original.is_none()
            || (self.published == self.revision && self.pending.is_none())
    }

    /// Returns a single current request, leaving later edits pending in memory.
    pub fn request(&mut self) -> Option<Request> {
        if self.pending.is_some() || self.gesture.is_some()
            || self.attempted == self.revision
        {
            return None;
        }
        let source = self.original.as_ref()?.clone();
        self.pending = Some(self.revision);
        self.attempted = self.revision;
        Some(Request {
            revision: self.revision,
            source,
            recipe: self.recipe.clone(),
            font_path: self.font_path.clone(),
        })
    }

    /// Applies only the completion corresponding to both pending and current work.
    /// A failed current render retains the previous completed raster. Admission remains disabled until another edit, undo, reset or explicit retry renders successfully. Obsolete failures are dropped.
    pub fn completed(
        &mut self,
        revision: u64,
        result: Result<Arc<Bitmap>>,
    ) -> Result<Option<Arc<Bitmap>>> {
        if self.pending != Some(revision) {
            return Ok(None);
        }
        self.pending = None;
        if revision != self.revision {
            return Ok(None);
        }

        match result {
            Ok(bitmap) => {
                self.displayed = Some(bitmap.clone());
                self.published = revision;
                self.error = None;
                Ok(Some(bitmap))
            }
            Err(error) => {
                self.error = Some(error.to_string());
                Err(error)
            }
        }
    }

    pub fn submission_failed(&mut self, revision: u64, message: String) {
        if self.pending == Some(revision) {
            self.pending = None;
            self.error = Some(message);
        }
    }

    fn remember(stack: &mut Vec<Recipe>, recipe: Recipe) {
        if stack.len() == HISTORY {
            stack.remove(0);
        }
        stack.push(recipe);
    }

    fn record(&mut self, before: Recipe) {
        if before != self.recipe {
            Self::remember(&mut self.undo, before);
            self.redo.clear();
            self.changed();
        }
    }

    fn undo(&mut self) {
        if let Some(recipe) = self.undo.pop() {
            Self::remember(&mut self.redo, self.recipe.clone());
            self.recipe = recipe;
            self.selected = self.selected.min(self.recipe.captions.len().saturating_sub(1));
            self.changed();
        }
    }

    fn redo(&mut self) {
        if let Some(recipe) = self.redo.pop() {
            Self::remember(&mut self.undo, self.recipe.clone());
            self.recipe = recipe;
            self.selected = self.selected.min(self.recipe.captions.len().saturating_sub(1));
            self.changed();
        }
    }

    fn finish_gesture(&mut self) {
        if let Some(gesture) = self.gesture.take() {
            if gesture.before != self.recipe {
                Self::remember(&mut self.undo, gesture.before);
                self.redo.clear();
            }
        }
    }

    pub fn preview(&self) -> Option<&Bitmap> {
        if self.tool == 1 {
            self.original.as_deref()
        } else {
            self.displayed.as_deref()
        }
    }

    /// Returns true when the preview's source or editor visibility changed.
    /// Recipe changes are rendered asynchronously; their completion dirties the texture. Canvas indicators are ordinary draw-list geometry.
    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        actions: &mut WindowActions,
        unavailable: bool,
    ) -> bool {
        let old_tool = self.tool;
        let old_open = self.open;
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.b7558a127dfd4f1b921b",
            Style::column().width_px(frame.ui.m(310.0)).shrink(0.0),
        );
        frame.begin_scroll(
            "scan.editor.controls",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(310.0);

        if frame.button("gui.s.9874f2e9ab67adbbcc99") {
            self.finish_gesture();
            self.open = false;
        }

        frame.begin_disabled(unavailable);
        if frame.button("gui.s.cdb2651ab64e08913cc0") {
            actions.file = Some(FileAction::OpenScanImage);
        }
        frame.begin_disabled(!self.ready() || self.original.is_none());
        if frame.button("gui.s.3c0fec3cedc5dfc8e9c1") {
            actions.file = Some(FileAction::SaveScanSource);
        }
        frame.end_disabled();

        frame.begin(Style::row().gap(gap));
        frame.begin_disabled(self.undo.is_empty() || self.gesture.is_some());
        if frame.button("gui.s.789e30f45ed5940b69a9") {
            self.undo();
        }
        frame.end_disabled();
        frame.begin_disabled(self.redo.is_empty() || self.gesture.is_some());
        if frame.button("gui.s.c1a1b792f91dbdfdace2") {
            self.redo();
        }
        frame.end_disabled();
        frame.end();

        let before = self.recipe.clone();
        if let Some(source) = &self.original {
            let width = source.width as u32;
            let height = source.height as u32;

            if frame.button("gui.s.1db7b9260b07a60241f9") {
                self.recipe = Recipe::new(width as usize, height as usize);
                self.selected = 0;
                self.tool = 0;
            }
            frame.combo(
                "gui.s.073ff42e49ecd6d34dac", &mut self.tool,
                &["gui.s.22c725a914a543689bc6", "gui.s.39128971390820adc95a", "gui.s.1364b825c9eba307bad1"],
            );
            frame.combo(
                "gui.s.c1dcd8caa827d83abc2b", &mut self.recipe.rotation,
                &["0", "gui.s.4e4b251a9e045e74914d", "180", "gui.s.ba10db946f9de0d70e60"],
            );
            frame.checkbox("gui.s.ce610e62d63f84719212", &mut self.recipe.mirror_x);
            frame.checkbox("gui.s.49e93c512d095694f3c8", &mut self.recipe.mirror_y);
            frame.slider(
                "gui.s.b6b599952920ea21eaef", &mut self.recipe.brightness, -96.0, 96.0, 0, "",
            );
            frame.slider(
                "gui.s.2868cc297b996a9bba6b", &mut self.recipe.contrast, -75.0, 100.0, 0, "%",
            );
            frame.checkbox("gui.s.bf5a16ab547f5e360ba4", &mut self.recipe.monochrome);

            frame.separator();
            frame.label_dim("gui.s.c76691dbeca602488e8f");
            frame.slider_u32(
                "gui.s.b2aa76f31acb9ce61cdd", &mut self.recipe.crop.left,
                0, self.recipe.crop.right - 1, "gui.s.200b64b5518d97c29a80",
            );
            frame.slider_u32(
                "gui.s.e62f2655a5302f9f757c", &mut self.recipe.crop.top,
                0, self.recipe.crop.bottom - 1, "gui.s.200b64b5518d97c29a80",
            );
            frame.slider_u32(
                "gui.s.79370a32400e58123d80", &mut self.recipe.crop.right,
                self.recipe.crop.left + 1, width, "gui.s.200b64b5518d97c29a80",
            );
            frame.slider_u32(
                "gui.s.a052416153563aff3d1a", &mut self.recipe.crop.bottom,
                self.recipe.crop.top + 1, height, "gui.s.200b64b5518d97c29a80",
            );
            if frame.button("gui.s.de50c3881a3cfec5a33f") {
                self.recipe.crop = Crop {
                    left: 0, top: 0, right: width, bottom: height,
                };
            }

            frame.separator();
            frame.label_dim("gui.s.f6a11313d4171a910315");
            frame.begin_disabled(self.recipe.captions.len() == MAX_LAYERS);
            if frame.button("gui.s.ac58a4958ea66e1a0713") {
                self.recipe.captions.push(Caption::default());
                self.selected = self.recipe.captions.len() - 1;
                self.tool = 2;
            }
            frame.end_disabled();

            if !self.recipe.captions.is_empty() {
                let labels: Vec<String> = self.recipe.captions.iter()
                    .enumerate().map(|(index, caption)| {
                        format!("{}: {}", index + 1, caption.text.chars().take(20).collect::<String>(),)
                    }).collect();
                let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                frame.combo("gui.s.5deaa8be8b9b31b6d722", &mut self.selected, &labels);
                self.selected = self.selected.min(self.recipe.captions.len() - 1);

                let caption = &mut self.recipe.captions[self.selected];
                frame.text_edit(crate::i18n::tr("gui.s.eaa9201f5cc10bb6e500"), &mut caption.text);
                frame.slider_u32("gui.s.4189bd40cfae04de0426", &mut caption.size, 6, 64, "gui.s.200b64b5518d97c29a80");
                frame.slider_u32("gui.s.543a2e6300d310b830d3", &mut caption.x, 0, 100, "%");
                frame.slider_u32("gui.s.6326c09b09468f146381", &mut caption.y, 0, 100, "%");

                let colors = [0xFFFFFF, 0xFFE040, 0xFF6060, 0x40E0FF, 0x000000];
                let mut color = colors.iter().position(|value| {
                    *value == caption.color
                }).unwrap_or(0);
                if frame.combo(
                    "gui.s.f123cbff66d3d7861ff1", &mut color,
                    &["gui.s.d300e1656de350e6be65", "gui.s.3d836c81e310d3d862f3", "gui.s.a77f56f1fabadeaa2eb8", "gui.s.6528e5e9fb1a8a608ed5", "gui.s.6077c37a3b428e1d5b29"],
                ) {
                    caption.color = colors[color];
                }
                frame.checkbox("gui.s.928cd21b77fd8931d29d", &mut caption.backing);
                frame.checkbox("gui.s.1d0f97b0fc1cc8c82722", &mut caption.outline);

                if frame.button("gui.s.2c269ea7d5f9f29a5f77") {
                    self.recipe.captions.remove(self.selected);
                    self.selected = self.selected.min(
                        self.recipe.captions.len().saturating_sub(1),
                    );
                }
            }

            frame.begin_disabled(self.recipe.captions.is_empty());
            if frame.button("gui.s.c76c17c90eb23c8d5ea1") {
                self.template = Some(self.recipe.captions.clone());
            }
            frame.end_disabled();

            frame.begin_disabled(self.template.is_none());
            if frame.button("gui.s.a696518791c9212e454a") {
                if let Some(template) = &self.template {
                    self.recipe.captions = template.clone();
                    self.selected = 0;
                }
            }
            frame.end_disabled();
        }
        self.record(before);
        frame.end_disabled();

        frame.begin_disabled(
            unavailable || self.ready() || self.pending.is_some(),
        );
        if frame.button("gui.s.64c251e3385340448b5f") {
            self.attempted = 0;
            self.error = None;
        }
        frame.end_disabled();

        let status = if let Some(error) = &self.error {
            error.as_str()
        } else if self.pending.is_some() || !self.ready() {
            crate::i18n::tr("gui.s.a4f375cfe931da984418")
        } else {
            crate::i18n::tr("gui.s.10cb507afd2825465387")
        };
        frame.readout("gui.s.22c725a914a543689bc6", status);
        if let Some(bitmap) = self.preview() {
            frame.readout("gui.s.1c5203977a65a69987dc", &{
    let __i18n_argument_0 = &(bitmap.width);
    let __i18n_argument_1 = &(bitmap.height);
    crate::i18n::format("gui.f.07c849bc7379396c8f9e", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
        }
        frame.hint("gui.s.824f111ae326aef8356a");
        frame.hint("gui.s.364076c639c50dcced0e");
        frame.end_scroll();
        frame.end_panel();

        frame.begin_panel(
            "gui.s.bcdef83b209c342390cd",
            Style::column().grow(1.0).shrink(1.0),
        );
        frame.custom(
            PREVIEW,
            Style::column().grow(1.0).shrink(1.0).min_h(frame.ui.m(100.0)),
        );
        frame.end_panel();
        frame.end();

        if self.open && !unavailable {
            self.interact(frame);
        } else {
            self.finish_gesture();
        }
        old_tool != self.tool || old_open != self.open
    }

    fn interact(&mut self, frame: &mut Frame<'_>) {
        if self.tool == 0 || self.original.is_none() {
            self.finish_gesture();
            return;
        }

        let Some(rect) = frame.ui.custom_rect(PREVIEW) else {
            self.finish_gesture();
            return;
        };
        let Some(bitmap) = self.preview() else {
            return;
        };
        let image = image_rect(rect, bitmap.width, bitmap.height);
        let dimensions = (bitmap.width, bitmap.height);
        let drag = frame.ui.custom_drag(PREVIEW, MouseButton::Left);

        let Some(drag) = drag else {
            self.finish_gesture();
            return;
        };
        let px = rect.x + drag.x * rect.w;
        let py = rect.y + drag.y * rect.h;
        if drag.started {
            self.finish_gesture();
            if image.is_empty() || !image.contains(px, py) {
                return;
            }
            self.gesture = Some(Gesture {
                before: self.recipe.clone(),
                anchor: [
                    ((px - image.x) / image.w).clamp(0.0, 1.0),
                    ((py - image.y) / image.h).clamp(0.0, 1.0),
                ],
                tool: self.tool,
            });
        }

        let Some(gesture) = &self.gesture else {
            return;
        };
        if image.is_empty() || gesture.tool != self.tool {
            self.finish_gesture();
            return;
        }

        let position = [
            ((px - image.x) / image.w).clamp(0.0, 1.0),
            ((py - image.y) / image.h).clamp(0.0, 1.0),
        ];
        let before = self.recipe.clone();
        if self.tool == 1 {
            self.recipe.crop = crop_rectangle(gesture.anchor, position, dimensions);
        } else if let Some(caption) = self.recipe.captions.get_mut(self.selected) {
            caption.x = (position[0] * 100.0).round() as u32;
            caption.y = (position[1] * 100.0).round() as u32;
        }
        if before != self.recipe {
            self.changed();
        }
    }

    pub fn draw(&self, ui: &Ui, list: &mut DrawList, texture: Option<TextureId>) {
        let Some(rect) = ui.custom_rect(PREVIEW) else {
            return;
        };
        list.fill_rect(rect, Color::rgb(10, 10, 12));
        let (Some(bitmap), Some(texture)) = (self.preview(), texture) else {
            return;
        };
        let image = image_rect(rect, bitmap.width, bitmap.height);
        if image.is_empty() {
            return;
        }

        list.push_clip(rect);
        list.image(
            image, texture, [0.0, 0.0],
            [bitmap.width as f32 / 256.0, bitmap.height as f32 / 256.0],
            Color::rgb(255, 255, 255), Mode::Rgba,
        );

        if self.tool == 1 {
            let crop = self.recipe.crop;
            let left = image.x + image.w * crop.left as f32 / bitmap.width as f32;
            let top = image.y + image.h * crop.top as f32 / bitmap.height as f32;
            let right = image.x + image.w * crop.right as f32 / bitmap.width as f32;
            let bottom = image.y + image.h * crop.bottom as f32 / bitmap.height as f32;
            let shade = Color::rgba(0, 0, 0, 150);

            list.fill_rect(Rect::new(image.x, image.y, image.w, top - image.y), shade);
            list.fill_rect(
                Rect::new(image.x, bottom, image.w, image.bottom() - bottom), shade,
            );
            list.fill_rect(Rect::new(image.x, top, left - image.x, bottom - top), shade);
            list.fill_rect(
                Rect::new(right, top, image.right() - right, bottom - top), shade,
            );
            list.stroke_rect(
                Rect::new(left, top, right - left, bottom - top),
                ui.line(1.0), ui.theme.accent,
            );
        } else if self.tool == 2 {
            if let Some(caption) = self.recipe.captions.get(self.selected) {
                let x = image.x + image.w * caption.x as f32 / 100.0;
                let y = image.y + image.h * caption.y as f32 / 100.0;
                let radius = ui.m(5.0);
                list.hline(x - radius, x + radius, y, ui.line(1.0), ui.theme.accent);
                list.vline(x, y - radius, y + radius, ui.line(1.0), ui.theme.accent);
            }
        }
        list.pop_clip();
    }
}

/// Aspect-preserving geometry shared by drawing and gesture conversion.
fn image_rect(rect: Rect, width: usize, height: usize) -> Rect {
    let available = rect.inset(8.0);
    if available.is_empty() || width == 0 || height == 0 {
        return Rect::default();
    }
    let scale = (available.w / width as f32).min(available.h / height as f32);
    let w = width as f32 * scale;
    let h = height as f32 * scale;
    Rect::new(
        available.x + (available.w - w) * 0.5,
        available.y + (available.h - h) * 0.5,
        w, h,
    )
}

/// Converts a drag in either direction to a nonempty half-open pixel rectangle.
/// The first pixel uses floor; the last boundary uses ceil. A click without travel selects one pixel. The final source boundary remains inclusive as a drag endpoint but exclusive as the stored crop boundary.
fn crop_rectangle(first: [f32; 2], last: [f32; 2], size: (usize, usize)) -> Crop {
    let axis = |a: f32, b: f32, length: usize| {
        let low = (a.min(b) * length as f32).floor()
            .clamp(0.0, length.saturating_sub(1) as f32) as u32;
        let high = (a.max(b) * length as f32).ceil()
            .clamp((low + 1) as f32, length as f32) as u32;
        (low, high)
    };
    let x = axis(first[0], last[0], size.0);
    let y = axis(first[1], last[1], size.1);
    Crop { left: x.0, top: y.0, right: x.1, bottom: y.1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Arc<Bitmap> {
        Arc::new(Bitmap {
            width: 16, height: 8,
            rgba: [10, 20, 30, 255].repeat(128),
        })
    }

    #[test]
    fn stale_composition_does_not_replace_a_later_recipe() {
        let mut editor = Editor::new();
        editor.load(source());
        editor.recipe.brightness = 10.0;
        editor.changed();
        let request = editor.request().unwrap();

        editor.recipe.brightness = 20.0;
        editor.changed();
        assert!(editor.completed(request.revision, Ok(source())).unwrap().is_none());
        assert!(!editor.ready());
        let latest = editor.request().unwrap();
        assert_eq!(latest.recipe.brightness, 20.0);
        assert_ne!(latest.revision, request.revision);
    }

    #[test]
    fn undo_and_redo_retain_recipes_not_source_rasters() {
        let mut editor = Editor::new();
        editor.load(source());
        let original = editor.original.as_ref().unwrap().clone();

        let before = editor.recipe.clone();
        editor.recipe.rotation = 1;
        editor.record(before);
        editor.undo();
        assert_eq!(editor.recipe.rotation, 0);
        editor.redo();
        assert_eq!(editor.recipe.rotation, 1);
        assert!(Arc::ptr_eq(editor.original.as_ref().unwrap(), &original));

        for index in 0..100 {
            let before = editor.recipe.clone();
            editor.recipe.brightness = index as f32 % 90.0;
            editor.record(before);
        }
        assert!(editor.undo.len() <= HISTORY);
    }

    #[test]
    fn reverse_drag_and_corner_click_keep_valid_crop_bounds() {
        let crop = crop_rectangle([0.8, 0.75], [0.2, 0.25], (100, 80));
        assert_eq!(crop, Crop { left: 20, top: 20, right: 80, bottom: 60 });

        let crop = crop_rectangle([1.0, 1.0], [1.0, 1.0], (16, 8));
        assert_eq!(crop, Crop { left: 15, top: 7, right: 16, bottom: 8 });
    }

    #[test]
    fn another_source_invalidates_pending_work_and_keeps_remembered_text() {
        let mut editor = Editor::new();
        editor.load(source());
        editor.template = Some(vec![Caption::default()]);
        editor.recipe.brightness = 10.0;
        editor.changed();
        let request = editor.request().unwrap();

        let next = source();
        editor.load(next.clone());
        assert!(editor.completed(request.revision, Ok(source())).unwrap().is_none());
        assert!(Arc::ptr_eq(editor.displayed.as_ref().unwrap(), &next));
        assert!(editor.recipe.captions.is_empty());
        assert_eq!(editor.template.as_ref().unwrap().len(), 1);
        assert!(editor.ready());
    }

    #[test]
    fn letterbox_space_is_not_part_of_the_image_rectangle() {
        let rect = image_rect(Rect::new(0.0, 0.0, 200.0, 200.0), 100, 50);
        assert_eq!(rect.w, 184.0);
        assert_eq!(rect.h, 92.0);
        assert!(!rect.contains(100.0, 10.0));
        assert!(rect.contains(100.0, 100.0));
    }

    #[test]
    fn failed_current_render_retains_the_completed_source() {
        let mut editor = Editor::new();
        editor.load(source());
        let previous = editor.displayed.as_ref().unwrap().clone();
        editor.recipe.brightness = 10.0;
        editor.changed();
        let request = editor.request().unwrap();

        assert!(editor.completed(
            request.revision, Err(Error::data("render rejected")),
        ).is_err());
        assert!(Arc::ptr_eq(editor.displayed.as_ref().unwrap(), &previous));
        assert!(!editor.ready());
        assert!(editor.request().is_none());
    }
}