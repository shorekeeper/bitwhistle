//! Worker-owned WASAPI capture and rendering without SDK bindings.
//! Every COM initialization, endpoint interface and audio-client call originates on the audio owner thread. Each stream holds a balanced MTA initialization lease. COM references are released before that lease; Rc markers prevent transferring interfaces to another thread.
//! Enumeration uses active IMMDevice endpoints and their stable endpoint IDs. Default selection resolves the multimedia-role endpoint at open time. A saved non-default ID is opened directly and must still be active. Enumeration indices and friendly names are display metadata. An unavailable endpoint is an explicit error.
//! Shared mode requests 48000 Hz mono signed 16-bit PCM and enables the Windows engine's automatic format conversion and sample-rate conversion quality flag. Device volume, session mute, enhancements, PTT and ducking keep their system state. Shared output diagnostics read the session volume and mute state when available.
//! Exclusive mode negotiates a supported 48000 Hz PCM or float endpoint format. Candidate formats include the endpoint mix layout at 48000 Hz, stereo PCM16 and mono PCM16. PCM containers of 16, 24 or 32 bits and float32 are supported, with one through eight interleaved channels. An endpoint without a supported 48000 Hz format is refused; modem frequencies and physical sample timing stay exact.
//! Rendering duplicates the mono signal into each endpoint channel. Capture averages the first two channels when at least two are present, otherwise reads its mono channel. Remaining surround channels are excluded. Converted capture values are clamped and rounded to the application's signed PCM16 representation before its existing digital input gain is applied. Input meters therefore describe converted mono PCM.
//! Native buffers are owned by WASAPI. GetBuffer pointers are borrowed only until the matching ReleaseBuffer. Native rendering copies from application storage. Capture publishes reusable 2048-sample PcmBlocks through the existing bounded channel. Discontinuity flags discard partial blocks and introduce a sequence gap after the initial native packet.
//! Streams use timer-driven buffers. The owner polls at two milliseconds while WASAPI is active. A nominal 100 ms native buffer provides scheduling margin; actual capacity is obtained from IAudioClient. Exclusive alignment failure is retried with a fresh client and the reported aligned frame count. Unsupported formats and endpoint-in-use errors remain explicit failures.
//! Output completion requires all prepared samples to have been submitted and GetCurrentPadding to reach zero. Stop and resource release follow that native drain observation. Cancellation stops immediately through the same audio owner's close path.
//! COM methods use published inherited vtable slots and system calling convention. WAVEFORMATEX bytes are serialized explicitly in aligned storage. PROPVARIANT storage is initialized and cleared even when property retrieval fails. Only owned strings, PCM and device records leave enumeration calls.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::mpsc;

use crate::config::{AudioBackend, AudioSettings};
use crate::core::{Error, Result};

use super::{Chunk, DeviceInfo, Devices, Level, PcmPool, BLOCK_SAMPLES, SAMPLE_RATE};

type Native = *mut c_void;
type Hresult = i32;

const ACTIVE: u32 = 1;
const SHARED: u32 = 0;
const EXCLUSIVE: u32 = 1;
const AUTO_CONVERT_PCM: u32 = 0x8000_0000;
const DEFAULT_SRC_QUALITY: u32 = 0x0800_0000;
const BUFFER_NOT_ALIGNED: u32 = 0x8889_0019;
const DISCONTINUITY: u32 = 1;
const SILENT: u32 = 2;
const TIMESTAMP_ERROR: u32 = 4;
const HNS_PER_SECOND: i64 = 10_000_000;
const NOMINAL_BUFFER_HNS: i64 = 1_000_000;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Guid {
    first: u32,
    second: u16,
    third: u16,
    tail: [u8; 8],
}

const ENUMERATOR_CLASS: Guid = Guid {
    first: 0xBCDE0395,
    second: 0xE52F,
    third: 0x467C,
    tail: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
const ENUMERATOR_INTERFACE: Guid = Guid {
    first: 0xA95664D2,
    second: 0x9614,
    third: 0x4F35,
    tail: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
const AUDIO_CLIENT: Guid = Guid {
    first: 0x1CB9AD4C,
    second: 0xDBFA,
    third: 0x4C32,
    tail: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
};
const CAPTURE_CLIENT: Guid = Guid {
    first: 0xC8ADBD64,
    second: 0xE71E,
    third: 0x48A0,
    tail: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
};
const RENDER_CLIENT: Guid = Guid {
    first: 0xF294ACFC,
    second: 0x3146,
    third: 0x4483,
    tail: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
};
const SIMPLE_VOLUME: Guid = Guid {
    first: 0x87CE5498,
    second: 0x68D6,
    third: 0x44E5,
    tail: [0x92, 0x15, 0x6D, 0xA4, 0x7E, 0xF8, 0x83, 0xD8],
};
const FRIENDLY_NAME: PropertyKey = PropertyKey {
    format: Guid {
        first: 0xA45C254E,
        second: 0xDF1C,
        third: 0x4EFD,
        tail: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    },
    id: 14,
};

#[link(name = "ole32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn CoInitializeEx(reserved: Native, flags: u32) -> Hresult;
    fn CoUninitialize();
    fn CoCreateInstance(
        class: *const Guid,
        outer: Native,
        context: u32,
        interface: *const Guid,
        object: *mut Native,
    ) -> Hresult;
    fn CoTaskMemFree(memory: Native);
    fn PropVariantClear(value: *mut PropertyValue) -> Hresult;
}

fn check(operation: &str, result: Hresult) -> Result<()> {
    if result >= 0 {
        Ok(())
    } else {
        Err(Error::with_code(
            crate::core::error::Category::Platform,
            format!("{} failed: HRESULT 0x{:08X}", operation, result as u32),
            result as i64,
        ))
    }
}

struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn new() -> Result<Self> {
        check("WASAPI CoInitializeEx", unsafe {
            CoInitializeEx(std::ptr::null_mut(), 0)
        })?;
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize(); }
    }
}

