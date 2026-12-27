//! Desktop settings and retained INI storage.
//! Loading is read-only, including when the file does not exist. Save updates known keys while preserving unknown sections, keys and comments.
//! Window dimensions are client pixels. Interface metrics and font sizes are logical pixels at 96 DPI; the frame builder applies display and user scale. RGB values use six hexadecimal digits. Frame limits use frames per second; zero disables the software limiter.
//! Device, frame-slot, font-file, gamma and atlas settings are consumed during construction. Presentation policy, interface metrics and diagnostic display can change while the application runs.

use std::path::{Path, PathBuf};

use crate::chord::ChordProfile;
use crate::config::ini::Ini;
use crate::config::settings::{AppearanceSettings, RenderSettings};
use crate::config::ConfigEnum;
use crate::core::Result;
use crate::protocol::FrameKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalMode {
    Acoustic,
    Radio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportMode {
    Packet,
    Selective,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Text,
    Command,
}

impl MessageKind {
    pub fn frame_kind(self) -> FrameKind {
        match self {
            Self::Text => FrameKind::Text,
            Self::Command => FrameKind::Command,
        }
    }
}

macro_rules! config_enum {
    ($ty:ty; $( $variant:path => $name:literal ),+ $(,)?) => {
        impl ConfigEnum for $ty {
            fn variants() -> &'static [&'static str] {
                &[$($name),+]
            }

            fn to_config(&self) -> &'static str {
                match self {
                    $($variant => $name),+
                }
            }

            fn from_config(value: &str) -> Option<Self> {
                match value {
                    $($name => Some($variant)),+,
                    _ => None,
                }
            }
        }
    };
}

config_enum!(PhysicalMode;
    PhysicalMode::Acoustic => "acoustic",
    PhysicalMode::Radio => "radio",
);
config_enum!(TransportMode;
    TransportMode::Packet => "packet",
    TransportMode::Selective => "selective",
);
config_enum!(MessageKind;
    MessageKind::Text => "text",
    MessageKind::Command => "command",
);
config_enum!(ChordProfile;
    ChordProfile::Robust => "robust",
    ChordProfile::Normal => "normal",
    ChordProfile::Fast => "fast",
);

#[derive(Debug, Clone)]
pub struct WindowSettings {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Debug, Clone)]
pub struct FontSettings {
    pub ui_path: String,
    pub mono_path: String,
    /// Fixed square atlas side, in texels.
    pub atlas_size: u32,
    /// Coverage-to-alpha exponent compensation used during rasterization.
    pub gamma: f32,
}

/// Native audio choice and digital gain.
/// Index -1 with an empty name selects the Windows default mapper. Other selections retain both the native index and capabilities name. Opening resolves the current enumeration and refuses missing or ambiguous devices. Gains are decibels applied to PCM. Synthesized lead-in shape, independent of the modem payload waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoxSignal {
    Tone,
    DualTone,
    Sweep,
    WakeComb,
    /// 2100 Hz with a phase reversal every 450 ms, after the V.25 answer tone.
    AnswerTone,
    /// AnswerTone with 15 Hz amplitude modulation at 20 percent depth, after V.8 ANSam.
    Ansam,
    /// 300 baud continuous-phase FSK between 1300 and 1700 Hz, keyed by a seven-bit LFSR.
    FskTraining,
    /// 1200 baud Bell 202 tones at 1200 and 2200 Hz carrying NRZI-coded 0x7E flags.
    PacketFlags,
    /// Linear sweep from the first to the second configured frequency, repeated every 100 ms.
    ChirpTrain,
}

impl VoxSignal {
    pub const LABELS: [&'static str; 9] = [
        "gui.s.df35e37902261a953100",
        "gui.s.736104b98070659449b7",
        "gui.s.b46a7a869c0a61e8f241",
        "gui.s.7b6cff0fa327b49c66bb",
        "gui.s.vox_answer_tone",
        "gui.s.vox_ansam",
        "gui.s.vox_fsk_training",
        "gui.s.vox_packet_flags",
        "gui.s.vox_chirp_train",
    ];

    /// True when synthesis reads the first configured frequency. The other signals use fixed frequencies or the carrier grid.
    pub fn uses_first(self) -> bool {
        matches!(self, Self::Tone | Self::DualTone | Self::Sweep | Self::ChirpTrain)
    }

    /// True when synthesis reads the second configured frequency.
    pub fn uses_second(self) -> bool {
        matches!(self, Self::DualTone | Self::Sweep | Self::ChirpTrain)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Tone => 0,
            Self::DualTone => 1,
            Self::Sweep => 2,
            Self::WakeComb => 3,
            Self::AnswerTone => 4,
            Self::Ansam => 5,
            Self::FskTraining => 6,
            Self::PacketFlags => 7,
            Self::ChirpTrain => 8,
        }
    }

    pub fn from_index(index: usize) -> Self {
        match index {
            1 => Self::DualTone,
            2 => Self::Sweep,
            3 => Self::WakeComb,
            4 => Self::AnswerTone,
            5 => Self::Ansam,
            6 => Self::FskTraining,
            7 => Self::PacketFlags,
            8 => Self::ChirpTrain,
            _ => Self::Tone,
        }
    }
}

config_enum!(VoxSignal;
    VoxSignal::Tone => "tone",
    VoxSignal::DualTone => "dual_tone",
    VoxSignal::Sweep => "sweep",
    VoxSignal::WakeComb => "wake_comb",
    VoxSignal::AnswerTone => "answer_tone",
    VoxSignal::Ansam => "ansam",
    VoxSignal::FskTraining => "fsk_training",
    VoxSignal::PacketFlags => "packet_flags",
    VoxSignal::ChirpTrain => "chirp_train",
);

