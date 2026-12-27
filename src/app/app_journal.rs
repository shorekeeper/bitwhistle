//! Read-only application-log workspace with bounded, nonblocking publication.
//! The core logger retains recent lines independently of file output. This view polls that memory tail at most five times per second, including while its tab is hidden. It reads memory only.
//! The document retains the latest 128 physical lines. Logger lines are bounded to 500 UTF-8 bytes, so separators plus text fit the editor's 65536-byte limit. Older lines leave this display and remain in the session file.
//! Clear view discards this owner's history and advances its publication cursor. The shared logger tail, session file and reception stay as they are. New application records appear after that cursor on subsequent polls.
//! TextEditor provides selection, scrolling and clipboard copy. Publication retains the viewport according to the editor's existing document rules; the viewport holds while an operator selects text.
//! Log values retain the wording recorded at publication. Selecting another GUI language changes controls; recorded lines keep their wording.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::core::{log, Result};
use crate::font::FontSystem;
use crate::gui::layout::Style;
use crate::gui::text::TextEditor;
use crate::gui::{Frame, Ui};
use crate::render::DrawList;

const RETAINED_LINES: usize = 128;
const POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) struct Journal {
    cursor: u64,
    next_poll: Instant,
    lines: VecDeque<String>,
    document: TextEditor,
    widget: u64,
}

impl Journal {
    pub fn new() -> Self {
        Self {
            cursor: 0,
            next_poll: Instant::now(),
            lines: VecDeque::with_capacity(RETAINED_LINES),
            document: TextEditor::new(65536, true),
            widget: 0,
        }
    }

    /// Reads a bounded memory snapshot and returns immediately.
    /// An initial cursor of zero includes the logger's retained startup tail. Evicted older tail entries are simply absent.
    pub fn poll(&mut self) -> Result<()> {
        let now = Instant::now();
        if now < self.next_poll {
            return Ok(());
        }
        self.next_poll = now + POLL_INTERVAL;

        let snapshot = log::recent(self.cursor);
        self.cursor = snapshot.cursor;
        if snapshot.lines.is_empty() {
            return Ok(());
        }

        for line in snapshot.lines {
            if self.lines.len() == RETAINED_LINES {
                self.lines.pop_front();
            }
            self.lines.push_back(line);
        }

        let mut text = String::with_capacity(
            self.lines.iter().map(String::len).sum::<usize>() + self.lines.len(),
        );
        for (index, line) in self.lines.iter().enumerate() {
            if index != 0 {
                text.push('\n');
            }
            text.push_str(line);
        }
        self.document.publish_text(&text)
    }

    fn clear(&mut self) {
        self.cursor = log::position();
        self.lines.clear();
        self.document.set_text("")
            .expect("an empty journal document fits its byte limit");
        self.next_poll = Instant::now();
    }

    pub fn build(&mut self, frame: &mut Frame<'_>, owner: *mut std::ffi::c_void) {
        let gap = frame.ui.m(8.0);
        frame.begin_panel(
            "gui.s.application_journal",
            Style::column().grow(1.0).shrink(1.0),
        );
        frame.begin(
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );

        frame.begin(Style::row().gap(gap).wrap());
        if frame.button("gui.s.clear_log_view") {
            self.clear();
        }
        frame.readout(
            "gui.s.log_view_lines",
            &format!("{} / {}", self.lines.len(), RETAINED_LINES),
        );
        frame.end();

        let path = log::path().map(|path| path.display().to_string())
            .unwrap_or_else(|| crate::i18n::tr("gui.s.log_stderr").to_string());
        frame.readout("gui.s.log_file", &path);

        self.widget = frame.text_area(
            "journal.application.document",
            &mut self.document,
            Style::column().grow(1.0).shrink(1.0),
            owner,
        );

        frame.end();
        frame.end_panel();
    }

    pub fn draw(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        self.document.draw(
            ui, fonts, list,
            ui.widget_rect(self.widget),
            ui.widget_focused(self.widget),
            ui.text_px(),
            ui.frame_time(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_display_history_fits_the_document_limit() {
        let bytes = RETAINED_LINES * 500 + RETAINED_LINES - 1;
        assert!(bytes <= 65536);
    }

    #[test]
    fn an_empty_view_has_no_native_or_file_resource() {
        let journal = Journal::new();
        assert_eq!(journal.cursor, 0);
        assert!(journal.lines.is_empty());
        assert_eq!(journal.document.text(), "");
        assert_eq!(journal.widget, 0);
    }
}