#[repr(C)]
struct Interface {
    table: *const *const c_void,
}

struct Com {
    pointer: Native,
    _thread: PhantomData<Rc<()>>,
}

impl Com {
    fn created(operation: &str, result: Hresult, pointer: Native) -> Result<Self> {
        let value = Self { pointer, _thread: PhantomData };
        check(operation, result)?;
        if pointer.is_null() {
            return Err(Error::platform(format!(
                "{} returned a null interface", operation,
            )));
        }
        Ok(value)
    }

    /// Private callers supply the published slot and exact interface signature. The owned COM reference keeps its vtable alive throughout this call.
    unsafe fn method<F: Copy>(&self, slot: usize) -> F {
        assert!(!self.pointer.is_null());
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<Native>());
        let interface = self.pointer as *const Interface;
        let address = *(*interface).table.add(slot);
        assert!(!address.is_null());
        std::mem::transmute_copy(&address)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            type Release = unsafe extern "system" fn(Native) -> u32;
            unsafe {
                let release: Release = self.method(2);
                release(self.pointer);
            }
        }
    }
}

struct TaskMemory(Native);

impl Drop for TaskMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(self.0); }
        }
    }
}

#[repr(C)]
struct PropertyKey {
    format: Guid,
    id: u32,
}

/// Only the LPWSTR property form is read. All union storage starts initialized and PropVariantClear releases native ownership for every returned form.
#[repr(C)]
struct PropertyValue {
    kind: u16,
    reserved: [u16; 3],
    value: [u64; 2],
}

impl PropertyValue {
    fn empty() -> Self {
        Self { kind: 0, reserved: [0; 3], value: [0; 2] }
    }
}

impl Drop for PropertyValue {
    fn drop(&mut self) {
        unsafe {
            PropVariantClear(self);
        }
    }
}

/// Reads a native terminated string while its COM/task-memory owner is alive. The search bound prevents unbounded copying from a malformed native record.
unsafe fn string(pointer: *const u16) -> Result<String> {
    if pointer.is_null() {
        return Err(Error::platform("WASAPI returned a null string"));
    }
    let mut length = 0usize;
    while length < 32768 {
        if pointer.add(length).read() == 0 {
            let units = std::slice::from_raw_parts(pointer, length);
            return String::from_utf16(units)
                .map_err(|_| Error::platform("WASAPI string is invalid UTF-16"));
        }
        length += 1;
    }
    Err(Error::platform("WASAPI string exceeds its termination bound"))
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Copy)]
enum Flow {
    Render,
    Capture,
}

impl Flow {
    fn code(self) -> u32 {
        match self {
            Self::Render => 0,
            Self::Capture => 1,
        }
    }
}

fn enumerator() -> Result<Com> {
    let mut pointer = std::ptr::null_mut();
    let result = unsafe {
        CoCreateInstance(
            &ENUMERATOR_CLASS,
            std::ptr::null_mut(),
            1,
            &ENUMERATOR_INTERFACE,
            &mut pointer,
        )
    };
    Com::created("MMDevice enumerator", result, pointer)
}

fn endpoint_id(device: &Com) -> Result<String> {
    type GetId = unsafe extern "system" fn(Native, *mut *mut u16) -> Hresult;
    let mut pointer = std::ptr::null_mut();
    let result = unsafe {
        let get: GetId = device.method(5);
        get(device.pointer, &mut pointer)
    };
    let memory = TaskMemory(pointer as Native);
    check("IMMDevice::GetId", result)?;
    unsafe { string(memory.0 as *const u16) }
}

fn endpoint_name(device: &Com) -> Result<String> {
    type OpenStore = unsafe extern "system" fn(Native, u32, *mut Native) -> Hresult;
    let mut pointer = std::ptr::null_mut();
    let result = unsafe {
        let open: OpenStore = device.method(4);
        open(device.pointer, 0, &mut pointer)
    };
    let store = Com::created("IMMDevice property store", result, pointer)?;

    type GetValue = unsafe extern "system" fn(
        Native, *const PropertyKey, *mut PropertyValue,
    ) -> Hresult;
    let mut value = PropertyValue::empty();
    let result = unsafe {
        let get: GetValue = store.method(5);
        get(store.pointer, &FRIENDLY_NAME, &mut value)
    };
    check("WASAPI endpoint friendly name", result)?;
    if value.kind != 31 {
        return Err(Error::platform("WASAPI friendly name is not LPWSTR"));
    }
    unsafe { string(value.value[0] as *const u16) }
}