/// Audio prefix applied before the unchanged canonical start comb.
/// Durations use milliseconds. Frequency values use Hz. level_dbfs is the synthesized segment peak before optional global output attenuation. follow_output_gain controls that attenuation independently of payload gain. replies and preview route the prefix to those modem playback purposes.
#[derive(Debug, Clone, Copy)]
pub struct VoxSettings {
    pub enabled: bool,
    pub signal: VoxSignal,
    pub duration_ms: u32,
    pub frequency_hz: f32,
    pub second_hz: f32,
    pub level_dbfs: f32,
    pub fade_ms: u32,
    pub follow_output_gain: bool,
    pub extra_comb: bool,
    pub comb_ms: u32,
    pub replies: bool,
    pub preview: bool,
}

impl Default for VoxSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            signal: VoxSignal::Tone,
            duration_ms: 400,
            frequency_hz: 1000.0,
            second_hz: 1800.0,
            level_dbfs: -6.0,
            fade_ms: 8,
            follow_output_gain: true,
            extra_comb: false,
            comb_ms: 200,
            replies: true,
            preview: true,
        }
    }
}

/// Native stream implementation, frozen when input or output opens.
/// Shared uses the Windows audio engine and its endpoint-format conversion. Exclusive bypasses shared mixing and requires an available endpoint accepting a supported 48000 Hz format. Failure is reported as an error. WinMM retains the application's waveIn/waveOut implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    WasapiShared,
    WasapiExclusive,
    WinMM,
}

config_enum!(AudioBackend;
    AudioBackend::WasapiShared => "wasapi_shared",
    AudioBackend::WasapiExclusive => "wasapi_exclusive",
    AudioBackend::WinMM => "winmm",
);

/// Native endpoint selection and digital gain are copied when a stream opens.
/// WASAPI selections retain the IMMDevice endpoint ID as well as displayed metadata. Endpoint IDs identify saved WASAPI devices. Empty IDs with index -1 and empty names select the default multimedia endpoint at stream-open time.
#[derive(Debug, Clone)]
pub struct AudioSettings {
    pub backend: AudioBackend,
    pub input_endpoint: String,
    pub output_endpoint: String,
    pub input_index: i32,
    pub input_name: String,
    pub output_index: i32,
    pub output_name: String,
    pub input_gain_db: f32,
    pub output_gain_db: f32,
    pub vox: VoxSettings,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            backend: AudioBackend::WasapiShared,
            input_endpoint: String::new(),
            output_endpoint: String::new(),
            input_index: -1,
            input_name: String::new(),
            output_index: -1,
            output_name: String::new(),
            input_gain_db: 0.0,
            output_gain_db: -12.0,
            vox: VoxSettings::default(),
        }
    }
}

/// Acknowledged audio timing and retry policy.
/// All delays use milliseconds. Timeout begins after native input reopening. Turnaround includes the selective trailing waveform. Attempts count transmissions without acknowledgment progress; progress resets the limit.
#[derive(Debug, Clone, Copy)]
pub struct LinkSettings {
    pub auto_reply: bool,
    pub ack_timeout_ms: u32,
    pub turnaround_ms: u32,
    pub next_burst_ms: u32,
    pub max_attempts: u32,
}

impl Default for LinkSettings {
    fn default() -> Self {
        Self {
            auto_reply: true,
            ack_timeout_ms: 10000,
            turnaround_ms: 700,
            next_burst_ms: 250,
            max_attempts: 3,
        }
    }
}

/// Receiver choices independent of encoder controls.
/// Speed profile is detected from the received start markers. Radio currently uses the selective physical decoder.
#[derive(Debug, Clone, Copy)]
pub struct ReceiverSettings {
    pub physical: PhysicalMode,
    pub transport: TransportMode,
}

impl Default for ReceiverSettings {
    fn default() -> Self {
        Self {
            physical: PhysicalMode::Acoustic,
            transport: TransportMode::Packet,
        }
    }
}

/// Independent scan representation, encoded in each protected group header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Mono,
    Colour,
}

impl ScanMode {
    pub const LABELS: [&'static str; 2] = [
        "gui.s.6ba9df58ab3b97d8974d",
        "gui.s.2ae08672478410946de4",
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Mono => 0,
            Self::Colour => 1,
        }
    }

    pub fn from_index(index: usize) -> Self {
        if index == 1 { Self::Colour } else { Self::Mono }
    }

    pub fn wire(self) -> u8 {
        match self {
            Self::Mono => 1,
            Self::Colour => 2,
        }
    }

    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Mono),
            2 => Some(Self::Colour),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Mono => crate::i18n::tr("gui.s.6ba9df58ab3b97d8974d"),
            Self::Colour => crate::i18n::tr("gui.s.2ae08672478410946de4"),
        }
    }
}

config_enum!(ScanMode;
    ScanMode::Mono => "mono",
    ScanMode::Colour => "colour",
);

/// Scan response policy, independent of monochrome or colour representation.
/// P2P confirms waveform parameters through a Radio Offer/ACK exchange before sending pixels. MP broadcasts independently described groups and stays silent on the control path. PTT is external under both policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanLinkMode {
    P2P,
    Multipoint,
}

