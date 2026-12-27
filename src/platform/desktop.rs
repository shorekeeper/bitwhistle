//! Native clipboard and single-file dialogs.
//! Clipboard text uses CF_UNICODETEXT and movable global storage. Successful SetClipboardData transfers allocation ownership to Windows. Failed writes retain ownership locally and release the allocation.
//! Reads borrow clipboard-owned storage only while the clipboard is open and the allocation is locked. The byte length bounds the terminator search. A one-MiB read limit prevents a foreign clipboard allocation from causing an unbounded copy.
//! Dialog buffers hold UTF-16 paths. Conversion through OsString preserves native Windows path spelling without a lossy Unicode conversion. Dialog cancellation returns None; a nonzero common-dialog error becomes an error. OFN_NOCHANGEDIR prevents file selection from changing the process directory.

use std::ffi::c_void;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use crate::core::{Error, Result};
use crate::platform::win32::{ffi::HWND, wide};

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_EXPLORER: u32 = 0x0008_0000;
const OFN_ENABLESIZING: u32 = 0x0080_0000;

#[link(name = "kernel32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalFree(memory: *mut c_void) -> *mut c_void;
    fn GlobalLock(memory: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(memory: *mut c_void) -> i32;
    fn GlobalSize(memory: *mut c_void) -> usize;
}

#[link(name = "user32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn OpenClipboard(owner: HWND) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
}

#[repr(C)]
#[allow(non_snake_case)]
struct OpenFileName {
    lStructSize: u32,
    hwndOwner: HWND,
    hInstance: *mut c_void,
    lpstrFilter: *const u16,
    lpstrCustomFilter: *mut u16,
    nMaxCustFilter: u32,
    nFilterIndex: u32,
    lpstrFile: *mut u16,
    nMaxFile: u32,
    lpstrFileTitle: *mut u16,
    nMaxFileTitle: u32,
    lpstrInitialDir: *const u16,
    lpstrTitle: *const u16,
    Flags: u32,
    nFileOffset: u16,
    nFileExtension: u16,
    lpstrDefExt: *const u16,
    lCustData: isize,
    lpfnHook: Option<unsafe extern "system" fn(HWND, u32, usize, isize) -> usize>,
    lpTemplateName: *const u16,
    pvReserved: *mut c_void,
    dwReserved: u32,
    FlagsEx: u32,
}

#[link(name = "comdlg32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn GetOpenFileNameW(info: *mut OpenFileName) -> i32;
    fn GetSaveFileNameW(info: *mut OpenFileName) -> i32;
    fn CommDlgExtendedError() -> u32;
}

/// An open clipboard lease. Drop closes only a successfully opened clipboard.
struct Clipboard;

impl Clipboard {
    fn open(owner: HWND) -> Result<Self> {
        if unsafe { OpenClipboard(owner) } == 0 {
            return Err(Error::platform("clipboard is unavailable"));
        }
        Ok(Self)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard(); }
    }
}

/// Local ownership of a movable allocation, before clipboard transfer.
struct Allocation(*mut c_void);

impl Drop for Allocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0); }
        }
    }
}

/// Lock lease for either locally owned or clipboard-owned storage.
struct Locked {
    handle: *mut c_void,
    address: *mut c_void,
}

impl Locked {
    fn new(handle: *mut c_void) -> Result<Self> {
        let address = unsafe { GlobalLock(handle) };
        if address.is_null() {
            return Err(Error::platform("cannot lock clipboard storage"));
        }
        Ok(Self { handle, address })
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Zero also reports that the final lock was released. The return value alone is therefore not a failure indicator for GlobalUnlock.
        unsafe { GlobalUnlock(self.handle); }
    }
}

/// Copies text with CRLF line endings into the system clipboard.
/// owner is the application's live HWND. Embedded NUL cannot be represented by CF_UNICODETEXT and is rejected before existing clipboard data is cleared.
pub fn copy_text(owner: HWND, text: &str) -> Result<()> {
    if owner.is_null() {
        return Err(Error::platform("clipboard write requires a live window"));
    }
    if text.contains('\0') {
        return Err(Error::data("clipboard text contains NUL"));
    }

    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let native = normalized.replace('\n', "\r\n");
    let units = wide(&native);
    let bytes = units.len().checked_mul(2)
        .ok_or_else(|| Error::data("clipboard text is too large"))?;

    let mut allocation = Allocation(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) });
    if allocation.0.is_null() {
        return Err(Error::platform("cannot allocate clipboard storage"));
    }

    {
        let locked = Locked::new(allocation.0)?;
        unsafe {
            std::ptr::copy_nonoverlapping(
                units.as_ptr(), locked.address as *mut u16, units.len(),
            );
        }
    }

    let _clipboard = Clipboard::open(owner)?;
    if unsafe { EmptyClipboard() } == 0 {
        return Err(Error::platform("cannot empty clipboard"));
    }
    if unsafe { SetClipboardData(CF_UNICODETEXT, allocation.0) }.is_null() {
        return Err(Error::platform("cannot publish clipboard text"));
    }

    allocation.0 = std::ptr::null_mut();
    Ok(())
}