fn enumerate_flow(enumerator: &Com, flow: Flow) -> Result<Vec<DeviceInfo>> {
    type Enumerate = unsafe extern "system" fn(
        Native, u32, u32, *mut Native,
    ) -> Hresult;
    let mut pointer = std::ptr::null_mut();
    let result = unsafe {
        let enumerate: Enumerate = enumerator.method(3);
        enumerate(enumerator.pointer, flow.code(), ACTIVE, &mut pointer)
    };
    let collection = Com::created("active WASAPI endpoints", result, pointer)?;

    type GetCount = unsafe extern "system" fn(Native, *mut u32) -> Hresult;
    let mut count = 0;
    check("WASAPI endpoint count", unsafe {
        let get: GetCount = collection.method(3);
        get(collection.pointer, &mut count)
    })?;
    if count > 1024 {
        return Err(Error::platform("WASAPI endpoint count exceeds its bound"));
    }

    let mut devices = Vec::with_capacity(count as usize + 1);
    devices.push(DeviceInfo {
        id: u32::MAX,
        name: String::new(),
        endpoint: String::new(),
    });

    type Item = unsafe extern "system" fn(Native, u32, *mut Native) -> Hresult;
    for index in 0..count {
        let mut pointer = std::ptr::null_mut();
        let result = unsafe {
            let item: Item = collection.method(4);
            item(collection.pointer, index, &mut pointer)
        };
        let device = Com::created("WASAPI endpoint item", result, pointer)?;
        let endpoint = endpoint_id(&device)?;
        let name = endpoint_name(&device)?;
        devices.push(DeviceInfo { id: index, name, endpoint });
    }
    Ok(devices)
}

pub(super) fn enumerate() -> Result<Devices> {
    let _apartment = Apartment::new()?;
    let enumerator = enumerator()?;
    Ok(Devices {
        inputs: enumerate_flow(&enumerator, Flow::Capture)?,
        outputs: enumerate_flow(&enumerator, Flow::Render)?,
    })
}

fn selected_device(
    enumerator: &Com,
    settings: &AudioSettings,
    flow: Flow,
) -> Result<Com> {
    let (endpoint, index, name) = match flow {
        Flow::Capture => (
            &settings.input_endpoint, settings.input_index, &settings.input_name,
        ),
        Flow::Render => (
            &settings.output_endpoint, settings.output_index, &settings.output_name,
        ),
    };
    let mut pointer = std::ptr::null_mut();

    let result = if !endpoint.is_empty() {
        let endpoint = wide(endpoint);
        type GetDevice = unsafe extern "system" fn(
            Native, *const u16, *mut Native,
        ) -> Hresult;
        unsafe {
            let get: GetDevice = enumerator.method(5);
            get(enumerator.pointer, endpoint.as_ptr(), &mut pointer)
        }
    } else if index == -1 && name.is_empty() {
        type GetDefault = unsafe extern "system" fn(
            Native, u32, u32, *mut Native,
        ) -> Hresult;
        unsafe {
            let get: GetDefault = enumerator.method(4);
            // eMultimedia, matching a generic playback/capture default.
            get(enumerator.pointer, flow.code(), 1, &mut pointer)
        }
    } else {
        return Err(Error::platform(
            "saved device has no WASAPI endpoint ID; select an endpoint or Windows default",
        ));
    };

    let device = Com::created("selected WASAPI endpoint", result, pointer)?;
    type GetState = unsafe extern "system" fn(Native, *mut u32) -> Hresult;
    let mut state = 0;
    check("WASAPI endpoint state", unsafe {
        let get: GetState = device.method(6);
        get(device.pointer, &mut state)
    })?;
    if state & ACTIVE == 0 {
        return Err(Error::platform("selected WASAPI endpoint is not active"));
    }
    Ok(device)
}

fn activate_client(device: &Com) -> Result<Com> {
    type Activate = unsafe extern "system" fn(
        Native, *const Guid, u32, Native, *mut Native,
    ) -> Hresult;
    let mut pointer = std::ptr::null_mut();
    let result = unsafe {
        let activate: Activate = device.method(3);
        activate(
            device.pointer, &AUDIO_CLIENT, 23,
            std::ptr::null_mut(), &mut pointer,
        )
    };
    Com::created("IAudioClient activation", result, pointer)
}

#[repr(C, align(8))]
#[derive(Clone)]
struct FormatBytes {
    bytes: [u8; 40],
}

#[derive(Clone, Copy)]
enum Encoding {
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

#[derive(Clone)]
struct Format {
    native: FormatBytes,
    channels: usize,
    block_align: usize,
    encoding: Encoding,
}

impl Format {
    fn pcm16(channels: u16) -> Self {
        let mut bytes = [0u8; 40];
        bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&channels.to_le_bytes());
        bytes[4..8].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
        bytes[8..12].copy_from_slice(&(SAMPLE_RATE * channels as u32 * 2).to_le_bytes());
        bytes[12..14].copy_from_slice(&(channels * 2).to_le_bytes());
        bytes[14..16].copy_from_slice(&16u16.to_le_bytes());
        Self {
            native: FormatBytes { bytes },
            channels: channels as usize,
            block_align: channels as usize * 2,
            encoding: Encoding::Pcm16,
        }
    }

