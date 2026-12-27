//! Audio controls and bounded input visualization.
//! Device lists contain the native default mapper followed by enumerated devices. Persisted selection includes both name and index so duplicate truncated WinMM names remain distinguishable.
//! Input and output commands are asynchronous. Pending flags prevent another command for the same stream before the owner reports its result. Gain and device settings are frozen in each start request; controls are disabled while their affected streams are active.
//! The input plot displays only the latest complete PCM block. Each block replaces the previous one. Counters expose missing application blocks, and source session identifiers reject stale blocks left over from a previous stream. Output meters describe the entire scaled playback buffer.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::audio::{Audio, DeviceInfo, Event, Level, Operation};
use crate::config::{AppSettings, AudioSettings};
use crate::core::Result;
use crate::font::{FontId, FontSystem};

use crate::gui::Frame;
use crate::render::{DrawList, Rect};

use super::jobs::Prepared;
use super::live::LiveReceiver;

/// Stream transition notifications after AudioView has updated its state. The exchange controller consumes these before forwarding captured PCM.
pub enum Signal {
    InputStarted,
    InputStopped,
    OutputStarted,
    OutputStopped { completed: bool },
    Failed { operation: Operation, message: String },
}

pub struct AudioView {
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    scanning: bool,
    input_active: bool,
    input_pending: bool,
    output_active: bool,
    output_pending: bool,
    session: u64,
    next_sequence: u64,
    missing: u64,
    dropped: u64,
    input_level: Level,
    output_level: Level,
    raw_rails: u32,
    raw_level: Level,
    input_status: String,
    output_status: String,
    pub notice: Option<String>,
    managed: bool,
    signals: VecDeque<Signal>,
    scope: Vec<[f32; 2]>,
    /// Zero is generated PCM; one is the latest input block.
    pub plot: usize,
}

impl AudioView {
    pub fn new() -> Self {
        Self {
            inputs: Vec::new(),
            outputs: Vec::new(),
            scanning: true,
            input_active: false,
            input_pending: false,
            output_active: false,
            output_pending: false,
            session: 0,
            next_sequence: 0,
            missing: 0,
            dropped: 0,
            input_level: Level::default(),
            output_level: Level::default(),
            raw_rails: 0,
            raw_level: Level::default(),
            input_status: crate::i18n::tr("gui.s.8f2dfd146c05bd58657c").to_string(),
            output_status: crate::i18n::tr("gui.s.f8714ed0dfcc9435c3e8").to_string(),
            notice: None,
            managed: false,
            signals: VecDeque::with_capacity(16),
            scope: Vec::with_capacity(512),
            plot: 0,
        }
    }

    pub fn poll_events(&mut self, audio: &Audio, receiver: &mut LiveReceiver) -> Result<()> {
        while let Some(event) = audio.event()? {
            match event {
                Event::Devices(devices) => {
                    self.inputs = devices.inputs;
                    self.outputs = devices.outputs;
                    self.scanning = false;
                    self.notice = Some(crate::i18n::tr("gui.s.73053f2532309e106e1b").to_string());
                }
                Event::InputStarted { session, name } => {
                    self.session = session;
                    self.next_sequence = 0;
                    self.missing = 0;
                    self.dropped = 0;
                    self.scope.clear();
                    self.input_level = Level::default();
                    self.raw_rails = 0;
                    self.raw_level = Level::default();
                    self.input_active = true;
                    self.input_pending = false;
                    self.input_status = display_name(&name);
                    self.plot = 1;
                    self.signals.push_back(Signal::InputStarted);
                }
                Event::InputStopped => {
                    receiver.source_closed(crate::i18n::tr("gui.s.787656bca2e4f06f2a9f"));
                    self.input_active = false;
                    self.input_pending = false;
                    self.input_status = crate::i18n::tr("gui.s.8f2dfd146c05bd58657c").to_string();
                    self.session = 0;
                    self.signals.push_back(Signal::InputStopped);
                }
                Event::OutputStarted { name, level, warmup_ms } => {
                    self.signals.push_back(Signal::OutputStarted);
                    self.output_active = true;
                    self.output_pending = false;
                    self.output_status = if warmup_ms == 0 {
                        {
                            let __i18n_argument_0 = &(display_name(&name));
                            crate::i18n::format("gui.f.3796ee037db1d90c755c", &[
                                format!("{}", __i18n_argument_0 ),
                            ])
                        }
                    } else {
                        {
                            let __i18n_argument_0 = &(display_name(&name));
                            let __i18n_argument_1 = &(warmup_ms);
                            crate::i18n::format("gui.f.baf02103241a56f1f915", &[
                                format!("{}", __i18n_argument_0 ),
                                format!("{}", __i18n_argument_1 ),
                            ])
                        }
                    };
                    self.output_level = level;
                }
                Event::OutputStopped { completed } => {
                    self.signals.push_back(Signal::OutputStopped { completed });
                    self.output_active = false;
                    self.output_pending = false;
                    self.output_status = if completed {
                        crate::i18n::tr("gui.s.ddb4a9564a3e51ccc4ec").to_string()
                    } else {
                        crate::i18n::tr("gui.s.dec83dafdbea5b90bb77").to_string()
                    };
                }
                Event::Failed { operation, message } => {
                    self.signals.push_back(Signal::Failed {
                        operation, message: message.clone(),
                    });
                    match operation {
                        Operation::Input => {
                            receiver.source_closed(crate::i18n::tr("gui.s.4e3565140d39286af927"));
                            self.input_pending = false;
                            self.input_active = false;
                            self.session = 0;
                            self.input_status = message.clone();
                        }
                        Operation::Output => {
                            self.output_pending = false;
                            self.output_active = false;
                            self.output_status = message.clone();
                        }
                        Operation::Devices => self.scanning = false,
                    }
                    self.notice = Some(message);
                }
            }
        }

        Ok(())
    }