/// Reads available Unicode text and normalizes line endings to LF.
/// Missing text format returns None. Malformed termination or an oversized allocation returns an error. Invalid UTF-16 units use replacement characters.
pub fn paste_text(owner: HWND) -> Result<Option<String>> {
    let _clipboard = Clipboard::open(owner)?;
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return Ok(None);
    }

    let bytes = unsafe { GlobalSize(handle) };
    if bytes < 2 || bytes > MAX_CLIPBOARD_BYTES || bytes % 2 != 0 {
        return Err(Error::data("clipboard text allocation has an invalid size"));
    }

    let locked = Locked::new(handle)?;
    let units = unsafe {
        std::slice::from_raw_parts(locked.address as *const u16, bytes / 2)
    };
    let end = units.iter().position(|unit| *unit == 0)
        .ok_or_else(|| Error::data("clipboard text is not terminated"))?;
    let text = String::from_utf16_lossy(&units[..end]);
    Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")))
}

#[derive(Clone, Copy)]
pub enum FileKind {
    Text,
    Wave,
    Bitmap,
}

/// Selects one path using a modal dialog owned by the application window.
/// Native modal processing continues while the dialog is open. The returned path is submitted to the CPU worker, which performs the file I/O.
pub fn choose_file(
    owner: HWND,
    save: bool,
    kind: FileKind,
    suggested: &str,
) -> Result<Option<PathBuf>> {
    if owner.is_null() {
        return Err(Error::platform("file dialog requires a live window"));
    }

    let (filter, extension) = match kind {
        FileKind::Text => (
            "UTF-8 text (*.txt)\0*.txt\0All files (*.*)\0*.*\0\0",
            "txt",
        ),
        FileKind::Wave => (
            "Wave audio (*.wav)\0*.wav\0All files (*.*)\0*.*\0\0",
            "wav",
        ),
        FileKind::Bitmap if !save => (
            "Images (*.bmp;*.jpg;*.jpeg;*.png)\0*.bmp;*.jpg;*.jpeg;*.png\0All files (*.*)\0*.*\0\0",
            "bmp",
        ),
        FileKind::Bitmap => (
            "Bitmap image (*.bmp)\0*.bmp\0All files (*.*)\0*.*\0\0",
            "bmp",
        ),
    };
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let extension = wide(extension);
    let title = wide(if save { "Save file" } else { "Open file" });
    let mut path = vec![0u16; 32768];

    if !suggested.is_empty() {
        let initial: Vec<u16> = std::ffi::OsStr::new(suggested).encode_wide().collect();
        if initial.len() >= path.len() {
            return Err(Error::data("suggested path is too long"));
        }
        path[..initial.len()].copy_from_slice(&initial);
    }

    let flags = OFN_EXPLORER | OFN_ENABLESIZING | OFN_NOCHANGEDIR
        | OFN_PATHMUSTEXIST
        | if save { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST };

    let mut info = OpenFileName {
        lStructSize: std::mem::size_of::<OpenFileName>() as u32,
        hwndOwner: owner,
        hInstance: std::ptr::null_mut(),
        lpstrFilter: filter.as_ptr(),
        lpstrCustomFilter: std::ptr::null_mut(),
        nMaxCustFilter: 0,
        nFilterIndex: 1,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrFileTitle: std::ptr::null_mut(),
        nMaxFileTitle: 0,
        lpstrInitialDir: std::ptr::null(),
        lpstrTitle: title.as_ptr(),
        Flags: flags,
        nFileOffset: 0,
        nFileExtension: 0,
        lpstrDefExt: extension.as_ptr(),
        lCustData: 0,
        lpfnHook: None,
        lpTemplateName: std::ptr::null(),
        pvReserved: std::ptr::null_mut(),
        dwReserved: 0,
        FlagsEx: 0,
    };

    let accepted = unsafe {
        if save { GetSaveFileNameW(&mut info) } else { GetOpenFileNameW(&mut info) }
    };
    if accepted == 0 {
        let code = unsafe { CommDlgExtendedError() };
        if code == 0 {
            return Ok(None);
        }
        return Err(Error::with_code(
            crate::core::error::Category::Platform,
            "file dialog failed", code as i64,
        ));
    }

    let end = path.iter().position(|unit| *unit == 0)
        .ok_or_else(|| Error::platform("file dialog returned an unterminated path"))?;
    Ok(Some(PathBuf::from(std::ffi::OsString::from_wide(&path[..end]))))
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn file_dialog_layout_matches_64_bit_windows() {
        assert_eq!(size_of::<OpenFileName>(), 152);
        assert_eq!(offset_of!(OpenFileName, hwndOwner), 8);
        assert_eq!(offset_of!(OpenFileName, lpstrFile), 48);
        assert_eq!(offset_of!(OpenFileName, Flags), 96);
        assert_eq!(offset_of!(OpenFileName, lpfnHook), 120);
        assert_eq!(offset_of!(OpenFileName, FlagsEx), 148);
    }
}