    fn pointer(&self) -> *const c_void {
        self.native.bytes.as_ptr() as *const c_void
    }

    /// Copies the engine-owned WAVEFORMATEX/EXTENSIBLE before its task-memory allocation is released. Candidate rate is explicitly set to 48000 Hz.
    unsafe fn mix(client: &Com) -> Result<Self> {
        type GetMix = unsafe extern "system" fn(Native, *mut Native) -> Hresult;
        let mut pointer = std::ptr::null_mut();
        let result = {
            let get: GetMix = client.method(8);
            get(client.pointer, &mut pointer)
        };
        let memory = TaskMemory(pointer);
        check("IAudioClient::GetMixFormat", result)?;
        if memory.0.is_null() {
            return Err(Error::platform("WASAPI mix format is null"));
        }

        let mut bytes = [0u8; 40];
        std::ptr::copy_nonoverlapping(memory.0 as *const u8, bytes.as_mut_ptr(), 18);
        let extra = u16::from_le_bytes([bytes[16], bytes[17]]) as usize;
        if extra > 22 {
            return Err(Error::platform("WASAPI mix format extension is unsupported"));
        }
        if extra != 0 {
            std::ptr::copy_nonoverlapping(
                (memory.0 as *const u8).add(18), bytes.as_mut_ptr().add(18), extra,
            );
        }

        let channels = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
        let bits = u16::from_le_bytes([bytes[14], bytes[15]]) as usize;
        let align = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
        let tag = u16::from_le_bytes([bytes[0], bytes[1]]);
        if !(1..=8).contains(&channels)
            || ![16, 24, 32].contains(&bits)
            || align != channels * (bits / 8)
        {
            return Err(Error::platform("WASAPI mix channel or sample layout is unsupported"));
        }

        let subtype = if tag == 0xFFFE {
            if extra != 22 {
                return Err(Error::platform("WASAPI extensible format is incomplete"));
            }
            let valid = u16::from_le_bytes([bytes[18], bytes[19]]) as usize;
            if valid == 0 || valid > bits {
                return Err(Error::platform("WASAPI valid-bit count is invalid"));
            }
            let expected_tail = [
                0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
            ];
            if bytes[28..40] != expected_tail {
                return Err(Error::platform("WASAPI sample subtype is unsupported"));
            }
            u32::from_le_bytes(bytes[24..28].try_into().unwrap())
        } else {
            tag as u32
        };

        let encoding = match (subtype, bits) {
            (1, 16) => Encoding::Pcm16,
            (1, 24) => Encoding::Pcm24,
            (1, 32) => Encoding::Pcm32,
            (3, 32) => Encoding::Float32,
            _ => return Err(Error::platform("WASAPI sample encoding is unsupported")),
        };

        bytes[4..8].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
        bytes[8..12].copy_from_slice(&(SAMPLE_RATE * align as u32).to_le_bytes());
        Ok(Self {
            native: FormatBytes { bytes },
            channels,
            block_align: align,
            encoding,
        })
    }

    fn description(&self) -> String {
        let encoding = match self.encoding {
            Encoding::Pcm16 => "PCM16",
            Encoding::Pcm24 => "PCM24",
            Encoding::Pcm32 => "PCM32",
            Encoding::Float32 => "float32",
        };
        format!(
            "{} Hz {} channels {} align={}",
            SAMPLE_RATE, self.channels, encoding, self.block_align,
        )
    }

    /// Reads an interleaved native sample during one capture-buffer lease. Nonfinite float values become silence.
    unsafe fn read_sample(&self, pointer: *const u8) -> f64 {
        match self.encoding {
            Encoding::Pcm16 => pointer.cast::<i16>().read_unaligned() as f64 / 32768.0,
            Encoding::Pcm24 => {
                let value = pointer.read() as u32
                    | ((pointer.add(1).read() as u32) << 8)
                    | ((pointer.add(2).read() as u32) << 16);
                ((value << 8) as i32 >> 8) as f64 / 8_388_608.0
            }
            Encoding::Pcm32 => {
                pointer.cast::<i32>().read_unaligned() as f64 / 2_147_483_648.0
            }
            Encoding::Float32 => {
                let value = pointer.cast::<f32>().read_unaligned();
                if value.is_finite() { value as f64 } else { 0.0 }
            }
        }
    }

