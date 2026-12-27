//! Unified window-thread observation of audio and half-duplex controllers.
//! AudioView, Exchange and Scan retain their existing resource and command ownership. This workspace receives immutable state snapshots; observation is read-only. Explicit stop controls are declared by the original controller owners.
//! Snapshots are refreshed at most ten times per second. ACK deadlines and turnaround targets remain Instant values owned by their controllers. The display subtracts current time from them.
//! Progress has controller-specific units. Exchange counts acknowledged payload bytes. Scan transmission counts completed route entries; reception counts retained usable luma pixels. Native playback reports completion through the selected audio backend.
//! A transition records the time at which the window thread observed a changed stage or transmission identity. Its resolution is the 100 ms polling interval. Brief stages occurring entirely between polls may not appear on the timeline.
//! Three lanes distinguish native audio, acknowledged transport and Scan. A transmission counter distinguishes repeated bursts within the same stage. Scan contributes one record per stage or route entry.
//! History contains at most 96 transitions. A read-only document provides selection, scrolling and clipboard copy. Each line is limited to 512 UTF-8 bytes before publication, preserving the editor's 65536-byte bound. Timeline geometry reads that same retained history.
//! Clearing removes only this workspace's transition history. Receive documents, pictures, acknowledgments, audio state and the session file are kept. A language change rebuilds display text from retained stage keys; recorded diagnostic details retain their original evidence when not re-localizable.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use crate::core::Result;
use crate::font::{FontId, FontSystem};
use crate::gui::layout::Style;
use crate::gui::text::TextEditor;
use crate::gui::{Frame, Ui};
use crate::render::{Color, DrawList, Rect};

use super::audio_view::AudioView;
use super::exchange::Exchange;
use super::scan::Scan;

const HISTORY: usize = 96;
const LINE_BYTES: usize = 512;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const TIMELINE: u32 = 3301;

const LANES: [&str; 3] = [
    "gui.s.session_audio",
    "gui.s.session_transfer",
    "gui.s.session_scan",
];

/// Complete display snapshot of owned values.
/// marker changes only for an independently identified native session or transmission route entry. deadline is an existing controller target. progress pairs contain completed units and total units, with a separate resource key naming those units.
pub(super) struct State {
    pub stage: &'static str,
    pub marker: u64,
    pub active: bool,
    pub detail: String,
    pub counters: String,
    pub progress: Option<(u64, u64)>,
    pub progress_label: &'static str,
    pub deadline: Option<Instant>,
}

impl State {
    fn empty() -> Self {
        Self {
            stage: "gui.s.session_idle",
            marker: 0,
            active: false,
            detail: String::new(),
            counters: String::new(),
            progress: None,
            progress_label: "gui.s.session_progress",
            deadline: None,
        }
    }
}

struct Transition {
    at: Instant,
    lane: usize,
    stage: &'static str,
    marker: u64,
    active: bool,
    detail: String,
}

pub(super) struct Sessions {
    states: [State; 3],
    signatures: [Option<(&'static str, u64, bool)>; 3],
    history: VecDeque<Transition>,
    epoch: Instant,
    next_poll: Instant,
    seconds: u32,
    document: TextEditor,
    widget: u64,
}

impl Sessions {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            states: [State::empty(), State::empty(), State::empty()],
            signatures: [None; 3],
            history: VecDeque::with_capacity(HISTORY),
            epoch: now,
            next_poll: now,
            seconds: 60,
            document: TextEditor::new(65536, true),
            widget: 0,
        }
    }

    /// Samples the original owners after their ordinary event processing. This is a read of window-thread state.
    pub fn poll(
        &mut self,
        audio: &AudioView,
        exchange: &Exchange,
        scan: &Scan,
    ) -> Result<()> {
        let now = Instant::now();
        if now < self.next_poll {
            return Ok(());
        }
        self.next_poll = now + POLL_INTERVAL;
        self.observe(now, [
            audio.session_state(),
            exchange.session_state(),
            scan.session_state(),
        ])
    }

