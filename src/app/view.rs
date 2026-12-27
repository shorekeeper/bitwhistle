//! Desktop workspace and configuration controls.
//! Encoder text, prepared PCM and decoder inspection results are independent retained objects. An existing PCM buffer keeps its meaning when a control changes; each generated buffer carries the choices used to construct it.
//! GUI declaration uses the imported widget system. Plot and decoded-text geometry are emitted after layout; popup lists and the custom window edge are emitted into the top layer.

use std::ffi::c_void;
use std::path::PathBuf;

use crate::audio::Audio;
use crate::config::file::parse_rgb;
use super::audio_view::AudioView;
use super::live::LiveReceiver;
use super::exchange::Exchange;
use super::scan::Scan;
use crate::gui::text::TextEditor;
use crate::config::{AppSettings, PhysicalMode, TransportMode};
use crate::core::Result;
use crate::font::{FontId, FontSystem};
use crate::gui::layout::{Align, Style};
use crate::gui::{Frame, TextAlign, Ui, WindowButton};
use crate::render::{DrawList, Rect, RenderStats};

use super::jobs::{CodecChoice, Inspection, Prepared, Reply, Worker};

const WAVEFORM: u32 = 1;

/// File operations are requested by the view, selected by the native shell, and executed by the worker. Cancellation submits no request.
#[derive(Clone, Copy)]
pub enum FileAction {
    OpenPayload,
    SavePayload,
    SaveDecoded,
    SaveWave,
    SaveSignalWave,
    OpenScanImage,
    SaveScanImage,
    SaveScanSource,
    SaveScanCollection,
}

#[derive(Default)]
pub struct WindowActions {
    pub drag: bool,
    pub toggle_maximized: bool,
    pub minimize: bool,
    pub close: bool,
    pub save: bool,
    pub file: Option<FileAction>,
}

pub struct Diagnostics<'a> {
    pub device: &'a str,
    pub present: &'a str,
    pub surface: (u32, u32),
    pub frame_ms: f32,
    /// Successful presentation submissions per second over the latest interval.
    pub presented_fps: f32,
    pub render: RenderStats,
}

/// UI-owned state. Native resources and persistent configuration have separate owners; this object keeps only editable text and completed worker results.
pub struct View {
    /// Native launch identity, copied once.
    caption: String,
    tab: usize,
    encoder_page: usize,
    journal_page: usize,
    settings_page: usize,
    exchange: Exchange,
    sessions: super::session_view::Sessions,
    conversation: super::conversation::Conversation,

    audio: AudioView,
    signal: super::signal_view::SignalView,
    live: LiveReceiver,
    application_journal: super::app_journal::Journal,
    scan: Scan,
    payload: TextEditor,
    decoded: TextEditor,
    payload_widget: u64,
    decoded_widget: u64,
    prepared: Option<Prepared>,
    inspection: Option<Inspection>,
    encoder_status: String,
    decoder_status: String,
    busy: bool,
    accent_text: String,
    /// Renderer fallback reason, copied once after construction. Empty when the configured or preferred backend is active.
    render_note: String,
    /// Backend setting the running renderer was constructed from. A differing selection takes effect at the next launch.
    startup_backend: crate::config::settings::RenderBackend,
    pub notice: String,
}

impl View {
    pub fn new(
        settings: &AppSettings,
        configuration: &std::path::Path,
    ) -> Result<Self> {
        Ok(Self {
            caption: "Bitwhistle".to_string(),
            tab: 0,
            encoder_page: 0,
            journal_page: 0,
            settings_page: 0,
            exchange: Exchange::new()?,
            sessions: super::session_view::Sessions::new(),
            conversation: super::conversation::Conversation::new(
                &settings.terminal, configuration,
            )?,

            audio: AudioView::new(),
            signal: super::signal_view::SignalView::new(settings.signal)?,
            live: LiveReceiver::new()?,
            application_journal: super::app_journal::Journal::new(),
            scan: Scan::new()?,
            payload: TextEditor::new(crate::stream::MAX_MESSAGE_BYTES, false),
            decoded: TextEditor::new(crate::stream::MAX_MESSAGE_BYTES, true),
            payload_widget: 0,
            decoded_widget: 0,
            prepared: None,
            inspection: None,
            encoder_status: crate::i18n::tr("gui.s.f8714ed0dfcc9435c3e8").to_string(),
            decoder_status: crate::i18n::tr("gui.s.f8714ed0dfcc9435c3e8").to_string(),
            busy: false,
            accent_text: format!("#{:06X}", settings.accent_rgb),
            render_note: String::new(),
            startup_backend: settings.render.backend,
            notice: crate::i18n::tr("gui.s.10cb507afd2825465387").to_string(),
        })
    }

    /// Records why automatic backend selection left Vulkan. The text is shown under the backend selector for the whole session; an empty note shows nothing.
    pub fn set_render_note(&mut self, note: &str) {
        self.render_note.clear();
        self.render_note.push_str(note);
    }

    /// Updates the application-drawn title to match its native window title.
    pub fn set_caption(&mut self, caption: &str) {
        self.caption.clear();
        self.caption.push_str(caption);
    }