impl ScanLinkMode {
    pub const LABELS: [&'static str; 2] = ["gui.s.f62d9870dc02f12fe9eb", "gui.s.42e3ce907d966dd516bd"];

    pub fn index(self) -> usize {
        match self {
            Self::P2P => 0,
            Self::Multipoint => 1,
        }
    }

    pub fn from_index(index: usize) -> Self {
        if index == 0 { Self::P2P } else { Self::Multipoint }
    }
}

config_enum!(ScanLinkMode;
    ScanLinkMode::P2P => "p2p",
    ScanLinkMode::Multipoint => "mp",
);

/// Independent Scan configuration.
/// Pixel duration uses microseconds. Other durations use milliseconds. maximum_burst_ms limits each complete prepared pixel output, including wake, group headers, calibration and selected component addresses. P2P Radio control outputs are separate. A zero pause adds no silence beyond each group's synthesized trailing guard. rows_per_burst is an upper bound; preparation reduces it when necessary. level_dbfs is synthesized peak before native output attenuation. Dimensions are bounded to 256 pixels per side.
#[derive(Debug, Clone, Copy)]
pub struct ScanSettings {
    pub mode: ScanMode,
    pub maximum_side: u32,
    /// Pixel interval in microseconds: 500, 750 or whole milliseconds 1000..8000.
    pub pixel_us: u32,
    pub rows_per_burst: u32,
    pub maximum_burst_ms: u32,
    pub pause_ms: u32,
    pub wake_ms: u32,
    pub level_dbfs: f32,
    pub link_mode: ScanLinkMode,
    /// Address check bytes: zero, two, four or eight. CRC-16 is always present.
    pub address_parity: u32,
    /// Address-symbol duration: six or eight milliseconds. Group symbols stay 8 ms.
    pub address_ms: u32,
    /// True sends an address only before Y. Marker loss then skips to protected Y.
    pub row_address: bool,
    /// Protected group data symbols use six or eight milliseconds. Acquisition preambles retain eight milliseconds per symbol.
    pub header_ms: u32,
    /// Complete sequence passes, 1..4. Prepared PCM is shared between passes.
    pub passes: u32,
}

impl ScanSettings {
    /// Fractional pixel intervals are explicit experimental choices. Other supported intervals remain integer milliseconds.
    pub const fn supports_pixel_us(value: u32) -> bool {
        value == 500 || value == 750
            || (value >= 1000 && value <= 8000 && value % 1000 == 0)
    }
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            mode: ScanMode::Mono,
            maximum_side: 64,
            pixel_us: 2000,
            rows_per_burst: 16,
            maximum_burst_ms: 10000,
            pause_ms: 1000,
            wake_ms: 400,
            level_dbfs: -6.0,
            link_mode: ScanLinkMode::Multipoint,
            address_parity: 2,
            address_ms: 8,
            row_address: false,
            header_ms: 8,
            passes: 1,
        }
    }
}

/// Spectrum diagnostics settings, independent of physical decoder timing.
/// gpu_spectrum selects a Vulkan compute path for the Signal waterfall only. spectra_per_second bounds requested observations. Frame pacing remains the application's existing display.frame_limit setting.
#[derive(Debug, Clone, Copy)]
pub struct SignalSettings {
    pub gpu_spectrum: bool,
    pub spectra_per_second: u32,
}

impl Default for SignalSettings {
    fn default() -> Self {
        Self { gpu_spectrum: true, spectra_per_second: 60 }
    }
}

/// Conversation presentation preferences.
/// Progress displays admitted wire bytes. Timestamps store the first local observation in Unix milliseconds and display its UTC time of day. selected_message opens an independent complete-text document beneath the transcript. Each preference is persisted in the profile's chat section.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatSettings {
    pub colors: bool,
    pub delivery: bool,
    pub progress: bool,
    pub identifiers: bool,
    pub replies: bool,
    pub timestamps: bool,
    pub timestamp_above: bool,
    pub timestamp_italic: bool,
    pub selected_message: bool,
    pub online_only: bool,
    /// Seconds since the latest admitted incoming routing or control record.
    pub online_seconds: u32,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            colors: true,
            delivery: true,
            progress: false,
            identifiers: false,
            replies: true,
            timestamps: false,
            timestamp_above: false,
            timestamp_italic: false,
            selected_message: false,
            online_only: false,
            online_seconds: 180,
        }
    }
}

