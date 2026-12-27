//! Native Bitwhistle executable.
//! Codec and transport modules are independent of the window and renderer. Startup creates the desktop application as the single entry path.

// Native ABI names retain their published spelling. Other compiler warnings are errors for ordinary builds and test builds.
#![deny(warnings)]
#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod terminal;
mod audio;
mod config;
mod core;
mod font;
mod image;
mod scan;
mod gui;
mod i18n;
mod platform;
mod render;

#[allow(dead_code)]
mod chord;
mod rs_fec;
#[allow(dead_code)]
mod link;
#[allow(dead_code)]
mod modem;
#[allow(dead_code)]
mod protocol;
#[allow(dead_code)]
mod radio;
mod radio_dsp;
mod radio_trace;
mod radio_gain;
#[allow(dead_code)]
mod stream;
#[allow(dead_code)]
mod transport;

fn main() -> std::process::ExitCode {
    match app::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            crate::log_error!("app", "fatal: {}", error);
            crate::core::log::flush();
            platform::fatal::show(&error.to_string());
            std::process::ExitCode::FAILURE
        }
    }
}