    /// Refreshes application-owned diagnostic text after catalogue selection.
    /// Operator documents, decoded payloads, device names and image captions remain unchanged. Short retained status messages are translated by GUI rendering from the catalogue's bounded formatted-message identities.
    pub fn relocalize(&mut self) -> Result<()> {
        self.conversation.relocalize()?;
        self.sessions.relocalize()
    }

    /// Controllers borrow current settings before widget declaration. Each active exchange retains its own explicit start-time snapshot.
    pub fn poll(
        &mut self,
        worker: &Worker,
        audio: &Audio,
        settings: &AppSettings,
    ) -> Result<()> {
        self.application_journal.poll()?;
        self.audio.poll_events(audio, &mut self.live)?;
        self.conversation.set_chat(settings.terminal.chat)?;
        self.conversation.tick(&mut self.audio, &mut self.live, audio)?;
        self.scan.tick(
            &mut self.audio, &mut self.live, audio, &mut self.signal,
        )?;
        if !self.scan.managed() && !self.conversation.managed() {
            self.exchange.tick(
                settings, &mut self.audio, &mut self.live, audio,
            )?;
        }
        self.audio.drain_input(
            audio, &mut self.live, &mut self.scan, &mut self.signal,
            &mut self.conversation,
        )?;
        self.live.poll(&mut self.signal)?;
        if let Some(message) = self.conversation.take_received() {
            let text = std::str::from_utf8(&message.payload)
                .map_err(|error| crate::core::Error::data(error.to_string()))?;
            self.decoded.publish_text(text)?;
            self.inspection = None;
        }
        self.signal.poll()?;
        self.sessions.poll(&self.audio, &self.exchange, &self.scan)?;
        if let Some(notice) = self.signal.notice.take() {
            self.notice = notice;
        }
        if let Some(text) = self.live.take_text() {
            self.decoded.publish_text(&text)?;
            self.inspection = None;
            self.notice = crate::i18n::tr("gui.s.a608c4d5a9000ebca0c3").to_string();
        }
        if let Some(notice) = self.audio.notice.take() {
            self.notice = notice;
        }
        while let Some(reply) = worker.poll()? {
            self.busy = false;
            match reply {
                Reply::Generated(Ok(prepared)) => {
                    self.encoder_status = {
                        let __i18n_argument_0 = &(prepared.mode_name());
                        let __i18n_argument_1 = &(prepared.duration_s());
                        let __i18n_argument_2 = &(prepared.payload.len());
                        crate::i18n::format("gui.f.81bd64e227cc5a0cd471", &[
                            format!("{}", __i18n_argument_0 ),
                            format!("{:.3}", __i18n_argument_1 ),
                            format!("{}", __i18n_argument_2 ),
                        ])
                    };
                    self.prepared = Some(prepared);
                    self.inspection = None;
                    if !self.live.running() {
                        self.decoded.set_text("")?;
                    }
                    self.decoder_status = crate::i18n::tr("gui.s.4d5f41a9d9ad52893964").to_string();
                    self.notice = crate::i18n::tr("gui.s.6df72ca68906238cb1e1").to_string();
                }
                Reply::Generated(Err(error)) => {
                    self.encoder_status = error.to_string();
                    self.notice = crate::i18n::tr("gui.s.9c40e53caa1c787c081c").to_string();
                }
                Reply::Inspected(Ok(inspection)) => {
                    self.decoder_status = if inspection.blocks == 0 {
                        {
                            let __i18n_argument_0 = &(inspection.corrected_bytes);
                            crate::i18n::format("gui.f.16ec499bc39bf84351b9", &[
                                format!("{}", __i18n_argument_0 ),
                            ])
                        }
                    } else {
                        {
                            let __i18n_argument_0 = &(inspection.blocks);
                            let __i18n_argument_1 = &(inspection.corrected_bytes);
                            crate::i18n::format("gui.f.cc56756e7189055e14fc", &[
                                format!("{}", __i18n_argument_0 ),
                                format!("{}", __i18n_argument_1 ),
                            ])
                        }
                    };
                    self.decoded.set_text(&inspection.text)?;
                    self.inspection = Some(inspection);
                    self.notice = crate::i18n::tr("gui.s.0a4fc4d79a0e011a83ee").to_string();
                }
                Reply::Inspected(Err(error)) => {
                    self.decoder_status = error.to_string();
                    self.inspection = None;
                    self.decoded.set_text("")?;
                    self.notice = crate::i18n::tr("gui.s.7d517e078b0ec902b9cb").to_string();
                }
                Reply::LoadedText(Ok(text)) => {
                    match self.payload.set_text(&text) {
                        Ok(()) => self.notice = crate::i18n::tr("gui.s.fe981cb361b6b5389f3e").to_string(),
                        Err(error) => self.notice = error.to_string(),
                    }
                }
                Reply::LoadedText(Err(error)) => {
                    self.notice = error.to_string();
                }
                Reply::Saved(Ok(path)) => {
                    self.notice = {
                        let __i18n_argument_0 = &(path.display());
                        crate::i18n::format("gui.f.f1434645ef8730dcd9b5", &[
                            format!("{}", __i18n_argument_0 ),
                        ])
                    };
                }
                Reply::Saved(Err(error)) => {
                    self.notice = error.to_string();
                }
            }
        }
        if !self.scan.managed() && !self.conversation.managed() {
            self.exchange.tick(
                settings, &mut self.audio, &mut self.live, audio,
            )?;
        }
        if let Some(notice) = self.conversation.notice.take() {
            self.notice = notice;
        }
        if let Some(notice) = self.scan.notice.take() {
            self.notice = notice;
        }
        if let Some(notice) = self.exchange.notice.take() {
            self.notice = notice;
        }

        Ok(())
    }