/// Terminal identity for addressed Radio dialogue.
/// ID zero is assigned a nonzero candidate during application startup. Destination zero selects broadcast. Callsigns accompany message envelopes; hexadecimal terminal IDs govern routing and ACK matching.
#[derive(Debug, Clone)]
pub struct TerminalSettings {
    /// Selects addressed Radio messages in the ordinary text and image workspace. The Dialogue workspace always uses the terminal addressing fields.
    pub enabled: bool,
    pub id: u32,
    pub callsign: String,
    pub peer: u32,
    pub peer_callsign: String,
    pub chat: ChatSettings,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            id: 0,
            callsign: String::new(),
            peer: 0,
            peer_callsign: String::new(),
            chat: ChatSettings::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppSettings {
    pub window: WindowSettings,
    pub render: RenderSettings,
    pub audio: AudioSettings,
    pub terminal: TerminalSettings,
    pub receiver: ReceiverSettings,
    pub link: LinkSettings,
    pub signal: SignalSettings,
    pub scan: ScanSettings,
    pub font: FontSettings,
    pub appearance: AppearanceSettings,
    pub accent_rgb: u32,
    /// Catalogue choice applies to GUI display without changing protocol data.
    pub language: crate::i18n::Language,
    /// Word wrapping for operator text, received text and addressed dialogue.
    pub word_wrap: bool,
    pub show_diagnostics: bool,
    pub frame_limit: u32,
    pub ui_scale: f32,
    pub ui_font_px: f32,
    pub physical: PhysicalMode,
    pub transport: TransportMode,
    pub profile: ChordProfile,
    pub kind: MessageKind,
}

impl Default for AppSettings {
    fn default() -> Self {
        let mut render = RenderSettings::default();
        render.background_rgb = 0x1E1E1E;

        Self {
            window: WindowSettings { width: 1280, height: 800, maximized: false },
            render,
            audio: AudioSettings::default(),
            terminal: TerminalSettings::default(),
            receiver: ReceiverSettings::default(),
            link: LinkSettings::default(),
            signal: SignalSettings::default(),
            scan: ScanSettings::default(),
            font: FontSettings {
                ui_path: String::new(),
                mono_path: String::new(),
                atlas_size: 1024,
                gamma: 1.25,
            },
            appearance: AppearanceSettings::default(),
            accent_rgb: 0x4A9EFF,
            language: crate::i18n::Language::English,
            word_wrap: true,
            show_diagnostics: false,
            frame_limit: 60,
            ui_scale: 1.0,
            ui_font_px: 12.0,
            physical: PhysicalMode::Acoustic,
            transport: TransportMode::Packet,
            profile: ChordProfile::Normal,
            kind: MessageKind::Text,
        }
    }
}

/// Applies typed readers to a group of fields.
/// Bounds belong to the file conversion. Missing or invalid entries retain the declared defaults.
macro_rules! read_fields {
    ($ini:expr, $out:expr, $base:expr, $section:literal;
        $( $field:ident : $reader:ident($key:literal $(, $bound:expr)*)),* $(,)?
    ) => {
        $(
            $out.$field = $ini.$reader(
                $section, $key, $base.$field $(, $bound)*,
            );
        )*
    };
}

macro_rules! write_fields {
    ($ini:expr, $value:expr, $section:literal;
        $( $field:ident : $writer:ident($key:literal)),* $(,)?
    ) => {
        $(
            $ini.$writer($section, $key, $value.$field);
        )*
    };
}

impl AppSettings {
    pub fn from_ini(ini: &Ini) -> Self {
        let defaults = Self::default();
        let mut out = defaults.clone();

        read_fields!(ini, out.window, defaults.window, "window";
            width: get_u32_clamped("width", 640, 7680),
            height: get_u32_clamped("height", 480, 4320),
            maximized: get_bool("maximized"),
        );

        read_fields!(ini, out.render, defaults.render, "render";
            backend: get_enum("backend"),
            validation: get_bool("validation"),
            device_index: get_i32("device_index"),
            log_device_info: get_bool("log_device_info"),
            frames_in_flight: get_u32_clamped("frames_in_flight", 1, 4),
            swapchain_images: get_u32_clamped("swapchain_images", 0, 8),
            present_mode: get_enum("present_mode"),
            vsync: get_bool("vsync"),
            max_textures: get_u32_clamped("max_textures", 4, 4096),
            vertex_buffer_kb: get_u32_clamped("vertex_buffer_kb", 64, 65536),
            index_buffer_kb: get_u32_clamped("index_buffer_kb", 64, 65536),
        );
        out.render.device_name =
            ini.get_string("render", "device_name", &defaults.render.device_name);
        out.render.background_rgb =
            read_rgb(ini, "render", "background", defaults.render.background_rgb);

        read_fields!(ini, out.terminal.chat, defaults.terminal.chat, "chat";
            colors: get_bool("colors"),
            delivery: get_bool("delivery"),
            progress: get_bool("progress"),
            identifiers: get_bool("identifiers"),
            replies: get_bool("replies"),
            timestamps: get_bool("timestamps"),
            timestamp_above: get_bool("timestamp_above"),
            timestamp_italic: get_bool("timestamp_italic"),
            selected_message: get_bool("selected_message"),
            online_only: get_bool("online_only"),
            online_seconds: get_u32_clamped("online_seconds", 30, 3600),
        );

        read_fields!(ini, out.terminal, defaults.terminal, "terminal";
            enabled: get_bool("enabled"),
            id: get_u32("id"),
            peer: get_u32("peer"),
        );
        out.terminal.callsign = ini.get_string(
            "terminal", "callsign", &defaults.terminal.callsign,
        ).to_ascii_uppercase();
        out.terminal.peer_callsign = ini.get_string(
            "terminal", "peer_callsign", &defaults.terminal.peer_callsign,
        ).to_ascii_uppercase();
        if !crate::terminal::valid_call(&out.terminal.callsign) {
            out.terminal.callsign.clear();
        }
        if !crate::terminal::valid_call(&out.terminal.peer_callsign) {
            out.terminal.peer_callsign.clear();
        }

        read_fields!(ini, out.audio, defaults.audio, "audio";
            backend: get_enum("backend"),
            input_index: get_i32("input_index"),
            output_index: get_i32("output_index"),
            input_gain_db: get_f32_clamped("input_gain_db", -24.0, 24.0),
            output_gain_db: get_f32_clamped("output_gain_db", -60.0, 0.0),
        );
        out.audio.input_endpoint =
            ini.get_string("audio", "input_endpoint", &defaults.audio.input_endpoint);
        out.audio.output_endpoint =
            ini.get_string("audio", "output_endpoint", &defaults.audio.output_endpoint);
        out.audio.input_name =
            ini.get_string("audio", "input_name", &defaults.audio.input_name);
        out.audio.output_name =
            ini.get_string("audio", "output_name", &defaults.audio.output_name);

        read_fields!(ini, out.audio.vox, defaults.audio.vox, "vox";
            enabled: get_bool("enabled"),
            signal: get_enum("signal"),
            duration_ms: get_u32_clamped("duration_ms", 1, 5000),
            frequency_hz: get_f32_clamped("frequency_hz", 300.0, 2700.0),
            second_hz: get_f32_clamped("second_hz", 300.0, 2700.0),
            level_dbfs: get_f32_clamped("level_dbfs", -60.0, -3.0),
            fade_ms: get_u32_clamped("fade_ms", 0, 100),
            follow_output_gain: get_bool("follow_output_gain"),
            extra_comb: get_bool("extra_comb"),
            comb_ms: get_u32_clamped("comb_ms", 1, 5000),
            replies: get_bool("replies"),
            preview: get_bool("preview"),
        );

        out.font.ui_path = ini.get_string("font", "ui_path", &defaults.font.ui_path);
        out.font.mono_path = ini.get_string("font", "mono_path", &defaults.font.mono_path);
        read_fields!(ini, out.font, defaults.font, "font";
            atlas_size: get_u32_clamped("atlas_size", 256, 4096),
            gamma: get_f32_clamped("gamma", 0.5, 3.0),
        );

        read_fields!(ini, out, defaults, "display";
            language: get_enum("language"),
            word_wrap: get_bool("word_wrap"),
            show_diagnostics: get_bool("diagnostics"),
            frame_limit: get_u32_clamped("frame_limit", 0, 1000),
            ui_scale: get_f32_clamped("ui_scale", 0.5, 4.0),
            ui_font_px: get_f32_clamped("font_size_px", 8.0, 48.0),
        );

        out.accent_rgb = read_rgb(ini, "appearance", "accent", defaults.accent_rgb);
        out.appearance.data_background_rgb = read_rgb(
            ini, "appearance", "data_background",
            defaults.appearance.data_background_rgb,
        );

        read_fields!(ini, out.appearance, defaults.appearance, "appearance";
            grid_minor_alpha: get_f32_clamped("grid_minor_alpha", 0.0, 1.0),
            separator_alpha: get_f32_clamped("separator_alpha", 0.0, 1.0),
            row_height: get_f32_clamped("row_height", 14.0, 64.0),
            gap: get_f32_clamped("gap", 0.0, 32.0),
            panel_margin: get_f32_clamped("panel_margin", 0.0, 64.0),
            group_padding: get_f32_clamped("group_padding", 0.0, 64.0),
            caption_height: get_f32_clamped("caption_height", 24.0, 80.0),
            hint_scale: get_f32_clamped("hint_scale", 0.5, 1.5),
            focus_ring: get_bool("focus_ring"),
            accent_hover: get_bool("accent_hover"),
            group_tick: get_bool("group_tick"),
            tab_style: get_enum("tab_style"),
            value_column: get_bool("value_column"),
            numeric_entry: get_bool("numeric_entry"),
            popup_shade: get_f32_clamped("popup_shade", 0.0, 1.0),
            group_activity: get_bool("group_activity"),
            keyboard_focus: get_bool("keyboard_focus"),
            splitter_grip: get_bool("splitter_grip"),
            animate: get_bool("animate"),
            anim_ms: get_f32_clamped("animation_ms", 1.0, 5000.0),
            anim_curve: get_enum("animation_curve"),
        );

        read_fields!(ini, out.signal, defaults.signal, "signal";
            gpu_spectrum: get_bool("gpu_spectrum"),
            spectra_per_second: get_u32_clamped("spectra_per_second", 1, 120),
        );

        read_fields!(ini, out.scan, defaults.scan, "scan";
            mode: get_enum("mode"),
            maximum_side: get_u32_clamped("maximum_side", 8, 256),
            pixel_us: get_u32_clamped("pixel_us", 500, 8000),
            rows_per_burst: get_u32_clamped("rows_per_burst", 1, 64),
            maximum_burst_ms: get_u32_clamped("maximum_burst_ms", 2000, 60000),
            pause_ms: get_u32_clamped("pause_ms", 0, 5000),
            wake_ms: get_u32_clamped("wake_ms", 0, 5000),
            level_dbfs: get_f32_clamped("level_dbfs", -30.0, -3.0),
            link_mode: get_enum("link_mode"),
            address_parity: get_u32_clamped("address_parity", 0, 8),
            address_ms: get_u32_clamped("address_ms", 6, 8),
            row_address: get_bool("row_address"),
            header_ms: get_u32_clamped("header_ms", 6, 8),
            passes: get_u32_clamped("passes", 1, 4),
        );
        if ini.raw("scan", "pixel_us").is_none() {
            out.scan.pixel_us = ini.get_u32_clamped(
                "scan", "pixel_ms", defaults.scan.pixel_us / 1000, 1, 8,
            ) * 1000;
        }
        if !ScanSettings::supports_pixel_us(out.scan.pixel_us) {
            out.scan.pixel_us = defaults.scan.pixel_us;
        }
        if ![6, 8].contains(&out.scan.header_ms) {
            out.scan.header_ms = defaults.scan.header_ms;
        }
        if ![0, 2, 4, 8].contains(&out.scan.address_parity) {
            out.scan.address_parity = defaults.scan.address_parity;
        }
        if ![6, 8].contains(&out.scan.address_ms) {
            out.scan.address_ms = defaults.scan.address_ms;
        }

        read_fields!(ini, out.link, defaults.link, "link";
            auto_reply: get_bool("auto_reply"),
            ack_timeout_ms: get_u32_clamped("ack_timeout_ms", 8000, 60000),
            turnaround_ms: get_u32_clamped("turnaround_ms", 650, 5000),
            next_burst_ms: get_u32_clamped("next_burst_ms", 0, 5000),
            max_attempts: get_u32_clamped("max_attempts", 1, 12),
        );

        read_fields!(ini, out.receiver, defaults.receiver, "receiver";
            physical: get_enum("physical"),
            transport: get_enum("transport"),
        );
        if out.receiver.physical == PhysicalMode::Radio {
            out.receiver.transport = TransportMode::Selective;
        }

        read_fields!(ini, out, defaults, "codec";
            physical: get_enum("physical"),
            transport: get_enum("transport"),
            profile: get_enum("profile"),
            kind: get_enum("kind"),
        );
        if out.physical == PhysicalMode::Radio {
            out.transport = TransportMode::Selective;
        }
        out
    }