    unsafe fn capture_frame(&self, pointer: *const u8) -> i16 {
        let first = self.read_sample(pointer);
        let value = if self.channels >= 2 {
            let channel_bytes = self.block_align / self.channels;
            (first + self.read_sample(pointer.add(channel_bytes))) * 0.5
        } else {
            first
        };
        (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16
    }

    /// Writes one application sample into every native output channel. Extensible PCM valid bits occupy the high bits of their container.
    unsafe fn render_frame(&self, pointer: *mut u8, sample: i16) {
        let bytes = self.block_align / self.channels;
        for channel in 0..self.channels {
            let destination = pointer.add(channel * bytes);
            match self.encoding {
                Encoding::Pcm16 => destination.cast::<i16>().write_unaligned(sample),
                Encoding::Pcm24 => {
                    let value = ((sample as i32) << 8).to_le_bytes();
                    std::ptr::copy_nonoverlapping(value.as_ptr(), destination, 3);
                }
                Encoding::Pcm32 => {
                    destination.cast::<i32>().write_unaligned((sample as i32) << 16);
                }
                Encoding::Float32 => {
                    destination.cast::<f32>().write_unaligned(sample as f32 / 32768.0);
                }
            }
        }
    }
}

fn supported(client: &Com, format: &Format) -> bool {
    type IsSupported = unsafe extern "system" fn(
        Native, u32, *const c_void, *mut Native,
    ) -> Hresult;
    unsafe {
        let query: IsSupported = client.method(7);
        query(client.pointer, EXCLUSIVE, format.pointer(), std::ptr::null_mut()) == 0
    }
}

fn exclusive_format(client: &Com) -> Result<Format> {
    let mut candidates = Vec::with_capacity(4);
    if let Ok(mix) = unsafe { Format::mix(client) } {
        candidates.push(mix);
    }
    candidates.push(Format::pcm16(2));
    candidates.push(Format::pcm16(1));

    for format in candidates {
        if supported(client, &format) {
            return Ok(format);
        }
    }
    Err(Error::platform(
        "WASAPI Exclusive endpoint does not support a compatible 48000 Hz format",
    ))
}

fn buffer_frames(client: &Com) -> Result<u32> {
    type GetSize = unsafe extern "system" fn(Native, *mut u32) -> Hresult;
    let mut frames = 0;
    check("IAudioClient::GetBufferSize", unsafe {
        let get: GetSize = client.method(4);
        get(client.pointer, &mut frames)
    })?;
    if frames == 0 || frames > SAMPLE_RATE {
        return Err(Error::platform("WASAPI native buffer exceeds one second or is empty"));
    }
    Ok(frames)
}

fn initialize_client(
    client: &Com,
    backend: AudioBackend,
    format: &Format,
    duration: i64,
    period: i64,
) -> Hresult {
    type Initialize = unsafe extern "system" fn(
        Native, u32, u32, i64, i64, *const c_void, *const Guid,
    ) -> Hresult;
    let exclusive = backend == AudioBackend::WasapiExclusive;
    unsafe {
        let initialize: Initialize = client.method(3);
        initialize(
            client.pointer,
            if exclusive { EXCLUSIVE } else { SHARED },
            if exclusive { 0 } else { AUTO_CONVERT_PCM | DEFAULT_SRC_QUALITY },
            duration,
            if exclusive { period } else { 0 },
            format.pointer(),
            std::ptr::null(),
        )
    }
}

struct Stream {
    // COM resources precede their balanced apartment lease in drop order.
    service: Com,
    client: Com,
    _device: Com,
    format: Format,
    buffer_frames: u32,
    started: bool,
    _apartment: Apartment,
}

impl Stream {
    fn open(
        settings: &AudioSettings,
        flow: Flow,
        service_id: &Guid,
    ) -> Result<(Self, String)> {
        let apartment = Apartment::new()?;
        let enumerator = enumerator()?;
        let device = selected_device(&enumerator, settings, flow)?;
        let id = endpoint_id(&device)?;
        let name = endpoint_name(&device)?;
        let mut client = activate_client(&device)?;
        let exclusive = settings.backend == AudioBackend::WasapiExclusive;

        let format = if exclusive {
            exclusive_format(&client)?
        } else {
            Format::pcm16(1)
        };

        let mut period = 0i64;
        if exclusive {
            type GetPeriod = unsafe extern "system" fn(
                Native, *mut i64, *mut i64,
            ) -> Hresult;
            let mut minimum = 0;
            check("IAudioClient::GetDevicePeriod", unsafe {
                let get: GetPeriod = client.method(9);
                get(client.pointer, &mut period, &mut minimum)
            })?;
            if period <= 0 || minimum <= 0 || period > HNS_PER_SECOND {
                return Err(Error::platform("WASAPI endpoint period is invalid"));
            }
        }

        let duration = if exclusive {
            let periods = (NOMINAL_BUFFER_HNS + period - 1) / period;
            periods * period
        } else {
            NOMINAL_BUFFER_HNS
        };
        let mut result = initialize_client(
            &client, settings.backend, &format, duration, period,
        );

        if exclusive && result as u32 == BUFFER_NOT_ALIGNED {
            let aligned = buffer_frames(&client)?;
            let duration = (
                aligned as i64 * HNS_PER_SECOND + SAMPLE_RATE as i64 / 2
            ) / SAMPLE_RATE as i64;
            crate::log_info!(
                "audio", "WASAPI Exclusive alignment retry frames={} duration_hns={}",
                aligned, duration,
            );
            client = activate_client(&device)?;
            result = initialize_client(
                &client, settings.backend, &format, duration, period.min(duration),
            );
        }
        check("WASAPI stream initialization", result)?;

        let frames = buffer_frames(&client)?;
        type GetService = unsafe extern "system" fn(
            Native, *const Guid, *mut Native,
        ) -> Hresult;
        let mut pointer = std::ptr::null_mut();
        let result = unsafe {
            let get: GetService = client.method(14);
            get(client.pointer, service_id, &mut pointer)
        };
        let service = Com::created("WASAPI stream service", result, pointer)?;

        crate::log_info!(
            "audio",
            "WASAPI open backend={:?} flow={} endpoint={:?} name={:?} \
             format={} native_frames={} native_ms={:.3}",
            settings.backend, flow.code(), id, name, format.description(),
            frames, frames as f64 * 1000.0 / SAMPLE_RATE as f64,
        );

        let stream = Self {
            service,
            client,
            _device: device,
            format,
            buffer_frames: frames,
            started: false,
            _apartment: apartment,
        };
        if !exclusive && matches!(flow, Flow::Render) {
            stream.log_session_volume();
        }
        Ok((stream, name))
    }

