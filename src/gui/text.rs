//! Bounded UTF-8 document editor.
//! Caret and selection endpoints are byte offsets at character boundaries. Horizontal placement uses the same font measurements as text drawing. Vertical movement retains a preferred pixel column across unequal lines.
//! LF is the internal line separator. Tabs are retained and use FontSystem's four-space advance. The editor does not apply shaping or grapheme-cluster navigation: left and right move by Unicode scalar values.
//! Each mutation records a complete snapshot. History is bounded to 64 undo and 64 redo entries, each at most the document byte limit. New edits clear redo history. The document limit is capped at 65536 bytes.
//! A read-only editor still accepts selection, navigation and copy. All mutations from keyboard or clipboard are refused. Programmatic replacement remains available to publish a newly decoded result.

use std::ffi::c_void;
use std::ops::Range;

use crate::core::{Error, Result};
use crate::font::{FontId, FontSystem, TextStyle};
use crate::gui::input::InputState;
use crate::gui::layout::Style;
use crate::platform::desktop;
use crate::platform::{CursorKind, Key};
use crate::render::{DrawList, Rect};

use super::{Frame, Item};

const HISTORY_ENTRIES: usize = 64;

#[derive(Clone)]
struct Snapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

pub struct TextEditor {
    text: String,
    /// Presentation belongs to the current published byte image. Mutations clear it rather than retaining stale ranges against different text.
    styles: Vec<TextStyle>,
    caret: usize,
    anchor: usize,
    max_bytes: usize,
    read_only: bool,
    /// When enabled, unmodified Enter publishes a submission gesture. Shift+Enter retains ordinary newline insertion.
    enter_submits: bool,
    submitted: bool,
    /// Display the final visible rows after every publication and resize. The owning view supplies an explicit toggle for reading older records.
    follow_tail: bool,
    /// Wrapped display rows retain every UTF-8 byte within each logical line. Logical LF offsets remain the source for rebuilding these visual ranges.
    word_wrap: bool,
    wrapped: Vec<(usize, usize)>,
    text_revision: u64,
    wrapped_revision: u64,
    wrapped_width: f32,
    wrapped_size: f32,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Byte offset of the first character on each logical line.
    lines: Vec<usize>,
    scroll_x: f32,
    scroll_y: f32,
    preferred_x: Option<f32>,
    dragging: bool,
    reveal_caret: bool,
    error: Option<String>,
}

