//! Shared error and logging facilities.

pub mod error;
pub mod file;
pub mod log;

pub use error::{Error, Result};

#[macro_export]
macro_rules! log_debug {
    ($target:expr, $($arg:tt)*) => {{
        if cfg!(debug_assertions) {
            $crate::core::log::write(
                $crate::core::log::Level::Debug, $target, format_args!($($arg)*),
            );
        }
    }};
}

#[macro_export]
macro_rules! log_info {
    ($target:expr, $($arg:tt)*) => {{
        $crate::core::log::write(
            $crate::core::log::Level::Info, $target, format_args!($($arg)*),
        );
    }};
}

#[macro_export]
macro_rules! log_warn {
    ($target:expr, $($arg:tt)*) => {{
        $crate::core::log::write(
            $crate::core::log::Level::Warn, $target, format_args!($($arg)*),
        );
    }};
}

#[macro_export]
macro_rules! log_error {
    ($target:expr, $($arg:tt)*) => {{
        $crate::core::log::write(
            $crate::core::log::Level::Error, $target, format_args!($($arg)*),
        );
    }};
}