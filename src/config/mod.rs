//! Persistent desktop configuration.
//! Ini preserves unknown entries and comments. AppSettings stores the bounded values consumed by window construction, rendering, typography and codec controls. File enum names remain independent of widget display text.

pub mod file;
pub mod ini;
pub mod settings;

pub use file::{
    ScanSettings, ScanMode, ScanLinkMode,
    AppSettings, AudioSettings, AudioBackend, ConfigFile, MessageKind, PhysicalMode,
    VoxSettings, VoxSignal,
    LinkSettings, ReceiverSettings, SignalSettings, TerminalSettings, TransportMode,
};

/// Stable, case-normalized values used by INI readers and enum controls.
pub trait ConfigEnum: Copy + Sized {
    fn variants() -> &'static [&'static str];
    fn to_config(&self) -> &'static str;
    fn from_config(value: &str) -> Option<Self>;
}