    fn log_session_volume(&self) {
        type GetService = unsafe extern "system" fn(
            Native, *const Guid, *mut Native,
        ) -> Hresult;
        let mut pointer = std::ptr::null_mut();
        let result = unsafe {
            let get: GetService = self.client.method(14);
            get(self.client.pointer, &SIMPLE_VOLUME, &mut pointer)
        };
        let volume = match Com::created("WASAPI session volume", result, pointer) {
            Ok(volume) => volume,
            Err(error) => {
                crate::log_warn!("audio", "session volume query unavailable: {}", error);
                return;
            }
        };

        type GetVolume = unsafe extern "system" fn(Native, *mut f32) -> Hresult;
        type GetMute = unsafe extern "system" fn(Native, *mut i32) -> Hresult;
        let mut level = 0.0f32;
        let mut muted = 0i32;
        let level_result = unsafe {
            let get: GetVolume = volume.method(4);
            get(volume.pointer, &mut level)
        };
        let mute_result = unsafe {
            let get: GetMute = volume.method(6);
            get(volume.pointer, &mut muted)
        };
        if level_result >= 0 && mute_result >= 0 {
            crate::log_info!(
                "audio", "WASAPI session volume={:.3} mute={}", level, muted != 0,
            );
        } else {
            crate::log_warn!(
                "audio", "session level queries failed volume=0x{:08X} mute=0x{:08X}",
                level_result as u32, mute_result as u32,
            );
        }
    }

    fn start(&mut self) -> Result<()> {
        type Start = unsafe extern "system" fn(Native) -> Hresult;
        check("IAudioClient::Start", unsafe {
            let start: Start = self.client.method(10);
            start(self.client.pointer)
        })?;
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if !self.started {
            return Ok(());
        }
        type Stop = unsafe extern "system" fn(Native) -> Hresult;
        check("IAudioClient::Stop", unsafe {
            let stop: Stop = self.client.method(11);
            stop(self.client.pointer)
        })?;
        self.started = false;
        Ok(())
    }

    fn padding(&self) -> Result<u32> {
        type Padding = unsafe extern "system" fn(Native, *mut u32) -> Hresult;
        let mut frames = 0;
        check("IAudioClient::GetCurrentPadding", unsafe {
            let get: Padding = self.client.method(6);
            get(self.client.pointer, &mut frames)
        })?;
        if frames > self.buffer_frames {
            return Err(Error::platform("WASAPI padding exceeds its native buffer"));
        }
        Ok(frames)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            crate::log_error!("audio", "WASAPI stop during release: {}", error);
        }
    }
}

pub(super) struct Capture {
    stream: Stream,
    raw: Vec<i16>,
    session: u64,
    sequence: u64,
    dropped: u64,
    gain: f64,
    packets: u64,
    discontinuities: u64,
}

impl Capture {
    pub fn open(settings: &AudioSettings, session: u64) -> Result<(Self, String)> {
        super::validate_gain(settings.input_gain_db, -24.0, 24.0)?;
        let (mut stream, name) = Stream::open(settings, Flow::Capture, &CAPTURE_CLIENT)?;
        stream.start()?;
        crate::log_info!(
            "audio", "WASAPI capture started session={} gain_db={:.1}",
            session, settings.input_gain_db,
        );

        Ok((Self {
            stream,
            raw: Vec::with_capacity(BLOCK_SAMPLES),
            session,
            sequence: 0,
            dropped: 0,
            gain: 10f64.powf(settings.input_gain_db as f64 / 20.0),
            packets: 0,
            discontinuities: 0,
        }, name))
    }