    pub fn drain_input(
        &mut self,
        audio: &Audio,
        receiver: &mut LiveReceiver,
        scan: &mut super::scan::Scan,
        signal: &mut super::signal_view::SignalView,
        conversation: &mut super::conversation::Conversation,
    ) -> Result<()> {
        // The upstream channel is bounded; draining it is a nonblocking memory operation.
        while let Some(chunk) = audio.chunk()? {
            if !self.input_active || chunk.session != self.session {
                continue;
            }
            self.missing = self.missing.saturating_add(
                chunk.sequence.saturating_sub(self.next_sequence),
            );
            self.next_sequence = chunk.sequence.saturating_add(1);
            self.dropped = chunk.dropped;
            self.input_level = chunk.level;
            self.raw_rails = chunk.raw_rail_samples;
            self.raw_level = chunk.raw_level;
            self.scope.clear();

            for bucket in chunk.samples.chunks(4) {
                let mut low = 1.0f32;
                let mut high = -1.0f32;
                for &sample in bucket {
                    let value = sample as f32 / 32768.0;
                    low = low.min(value);
                    high = high.max(value);
                }
                self.scope.push([low, high]);
            }
            signal.feed(&chunk)?;
            scan.feed(&chunk)?;
            conversation.feed(&chunk)?;
            receiver.feed(chunk)?;
        }
        Ok(())
    }

    /// Exposes native lifecycle state; notifications stay queued.
    /// The Exchange and Scan owners continue to drain Signal in their existing order. Output progress comes from native events.
    pub(super) fn session_state(&self) -> super::session_view::State {
        let stage = if self.output_pending {
            "gui.s.session_audio_output_pending"
        } else if self.output_active {
            "gui.s.session_audio_playing"
        } else if self.input_pending {
            "gui.s.session_audio_input_pending"
        } else if self.input_active {
            "gui.s.session_audio_capturing"
        } else {
            "gui.s.session_audio_closed"
        };

        super::session_view::State {
            stage,
            marker: self.session,
            active: self.input_active || self.input_pending
                || self.output_active || self.output_pending,
            detail: if self.output_active || self.output_pending {
                self.output_status.clone()
            } else {
                self.input_status.clone()
            },
            counters: crate::i18n::format("gui.f.session_audio_counters", &[
                self.missing.to_string(), self.dropped.to_string(),
            ]),
            progress: None,
            progress_label: "gui.s.session_progress",
            deadline: None,
        }
    }

    pub fn take_signal(&mut self) -> Option<Signal> {
        self.signals.pop_front()
    }

    pub fn set_managed(&mut self, managed: bool) {
        self.managed = managed;
    }

    pub fn managed(&self) -> bool {
        self.managed
    }

    /// Playback and exchanges retain immutable command-time output settings.
    pub fn output_locked(&self) -> bool {
        self.managed || self.output_active || self.output_pending
    }

    pub fn input_ready(&self) -> bool {
        self.input_active && !self.input_pending
    }

    pub fn input_pending(&self) -> bool {
        self.input_pending
    }