    fn observe(&mut self, now: Instant, states: [State; 3]) -> Result<()> {
        let mut changed = false;
        for (lane, state) in states.iter().enumerate() {
            let signature = (state.stage, state.marker, state.active);
            if self.signatures[lane] != Some(signature) {
                self.signatures[lane] = Some(signature);
                if self.history.len() == HISTORY {
                    self.history.pop_front();
                }
                self.history.push_back(Transition {
                    at: now,
                    lane,
                    stage: state.stage,
                    marker: state.marker,
                    active: state.active,
                    detail: state.detail.clone(),
                });
                changed = true;
            }
        }
        self.states = states;
        if changed {
            self.rebuild()?;
        }
        Ok(())
    }

    fn rebuild(&mut self) -> Result<()> {
        let mut text = String::new();
        for transition in &self.history {
            let seconds = transition.at.saturating_duration_since(self.epoch)
                .as_secs_f64();
            let detail = crate::i18n::display(&transition.detail);
            let mut line = crate::i18n::format("gui.f.session_event", &[
                format!("{:.3}", seconds),
                crate::i18n::tr(LANES[transition.lane]).to_string(),
                crate::i18n::tr(transition.stage).to_string(),
                transition.marker.to_string(),
                detail,
            ]);
            if line.len() > LINE_BYTES {
                let mut end = LINE_BYTES;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
        self.document.publish_text(&text)
    }

    pub fn relocalize(&mut self) -> Result<()> {
        self.rebuild()
    }

    fn clear(&mut self) {
        self.history.clear();
        self.signatures = [None; 3];
        self.epoch = Instant::now();
        self.document.set_text("")
            .expect("empty transition document fits its byte limit");
        self.next_poll = Instant::now();
    }

    pub fn build(&mut self, frame: &mut Frame<'_>, owner: *mut c_void) {
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.session_states",
            Style::column().width_px(frame.ui.m(340.0)).shrink(0.0),
        );
        frame.begin_scroll(
            "session.states",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(340.0);

        for (lane, state) in self.states.iter().enumerate() {
            frame.label(LANES[lane]);
            frame.readout(
                "gui.s.session_stage",
                crate::i18n::tr(state.stage),
            );
            if !state.detail.is_empty() {
                frame.label_dim(&crate::i18n::display(&state.detail));
            }
            if let Some((completed, total)) = state.progress {
                frame.readout(
                    state.progress_label,
                    &format!("{} / {}", completed, total),
                );
            }
            if let Some(deadline) = state.deadline {
                let remaining = deadline.saturating_duration_since(Instant::now())
                    .as_secs_f64();
                frame.readout(
                    "gui.s.session_remaining",
                    &crate::i18n::format("gui.f.session_seconds", &[
                        format!("{:.1}", remaining),
                    ]),
                );
            }
            if !state.counters.is_empty() {
                frame.label_dim(&crate::i18n::display(&state.counters));
            }
            frame.separator();
        }

        frame.hint("gui.s.session_progress_hint");
        frame.end_scroll();
        frame.end_panel();

        frame.begin(Style::column().grow(1.0).shrink(1.0).gap(gap));
        frame.begin_panel(
            "gui.s.session_timeline",
            Style::column().height_px(frame.ui.m(210.0)).shrink(1.0),
        );
        frame.begin(Style::row().gap(gap));
        frame.slider_u32(
            "gui.s.session_window", &mut self.seconds, 15, 300, "s",
        );
        if frame.button("gui.s.session_clear") {
            self.clear();
        }
        frame.end();
        frame.custom(
            TIMELINE,
            Style::column().grow(1.0).shrink(1.0),
        );
        frame.end_panel();

        frame.begin_panel(
            "gui.s.session_transitions",
            Style::column().grow(1.0).shrink(1.0),
        );
        self.widget = frame.text_area(
            "session.transitions.document",
            &mut self.document,
            Style::column().grow(1.0).shrink(1.0),
            owner,
        );
        frame.end_panel();
        frame.end();
        frame.end();
    }

    pub fn draw(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        self.document.draw(
            ui, fonts, list,
            ui.widget_rect(self.widget),
            ui.widget_focused(self.widget),
            ui.text_px(),
            ui.frame_time(),
        );

        let Some(rect) = ui.custom_rect(TIMELINE) else {
            return;
        };
        list.fill_rect(rect, ui.theme.data_background);
        let plot = Rect::new(
            rect.x + ui.m(105.0),
            rect.y + ui.m(8.0),
            (rect.w - ui.m(115.0)).max(0.0),
            (rect.h - ui.m(28.0)).max(0.0),
        );
        if plot.is_empty() {
            return;
        }

        let now = Instant::now();
        let window = self.seconds as f64;
        let x_at = |time: Instant| {
            let age = now.saturating_duration_since(time).as_secs_f64();
            plot.right() - plot.w * (age / window) as f32
        };
        let row_height = plot.h / 3.0;

        list.push_clip(rect);
        for (lane, label) in LANES.iter().enumerate() {
            let top = plot.y + lane as f32 * row_height;
            let baseline = top + row_height * 0.5 + ui.m(4.0);
            fonts.draw_text(
                list, rect.x + ui.m(5.0), baseline,
                crate::i18n::tr(label),
                FontId::Ui, ui.m(11.0), ui.theme.text_dim,
            );
            list.hline(
                plot.x, plot.right(), top + row_height,
                1.0, ui.theme.grid_major,
            );
        }

        list.push_clip(plot);
        for (index, transition) in self.history.iter().enumerate() {
            let next = self.history.iter().skip(index + 1)
                .find(|next| next.lane == transition.lane)
                .map_or(now, |next| next.at);
            let left = x_at(transition.at).max(plot.x);
            let right = x_at(next).min(plot.right());
            if right <= left {
                continue;
            }

            let top = plot.y + transition.lane as f32 * row_height + ui.m(4.0);
            let height = (row_height - ui.m(8.0)).max(0.0);
            let color = if transition.active {
                match transition.lane {
                    0 => Color::rgb(80, 155, 225),
                    1 => Color::rgb(65, 195, 150),
                    _ => Color::rgb(220, 170, 65),
                }
            } else {
                ui.theme.border_strong
            };
            list.fill_rect(
                Rect::new(left, top, right - left, height),
                color.with_alpha(0.22),
            );
            list.vline(left, top, top + height, 1.0, color);
        }
        list.pop_clip();

        let caption = crate::i18n::format("gui.f.session_axis", &[
            self.seconds.to_string(),
        ]);
        fonts.draw_text(
            list, plot.x, plot.bottom() + ui.m(17.0), &caption,
            FontId::Mono, ui.m(10.0), ui.theme.text_dim,
        );
        list.pop_clip();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(stage: &'static str, marker: u64) -> State {
        State {
            stage, marker, active: true,
            detail: String::new(),
            counters: String::new(),
            progress: None,
            progress_label: "gui.s.session_progress",
            deadline: None,
        }
    }

    #[test]
    fn unchanged_controller_stages_do_not_grow_transition_history() {
        let mut view = Sessions::new();
        let now = Instant::now();
        for _ in 0..10 {
            view.observe(now, [
                state("gui.s.session_audio_playing", 1),
                state("gui.s.session_wait_ack", 1),
                state("gui.s.session_receiving", 1),
            ]).unwrap();
        }
        assert_eq!(view.history.len(), 3);
    }

    #[test]
    fn transmission_identity_changes_are_retained_with_a_bounded_history() {
        let mut view = Sessions::new();
        let now = Instant::now();
        for marker in 0..200 {
            view.observe(now, [
                state("gui.s.session_audio_playing", marker),
                State::empty(),
                State::empty(),
            ]).unwrap();
        }
        assert_eq!(view.history.len(), HISTORY);
        assert_eq!(view.history.back().unwrap().marker, 199);
        assert!(view.document.text().len() <= 65536);
    }

    #[test]
    fn clearing_has_no_controller_or_native_resource_side_effect() {
        let mut view = Sessions::new();
        view.observe(Instant::now(), [
            State::empty(), State::empty(), State::empty(),
        ]).unwrap();
        view.clear();
        assert!(view.history.is_empty());
        assert_eq!(view.document.text(), "");
        assert!(view.signatures.iter().all(Option::is_none));
    }
}