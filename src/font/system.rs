//! Font file discovery.
//! Search order is the configured path, a fonts directory beside the executable, then the Windows Fonts directory. Discovery tests file existence; Font::parse determines whether the contents are supported.
//! Candidate names identify ordinary TrueType faces. The parser also accepts the first TrueType face of a TTC collection and rejects CFF outlines.

use std::path::PathBuf;

/// Preferred interface faces, first match wins.
pub const UI_CANDIDATES: &[&str] = &[
    "segoeui.ttf",
    "tahoma.ttf",
    "verdana.ttf",
    "arial.ttf",
    "calibri.ttf",
];

/// Preferred fixed pitch faces for numeric values and diagnostics.
pub const MONO_CANDIDATES: &[&str] = &["consola.ttf", "cour.ttf", "lucon.ttf"];

pub fn find_font(explicit: &str, candidates: &[&str]) -> Option<PathBuf> {
    if !explicit.is_empty() {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
        crate::log_warn!("font", "configured font not found: {}", explicit);
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("fonts");
            for name in candidates {
                let p = local.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    if let Some(win) = crate::platform::win32::windows_directory() {
        let dir = win.join("Fonts");
        for name in candidates {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    None
}