    pub fn exchange_ready(&self) -> bool {
        !self.managed && !self.scanning && !self.input_pending
            && !self.output_active && !self.output_pending
    }

    /// Requests input closure once and reports completed closure on later polls.
    pub fn close_input(&mut self, audio: &Audio) -> Result<bool> {
        if self.input_pending {
            return Ok(false);
        }
        if self.input_active {
            audio.stop_input()?;
            self.input_pending = true;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// Requests output interruption once. Native completion or reset return is observed through OutputStopped before restoration continues.
    pub fn close_output(&mut self, audio: &Audio) -> Result<bool> {
        if self.output_pending {
            return Ok(false);
        }
        if self.output_active {
            audio.stop_output()?;
            self.output_pending = true;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// Plays a complete scan group exactly as prepared.
    /// The scan waveform already contains its own wake tone and group header. Input closure and native output availability are checked before submission.
    pub fn play_scan(
        &mut self,
        settings: &AudioSettings,
        samples: Arc<[i16]>,
        audio: &Audio,
    ) -> Result<()> {
        if self.input_active || self.input_pending
            || self.output_active || self.output_pending
        {
            return Err(crate::core::Error::platform(
                crate::i18n::tr("gui.s.d58db123011eb2c407db"),
            ));
        }
        audio.play(settings, samples)?;
        self.output_pending = true;
        Ok(())
    }

    /// Exchange playback requires input closure and an idle output stream.
    pub fn play_managed(
        &mut self,
        settings: &AudioSettings,
        samples: Arc<[i16]>,
        audio: &Audio,
        physical: crate::config::PhysicalMode,
        purpose: crate::audio::vox::Purpose,
    ) -> Result<()> {
        if self.input_active || self.input_pending
            || self.output_active || self.output_pending
        {
            return Err(crate::core::Error::platform(
                crate::i18n::tr("gui.s.d54de89b48d89b219823"),
            ));
        }
        audio.play_modem(settings, samples, physical, purpose)?;
        self.output_pending = true;
        Ok(())
    }

    /// True when a new reception request can use or open the input stream.
    pub fn can_start_input(&self) -> bool {
        !self.managed && !self.scanning && !self.input_pending
    }

    /// Keeps an active monitor or requests one native input open.
    /// Stream settings are captured by Audio::start_input. Starting the decoder does not reopen an already active stream or alter its frozen gain.
    pub fn ensure_input(&mut self, settings: &AudioSettings, audio: &Audio) -> Result<()> {
        if self.scanning || self.input_pending {
            return Err(crate::core::Error::platform(crate::i18n::tr("gui.s.ca6f9f882c5854c06d4a")));
        }
        if !self.input_active {
            audio.start_input(settings)?;
            self.input_pending = true;
        }
        Ok(())
    }

    pub fn input_summary(&self) -> String {
        if self.input_pending {
            crate::i18n::tr("gui.s.8fc73dad4dcb69c15475").to_string()
        } else if self.input_active {
            {
                let __i18n_argument_0 = &(self.input_level.rms_dbfs);
                let __i18n_argument_1 = &(self.input_level.peak_dbfs);
                crate::i18n::format("gui.f.e434e36edf6dcfc4f37b", &[
                    format!("{:.1}", __i18n_argument_0 ),
                    format!("{:.1}", __i18n_argument_1 ),
                ])
            }
        } else {
            self.input_status.clone()
        }
    }

    /// Distinguishes native returned PCM from application-scaled PCM.
    /// Rail counts refer to the latest block. Peaks limited before the native PCM was returned stay limited at any application gain.
    pub fn headroom_summary(&self) -> String {
        if !self.input_active {
            return crate::i18n::tr("gui.s.rx_no_input").to_string();
        }

        crate::i18n::format("gui.f.rx_headroom", &[
            format!("{:.1}", self.raw_level.rms_dbfs),
            format!("{:.1}", self.raw_level.peak_dbfs),
            self.raw_level.rail_samples.to_string(),
            self.input_level.rail_samples.to_string(),
        ])
    }

    pub fn input_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AudioSettings,
        audio: &Audio,
    ) {
        frame.begin_disabled(self.managed || self.input_pending || self.scanning);
        if frame.button(if self.input_active { "gui.s.93866d12725d1f8c9218" } else { "gui.s.b4f3b70b1dd602c26478" }) {
            let result = if self.input_active {
                audio.stop_input()
            } else {
                audio.start_input(settings)
            };
            match result {
                Ok(()) => self.input_pending = true,
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();

        frame.readout("gui.s.6f567d97741a8d196ec0", &self.input_status);
        frame.readout("gui.s.fbe7030cbe8797ff5ab6", &{
    let __i18n_argument_0 = &(self.input_level.rms_dbfs);
    let __i18n_argument_1 = &(self.input_level.peak_dbfs);
    crate::i18n::format("gui.f.bb9f248f846a2fb2f4e2", &[
        format!("{:.1}", __i18n_argument_0 ),
        format!("{:.1}", __i18n_argument_1 ),
    ])
});
        frame.readout("gui.s.862609c3f0de4a5c8112", &{
    let __i18n_argument_0 = &(self.raw_rails);
    let __i18n_argument_1 = &(self.input_level.rail_samples);
    crate::i18n::format("gui.f.8dbd46b061e8c4b92682", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
        frame.readout("gui.s.9ec33fd7323a654a6ce2", &{
    let __i18n_argument_0 = &(self.missing);
    let __i18n_argument_1 = &(self.dropped);
    crate::i18n::format("gui.f.fb1d53bc33ac32d6c65f", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
    }

    /// Plays the configured prefix as a standalone test.
    /// Input must be closed. This explicit test also works with the lead-in master switch off so its level can be set before enabling transmissions.
    pub fn warmup_test_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AudioSettings,
        audio: &Audio,
        physical: crate::config::PhysicalMode,
    ) {
        let unavailable = if self.output_active {
            self.managed || self.output_pending
        } else {
            !self.exchange_ready() || self.input_active || self.input_pending
        };

        frame.begin_disabled(unavailable);
        if frame.button(if self.output_active {
            "gui.s.a9867be0b02f9ee229e8"
        } else {
            "gui.s.271c80060e7848408dbb"
        }) {
            let result = if self.output_active {
                self.close_output(audio).map(|_| ())
            } else {
                audio.test_warmup(settings, physical).map(|_| {
                    self.output_pending = true;
                })
            };
            if let Err(error) = result {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();
        frame.readout("gui.s.8ff887339e883c1384e9", &self.output_status);
    }

    pub fn output_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AudioSettings,
        audio: &Audio,
        prepared: Option<&Prepared>,
    ) {
        frame.begin_disabled(
            self.managed || self.output_pending || self.scanning
                || (!self.output_active && (
                    prepared.is_none() || self.input_active || self.input_pending
                )),
        );
        if frame.button(if self.output_active { "gui.s.03b626c9c95e59eb2229" } else { "gui.s.df4218433c29ee0c98c2" }) {
            let result = if self.output_active {
                audio.stop_output()
            } else if let Some(prepared) = prepared {
                audio.play_modem(
                    settings,
                    prepared.samples.clone(),
                    prepared.choice.physical,
                    crate::audio::vox::Purpose::Preview,
                )
            } else {
                Ok(())
            };
            match result {
                Ok(()) => self.output_pending = true,
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();
        frame.readout("gui.s.8ff887339e883c1384e9", &self.output_status);
        frame.readout("gui.s.5e7b1fbc466454c06830", &{
    let __i18n_argument_0 = &(self.output_level.rms_dbfs);
    let __i18n_argument_1 = &(self.output_level.peak_dbfs);
    crate::i18n::format("gui.f.bb9f248f846a2fb2f4e2", &[
        format!("{:.1}", __i18n_argument_0 ),
        format!("{:.1}", __i18n_argument_1 ),
    ])
});
        frame.hint("gui.s.d1f77d637fee8f0adfd9");
    }

    pub fn settings(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        audio: &Audio,
    ) {
        let open = frame.begin_group("gui.s.274275367256fba27e50");
        if open {
            frame.begin_disabled(
                self.managed || self.scanning
                    || self.input_active || self.input_pending
                    || self.output_active || self.output_pending,
            );
            if frame.enum_combo("gui.s.audio_backend", &mut settings.audio.backend) {
                // Backend identifiers belong to different native namespaces. An explicit backend change resets both selections to the current backend's default.
                settings.audio.input_index = -1;
                settings.audio.output_index = -1;
                settings.audio.input_name.clear();
                settings.audio.output_name.clear();
                settings.audio.input_endpoint.clear();
                settings.audio.output_endpoint.clear();
                self.inputs.clear();
                self.outputs.clear();

                match audio.rescan(settings.audio.backend) {
                    Ok(()) => self.scanning = true,
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            frame.end_disabled();
            frame.hint("gui.s.audio_backend_hint");
            frame.begin_disabled(
                self.managed || self.input_active || self.input_pending || self.scanning,
            );
            select_device(
                frame, crate::i18n::tr("gui.s.27f1d117b5c4b2367fcc"), &self.inputs,
                &mut settings.audio.input_index, &mut settings.audio.input_name,
                &mut settings.audio.input_endpoint,
            );
            frame.slider(
                "gui.s.abad45bd0f935c46d163", &mut settings.audio.input_gain_db,
                -24.0, 24.0, 1, "gui.s.ebd66bcb1eecc13ea67e",
            );
            frame.end_disabled();

            frame.begin_disabled(
                self.managed || self.output_active || self.output_pending || self.scanning,
            );
            select_device(
                frame, crate::i18n::tr("gui.s.55afa49a52f15beb5aee"), &self.outputs,
                &mut settings.audio.output_index, &mut settings.audio.output_name,
                &mut settings.audio.output_endpoint,
            );
            frame.slider(
                "gui.s.dde3e67be7191b4fe9b6", &mut settings.audio.output_gain_db,
                -60.0, 0.0, 1, "gui.s.ebd66bcb1eecc13ea67e",
            );
            frame.end_disabled();

            frame.begin_disabled(
                self.managed || self.scanning || self.input_active || self.output_active
                    || self.input_pending || self.output_pending,
            );
            if frame.button("gui.s.aa0366ea42b4f5de4203") {
                match audio.rescan(settings.audio.backend) {
                    Ok(()) => self.scanning = true,
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            frame.end_disabled();
            self.input_controls(frame, &settings.audio, audio);
            frame.readout("gui.s.fda1a0f49f8518921187", "gui.s.752838a0b30db126c578");
            frame.hint("gui.s.f9c53a83cdfb88a52dd1");
        }
        frame.end_group();
    }

    pub fn draw_input(
        &self,
        fonts: &mut FontSystem,
        list: &mut DrawList,
        plot: Rect,
        ui: &crate::gui::Ui,
    ) {
        let center = plot.y + plot.h * 0.5;
        let count = self.scope.len();
        for (index, &[low, high]) in self.scope.iter().enumerate() {
            let x = plot.x + plot.w * index as f32 / count.max(1) as f32;
            list.vline(
                x, center - high * plot.h * 0.48,
                center - low * plot.h * 0.48, 1.0, ui.theme.accent,
            );
        }
        let caption = {
            let __i18n_argument_0 = &(self.input_level.rms_dbfs);
            let __i18n_argument_1 = &(self.input_level.peak_dbfs);
            crate::i18n::format("gui.f.13bb9128c0006c21082d", &[
                format!("{:.1}", __i18n_argument_0 ),
                format!("{:.1}", __i18n_argument_1 ),
            ])
        };
        fonts.draw_text(
            list, plot.x, plot.bottom() + ui.m(17.0), &caption,
            FontId::Mono, ui.m(11.0), ui.theme.text_dim,
        );
    }
}

fn display_name(name: &str) -> String {
    if name.is_empty() { crate::i18n::tr("gui.s.7d295e7b49caf232e6d9").to_string() } else { name.to_string() }
}

/// Retains unavailable selections until the operator explicitly chooses another.
/// A missing saved device keeps its stored identity. The additional list entry states that unresolved choice.
fn select_device(
    frame: &mut Frame<'_>,
    key: &str,
    devices: &[DeviceInfo],
    saved_index: &mut i32,
    saved_name: &mut String,
    saved_endpoint: &mut String,
) {
    let mut labels: Vec<String> = devices.iter().map(|device| {
        if device.id == u32::MAX {
            crate::i18n::tr("gui.s.audio_default_device").to_string()
        } else {
            device.name.clone()
        }
    }).collect();

    let mut index = devices.iter().position(|device| {
        if !saved_endpoint.is_empty() {
            device.endpoint == *saved_endpoint
        } else {
            device.endpoint.is_empty()
                && device.id as i32 == *saved_index
                && device.name == *saved_name
        }
    }).unwrap_or(devices.len());

    if index == devices.len() {
        labels.push(crate::i18n::format(
            "gui.f.audio_unavailable_device",
            &[saved_name.clone()],
        ));
    }

    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    if frame.combo(key, &mut index, &labels) {
        if let Some(device) = devices.get(index) {
            *saved_index = device.id as i32;
            *saved_name = device.name.clone();
            *saved_endpoint = device.endpoint.clone();
        }
    }
}