    fn publish(&mut self, sender: &mpsc::SyncSender<Chunk>, pool: &PcmPool) -> Result<()> {
        let sequence = self.sequence;
        self.sequence = self.sequence.saturating_add(1);

        if let Some(mut samples) = pool.take() {
            let raw_level = super::level(&self.raw);
            samples.fill_scaled(&self.raw, self.gain);
            let level = super::level(&samples);
            let chunk = Chunk {
                session: self.session,
                sequence,
                dropped: self.dropped,
                samples,
                level,
                raw_level,
                raw_rail_samples: raw_level.rail_samples,
            };
            match sender.try_send(chunk) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    self.dropped = self.dropped.saturating_add(1);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(Error::platform("WASAPI capture consumer disconnected"));
                }
            }
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
        self.raw.clear();
        Ok(())
    }

    unsafe fn consume(
        &mut self,
        pointer: *const u8,
        frames: u32,
        silent: bool,
        sender: &mpsc::SyncSender<Chunk>,
        pool: &PcmPool,
    ) -> Result<()> {
        if !silent && pointer.is_null() {
            return Err(Error::platform("WASAPI capture buffer is null without silence flag"));
        }
        for frame in 0..frames as usize {
            let sample = if silent {
                0
            } else {
                self.stream.format.capture_frame(
                    pointer.add(frame * self.stream.format.block_align),
                )
            };
            self.raw.push(sample);
            if self.raw.len() == BLOCK_SAMPLES {
                self.publish(sender, pool)?;
            }
        }
        Ok(())
    }

    /// Drains at most sixty-four native packets per owner iteration.
    /// ReleaseBuffer executes after conversion even if publication fails. References into native sample storage end before that release.
    pub fn pump(&mut self, sender: &mpsc::SyncSender<Chunk>, pool: &PcmPool) -> Result<()> {
        type NextPacket = unsafe extern "system" fn(Native, *mut u32) -> Hresult;
        type GetBuffer = unsafe extern "system" fn(
            Native, *mut *mut u8, *mut u32, *mut u32, *mut u64, *mut u64,
        ) -> Hresult;
        type ReleaseBuffer = unsafe extern "system" fn(Native, u32) -> Hresult;

        for _ in 0..64 {
            let mut available = 0;
            check("IAudioCaptureClient::GetNextPacketSize", unsafe {
                let next: NextPacket = self.stream.service.method(5);
                next(self.stream.service.pointer, &mut available)
            })?;
            if available == 0 {
                break;
            }

            let mut pointer = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            check("IAudioCaptureClient::GetBuffer", unsafe {
                let get: GetBuffer = self.stream.service.method(3);
                get(
                    self.stream.service.pointer, &mut pointer, &mut frames, &mut flags,
                    std::ptr::null_mut(), std::ptr::null_mut(),
                )
            })?;

            let result = if frames > self.stream.buffer_frames {
                Err(Error::platform("WASAPI capture packet exceeds its native buffer"))
            } else {
                if flags & DISCONTINUITY != 0 && self.packets != 0 {
                    self.raw.clear();
                    self.sequence = self.sequence.saturating_add(1);
                    self.dropped = self.dropped.saturating_add(1);
                    self.discontinuities = self.discontinuities.saturating_add(1);
                    crate::log_warn!(
                        "audio",
                        "WASAPI capture discontinuity session={} count={} sequence={}",
                        self.session, self.discontinuities, self.sequence,
                    );
                }
                if flags & TIMESTAMP_ERROR != 0 {
                    crate::log_warn!(
                        "audio", "WASAPI capture timestamp flag session={} packet={}",
                        self.session, self.packets,
                    );
                }
                self.packets = self.packets.saturating_add(1);
                unsafe {
                    self.consume(pointer, frames, flags & SILENT != 0, sender, pool)
                }
            };

            let released = unsafe {
                let release: ReleaseBuffer = self.stream.service.method(4);
                release(self.stream.service.pointer, frames)
            };
            result?;
            check("IAudioCaptureClient::ReleaseBuffer", released)?;
        }
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        crate::log_info!(
            "audio",
            "WASAPI capture close session={} blocks={} dropped={} \
             packets={} discontinuities={} partial_samples={}",
            self.session, self.sequence, self.dropped,
            self.packets, self.discontinuities, self.raw.len(),
        );
        self.stream.stop()
    }
}

pub(super) struct Playback {
    stream: Stream,
    samples: Vec<i16>,
    submitted: usize,
    completed: bool,
}

impl Playback {
    pub fn open(
        settings: &AudioSettings,
        samples: &[i16],
        plan: Option<super::vox::Plan>,
    ) -> Result<(Self, String, Level, u32)> {
        super::validate_gain(settings.output_gain_db, -60.0, 0.0)?;
        if samples.is_empty() || samples.len() > super::MAX_OUTPUT_SAMPLES {
            return Err(Error::data("output PCM length is empty or exceeds 32 MiB"));
        }

        let (samples, added) = super::vox::prepare(
            samples, plan, &settings.vox, settings.output_gain_db,
            super::MAX_OUTPUT_SAMPLES,
        )?;
        let meter = super::level(&samples);
        let warmup_ms = (added * 1000 / SAMPLE_RATE as usize) as u32;
        let (stream, name) = Stream::open(settings, Flow::Render, &RENDER_CLIENT)?;
        crate::log_info!(
            "audio",
            "WASAPI playback prepared samples={} duration_ms={:.3} gain_db={:.1} \
             prefix_ms={} rms_dbfs={:.1} peak_dbfs={:.1} rails={}",
            samples.len(), samples.len() as f64 * 1000.0 / SAMPLE_RATE as f64,
            settings.output_gain_db, warmup_ms,
            meter.rms_dbfs, meter.peak_dbfs, meter.rail_samples,
        );

        let mut playback = Self {
            stream, samples, submitted: 0, completed: false,
        };
        playback.fill(playback.stream.buffer_frames)?;
        playback.stream.start()?;
        crate::log_info!("audio", "WASAPI playback started queued_frames={}", playback.submitted);
        Ok((playback, name, meter, warmup_ms))
    }

