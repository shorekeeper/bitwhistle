//! WinMM waveform and event ABI.
//! The application submits mono, signed 16-bit PCM at 48000 samples per second. WAVEFORMATEX is an eighteen-byte packed record. Wave headers retain native pointer-sized fields and occupy forty-eight bytes on 64-bit Windows.
//! Input and output capabilities expose fixed UTF-16 device names. Opening the requested PCM format is the authoritative format check; the legacy format masks are informational.
//! Callbacks receive pointer-sized instance and buffer arguments. A callback reads those arguments and signals an event.

#![allow(dead_code)]

use std::ffi::c_void;

pub type Handle = *mut c_void;
pub type MmResult = u32;

pub const WAVE_MAPPER: u32 = u32::MAX;
pub const CALLBACK_FUNCTION: u32 = 0x0003_0000;
pub const WIM_DATA: u32 = 0x03C0;
pub const WOM_DONE: u32 = 0x03BD;
pub const WAIT_OBJECT_0: u32 = 0;
pub const WAIT_TIMEOUT: u32 = 258;
pub const WAIT_FAILED: u32 = u32::MAX;

#[repr(C, packed)]
pub struct WaveFormat {
    pub tag: u16,
    pub channels: u16,
    pub samples_per_second: u32,
    pub bytes_per_second: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub extra_bytes: u16,
}

impl WaveFormat {
    pub fn mono_pcm() -> Self {
        Self {
            tag: 1,
            channels: 1,
            samples_per_second: 48000,
            bytes_per_second: 96000,
            block_align: 2,
            bits_per_sample: 16,
            extra_bytes: 0,
        }
    }
}

#[repr(C)]
pub struct WaveHeader {
    pub data: *mut u8,
    pub buffer_bytes: u32,
    pub recorded_bytes: u32,
    pub user: usize,
    pub flags: u32,
    pub loops: u32,
    pub next: *mut WaveHeader,
    pub reserved: usize,
}

#[repr(C)]
pub struct InputCaps {
    pub manufacturer: u16,
    pub product: u16,
    pub driver_version: u32,
    pub name: [u16; 32],
    pub formats: u32,
    pub channels: u16,
    pub reserved: u16,
}

#[repr(C)]
pub struct OutputCaps {
    pub manufacturer: u16,
    pub product: u16,
    pub driver_version: u32,
    pub name: [u16; 32],
    pub formats: u32,
    pub channels: u16,
    pub reserved: u16,
    pub support: u32,
}

#[link(name = "kernel32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    pub fn CreateEventW(
        attributes: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> Handle;
    pub fn SetEvent(event: Handle) -> i32;
    pub fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    pub fn CloseHandle(handle: Handle) -> i32;
}

#[link(name = "winmm.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    pub fn waveInGetNumDevs() -> u32;
    pub fn waveOutGetNumDevs() -> u32;
    pub fn waveInGetDevCapsW(id: usize, caps: *mut InputCaps, bytes: u32) -> MmResult;
    pub fn waveOutGetDevCapsW(id: usize, caps: *mut OutputCaps, bytes: u32) -> MmResult;

    pub fn waveInOpen(
        handle: *mut Handle,
        id: u32,
        format: *const WaveFormat,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> MmResult;
    pub fn waveOutOpen(
        handle: *mut Handle,
        id: u32,
        format: *const WaveFormat,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> MmResult;

    pub fn waveInPrepareHeader(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    pub fn waveInUnprepareHeader(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    pub fn waveInAddBuffer(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    pub fn waveInStart(handle: Handle) -> MmResult;
    pub fn waveInReset(handle: Handle) -> MmResult;
    pub fn waveInClose(handle: Handle) -> MmResult;

    pub fn waveOutPrepareHeader(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    pub fn waveOutUnprepareHeader(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    pub fn waveOutWrite(
        handle: Handle, header: *mut WaveHeader, bytes: u32,
    ) -> MmResult;
    /// Read-only queries on an opened waveform output.
    /// GetID reports the WinMM device identity associated with the handle. GetVolume packs left-channel volume into the low word and right-channel volume into the high word, each ranging from zero through 0xFFFF. These values describe WinMM waveform volume.
    pub fn waveOutGetID(handle: Handle, id: *mut u32) -> MmResult;
    pub fn waveOutGetVolume(handle: Handle, volume: *mut u32) -> MmResult;
    pub fn waveOutReset(handle: Handle) -> MmResult;
    pub fn waveOutClose(handle: Handle) -> MmResult;
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn audio_records_match_windows_abi() {
        assert_eq!(size_of::<WaveFormat>(), 18);
        assert_eq!(offset_of!(WaveFormat, samples_per_second), 4);
        assert_eq!(offset_of!(WaveFormat, extra_bytes), 16);

        assert_eq!(size_of::<WaveHeader>(), 48);
        assert_eq!(offset_of!(WaveHeader, data), 0);
        assert_eq!(offset_of!(WaveHeader, recorded_bytes), 12);
        assert_eq!(offset_of!(WaveHeader, user), 16);
        assert_eq!(offset_of!(WaveHeader, flags), 24);
        assert_eq!(offset_of!(WaveHeader, next), 32);

        assert_eq!(size_of::<InputCaps>(), 80);
        assert_eq!(size_of::<OutputCaps>(), 84);
        assert_eq!(offset_of!(InputCaps, name), 8);
        assert_eq!(offset_of!(OutputCaps, support), 80);
    }
}