impl TextEditor {
    pub fn new(max_bytes: usize, read_only: bool) -> Self {
        Self {
            text: String::new(),
            styles: Vec::new(),
            caret: 0,
            anchor: 0,
            max_bytes: max_bytes.min(65536),
            read_only,
            enter_submits: false,
            submitted: false,
            follow_tail: false,
            word_wrap: false,
            wrapped: Vec::new(),
            text_revision: 0,
            wrapped_revision: u64::MAX,
            wrapped_width: 0.0,
            wrapped_size: 0.0,
            undo: Vec::new(),
            redo: Vec::new(),
            lines: vec![0],
            scroll_x: 0.0,
            scroll_y: 0.0,
            preferred_x: None,
            dragging: false,
            reveal_caret: false,
            error: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Publishes replacement text without jumping a growing document to its beginning. Selection endpoints remain valid UTF-8 byte boundaries.
    /// Undo history is cleared because publication is not an operator edit. A shorter replacement resets scroll; an equal or longer replacement retains the previous viewport for incremental diagnostic tables.
    pub fn publish_text(&mut self, text: &str) -> Result<()> {
        let old_len = self.text.len();
        let caret = self.caret;
        let anchor = self.anchor;
        let scroll = (self.scroll_x, self.scroll_y);
        self.set_text(text)?;

        self.caret = caret.min(self.text.len());
        while !self.text.is_char_boundary(self.caret) {
            self.caret -= 1;
        }
        self.anchor = anchor.min(self.text.len());
        while !self.text.is_char_boundary(self.anchor) {
            self.anchor -= 1;
        }
        if self.text.len() >= old_len {
            self.scroll_x = scroll.0;
            self.scroll_y = scroll.1;
        }
        Ok(())
    }

    pub fn input_caret(&self) -> usize {
        self.caret
    }

    /// Replaces a complete completion range while retaining surrounding text.
    /// Range endpoints are UTF-8 byte boundaries in the current document. The new caret follows the inserted token, before the preserved suffix. Full document validation precedes replacement.
    pub fn complete_range(&mut self, range: Range<usize>, value: &str) -> Result<()> {
        if range.start > range.end || range.end > self.text.len()
            || !self.text.is_char_boundary(range.start)
            || !self.text.is_char_boundary(range.end)
        {
            return Err(Error::data("composer completion range is invalid"));
        }

        let value = normalize(value);
        let caret = range.start + value.len();
        let mut text = String::with_capacity(
            self.text.len() - range.len() + value.len(),
        );
        text.push_str(&self.text[..range.start]);
        text.push_str(&value);
        text.push_str(&self.text[range.end..]);
        self.set_text(&text)?;
        self.caret = caret;
        self.anchor = caret;
        self.reveal_caret = true;
        self.submitted = false;
        Ok(())
    }

    /// Returns the byte under a pointer inside an actual visible text advance.
    /// Cached wrapped rows and current tail-following scroll use the same row geometry as drawing. Empty rows and trailing viewport space have no byte.
    pub fn hovered_byte(
        &self,
        ui: &super::Ui,
        fonts: &FontSystem,
        widget: u64,
    ) -> Option<usize> {
        let rect = ui.widget_rect(widget);
        let pointer = ui.widget_pointer(widget)?;
        let inner = rect.inset(6.0);
        if !inner.contains(pointer.0, pointer.1) {
            return None;
        }

        let px = ui.text_px();
        let height = fonts.line_height(FontId::Mono, px).max(1.0);
        let scroll = if self.follow_tail {
            (self.row_count() as f32 * height - inner.h).max(0.0)
        } else {
            self.scroll_y
        };
        let row = ((pointer.1 - inner.y + scroll) / height).floor() as usize;
        if row >= self.row_count() {
            return None;
        }
        let range = self.line_range(row);
        let text = &self.text[range.clone()];
        let x = pointer.0 - inner.x + self.scroll_x;
        if x < 0.0 || x >= fonts.measure(text, FontId::Mono, px) {
            return None;
        }
        let offset = fonts.fit(text, FontId::Mono, px, x);
        (offset < text.len()).then_some(range.start + offset)
    }

    /// Publishes programmatically completed composer text with a trailing caret.
    /// Validation and publication use the document's existing byte bound and normalization. Selection collapses at the final UTF-8 boundary. The submission gesture is cleared and caret visibility follows the new text.
    pub fn set_input(&mut self, text: &str) -> Result<()> {
        self.set_text(text)?;
        self.caret = self.text.len();
        self.anchor = self.caret;
        self.reveal_caret = true;
        self.submitted = false;
        Ok(())
    }

    /// Selects composer-style Enter handling for this document.
    /// Submission retains the complete draft. The owner validates and admits transmission before clearing it. Shift+Enter inserts a newline.
    pub fn set_enter_submits(&mut self, enabled: bool) {
        self.enter_submits = enabled;
        self.submitted = false;
    }

    /// Consumes one keyboard submission request.
    pub fn take_submit(&mut self) -> bool {
        std::mem::take(&mut self.submitted)
    }

    /// Selects tail-following display without moving selection endpoints.
    /// Drawing derives the final scroll position from the current rectangle, so publication and resizing reach the last row immediately.
    pub fn set_follow_tail(&mut self, enabled: bool) {
        self.follow_tail = enabled;
    }

    /// Selects word wrapping for display, hit testing and vertical navigation.
    /// LF remains the stored line separator. Wrapping creates visual rows at whitespace boundaries; long words split at complete UTF-8 scalars. The document and selection endpoints retain their original byte offsets.
    pub fn set_word_wrap(&mut self, enabled: bool) {
        if self.word_wrap != enabled {
            self.word_wrap = enabled;
            self.wrapped.clear();
            self.wrapped_revision = u64::MAX;
            self.scroll_x = 0.0;
            self.preferred_x = None;
        }
    }

    fn row_count(&self) -> usize {
        if self.word_wrap && !self.wrapped.is_empty() {
            self.wrapped.len()
        } else {
            self.lines.len()
        }
    }

    /// Rebuilds visual rows only after text, width or font-size changes.
    /// Font measurements use the same snapped advances as text drawing. Layout runs before interaction and again after any mutation in that interaction. Empty previous-frame rectangles use logical rows until a measurable viewport exists.
    fn prepare_layout(&mut self, rect: Rect, fonts: &FontSystem, px: f32) {
        if !self.word_wrap {
            return;
        }
        self.scroll_x = 0.0;
        let width = rect.inset(6.0).w;
        if width <= 0.0 {
            return;
        }
        if self.wrapped_revision == self.text_revision
            && self.wrapped_width == width && self.wrapped_size == px
        {
            return;
        }

        self.wrapped = wrap_ranges(
            &self.text, &self.lines, width,
            |text, width| fonts.fit(text, FontId::Mono, px, width),
        );
        self.wrapped_revision = self.text_revision;
        self.wrapped_width = width;
        self.wrapped_size = px;
    }

    /// Replaces presentation ranges after their document has been published.
    /// Ranges must be ordered, nonempty, nonoverlapping and aligned to UTF-8 boundaries. Validation completes before replacing the current styles. Text bytes, wrapping, caret, selection and clipboard content are unchanged.
    pub fn set_styles(&mut self, styles: Vec<TextStyle>) -> Result<()> {
        let mut previous = 0usize;
        for style in &styles {
            if style.start < previous || style.end <= style.start
                || style.end > self.text.len()
                || !self.text.is_char_boundary(style.start)
                || !self.text.is_char_boundary(style.end)
            {
                return Err(Error::data("document style range is invalid"));
            }
            previous = style.end;
        }
        self.styles = styles;
        Ok(())
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// Publishes a new document and clears selection, scroll and history.
    /// Validation precedes replacement, so an invalid document leaves the current one untouched. Programmatic publication may update read-only editors because it is distinct from an operator edit.
    pub fn set_text(&mut self, text: &str) -> Result<()> {
        let normalized = normalize(text);
        if normalized.contains('\0') {
            return Err(Error::data("text document contains NUL"));
        }
        if normalized.len() > self.max_bytes {
            return Err(Error::data(format!(
                "text document exceeds {} UTF-8 bytes", self.max_bytes,
            )));
        }
        self.text = normalized;
        self.caret = 0;
        self.anchor = 0;
        self.undo.clear();
        self.redo.clear();
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.preferred_x = None;
        self.dragging = false;
        self.reveal_caret = false;
        self.error = None;
        self.index_lines();
        Ok(())
    }

    fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            caret: self.caret,
            anchor: self.anchor,
        }
    }

    fn remember(stack: &mut Vec<Snapshot>, snapshot: Snapshot) {
        if stack.len() == HISTORY_ENTRIES {
            stack.remove(0);
        }
        stack.push(snapshot);
    }

    fn checkpoint(&mut self) {
        let snapshot = self.snapshot();
        Self::remember(&mut self.undo, snapshot);
        self.redo.clear();
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.text = snapshot.text;
        self.caret = snapshot.caret;
        self.anchor = snapshot.anchor;
        self.preferred_x = None;
        self.reveal_caret = true;
        self.index_lines();
    }

    fn undo(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(snapshot) = self.undo.pop() {
            let current = self.snapshot();
            Self::remember(&mut self.redo, current);
            self.restore(snapshot);
        }
    }

    fn redo(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(snapshot) = self.redo.pop() {
            let current = self.snapshot();
            Self::remember(&mut self.undo, current);
            self.restore(snapshot);
        }
    }

    fn insert(&mut self, text: &str) {
        if self.read_only {
            return;
        }
        let text = normalize(text);
        if text.contains('\0') {
            self.error = Some("Text contains NUL".to_string());
            return;
        }
        let range = self.selection();
        if self.text.len() - range.len() + text.len() > self.max_bytes {
            self.error = Some(format!(
                "Payload limit is {} UTF-8 bytes", self.max_bytes,
            ));
            return;
        }
        if text.is_empty() && range.is_empty() {
            return;
        }

        self.checkpoint();
        let start = range.start;
        self.text.replace_range(range, &text);
        self.caret = start + text.len();
        self.anchor = self.caret;
        self.preferred_x = None;
        self.reveal_caret = true;
        self.index_lines();
    }

    fn erase(&mut self, backwards: bool, word: bool) {
        if self.read_only {
            return;
        }
        if self.selection().is_empty() {
            self.anchor = if backwards {
                if word { self.word_left(self.caret) } else { previous(&self.text, self.caret) }
            } else if word {
                self.word_right(self.caret)
            } else {
                next(&self.text, self.caret)
            };
        }
        self.insert("");
    }

    fn index_lines(&mut self) {
        self.styles.clear();
        self.text_revision = self.text_revision.wrapping_add(1);
        self.wrapped.clear();
        self.lines.clear();
        self.lines.push(0);
        for (offset, byte) in self.text.bytes().enumerate() {
            if byte == b'\n' {
                self.lines.push(offset + 1);
            }
        }
    }

    fn line_index(&self, offset: usize) -> usize {
        if self.word_wrap && !self.wrapped.is_empty() {
            self.wrapped.partition_point(|row| row.0 <= offset).saturating_sub(1)
        } else {
            self.lines.partition_point(|start| *start <= offset).saturating_sub(1)
        }
    }

    fn line_range(&self, index: usize) -> Range<usize> {
        if self.word_wrap && !self.wrapped.is_empty() {
            let row = self.wrapped[index];
            row.0..row.1
        } else {
            let start = self.lines[index];
            let end = self.lines.get(index + 1)
                .map(|start| start - 1).unwrap_or(self.text.len());
            start..end
        }
    }

    fn word_left(&self, at: usize) -> usize {
        let mut cursor = at;
        while cursor > 0 {
            let before = previous(&self.text, cursor);
            let ch = self.text[before..cursor].chars().next().unwrap();
            if !ch.is_whitespace() {
                break;
            }
            cursor = before;
        }
        if cursor == 0 {
            return 0;
        }
        let before = previous(&self.text, cursor);
        let category = word_class(self.text[before..cursor].chars().next().unwrap());
        while cursor > 0 {
            let before = previous(&self.text, cursor);
            let ch = self.text[before..cursor].chars().next().unwrap();
            if word_class(ch) != category {
                break;
            }
            cursor = before;
        }
        cursor
    }

    fn word_right(&self, at: usize) -> usize {
        let mut cursor = at;
        if cursor < self.text.len() {
            let category = word_class(self.text[cursor..].chars().next().unwrap());
            while cursor < self.text.len() {
                let ch = self.text[cursor..].chars().next().unwrap();
                if word_class(ch) != category {
                    break;
                }
                cursor = next(&self.text, cursor);
            }
        }
        while cursor < self.text.len() {
            let ch = self.text[cursor..].chars().next().unwrap();
            if !ch.is_whitespace() {
                break;
            }
            cursor = next(&self.text, cursor);
        }
        cursor
    }

    fn move_to(&mut self, offset: usize, select: bool) {
        self.caret = offset.min(self.text.len());
        if !select {
            self.anchor = self.caret;
        }
        self.reveal_caret = true;
    }

    fn at_column(&self, line: usize, x: f32, fonts: &FontSystem, px: f32) -> usize {
        let range = self.line_range(line);
        let text = &self.text[range.clone()];
        let fit = fonts.fit(text, FontId::Mono, px, x.max(0.0));
        if fit == text.len() {
            return range.end;
        }
        let after = next(text, fit);
        let left = fonts.measure(&text[..fit], FontId::Mono, px);
        let right = fonts.measure(&text[..after], FontId::Mono, px);
        range.start + if x >= (left + right) * 0.5 { after } else { fit }
    }

    fn vertical(
        &mut self,
        rows: isize,
        select: bool,
        fonts: &FontSystem,
        px: f32,
    ) {
        let line = self.line_index(self.caret);
        let range = self.line_range(line);
        let x = self.preferred_x.unwrap_or_else(|| {
            fonts.measure(&self.text[range.start..self.caret], FontId::Mono, px)
        });
        let target = (line as isize + rows).clamp(0, self.row_count() as isize - 1);
        let offset = self.at_column(target as usize, x, fonts, px);
        self.move_to(offset, select);
        self.preferred_x = Some(x);
    }

    fn hit(&self, rect: Rect, mouse: (f32, f32), fonts: &FontSystem, px: f32) -> usize {
        let height = fonts.line_height(FontId::Mono, px).max(1.0);
        let row = ((mouse.1 - rect.y + self.scroll_y) / height).floor();
        let row = row.max(0.0).min((self.row_count() - 1) as f32) as usize;
        let x = mouse.0 - rect.x + self.scroll_x;
        self.at_column(row, x, fonts, px)
    }

    fn copy(&mut self, owner: *mut c_void) -> bool {
        let range = self.selection();
        if range.is_empty() {
            return false;
        }
        match desktop::copy_text(owner, &self.text[range]) {
            Ok(()) => true,
            Err(error) => {
                self.error = Some(error.to_string());
                false
            }
        }
    }

    /// Consumes one GUI input snapshot using the previous layout rectangle.
    /// Wheel movement scrolls three text rows per notch. Shift-wheel scrolls horizontally. A captured selection extends outside the rectangle; the document moves by one row per frame while the pointer is above or below.
    fn interact(
        &mut self,
        input: &mut InputState,
        rect: Rect,
        focused: bool,
        hovered: bool,
        fonts: &FontSystem,
        px: f32,
        owner: *mut c_void,
    ) {
        if !focused {
            self.dragging = false;
        }
        let line_height = fonts.line_height(FontId::Mono, px).max(1.0);
        let inner = rect.inset(6.0);
        if self.follow_tail {
            self.scroll_y = (
                self.row_count() as f32 * line_height - inner.h
            ).max(0.0);
        }

        if hovered && input.wheel != 0.0 {
            if input.mods.shift {
                self.scroll_x = (self.scroll_x - input.wheel * px * 6.0).max(0.0);
            } else {
                self.scroll_y = (self.scroll_y - input.wheel * line_height * 3.0).max(0.0);
            }
            input.consume_wheel();
        }

        if focused && hovered && input.left_pressed() {
            let at = self.hit(inner, input.mouse, fonts, px);
            self.move_to(at, input.mods.shift);
            self.preferred_x = None;
            self.dragging = true;
            if input.double_click && at < self.text.len() {
                let category = word_class(self.text[at..].chars().next().unwrap());
                let mut start = at;
                let mut end = at;
                while start > 0 {
                    let before = previous(&self.text, start);
                    if word_class(self.text[before..start].chars().next().unwrap()) != category {
                        break;
                    }
                    start = before;
                }
                while end < self.text.len() {
                    if word_class(self.text[end..].chars().next().unwrap()) != category {
                        break;
                    }
                    end = next(&self.text, end);
                }
                self.anchor = start;
                self.caret = end;
                self.dragging = false;
                input.double_click = false;
            }
        } else if self.dragging {
            if input.left_down() && focused {
                if input.mouse.1 < inner.y {
                    self.scroll_y = (self.scroll_y - line_height).max(0.0);
                } else if input.mouse.1 > inner.bottom() {
                    self.scroll_y += line_height;
                }
                self.caret = self.hit(inner, input.mouse, fonts, px);
                self.reveal_caret = true;
            } else {
                self.dragging = false;
            }
        }

        if focused {
            let typed: String = input.text.iter().copied()
                .filter(|ch| !ch.is_control()).collect();
            if !typed.is_empty() {
                self.insert(&typed);
            }

            for press in &input.keys {
                let control = press.mods.ctrl;
                let shift = press.mods.shift;
                match press.key {
                    Key::Unknown(0x41) if control => {
                        self.anchor = 0;
                        self.caret = self.text.len();
                        self.reveal_caret = true;
                    }
                    Key::Unknown(0x43) if control => {
                        self.copy(owner);
                    }
                    Key::Unknown(0x58) if control && !self.read_only => {
                        if self.copy(owner) {
                            self.insert("");
                        }
                    }
                    Key::Unknown(0x56) if control && !self.read_only => {
                        match desktop::paste_text(owner) {
                            Ok(Some(text)) => self.insert(&text),
                            Ok(None) => {}
                            Err(error) => self.error = Some(error.to_string()),
                        }
                    }
                    Key::Unknown(0x5A) if control => {
                        if shift { self.redo(); } else { self.undo(); }
                    }
                    Key::Unknown(0x59) if control => self.redo(),
                    Key::Backspace => self.erase(true, control),
                    Key::Delete => self.erase(false, control),
                    Key::Enter if !control && !shift
                        && self.enter_submits && !self.read_only =>
                    {
                        if !press.repeat {
                            self.submitted = true;
                        }
                    }
                    Key::Enter if !control => self.insert("\n"),
                    Key::Left | Key::Right => {
                        let backwards = press.key == Key::Left;
                        let selection = self.selection();
                        let target = if !shift && !selection.is_empty() {
                            if backwards { selection.start } else { selection.end }
                        } else if backwards {
                            if control { self.word_left(self.caret) }
                            else { previous(&self.text, self.caret) }
                        } else if control {
                            self.word_right(self.caret)
                        } else {
                            next(&self.text, self.caret)
                        };
                        self.move_to(target, shift);
                        self.preferred_x = None;
                    }
                    Key::Home | Key::End => {
                        let start = press.key == Key::Home;
                        let range = self.line_range(self.line_index(self.caret));
                        let target = if control {
                            if start { 0 } else { self.text.len() }
                        } else if start {
                            range.start
                        } else {
                            range.end
                        };
                        self.move_to(target, shift);
                        self.preferred_x = None;
                    }
                    Key::Up => self.vertical(-1, shift, fonts, px),
                    Key::Down => self.vertical(1, shift, fonts, px),
                    Key::PageUp | Key::PageDown => {
                        let rows = (inner.h / line_height).floor().max(1.0) as isize;
                        self.vertical(
                            if press.key == Key::PageUp { -rows } else { rows },
                            shift, fonts, px,
                        );
                    }
                    _ => {}
                }
            }
        }

        let max_y = (self.row_count() as f32 * line_height - inner.h).max(0.0);
        self.scroll_y = if self.follow_tail {
            max_y
        } else {
            self.scroll_y.clamp(0.0, max_y)
        };
        if self.word_wrap {
            self.scroll_x = 0.0;
        }
        if focused && self.reveal_caret {
            let row = self.line_index(self.caret);
            let top = row as f32 * line_height;
            if top < self.scroll_y {
                self.scroll_y = top;
            } else if top + line_height > self.scroll_y + inner.h {
                self.scroll_y = (top + line_height - inner.h).max(0.0);
            }
            let range = self.line_range(row);
            let x = fonts.measure(&self.text[range.start..self.caret], FontId::Mono, px);
            if x < self.scroll_x {
                self.scroll_x = x;
            } else if x + 3.0 > self.scroll_x + inner.w {
                self.scroll_x = (x + 3.0 - inner.w).max(0.0);
            }
        }
        self.reveal_caret = false;
    }

    /// Draws visible visual rows using logical or wrapped byte ranges. Horizontal overflow is clipped.
    /// Selection that includes a line separator paints one additional space after the visible text. This makes selected blank lines observable.
    pub fn draw(
        &self,
        ui: &super::Ui,
        fonts: &mut FontSystem,
        list: &mut DrawList,
        rect: Rect,
        focused: bool,
        px: f32,
        time: f32,
    ) {
        if rect.is_empty() {
            return;
        }
        list.fill_rect(rect, ui.theme.surface_dark);
        list.stroke_rect(
            rect, ui.line(1.0),
            if focused { ui.theme.accent } else { ui.theme.border },
        );
        let inner = rect.inset(6.0);
        if inner.is_empty() {
            return;
        }
        list.push_clip(inner);

        let metrics = fonts.metrics(FontId::Mono, px);
        let height = metrics.line_height.max(1.0);
        let scroll_y = if self.follow_tail {
            (self.row_count() as f32 * height - inner.h).max(0.0)
        } else {
            self.scroll_y
        };
        let first = (scroll_y / height).floor().max(0.0) as usize;
        let count = (inner.h / height).ceil() as usize + 1;
        let selected = self.selection();

        for row in first..(first + count).min(self.row_count()) {
            let range = self.line_range(row);
            let y = inner.y + row as f32 * height - scroll_y;
            let x = inner.x - self.scroll_x;
            let start = selected.start.max(range.start).min(range.end);
            let end = selected.end.min(range.end).max(start);
            let selected_newline = selected.start <= range.end
                && selected.end > range.end
                && self.text.as_bytes().get(range.end) == Some(&b'\n');

            if end > start || selected_newline {
                let left = fonts.measure(
                    &self.text[range.start..start], FontId::Mono, px,
                );
                let mut right = fonts.measure(
                    &self.text[range.start..end], FontId::Mono, px,
                );
                if selected_newline {
                    right += fonts.measure(" ", FontId::Mono, px);
                }
                list.fill_rect(
                    Rect::new(x + left, y, (right - left).max(1.0), height),
                    ui.theme.accent.with_alpha(if focused { 0.32 } else { 0.18 }),
                );
            }

            fonts.draw_text_styled(
                list, x, y + metrics.ascent,
                &self.text[range.clone()], FontId::Mono, px, ui.theme.text,
                range.start, &self.styles,
            );
            if focused && row == self.line_index(self.caret)
                && self.caret >= range.start && self.caret <= range.end
                && (time * 2.0) as u64 % 2 == 0
            {
                let advance = fonts.measure(
                    &self.text[range.start..self.caret], FontId::Mono, px,
                );
                list.vline(
                    x + advance, y, y + height, ui.line(1.0), ui.theme.accent,
                );
            }
        }
        list.pop_clip();
    }
}

impl<'a> Frame<'a> {
    /// Declares a focusable document area and consumes its input.
    /// The returned stable identity names the rectangle after ends_frame. The application draws editor contents after layout, above container geometry and below popup lists.
    pub fn text_area(
        &mut self,
        key: &str,
        editor: &mut TextEditor,
        style: Style,
        owner: *mut c_void,
    ) -> u64 {
        let id = self.ui.id(key);
        self.ui.register_focusable(id);
        let rect = self.ui.prev_rect(id);
        let hovered = self.ui.hovered(id, rect);

        if hovered {
            self.ui.hot = id;
            self.ui.cursor = CursorKind::Text;
        }
        if hovered && self.ui.input.left_pressed()
            && (self.ui.active == 0 || self.ui.active == id)
        {
            self.ui.focus = id;
            self.ui.focus_is_text = true;
            self.ui.active = id;
        } else if self.ui.focus == id && self.ui.input.left_pressed() && !hovered {
            self.ui.focus = 0;
            self.ui.focus_is_text = false;
        }

        let focused = self.ui.focus == id && self.ui.enabled();
        if focused {
            self.ui.focus_is_text = true;
        }
        let px = self.ui.ui_px;
        editor.prepare_layout(rect, self.fonts, px);
        editor.interact(
            &mut self.ui.input, rect, focused, hovered, self.fonts, px, owner,
        );
        editor.prepare_layout(rect, self.fonts, px);
        if self.ui.active == id && !self.ui.input.left_down() {
            self.ui.active = 0;
        }
        self.ui.add(style, [0.0, px * 4.0], Item::TextArea { id });
        id
    }
}

/// Builds visual rows from logical LF-delimited lines and a measured fit.
/// Every non-LF byte belongs to exactly one row. A whitespace break includes its terminating whitespace, preserving caret and selection positions. Long words advance by at least one complete scalar when the viewport is narrower than that scalar's measured advance.
fn wrap_ranges(
    text: &str,
    lines: &[usize],
    width: f32,
    mut fit: impl FnMut(&str, f32) -> usize,
) -> Vec<(usize, usize)> {
    let mut rows = Vec::new();

    for (index, &first) in lines.iter().enumerate() {
        let last = lines.get(index + 1)
            .map_or(text.len(), |start| start - 1);
        if first == last {
            rows.push((first, last));
            continue;
        }

        let mut start = first;
        while start < last {
            let rest = &text[start..last];
            let mut count = fit(rest, width).min(rest.len());
            while !rest.is_char_boundary(count) {
                count -= 1;
            }

            if count == rest.len() {
                rows.push((start, last));
                break;
            }
            if count == 0 {
                count = rest.chars().next().unwrap().len_utf8();
            } else if let Some((position, ch)) = rest[..count].char_indices()
                .rev().find(|(_, ch)| ch.is_whitespace())
            {
                count = position + ch.len_utf8();
            }

            rows.push((start, start + count));
            start += count;
        }
    }
    if rows.is_empty() {
        rows.push((0, 0));
    }
    rows
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn previous(text: &str, at: usize) -> usize {
    let mut offset = at.saturating_sub(1);
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn next(text: &str, at: usize) -> usize {
    if at >= text.len() {
        return text.len();
    }
    at + text[at..].chars().next().unwrap().len_utf8()
}

fn word_class(ch: char) -> u8 {
    if ch.is_whitespace() { 0 }
    else if ch.is_alphanumeric() || ch == '_' { 1 }
    else { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wrap(text: &str, columns: usize) -> Vec<(usize, usize)> {
        let mut lines = vec![0];
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                lines.push(index + 1);
            }
        }
        wrap_ranges(text, &lines, columns as f32, |text, width| {
            text.char_indices().nth(width as usize)
                .map_or(text.len(), |(position, _)| position)
        })
    }

    #[test]
    fn word_wrap_preserves_spaces_and_splits_at_word_boundaries() {
        let text = "one two three";
        let rows = test_wrap(text, 7);
        let parts: Vec<&str> = rows.iter().map(|&(first, last)| {
            &text[first..last]
        }).collect();
        assert_eq!(parts, vec!["one ", "two ", "three"]);
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn long_words_wrap_at_complete_UTF8_scalars() {
        let text = "Язык";
        let rows = test_wrap(text, 1);
        assert_eq!(rows, vec![(0, 2), (2, 4), (4, 6), (6, 8)]);
        for (first, last) in rows {
            assert!(text.is_char_boundary(first));
            assert!(text.is_char_boundary(last));
        }
    }

    #[test]
    fn empty_logical_lines_remain_visible_after_wrapping() {
        let text = "one\n\nlast\n";
        assert_eq!(
            test_wrap(text, 20),
            vec![(0, 3), (4, 4), (5, 9), (10, 10)],
        );
    }

    #[test]
    fn wrapping_changes_display_rows_without_changing_document_bytes() {
        let mut editor = TextEditor::new(256, false);
        editor.set_text("one two three").unwrap();
        editor.set_word_wrap(true);
        editor.wrapped = test_wrap(editor.text(), 7);

        assert_eq!(editor.row_count(), 3);
        assert_eq!(editor.line_index(4), 1);
        assert_eq!(editor.line_range(1), 4..8);
        assert_eq!(editor.text(), "one two three");

        editor.set_word_wrap(false);
        assert_eq!(editor.row_count(), 1);
        assert_eq!(editor.line_range(0), 0..13);
    }

    #[test]
    fn scalar_navigation_keeps_utf8_boundaries() {
        let text = "a\u{0416}\u{1F642}";
        assert_eq!(next(text, 1), 3);
        assert_eq!(previous(text, text.len()), 3);
    }

    #[test]
    fn completion_retains_suffix_and_positions_caret_after_the_token() {
        let mut editor = TextEditor::new(256, false);
        editor.set_input("/to ONEX ale").unwrap();
        editor.complete_range(4..8, "9714DE28").unwrap();
        assert_eq!(editor.text(), "/to 9714DE28 ale");
        assert_eq!(editor.input_caret(), 12);

        let scalar = char::from_u32(0x0416).unwrap();
        editor.set_input(&format!("{} @ON tail", scalar)).unwrap();
        editor.complete_range(3..6, "@ONE").unwrap();
        assert_eq!(editor.text(), format!("{} @ONE tail", scalar));
        assert_eq!(editor.input_caret(), 7);
    }

    #[test]
    fn selection_replacement_is_undoable() {
        let mut editor = TextEditor::new(64, false);
        editor.set_text("one\ntwo").unwrap();
        editor.anchor = 0;
        editor.caret = 3;
        editor.insert("first");
        assert_eq!(editor.text(), "first\ntwo");
        editor.undo();
        assert_eq!(editor.text(), "one\ntwo");
        assert_eq!(editor.selection(), 0..3);
        editor.redo();
        assert_eq!(editor.text(), "first\ntwo");
    }

    #[test]
    fn oversize_paste_preserves_document_and_history() {
        let mut editor = TextEditor::new(4, false);
        editor.set_text("abcd").unwrap();
        editor.caret = 4;
        editor.anchor = 4;
        editor.insert("e");
        assert_eq!(editor.text(), "abcd");
        assert!(editor.undo.is_empty());
        assert!(editor.take_error().is_some());
    }

    #[test]
    fn read_only_publication_is_distinct_from_operator_editing() {
        let mut editor = TextEditor::new(64, true);
        editor.set_text("received").unwrap();
        editor.anchor = 0;
        editor.caret = editor.text.len();
        editor.insert("replacement");
        editor.erase(true, false);
        assert_eq!(editor.text(), "received");
    }

    #[test]
    fn submission_is_explicit_and_consumed_once() {
        let mut editor = TextEditor::new(256, false);
        assert!(!editor.enter_submits);
        assert!(!editor.follow_tail);

        editor.set_enter_submits(true);
        editor.set_text("retained draft").unwrap();
        editor.submitted = true;
        assert!(editor.take_submit());
        assert!(!editor.take_submit());
        assert_eq!(editor.text(), "retained draft");
    }

    #[test]
    fn tail_follow_policy_preserves_selection_and_document() {
        let mut editor = TextEditor::new(256, true);
        editor.set_text("one\ntwo").unwrap();
        editor.anchor = 0;
        editor.caret = 3;
        editor.set_follow_tail(true);
        assert_eq!(editor.selection(), 0..3);
        assert_eq!(editor.text(), "one\ntwo");
    }

    #[test]
    fn line_endings_and_history_are_bounded() {
        let mut editor = TextEditor::new(256, false);
        editor.set_text("a\r\nb\rc").unwrap();
        assert_eq!(editor.text(), "a\nb\nc");
        assert_eq!(editor.lines, vec![0, 2, 4]);
        editor.caret = editor.text.len();
        editor.anchor = editor.caret;
        for _ in 0..100 {
            editor.insert("x");
        }
        assert_eq!(editor.undo.len(), HISTORY_ENTRIES);
    }
}