    pub fn write_to(&self, ini: &mut Ini) {
        write_fields!(ini, self.window, "window";
            width: set_u32("width"),
            height: set_u32("height"),
            maximized: set_bool("maximized"),
        );
        write_fields!(ini, self.render, "render";
            backend: set_enum("backend"),
            validation: set_bool("validation"),
            device_index: set_i32("device_index"),
            log_device_info: set_bool("log_device_info"),
            frames_in_flight: set_u32("frames_in_flight"),
            swapchain_images: set_u32("swapchain_images"),
            present_mode: set_enum("present_mode"),
            vsync: set_bool("vsync"),
            max_textures: set_u32("max_textures"),
            vertex_buffer_kb: set_u32("vertex_buffer_kb"),
            index_buffer_kb: set_u32("index_buffer_kb"),
        );
        ini.set_string("render", "device_name", &self.render.device_name);
        write_rgb(ini, "render", "background", self.render.background_rgb);

        write_fields!(ini, self.terminal.chat, "chat";
            colors: set_bool("colors"),
            delivery: set_bool("delivery"),
            progress: set_bool("progress"),
            identifiers: set_bool("identifiers"),
            replies: set_bool("replies"),
            timestamps: set_bool("timestamps"),
            timestamp_above: set_bool("timestamp_above"),
            timestamp_italic: set_bool("timestamp_italic"),
            selected_message: set_bool("selected_message"),
            online_only: set_bool("online_only"),
            online_seconds: set_u32("online_seconds"),
        );

        write_fields!(ini, self.terminal, "terminal";
            enabled: set_bool("enabled"),
            id: set_u32("id"),
            peer: set_u32("peer"),
        );
        ini.set_string("terminal", "callsign", &self.terminal.callsign);
        ini.set_string("terminal", "peer_callsign", &self.terminal.peer_callsign);

        write_fields!(ini, self.audio, "audio";
            backend: set_enum("backend"),
            input_index: set_i32("input_index"),
            output_index: set_i32("output_index"),
            input_gain_db: set_f32("input_gain_db"),
            output_gain_db: set_f32("output_gain_db"),
        );
        ini.set_string("audio", "input_endpoint", &self.audio.input_endpoint);
        ini.set_string("audio", "output_endpoint", &self.audio.output_endpoint);
        ini.set_string("audio", "input_name", &self.audio.input_name);
        ini.set_string("audio", "output_name", &self.audio.output_name);

        write_fields!(ini, self.audio.vox, "vox";
            enabled: set_bool("enabled"),
            signal: set_enum("signal"),
            duration_ms: set_u32("duration_ms"),
            frequency_hz: set_f32("frequency_hz"),
            second_hz: set_f32("second_hz"),
            level_dbfs: set_f32("level_dbfs"),
            fade_ms: set_u32("fade_ms"),
            follow_output_gain: set_bool("follow_output_gain"),
            extra_comb: set_bool("extra_comb"),
            comb_ms: set_u32("comb_ms"),
            replies: set_bool("replies"),
            preview: set_bool("preview"),
        );

        ini.set_string("font", "ui_path", &self.font.ui_path);
        ini.set_string("font", "mono_path", &self.font.mono_path);
        write_fields!(ini, self.font, "font";
            atlas_size: set_u32("atlas_size"),
            gamma: set_f32("gamma"),
        );

        write_fields!(ini, self, "display";
            language: set_enum("language"),
            word_wrap: set_bool("word_wrap"),
            show_diagnostics: set_bool("diagnostics"),
            frame_limit: set_u32("frame_limit"),
            ui_scale: set_f32("ui_scale"),
            ui_font_px: set_f32("font_size_px"),
        );
        write_rgb(ini, "appearance", "accent", self.accent_rgb);
        write_rgb(
            ini, "appearance", "data_background",
            self.appearance.data_background_rgb,
        );

        write_fields!(ini, self.appearance, "appearance";
            grid_minor_alpha: set_f32("grid_minor_alpha"),
            separator_alpha: set_f32("separator_alpha"),
            row_height: set_f32("row_height"),
            gap: set_f32("gap"),
            panel_margin: set_f32("panel_margin"),
            group_padding: set_f32("group_padding"),
            caption_height: set_f32("caption_height"),
            hint_scale: set_f32("hint_scale"),
            focus_ring: set_bool("focus_ring"),
            accent_hover: set_bool("accent_hover"),
            group_tick: set_bool("group_tick"),
            tab_style: set_enum("tab_style"),
            value_column: set_bool("value_column"),
            numeric_entry: set_bool("numeric_entry"),
            popup_shade: set_f32("popup_shade"),
            group_activity: set_bool("group_activity"),
            keyboard_focus: set_bool("keyboard_focus"),
            splitter_grip: set_bool("splitter_grip"),
            animate: set_bool("animate"),
            anim_ms: set_f32("animation_ms"),
            anim_curve: set_enum("animation_curve"),
        );

        write_fields!(ini, self.signal, "signal";
            gpu_spectrum: set_bool("gpu_spectrum"),
            spectra_per_second: set_u32("spectra_per_second"),
        );

        write_fields!(ini, self.scan, "scan";
            mode: set_enum("mode"),
            maximum_side: set_u32("maximum_side"),
            pixel_us: set_u32("pixel_us"),
            rows_per_burst: set_u32("rows_per_burst"),
            maximum_burst_ms: set_u32("maximum_burst_ms"),
            pause_ms: set_u32("pause_ms"),
            wake_ms: set_u32("wake_ms"),
            level_dbfs: set_f32("level_dbfs"),
            link_mode: set_enum("link_mode"),
            address_parity: set_u32("address_parity"),
            address_ms: set_u32("address_ms"),
            row_address: set_bool("row_address"),
            header_ms: set_u32("header_ms"),
            passes: set_u32("passes"),
        );

        write_fields!(ini, self.link, "link";
            auto_reply: set_bool("auto_reply"),
            ack_timeout_ms: set_u32("ack_timeout_ms"),
            turnaround_ms: set_u32("turnaround_ms"),
            next_burst_ms: set_u32("next_burst_ms"),
            max_attempts: set_u32("max_attempts"),
        );

        write_fields!(ini, self.receiver, "receiver";
            physical: set_enum("physical"),
            transport: set_enum("transport"),
        );

        write_fields!(ini, self, "codec";
            physical: set_enum("physical"),
            transport: set_enum("transport"),
            profile: set_enum("profile"),
            kind: set_enum("kind"),
        );
    }
}

pub struct ConfigFile {
    path: PathBuf,
    document: Ini,
    pub settings: AppSettings,
}

impl ConfigFile {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let document = if path.is_file() {
            Ini::load(&path)?
        } else {
            default_document()
        };
        let settings = AppSettings::from_ini(&document);
        Ok(Self { path, document, settings })
    }