    /// Copies only still-unsubmitted source frames into a native render lease. Final short buffers are allowed because streams are timer-driven.
    fn fill(&mut self, available: u32) -> Result<()> {
        let count = (self.samples.len() - self.submitted).min(available as usize);
        if count == 0 {
            return Ok(());
        }

        type GetBuffer = unsafe extern "system" fn(
            Native, u32, *mut *mut u8,
        ) -> Hresult;
        type ReleaseBuffer = unsafe extern "system" fn(Native, u32, u32) -> Hresult;
        let mut pointer = std::ptr::null_mut();
        check("IAudioRenderClient::GetBuffer", unsafe {
            let get: GetBuffer = self.stream.service.method(3);
            get(self.stream.service.pointer, count as u32, &mut pointer)
        })?;

        if pointer.is_null() {
            let result = unsafe {
                let release: ReleaseBuffer = self.stream.service.method(4);
                release(self.stream.service.pointer, count as u32, SILENT)
            };
            check("release null WASAPI render buffer", result)?;
            return Err(Error::platform("WASAPI render buffer is null"));
        }

        unsafe {
            for frame in 0..count {
                self.stream.format.render_frame(
                    pointer.add(frame * self.stream.format.block_align),
                    self.samples[self.submitted + frame],
                );
            }
        }
        check("IAudioRenderClient::ReleaseBuffer", unsafe {
            let release: ReleaseBuffer = self.stream.service.method(4);
            release(self.stream.service.pointer, count as u32, 0)
        })?;
        self.submitted += count;
        Ok(())
    }

    pub fn pump(&mut self) -> Result<()> {
        if self.completed {
            return Ok(());
        }
        let padding = self.stream.padding()?;
        if self.submitted == self.samples.len() {
            if padding == 0 {
                self.completed = true;
                crate::log_info!(
                    "audio", "WASAPI native output drained submitted_frames={}",
                    self.submitted,
                );
            }
        } else {
            self.fill(self.stream.buffer_frames - padding)?;
        }
        Ok(())
    }

    pub fn finished(&self) -> bool {
        self.completed
    }

    pub fn close(mut self) -> Result<()> {
        crate::log_info!(
            "audio", "WASAPI playback close completed={} submitted={} total={}",
            self.completed, self.submitted, self.samples.len(),
        );
        self.stream.stop()
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};
    use super::*;

    #[test]
    fn COM_property_and_format_storage_match_64_bit_windows() {
        assert_eq!(size_of::<Guid>(), 16);
        assert_eq!(size_of::<PropertyKey>(), 20);
        assert_eq!(offset_of!(PropertyKey, id), 16);
        assert_eq!(size_of::<PropertyValue>(), 24);
        assert_eq!(offset_of!(PropertyValue, value), 8);
        assert_eq!(size_of::<FormatBytes>(), 40);
    }

    #[test]
    fn mono_application_format_has_exact_interface_units() {
        let format = Format::pcm16(1);
        let bytes = &format.native.bytes;
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 48000);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 96000);
        assert_eq!(format.block_align, 2);
        assert_eq!(format.channels, 1);
    }

    #[test]
    fn PCM16_rendering_duplicates_mono_into_stereo_without_gain_change() {
        let format = Format::pcm16(2);
        for sample in [i16::MIN, -1001, 0, 1001, i16::MAX] {
            let mut bytes = [0u8; 4];
            unsafe { format.render_frame(bytes.as_mut_ptr(), sample); }
            assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), sample);
            assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), sample);
            assert_eq!(unsafe { format.capture_frame(bytes.as_ptr()) }, sample);
        }
    }

    #[test]
    fn capture_downmix_uses_the_first_two_interleaved_channels() {
        let format = Format::pcm16(2);
        let mut bytes = [0u8; 4];
        bytes[..2].copy_from_slice(&1000i16.to_le_bytes());
        bytes[2..].copy_from_slice(&3000i16.to_le_bytes());
        assert_eq!(unsafe { format.capture_frame(bytes.as_ptr()) }, 2000);
    }

    #[test]
    fn float_and_wide_PCM_conversions_preserve_application_sample_values() {
        for encoding in [Encoding::Pcm24, Encoding::Pcm32, Encoding::Float32] {
            let mut format = Format::pcm16(1);
            format.encoding = encoding;
            format.block_align = if matches!(encoding, Encoding::Pcm24) { 3 } else { 4 };

            for sample in [i16::MIN, -1234, 0, 1234, i16::MAX] {
                let mut bytes = [0u8; 4];
                unsafe { format.render_frame(bytes.as_mut_ptr(), sample); }
                assert_eq!(unsafe { format.capture_frame(bytes.as_ptr()) }, sample);
            }
        }
    }
}