    /// Submits file work as owned requests.
    pub fn file_action(
        &mut self,
        action: FileAction,
        path: PathBuf,
        worker: &Worker,
    ) -> Result<()> {
        if self.busy || self.exchange.managed() {
            return Err(crate::core::Error::data(
                crate::i18n::tr("gui.s.850f766d01b6405f6a54"),
            ));
        }
        match action {
            FileAction::OpenPayload => worker.load_text(path)?,
            FileAction::OpenScanImage => return self.scan.open_file(path),
            FileAction::SaveScanImage => return self.scan.save_file(path),
            FileAction::SaveScanSource => return self.scan.save_source(path),
            FileAction::SaveScanCollection => return self.scan.save_collection(path),
            FileAction::SavePayload => {
                worker.save_text(path, self.payload.text().to_string())?;
            }
            FileAction::SaveDecoded => {
                worker.save_text(path, self.decoded.text().to_string())?;
            }
            FileAction::SaveWave => {
                let prepared = self.prepared.clone()
                    .ok_or_else(|| crate::core::Error::data(crate::i18n::tr("gui.s.dad9cb09de1806bdb6c7")))?;
                worker.save_wave(path, prepared)?;
            }
            FileAction::SaveSignalWave => {
                let samples = self.signal.samples()
                    .ok_or_else(|| crate::core::Error::data("no retained signal PCM"))?;
                worker.save_pcm(path, samples)?;
            }
        }
        self.busy = true;
        self.notice = crate::i18n::tr("gui.s.2a79e211d70a0f83d7c1").to_string();
        Ok(())
    }

    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        worker: &Worker,
        audio: &Audio,
        diagnostics: &Diagnostics<'_>,
        maximized: bool,
        owner: *mut c_void,
    ) -> WindowActions {

        self.payload.set_word_wrap(settings.word_wrap);
        self.decoded.set_word_wrap(settings.word_wrap);
        self.conversation.set_word_wrap(settings.word_wrap);

        let mut actions = WindowActions::default();
        let header = frame.ui.m(settings.appearance.caption_height);
        let gap = frame.ui.m(8.0);
        let text = frame.ui.theme.text;
        let dim = frame.ui.theme.text_dim;
        let fill = frame.ui.theme.panel_header;
        let border = frame.ui.theme.border;

        frame.begin_frame(
            Style::row().height_px(header)
                .padding_xy(frame.ui.m(10.0), 0.0)
                .gap(gap).align(Align::Center),
            fill, border,
        );
        frame.label_styled(
            &self.caption, text, FontId::Ui, TextAlign::Left,
            Style::row().height_px(header),
        );
        // Keep scan stop and restoration controls reachable while it owns audio. During Scan activity, diagnostics remain reachable without hiding cancellation. Other workspaces stay hidden for that duration.
        if self.scan.managed() {
            let mut page = match self.tab {
                4 => 1,
                5 => 2,
                _ => 0,
            };
            frame.tabs(
                "scan.navigation", &mut page,
                &["gui.s.bf470bc056225a782cb5", "gui.s.signal_tab", "gui.s.session_tab"],
            );
            self.tab = match page {
                1 => 4,
                2 => 5,
                _ => 3,
            };
        } else {
            frame.tabs(
                "navigation", &mut self.tab,
                &["gui.s.8c0b018ed35072ba83de", "gui.s.fb98772aadf735aa5762", "gui.s.72d44be1b00f22ebe0bc", "gui.s.bf470bc056225a782cb5", "gui.s.signal_tab", "gui.s.session_tab", "gui.s.dialog_tab"],
            );
        }

        let caption = frame.caption(
            "window.caption", Style::row().grow(1.0).align_self(Align::Stretch),
        );
        actions.drag = caption.drag;
        actions.toggle_maximized = caption.double;

        frame.label_mono(
            if self.busy || self.exchange.managed() { "gui.s.5e371bc5a7dcfca4f3b0" } else { "gui.s.c14ff568322e5e400940" },
            dim, TextAlign::Right,
            Style::row().width_px(frame.ui.m(66.0)).height_px(header),
        );
        actions.minimize =
            frame.window_button("window.minimize", WindowButton::Minimize);
        actions.toggle_maximized |= frame.window_button(
            "window.maximize",
            if maximized { WindowButton::Restore } else { WindowButton::Maximize },
        );
        actions.close = frame.window_button("window.close", WindowButton::Close);
        frame.end();

        frame.begin(
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        if self.tab == 0 {
            self.workspace(frame, settings, worker, audio, &mut actions, owner);
        } else if self.tab == 1 {
            self.settings(frame, settings, audio, &mut actions);
        } else if self.tab == 2 {
            frame.tabs(
                "journal.sources", &mut self.journal_page,
                &["gui.s.journal_receive", "gui.s.journal_application"],
            );
            if self.journal_page == 0 {
                self.live.journal_panel(frame, owner);
            } else {
                self.application_journal.build(frame, owner);
            }
        } else if self.tab == 3 {
            self.scan.build(
                frame, &mut settings.scan, &settings.audio,
                settings.profile, settings.link, &settings.font.ui_path,
                &mut self.audio, &mut self.live, &mut actions,
                self.busy || self.exchange.managed(),
            );
        } else if self.tab == 4 {
            self.scan.diagnostic_stop_control(frame);
            self.signal.build(
                frame, &settings.audio, &mut settings.signal,
                &mut settings.frame_limit, &mut self.audio, audio,
                &mut actions, self.busy,
            );
        } else if self.tab == 5 {
            self.scan.diagnostic_stop_control(frame);
            self.exchange.session_stop_control(frame, &mut self.live);
            self.sessions.build(frame, owner);
        } else {
            self.conversation.build(
                frame, &mut settings.terminal, &settings.audio,
                settings.link, settings.profile,
                &mut self.audio, &mut self.live,
                self.busy || self.exchange.managed() || self.scan.managed(),
                owner,
            );
        }
        frame.end();

        frame.begin_frame(
            Style::row().height_px(frame.ui.m(24.0))
                .padding_xy(frame.ui.m(8.0), 0.0).align(Align::Center),
            frame.ui.theme.panel, border,
        );
        frame.label_dim(&self.notice);
        frame.spacer(1.0);
        frame.label_mono(
            &crate::i18n::format("gui.f.application_fps", &[
                format!("{:.1}", diagnostics.presented_fps),
                format!("{:.2}", diagnostics.frame_ms),
            ]),
            dim, TextAlign::Right,
            Style::row().width_px(frame.ui.m(150.0)),
        );
        frame.label_dim(diagnostics.device);
        frame.end();

        if settings.show_diagnostics {
            frame.ui.set_overlay(vec![
                crate::i18n::tr("gui.s.5897a39afab24510b289").to_string(),
                {
                    let __i18n_argument_0 = &(diagnostics.device);
                    crate::i18n::format("gui.f.6a18a8f1ba6cf780f95e", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(diagnostics.surface.0);
                    let __i18n_argument_1 = &(diagnostics.surface.1);
                    crate::i18n::format("gui.f.ddaeaadbfa6c44747e6d", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(diagnostics.present);
                    crate::i18n::format("gui.f.7d8d194b1634035ed1cc", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(diagnostics.frame_ms);
                    crate::i18n::format("gui.f.a5f457eef6b3a3142141", &[
                        format!("{:.2}", __i18n_argument_0 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(diagnostics.render.draw_calls);
                    let __i18n_argument_1 = &(diagnostics.render.vertices);
                    crate::i18n::format("gui.f.9b60eee81589341e5530", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(diagnostics.render.uploads);
                    let __i18n_argument_1 = &(diagnostics.render.upload_bytes);
                    crate::i18n::format("gui.f.c3762f308b8afdffe19d", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(frame.fonts.cached_glyphs());
                    crate::i18n::format("gui.f.e40d4739794fb61190a9", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                },
                {
                    let __i18n_argument_0 = &(frame.fonts.atlas_used() * 100.0);
                    crate::i18n::format("gui.f.30f6b1e1b62334d6d49e", &[
                        format!("{:.1}", __i18n_argument_0 ),
                    ])
                },
            ]);
        }
        actions
    }

    fn workspace(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        worker: &Worker,
        audio: &Audio,
        actions: &mut WindowActions,
        owner: *mut c_void,
    ) {
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.55882a88c5fea3efaf58",
            Style::column().basis_percent(0.5).grow(1.0).shrink(1.0),
        );
        frame.begin(
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(frame.ui.viewport().w / frame.ui.scale() * 0.5);

        if self.encoder_page != 2 && self.encoder_page != 1 {
            self.conversation.identity_controls(
                frame, &mut settings.terminal,
                self.busy || self.exchange.managed() || self.scan.managed(),
                true,
            );
            if settings.terminal.enabled {
                settings.physical = PhysicalMode::Radio;
                settings.transport = TransportMode::Selective;
                settings.kind = crate::config::MessageKind::Text;
            }
        }

        // Keep the active exchange controls reachable until restoration ends.
        frame.begin_disabled(self.exchange.managed());
        frame.tabs(
            "encoder.tools", &mut self.encoder_page,
            &["gui.s.4e870c5b29f41979e187", "gui.s.7541148c3de566310e68", "gui.s.52a43bdf6cc72f118c09"],
        );
        frame.end_disabled();

        if self.encoder_page == 2 {
            self.warmup_settings(frame, settings, audio);
        } else {
        frame.begin_disabled(self.busy || self.exchange.managed());
        frame.begin_disabled(settings.terminal.enabled);
        frame.enum_combo("gui.s.1430c9cecb32b18fee15", &mut settings.physical);
        frame.end_disabled();
        if settings.physical == PhysicalMode::Radio {
            settings.transport = TransportMode::Selective;
        }
        frame.begin_disabled(settings.physical == PhysicalMode::Radio);
        frame.enum_combo("gui.s.ea94edc6307fce08a64d", &mut settings.transport);
        frame.end_disabled();

        frame.enum_combo("gui.s.9bce9a0d4f2f318ec4ba", &mut settings.profile);
        let mut kind = usize::from(
            settings.kind == crate::config::MessageKind::Command,
        );
        if frame.combo("gui.s.f8abd5c7e33bfbb51315", &mut kind, &["gui.s.873a791f5771fe91c822", "gui.s.27b20334b990d888a179"]) {
            settings.kind = if kind == 1 {
                crate::config::MessageKind::Command
            } else {
                crate::config::MessageKind::Text
            };
        }
        frame.begin(Style::row().gap(gap));
        if frame.button("gui.s.450af76ee0252a6f7db0") {
            actions.file = Some(FileAction::OpenPayload);
        }
        if frame.button("gui.s.4e878322d4906b3488ca") {
            actions.file = Some(FileAction::SavePayload);
        }
        frame.end();

        frame.label_dim("gui.s.a815a4a0fcda0a09580d");
        self.payload_widget = frame.text_area(
            "encoder.document", &mut self.payload,
            Style::column().grow(1.0).shrink(1.0).min_h(frame.ui.m(72.0)),
            owner,
        );
        frame.readout("gui.s.486172f7a2d5d5f3e695", &{
    let __i18n_argument_0 = &(self.payload.text().len());
    crate::i18n::format("gui.f.9c91a03451868bec3521", &[
        format!("{}", __i18n_argument_0 ),
    ])
});
        if self.encoder_page == 1 {
            frame.hint("gui.s.bbd7a7988b9de7d2e25f");
            if frame.button("gui.s.d51ce59eaf40d9887f93") {
                let choice = CodecChoice {
                    physical: settings.physical,
                    transport: settings.transport,
                    profile: settings.profile,
                    kind: settings.kind,
                };
                match worker.generate(choice, self.payload.text().to_string()) {
                    Ok(()) => {
                        self.busy = true;
                        self.encoder_status = crate::i18n::tr("gui.s.8d5b31ee7f33b3ade8df").to_string();
                        self.notice = crate::i18n::tr("gui.s.6fa55931aebfef652d0f").to_string();
                    }
                    Err(error) => self.encoder_status = error.to_string(),
                }
            }
            frame.end_disabled();
            frame.begin_disabled(
                self.busy || self.prepared.is_none() || self.exchange.managed(),
            );
            if frame.button("gui.s.9bd586d2306ef050f7e7") {
                actions.file = Some(FileAction::SaveWave);
            }
            frame.end_disabled();
            frame.readout("gui.s.2017b3c716ed462de92f", &self.encoder_status);
            self.audio.output_controls(
                frame, &settings.audio, audio, self.prepared.as_ref(),
            );
        } else {
            frame.end_disabled();
            if settings.terminal.enabled {
                self.conversation.workspace_controls(
                    frame, &mut settings.terminal, &settings.audio,
                    settings.link, settings.profile, crate::terminal::Kind::Text,
                    self.payload.text().as_bytes(),
                    self.busy || self.exchange.managed() || self.scan.managed(),
                    &mut self.audio, &mut self.live,
                );
            } else {
                self.exchange.controls(
                    frame, settings, self.payload.text(), self.busy,
                    &mut self.audio, &mut self.live,
                );
            }
        }
        }
        frame.end();
        frame.end_panel();

        frame.begin_panel(
            "gui.s.1841d74dc466db5acb06",
            Style::column().basis_percent(0.5).grow(1.0).shrink(1.0),
        );
        frame.begin(
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        if settings.terminal.enabled {
            self.conversation.receiver_controls(
                frame, &settings.terminal, &settings.audio,
                settings.link, settings.profile,
                self.busy || self.exchange.managed() || self.scan.managed(),
                &mut self.audio, &mut self.live,
            );
        } else {
            self.live.controls(frame, settings, &mut self.audio, audio);
        }
            frame.separator();

                frame.readout("gui.s.3db0f3f3b684b046dde5", "gui.s.efac813e565f73da8ef3");
                frame.begin_disabled(
                    self.busy || self.prepared.is_none()
                        || self.live.running() || self.exchange.managed(),
                );
                if frame.button("gui.s.4712018e3c55f3290d6c") {
                    if let Some(prepared) = &self.prepared {
                        match worker.inspect(prepared.clone()) {
                            Ok(()) => {
                                self.busy = true;
                                self.decoder_status = crate::i18n::tr("gui.s.bae922e0bbfe74b743e7").to_string();
                                self.notice = crate::i18n::tr("gui.s.6fa55931aebfef652d0f").to_string();
                            }
                            Err(error) => self.decoder_status = error.to_string(),
                        }
                    }
                }
                frame.end_disabled();

                frame.readout("gui.s.bc1c94cdf34cffe21820", &self.decoder_status);
                frame.begin_disabled(
                    self.busy || self.decoded.text().is_empty() || self.exchange.managed(),
                );
                if frame.button("gui.s.ec0aea54ce7326d327cb") {
                    actions.file = Some(FileAction::SaveDecoded);
                }
                frame.end_disabled();

                self.decoded_widget = frame.text_area(
                    "decoder.document", &mut self.decoded,
                    Style::column().grow(1.0).shrink(1.0).min_h(frame.ui.m(72.0)),
                    owner,
                );

        if let Some(error) = self.payload.take_error().or_else(|| self.decoded.take_error()) {
            self.notice = error;
        }

        frame.end();
        frame.end_panel();
        frame.end();
        frame.begin_panel(
            "gui.s.3b5b703d73adeea32cc5",
            Style::column().height_px(frame.ui.m(148.0)).shrink(1.0),
        );
        frame.combo("gui.s.a0fb95d0a59d45b0f7f4", &mut self.audio.plot, &["gui.s.55b184b9923b816c8b53", "gui.s.e227a39562916091f1d7"]);
        frame.custom(WAVEFORM, Style::column().grow(1.0).shrink(1.0));
        frame.end_panel();
    }

    /// Main-workspace lead-in controls.
    /// Editing is disabled while output or a managed exchange owns its starting settings. Testing is a separate native audio action that plays the wake signal alone.
    fn warmup_settings(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        audio: &Audio,
    ) {
        let gap = frame.ui.m(6.0);
        frame.begin_scroll(
            "encoder.vox",
            Style::column().grow(1.0).shrink(1.0).gap(gap),
        );
        frame.begin_disabled(self.audio.output_locked());

        let config = &mut settings.audio.vox;
        frame.checkbox("gui.s.d04568330c9f038cf0f9", &mut config.enabled);

        let mut signal = config.signal.index();
        if frame.combo(
            "gui.s.dd14700f7318007ed332", &mut signal,
            &crate::config::VoxSignal::LABELS,
        ) {
            config.signal = crate::config::VoxSignal::from_index(signal);
        }

        frame.slider_u32(
            "gui.s.e919338dea44d3f7fcf0", &mut config.duration_ms, 1, 5000, "gui.s.f7041ef34a2f4fb989e2",
        );

        frame.begin_disabled(!config.signal.uses_first());
        frame.slider(
            "gui.s.376a1966ca560781d69e", &mut config.frequency_hz,
            300.0, 2700.0, 1, "gui.s.0897d29a138bd90a8547",
        );
        frame.end_disabled();

        frame.begin_disabled(!config.signal.uses_second());
        frame.slider(
            "gui.s.94e5264a2ab0e5cc0443", &mut config.second_hz,
            300.0, 2700.0, 1, "gui.s.0897d29a138bd90a8547",
        );
        frame.end_disabled();

        frame.slider(
            "gui.s.a9d916f8e08d979e160c", &mut config.level_dbfs,
            -60.0, -3.0, 1, "gui.s.20d20e5a56ee4a9d1460",
        );
        frame.checkbox(
            "gui.s.41cec5308a45e8b7873a", &mut config.follow_output_gain,
        );
        frame.readout("gui.s.f39240fbb44e3b0b621d", &{
    let __i18n_argument_0 = &(crate::audio::vox::effective_level(
                config, settings.audio.output_gain_db,
            ));
    crate::i18n::format("gui.f.741f72e9e588f60c4941", &[
        format!("{:.1}", __i18n_argument_0 ),
    ])
});
        frame.slider_u32("gui.s.23cb12114e31c1977ed9", &mut config.fade_ms, 0, 100, "gui.s.f7041ef34a2f4fb989e2");

        frame.separator();
        frame.checkbox("gui.s.14221df4642e045742c2", &mut config.extra_comb);
        frame.begin_disabled(!config.extra_comb);
        frame.slider_u32(
            "gui.s.14c80ad5f5d0dd56f995", &mut config.comb_ms, 1, 5000, "gui.s.f7041ef34a2f4fb989e2",
        );
        frame.end_disabled();

        frame.checkbox("gui.s.f2ee4e941aaf183d25ab", &mut config.replies);
        frame.checkbox("gui.s.04fc0a55f101ef477aee", &mut config.preview);

        frame.readout("gui.s.1ec681961e2abdc2d959", &{
    let __i18n_argument_0 = &(config.duration_ms + if config.extra_comb { config.comb_ms } else { 0 });
    crate::i18n::format("gui.f.a15ace6a593f79efedce", &[
        format!("{}", __i18n_argument_0 ),
    ])
});
        frame.end_disabled();

        frame.separator();
        self.audio.warmup_test_controls(
            frame, &settings.audio, audio, settings.physical,
        );
        frame.hint("gui.s.6804e9af63f6a31f4061");
        frame.end_scroll();
    }

    fn settings(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        audio: &Audio,
        actions: &mut WindowActions,
    ) {
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        const PAGES: [&str; 3] = [
            "gui.s.71e035b669c43579e3ac", "gui.s.settings_nav_audio", "gui.s.settings_nav_display",
        ];

        // Side menu. Its width is fixed at 190 logical units, so the page beside it keeps its position across languages. Save sits here because it applies to every page.
        let (panel, border) = (frame.ui.theme.panel, frame.ui.theme.border);
        frame.begin_frame(
            Style::column().width_px(frame.ui.m(190.0)).shrink(0.0).padding(gap).gap(gap),
            panel, border,
        );
        frame.side_tabs("settings.pages", &mut self.settings_page, &PAGES);
        frame.spacer(1.0);
        frame.begin_disabled(self.exchange.managed());
        actions.save |= frame.button("gui.s.ef27633219f4db233774");
        frame.end_disabled();
        frame.end();

        // Rows are capped at 720 logical units, which keeps each value near its caption on a wide window. The field width handed to the rows is 12 units narrower than the column to cover the card padding.
        let logical = (frame.ui.viewport().w / frame.ui.scale() - 190.0 - 24.0).clamp(240.0, 720.0);
        frame.begin_scroll("settings.page", Style::column().grow(1.0).shrink(1.0).padding(gap));
        frame.ui.set_panel_width(logical - 12.0);
        frame.begin(Style::column().max_w(frame.ui.m(logical)).gap(gap));

        let page = self.settings_page.min(PAGES.len() - 1);
        frame.heading(PAGES[page]);
        match page {
            0 => self.interface_settings(frame, settings),
            1 => {
                self.audio.settings(frame, settings, audio);
                self.exchange.settings(frame, &mut settings.link);
            }
            _ => Self::display_settings(frame, settings, &self.render_note, self.startup_backend),
        }

        frame.end();
        frame.end_scroll();
        frame.end();
    }

    /// Interface page: appearance, animation and input cards.
    /// Every value here is copied into the theme at the start of the next frame. The accent field commits on enter after parsing a complete #RRGGBB value.
    fn interface_settings(&mut self, frame: &mut Frame<'_>, settings: &mut AppSettings) {
        frame.begin_card("gui.s.settings_group_appearance");
        frame.checkbox("gui.s.interface_word_wrap", &mut settings.word_wrap);
        let mut language = settings.language.index();
        if frame.combo(
            "gui.s.bf1eed9f4d9381ecafa1", &mut language,
            &["language.en_US", "language.ru_RU"],
        ) {
            settings.language = crate::i18n::Language::from_index(language);
        }
        frame.slider("gui.s.cd9be658f484fef573af", &mut settings.ui_scale, 0.5, 4.0, 2, "gui.s.b9cc050815a801453ced");
        frame.slider("gui.s.c0dff03af048420914b5", &mut settings.ui_font_px, 8.0, 48.0, 0, "gui.s.200b64b5518d97c29a80");
        if frame.text_submit(crate::i18n::tr("gui.s.3a8e83fec47d514151df"), &mut self.accent_text) {
            match parse_rgb(&self.accent_text) {
                Some(rgb) => settings.accent_rgb = rgb,
                None => self.notice = crate::i18n::tr("gui.s.ce4ea28014e459309da2").to_string(),
            }
        }

        frame.enum_combo("gui.s.641ad46a3724c7369ba9", &mut settings.appearance.tab_style);
        frame.slider("gui.s.8883dacf27ca8b580453", &mut settings.appearance.row_height, 14.0, 64.0, 0, "gui.s.200b64b5518d97c29a80");
        frame.slider("gui.s.c82a3ce3118e56ca7778", &mut settings.appearance.gap, 0.0, 32.0, 0, "gui.s.200b64b5518d97c29a80");
        frame.end_card();

        frame.begin_card("gui.s.settings_group_animation");
        frame.toggle("gui.s.57379419a940c67d0ae1", &mut settings.appearance.animate);
        frame.slider(
            "gui.s.2afd6d838ca3a85a6451", &mut settings.appearance.anim_ms, 1.0, 1000.0, 0, "gui.s.f7041ef34a2f4fb989e2",
        );
        frame.enum_combo("gui.s.d69de0b9b12b8e9d40a2", &mut settings.appearance.anim_curve);
        frame.end_card();

        frame.begin_card("gui.s.settings_group_input");
        frame.toggle("gui.s.6fc393085f5ef68c7426", &mut settings.appearance.keyboard_focus);
        frame.toggle("gui.s.b52af6569c15346520f8", &mut settings.appearance.focus_ring);
        frame.toggle("gui.s.b9ca40a57dc528770dde", &mut settings.appearance.accent_hover);
        frame.toggle("gui.s.ebdf5ed4c144a8de2397", &mut settings.appearance.numeric_entry);
        frame.end_card();
    }

    /// Display page: presentation, startup and font cards.
    /// Presentation values apply while the application runs; a changed present mode or vsync policy recreates the swapchain. The startup and font cards hold values consumed once during renderer and font construction, so an edit there takes effect on the next launch.
    fn display_settings(
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        render_note: &str,
        startup_backend: crate::config::settings::RenderBackend,
    ) {
        frame.begin_card("gui.s.settings_group_presentation");
        frame.enum_combo("gui.s.1390a2c53f3622898d48", &mut settings.render.present_mode);
        frame.toggle("gui.s.c005850b0655c600e078", &mut settings.render.vsync);
        frame.hint("gui.s.3e16f66b041a635f9328");
        frame.slider_u32("gui.s.5116a9536c693499e97e", &mut settings.frame_limit, 0, 240, "gui.s.e6b895af6e27815eef26");
        frame.toggle("gui.s.33d1118d1e9a937a74b1", &mut settings.show_diagnostics);
        frame.end_card();

        frame.begin_card("gui.s.settings_group_startup");
        frame.hint("gui.s.bd657dbc7c31effd955c");
        // Read once during renderer construction, like the rest of this card. The fallback reason is runtime text and passes through the catalogue unchanged.
        use crate::config::settings::RenderBackend;
        let mut backend = settings.render.backend.index();
        if frame.combo("gui.s.render_backend", &mut backend, &RenderBackend::LABELS) {
            settings.render.backend = RenderBackend::from_index(backend);
        }
        frame.hint("gui.s.render_backend_hint");
        if settings.render.backend != startup_backend {
            frame.hint("gui.s.render_backend_restart");
        }
        if !render_note.is_empty() {
            frame.hint(render_note);
        }
        frame.toggle("gui.s.c18a5c38093ee0a231e9", &mut settings.render.validation);
        frame.text_edit(crate::i18n::tr("gui.s.6803cd79ae850d61c067"), &mut settings.render.device_name);
        frame.slider_u32(
            "gui.s.0255f111e6976f0ec0fe", &mut settings.render.frames_in_flight, 1, 4, "",
        );
        let log_path = crate::core::log::path().map(|path| path.display().to_string())
            .unwrap_or_else(|| crate::i18n::tr("gui.s.log_stderr").to_string());
        frame.readout("gui.s.log_file", &log_path);
        frame.end_card();

        frame.begin_card("gui.s.settings_group_fonts");
        frame.text_edit(crate::i18n::tr("gui.s.7cacd4be65b3e2f79c08"), &mut settings.font.ui_path);
        frame.text_edit(crate::i18n::tr("gui.s.a17966c3e573e553c00d"), &mut settings.font.mono_path);
        frame.slider_u32("gui.s.22bad9990debaefc2b59", &mut settings.font.atlas_size, 256, 4096, "gui.s.200b64b5518d97c29a80");
        frame.slider("gui.s.6a52ea8763800384618a", &mut settings.font.gamma, 0.5, 3.0, 2, "");
        frame.end_card();
    }

    /// Publishes dirty thumbnail textures before draw-list construction.
    pub fn upload_images(&mut self, renderer: &mut crate::render::Renderer) -> Result<()> {
        self.signal.upload(renderer)?;
        self.scan.upload(renderer)
    }

    pub fn draw_overlays(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        self.conversation.draw_commands(ui, fonts, list);
    }

    pub fn draw_data(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        self.scan.draw(ui, list);
        self.live.draw_journal(ui, fonts, list);
        self.application_journal.draw(ui, fonts, list);
        self.signal.draw(ui, fonts, list);
        self.sessions.draw(ui, fonts, list);
        self.conversation.draw(ui, fonts, list);
        if let Some(rect) = ui.custom_rect(WAVEFORM) {
            self.draw_waveform(ui, fonts, list, rect);
        }
        self.payload.draw(
            ui, fonts, list, ui.widget_rect(self.payload_widget),
            ui.widget_focused(self.payload_widget), ui.text_px(), ui.frame_time(),
        );
        self.decoded.draw(
            ui, fonts, list, ui.widget_rect(self.decoded_widget),
            ui.widget_focused(self.decoded_widget), ui.text_px(), ui.frame_time(),
        );
    }

    fn draw_waveform(
        &self,
        ui: &Ui,
        fonts: &mut FontSystem,
        list: &mut DrawList,
        rect: Rect,
    ) {
        if rect.w < 32.0 || rect.h < 32.0 {
            return;
        }
        list.fill_rect(rect, ui.theme.data_background);
        list.push_clip(rect);
        let plot = Rect::new(
            rect.x + ui.m(10.0), rect.y + ui.m(10.0),
            (rect.w - ui.m(20.0)).max(0.0),
            (rect.h - ui.m(32.0)).max(0.0),
        );
        let center = plot.y + plot.h * 0.5;
        list.hline(plot.x, plot.right(), center, 1.0, ui.theme.grid_major);

        if self.audio.plot == 1 {
            self.audio.draw_input(fonts, list, plot, ui);
            list.pop_clip();
            return;
        }

        if let Some(prepared) = &self.prepared {
            let count = prepared.envelope.len();
            for (index, &[low, high]) in prepared.envelope.iter().enumerate() {
                let x = plot.x + plot.w * index as f32 / count.max(1) as f32;
                list.vline(
                    x, center - high * plot.h * 0.48,
                    center - low * plot.h * 0.48, 1.0, ui.theme.accent,
                );
            }
            let caption = {
                let __i18n_argument_0 = &(prepared.mode_name());
                let __i18n_argument_1 = &(prepared.duration_s());
                crate::i18n::format("gui.f.85a5ea7f557fee28303e", &[
                    format!("{}", __i18n_argument_0 ),
                    format!("{:.3}", __i18n_argument_1 ),
                ])
            };
            fonts.draw_text(
                list, plot.x, rect.bottom() - ui.m(7.0), &caption,
                FontId::Mono, ui.m(11.0), ui.theme.text_dim,
            );
        }
        list.pop_clip();
    }
}