    pub fn save(&mut self) -> Result<()> {
        self.settings.write_to(&mut self.document);
        self.document.save(&self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn default_document() -> Ini {
    let mut ini = Ini::new();
    ini.comment("", "Bitwhistle desktop configuration.");
    ini.comment("", "Known values are saved explicitly or when the window closes.");
    ini.comment("window", "Restored client dimensions in pixels.");
    ini.comment("render", "Device and allocation settings are read during construction.");
    ini.comment("render", "Auto presentation consults vsync; explicit modes use fallback selection.");
    ini.comment("render", "backend = auto tries Vulkan, then OpenGL; vulkan and opengl select one. Read at launch.");
    ini.comment("audio", "Index -1 and an empty name select the Windows default device.");
    ini.comment("audio", "Gain values are digital PCM decibels; output gain is attenuation only.");
    ini.comment("vox", "Playback lead-in before the unchanged start comb; no PTT control.");
    ini.comment("vox", "Durations use ms, frequencies use Hz and level is PCM peak dBFS.");
    ini.comment("vox", "Extra wake comb precedes the canonical comb without extending it.");
    ini.comment("vox", "Source WAV export does not include this lead-in.");
    ini.comment("font", "Empty paths search portable and installed system fonts.");
    ini.comment("font", "Atlas size and gamma are fixed until FontSystem is reconstructed.");
    ini.comment("display", "Logical font size, user scale and software frame-rate limit.");
    ini.comment("appearance", "Colours are #RRGGBB; dimensions use logical pixels at 96 DPI.");
    ini.comment("link", "Automatic replies transmit ACK or Repeat audio; PTT remains external.");
    ini.comment("link", "Delays use milliseconds. Selective bursts require trailing-waveform guard.");
    ini.comment("receiver", "Decoder choices are independent of encoder choices.");
    ini.comment("receiver", "Speed profile is detected from the waveform.");
    ini.comment("codec", "Radio uses the selective code-block transport.");
    ini
}

pub fn parse_rgb(value: &str) -> Option<u32> {
    let value = value.trim();
    let digits = value.strip_prefix('#')
        .or_else(|| value.strip_prefix("0x"))
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if digits.len() != 6 {
        return None;
    }
    u32::from_str_radix(digits, 16).ok().filter(|rgb| *rgb <= 0xFF_FFFF)
}

fn read_rgb(ini: &Ini, section: &str, key: &str, default: u32) -> u32 {
    match ini.raw(section, key) {
        None => default,
        Some(value) => match parse_rgb(value) {
            Some(rgb) => rgb,
            None => {
                crate::log_warn!("config", "[{}] {}: invalid RGB value", section, key);
                default
            }
        },
    }
}

fn write_rgb(ini: &mut Ini, section: &str, key: &str, value: u32) {
    ini.set_string(section, key, &format!("#{:06X}", value & 0xFF_FFFF));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_completion_filter_and_expiry_round_trip() {
        let mut settings = AppSettings::default();
        settings.terminal.chat.online_only = true;
        settings.terminal.chat.online_seconds = 240;

        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));
        assert!(loaded.terminal.chat.online_only);
        assert_eq!(loaded.terminal.chat.online_seconds, 240);

        let invalid = AppSettings::from_ini(&Ini::parse(
            "[chat]\nonline_seconds = 1\n",
        ));
        assert_eq!(invalid.terminal.chat.online_seconds, 180);
    }

    #[test]
    fn complete_selected_message_preference_round_trips() {
        let mut settings = AppSettings::default();
        settings.terminal.chat.selected_message = true;
        settings.terminal.chat.timestamps = true;
        settings.terminal.chat.timestamp_above = true;

        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));

        assert!(loaded.terminal.chat.selected_message);
        assert!(loaded.terminal.chat.timestamps);
        assert!(loaded.terminal.chat.timestamp_above);
    }

    #[test]
    fn desktop_settings_round_trip_and_preserve_foreign_keys() {
        let mut ini = Ini::parse("[foreign]\nopaque = keep\n");
        let mut settings = AppSettings::default();
        settings.physical = PhysicalMode::Radio;
        settings.transport = TransportMode::Selective;
        settings.profile = ChordProfile::Fast;
        settings.appearance.animate = false;
        settings.write_to(&mut ini);

        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));
        assert_eq!(loaded.physical, PhysicalMode::Radio);
        assert_eq!(loaded.profile, ChordProfile::Fast);
        assert!(!loaded.appearance.animate);
        assert_eq!(ini.raw("foreign", "opaque"), Some("keep"));
    }

    #[test]
    fn scan_address_settings_round_trip_without_changing_pixel_duration() {
        let mut settings = AppSettings::default();
        settings.scan.link_mode = ScanLinkMode::P2P;
        settings.scan.address_parity = 4;
        settings.scan.address_ms = 6;
        settings.scan.row_address = true;
        settings.scan.pause_ms = 0;

        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));

        assert_eq!(loaded.scan.link_mode, ScanLinkMode::P2P);
        assert_eq!(loaded.scan.address_parity, 4);
        assert_eq!(loaded.scan.address_ms, 6);
        assert!(loaded.scan.row_address);
        assert_eq!(loaded.scan.pause_ms, 0);
        assert_eq!(loaded.scan.pixel_us, settings.scan.pixel_us);
    }

    #[test]
    fn invalid_discrete_scan_values_keep_supported_defaults() {
        let settings = AppSettings::from_ini(&Ini::parse(
            "[scan]\naddress_parity = 3\naddress_ms = 7\n",
        ));
        assert_eq!(settings.scan.address_parity, 2);
        assert_eq!(settings.scan.address_ms, 8);
        assert_eq!(settings.scan.link_mode, ScanLinkMode::Multipoint);
    }

    #[test]
    fn native_audio_backend_and_endpoint_ids_round_trip() {
        let mut settings = AppSettings::default();
        settings.audio.backend = AudioBackend::WasapiExclusive;
        settings.audio.input_endpoint = "{capture-endpoint}".to_string();
        settings.audio.output_endpoint = "{render-endpoint}".to_string();

        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));

        assert_eq!(loaded.audio.backend, AudioBackend::WasapiExclusive);
        assert_eq!(loaded.audio.input_endpoint, "{capture-endpoint}");
        assert_eq!(loaded.audio.output_endpoint, "{render-endpoint}");
        assert_eq!(loaded.audio.input_gain_db, settings.audio.input_gain_db);
        assert_eq!(loaded.audio.output_gain_db, settings.audio.output_gain_db);
    }

    #[test]
    fn optional_terminal_identity_round_trips_across_text_and_image_settings() {
        let mut settings = AppSettings::default();
        settings.terminal.enabled = true;
        settings.terminal.id = 0x12345678;
        settings.terminal.peer = 0x87654321;
        settings.terminal.callsign = "ONE/A".to_string();
        settings.terminal.peer_callsign = "TWO/B".to_string();

        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));

        assert!(loaded.terminal.enabled);
        assert_eq!(loaded.terminal.id, 0x12345678);
        assert_eq!(loaded.terminal.peer, 0x87654321);
        assert_eq!(loaded.terminal.callsign, "ONE/A");
        assert_eq!(loaded.terminal.peer_callsign, "TWO/B");
    }

    #[test]
    fn render_backend_round_trips_and_unknown_names_keep_auto() {
        use crate::config::settings::RenderBackend;

        let mut settings = AppSettings::default();
        settings.render.backend = RenderBackend::OpenGl;
        let mut ini = Ini::new();
        settings.write_to(&mut ini);
        assert_eq!(ini.raw("render", "backend"), Some("opengl"));

        let loaded = AppSettings::from_ini(&Ini::parse(&ini.to_text()));
        assert_eq!(loaded.render.backend, RenderBackend::OpenGl);

        let unknown = AppSettings::from_ini(&Ini::parse("[render]\nbackend = direct3d\n"));
        assert_eq!(unknown.render.backend, RenderBackend::Auto);
    }

    #[test]
    fn invalid_resource_sizes_keep_bounded_defaults() {
        let settings = AppSettings::from_ini(&Ini::parse(
            "[font]\natlas_size = 0\ngamma = NaN\n\
             [display]\nui_scale = inf\n\
             [codec]\nphysical = radio\ntransport = packet\n",
        ));
        assert_eq!(settings.font.atlas_size, 1024);
        assert!(settings.font.gamma.is_finite());
        assert_eq!(settings.ui_scale, 1.0);
        assert_eq!(settings.transport, TransportMode::Selective);
    }
}