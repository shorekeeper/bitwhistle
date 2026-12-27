//! Selectable native PCM streams on one dedicated audio owner thread.
//! WASAPI Shared is the default. WASAPI Exclusive negotiates a supported 48000 Hz native format; an unsupported endpoint is an explicit error. WinMM retains waveIn/waveOut callbacks, stable headers and native teardown. Backend and endpoint settings are copied into each admitted stream command.
//! All native handles and COM references are opened, queued, stopped and closed exclusively on the audio thread. WASAPI borrows native packet buffers only until ReleaseBuffer. WinMM callbacks publish completion bits and signal an event.
//! Application capture remains mono signed PCM16 at 48000 Hz in reusable 2048-sample blocks. WASAPI Shared delegates endpoint conversion to Windows. Exclusive captures the first two endpoint channels as their average and converts supported PCM/float containers before application input gain. Native-format conversions precede raw application meters.
//! Input publication is bounded. A full queue or exhausted pool drops a block and the native owner continues. Sequence numbers expose discontinuities; physical consumers retain their established reset and picture-preservation behavior. WASAPI discontinuity flags also establish a sequence gap.
//! Output applies the same digital attenuation and optional modem VOX prefix before either backend opens. WinMM reports completion through WOM_DONE. WASAPI reports completion when submitted frames have drained native padding. Both paths report observed native completion.
//! WinMM teardown preserves referenced allocations if native APIs refuse to release them. WASAPI native buffers receive copies of application PCM; COM service and client references are released before their apartment lease.
//! Device volume, per-application mute, enhancements, AGC, PTT and Windows endpoint routing stay under operator and system control. Exclusive ownership can conflict with other applications. Native open failures remain explicit operator-visible errors.

mod block;
mod ffi;
mod wasapi;
pub mod vox;

pub use block::PcmBlock;
use block::PcmPool;

use std::cell::UnsafeCell;

use std::sync::{
    atomic::{AtomicU32, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};

use crate::config::{AudioBackend, AudioSettings};
use crate::core::{Error, Result};

use ffi::*;

pub const SAMPLE_RATE: u32 = 48000;
pub const BLOCK_SAMPLES: usize = 2048;
const INPUT_BUFFERS: usize = 8;
const APPLICATION_BUFFERS: usize = 8;
/// Thirty-two 2048-sample allocations occupy at most 128 KiB of PCM storage. This covers the audio queue, decoder queue and in-progress consumers at a fixed pool size.
const PCM_POOL_BUFFERS: usize = 32;
const MAX_OUTPUT_SAMPLES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct DeviceInfo {
    /// Native device index for this enumeration. WAVE_MAPPER denotes default.
    pub id: u32,
    /// Friendly endpoint name or fixed WinMM capabilities name.
    pub name: String,
    /// Stable WASAPI IMMDevice ID. Empty for WinMM and the default mapper.
    pub endpoint: String,
}

pub struct Devices {
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
}

#[derive(Debug, Clone, Copy)]
pub struct Level {
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
    /// Samples at either rail after digital scaling.
    pub rail_samples: u32,
}

impl Default for Level {
    fn default() -> Self {
        Self { rms_dbfs: -120.0, peak_dbfs: -120.0, rail_samples: 0 }
    }
}

/// One complete input block. session changes whenever input is reopened. sequence counts every completed block, including blocks dropped upstream.
pub struct Chunk {
    pub session: u64,
    pub sequence: u64,
    /// Completed blocks lost through application queue or pool exhaustion.
    pub dropped: u64,
    pub samples: PcmBlock,
    pub level: Level,
    /// Levels of the native returned PCM before application input gain. Device or upstream processing may already have affected these samples.
    pub raw_level: Level,
    pub raw_rail_samples: u32,
}

#[derive(Clone, Copy)]
pub enum Operation {
    Input,
    Output,
    Devices,
}

pub enum Event {
    Devices(Devices),
    InputStarted { session: u64, name: String },
    InputStopped,
    OutputStarted {
        name: String,
        level: Level,
        /// Synthesized prefix duration in ms, excluding source protocol PCM.
        warmup_ms: u32,
    },
    OutputStopped { completed: bool },
    Failed { operation: Operation, message: String },
}

enum Command {
    Rescan(AudioBackend),
    StartInput(AudioSettings),
    StopInput,
    Play {
        settings: AudioSettings,
        samples: Arc<[i16]>,
        plan: Option<vox::Plan>,
    },
    TestWarmup {
        settings: AudioSettings,
        plan: vox::Plan,
    },
    StopOutput,
}

/// Shared event handle with last-owner close semantics.
/// The kernel event is not thread-affine. Storing its numeric value allows the request sender and driver callback to signal it while stream handles and buffers stay with their owner thread.
struct Wake(usize);

impl Wake {
    fn new() -> Result<Self> {
        let handle = unsafe {
            CreateEventW(std::ptr::null(), 0, 0, std::ptr::null())
        };
        if handle.is_null() {
            return Err(Error::platform("cannot create audio wake event"));
        }
        Ok(Self(handle as usize))
    }

    fn signal(&self) {
        unsafe { SetEvent(self.0 as Handle); }
    }

    fn wait(&self, milliseconds: u32) -> Result<()> {
        match unsafe { WaitForSingleObject(self.0 as Handle, milliseconds) } {
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
            value => Err(Error::platform(format!("audio event wait failed: {}", value))),
        }
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0 as Handle); }
    }
}

struct Notification {
    ready: AtomicU32,
    wake: Arc<Wake>,
}

impl Notification {
    fn new(wake: Arc<Wake>) -> Box<Self> {
        Box::new(Self { ready: AtomicU32::new(0), wake })
    }
}

/// Native callback publishes only the immutable user slot and completion bit.
/// instance points to Notification retained until the stream is closed. param1 points to the returned header. The driver has completed its access to the associated PCM block before delivering this notification.
unsafe extern "system" fn completed(
    _handle: Handle,
    message: u32,
    instance: usize,
    param1: usize,
    _param2: usize,
) {
    if !matches!(message, WIM_DATA | WOM_DONE) || instance == 0 || param1 == 0 {
        return;
    }
    let notification = &*(instance as *const Notification);
    let header = param1 as *const WaveHeader;
    let slot = std::ptr::addr_of!((*header).user).read();
    if slot < INPUT_BUFFERS {
        notification.ready.fetch_or(1u32 << slot, Ordering::Release);
        notification.wake.signal();
    }
}

/// Stable driver-facing allocation.
/// UnsafeCell describes storage written by native code. Rust references to its header and samples exist only between driver completions.
struct Slot {
    header: Box<UnsafeCell<WaveHeader>>,
    samples: Box<[UnsafeCell<i16>]>,
    prepared: bool,
}

impl Slot {
    fn new(samples: Vec<i16>, index: usize) -> Result<Self> {
        let bytes = samples.len().checked_mul(2)
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(|| Error::data("audio buffer exceeds native byte count"))?;
        let mut samples: Box<[UnsafeCell<i16>]> = samples.into_iter()
            .map(UnsafeCell::new).collect::<Vec<_>>().into_boxed_slice();
        let data = samples.as_mut_ptr() as *mut i16 as *mut u8;
        let header = WaveHeader {
            data,
            buffer_bytes: bytes,
            recorded_bytes: 0,
            user: index,
            flags: 0,
            loops: 0,
            next: std::ptr::null_mut(),
            reserved: 0,
        };
        Ok(Self {
            header: Box::new(UnsafeCell::new(header)),
            samples,
            prepared: false,
        })
    }

    fn pointer(&self) -> *mut WaveHeader {
        self.header.get()
    }

    /// Called only after the acquire completion has returned this slot.
    fn recorded(&self) -> Result<&[i16]> {
        let bytes = unsafe {
            std::ptr::addr_of!((*self.pointer()).recorded_bytes).read()
        } as usize;
        if bytes % 2 != 0 || bytes / 2 > self.samples.len() {
            return Err(Error::platform("input driver returned an invalid PCM byte count"));
        }
        Ok(unsafe {
            std::slice::from_raw_parts(self.samples.as_ptr() as *const i16, bytes / 2)
        })
    }
}

struct Capture {
    handle: Handle,
    slots: Vec<Slot>,
    notification: Option<Box<Notification>>,
    ready: u32,
    cursor: usize,
    session: u64,
    sequence: u64,
    dropped: u64,
    gain: f64,
}

impl Capture {
    fn open(settings: &AudioSettings, wake: Arc<Wake>, session: u64) -> Result<(Self, String)> {
        validate_gain(settings.input_gain_db, -24.0, 24.0)?;
        let devices = enumerate_inputs();
        let selected = resolve(&devices, settings.input_index, &settings.input_name)?;
        crate::log_info!(
            "audio", "capture open session={} device={} name={:?} rate={} block={} gain_db={:.1}",
            session, selected.id, selected.name, SAMPLE_RATE, BLOCK_SAMPLES,
            settings.input_gain_db,
        );
        let mut capture = Self {
            handle: std::ptr::null_mut(),
            slots: Vec::with_capacity(INPUT_BUFFERS),
            notification: Some(Notification::new(wake)),
            ready: 0,
            cursor: 0,
            session,
            sequence: 0,
            dropped: 0,
            gain: 10f64.powf(settings.input_gain_db as f64 / 20.0),
        };
        let notification = capture.notification.as_ref().unwrap().as_ref()
            as *const Notification as usize;

        check("waveInOpen", unsafe {
            waveInOpen(
                &mut capture.handle, selected.id, &WaveFormat::mono_pcm(),
                completed as *const () as usize, notification, CALLBACK_FUNCTION,
            )
        })?;

        for index in 0..INPUT_BUFFERS {
            capture.slots.push(Slot::new(vec![0; BLOCK_SAMPLES], index)?);
            let slot = capture.slots.last_mut().unwrap();
            check("waveInPrepareHeader", unsafe {
                waveInPrepareHeader(capture.handle, slot.pointer(), header_size())
            })?;
            slot.prepared = true;
            check("waveInAddBuffer", unsafe {
                waveInAddBuffer(capture.handle, slot.pointer(), header_size())
            })?;
        }
        check("waveInStart", unsafe { waveInStart(capture.handle) })?;
        Ok((capture, selected.name))
    }

    /// Drains completed slots in submission order and requeues each once.
    /// A bit mask allows notifications to coalesce while the thread is asleep. The ring cursor prevents a later slot from overtaking an earlier one.
    fn pump(
        &mut self,
        sender: &mpsc::SyncSender<Chunk>,
        pool: &PcmPool,
    ) -> Result<()> {
        let notification = self.notification.as_ref().unwrap();
        self.ready |= notification.ready.swap(0, Ordering::Acquire);

        for _ in 0..INPUT_BUFFERS {
            let bit = 1u32 << self.cursor;
            if self.ready & bit == 0 {
                break;
            }
            self.ready &= !bit;
            let slot = &self.slots[self.cursor];
            {
                let raw = slot.recorded()?;
                let sequence = self.sequence;
                self.sequence = self.sequence.saturating_add(1);

                if let Some(mut samples) = pool.take() {
                    let raw_level = level(raw);
                    let raw_rail_samples = raw_level.rail_samples;
                    samples.fill_scaled(raw, self.gain);
                    let level = level(&samples);
                    let chunk = Chunk {
                        session: self.session,
                        sequence,
                        dropped: self.dropped,
                        samples,
                        level,
                        raw_level,
                        raw_rail_samples,
                    };

                    match sender.try_send(chunk) {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(_)) => {
                            // The rejected chunk returns its PCM allocation.
                            self.dropped = self.dropped.saturating_add(1);
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => {
                            return Err(Error::platform("input consumer disconnected"));
                        }
                    }
                } else {
                    // Native capture continues with its own stable buffer. A later delivered sequence exposes this missing block.
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            unsafe {
                std::ptr::addr_of_mut!((*slot.pointer()).recorded_bytes).write(0);
            }
            check("waveInAddBuffer", unsafe {
                waveInAddBuffer(self.handle, slot.pointer(), header_size())
            })?;
            self.cursor = (self.cursor + 1) % INPUT_BUFFERS;
        }
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        if self.handle.is_null() {
            return Ok(());
        }
        check("waveInReset", unsafe { waveInReset(self.handle) })?;
        for slot in &mut self.slots {
            if slot.prepared {
                check("waveInUnprepareHeader", unsafe {
                    waveInUnprepareHeader(self.handle, slot.pointer(), header_size())
                })?;
                slot.prepared = false;
            }
        }
        check("waveInClose", unsafe { waveInClose(self.handle) })?;
        self.handle = std::ptr::null_mut();
        Ok(())
    }

    fn close(mut self) -> Result<()> {
        crate::log_info!(
            "audio", "capture close session={} returned_blocks={} dropped_blocks={}",
            self.session, self.sequence, self.dropped,
        );
        self.release()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            crate::log_error!("audio", "{}; retaining native input storage", error);
            std::mem::forget(std::mem::take(&mut self.slots));
            if let Some(notification) = self.notification.take() {
                std::mem::forget(notification);
            }
        }
    }
}

struct Playback {
    handle: Handle,
    slot: Option<Slot>,
    notification: Option<Box<Notification>>,
}

impl Playback {
    fn open(
        settings: &AudioSettings,
        samples: &[i16],
        wake: Arc<Wake>,
        plan: Option<vox::Plan>,
    ) -> Result<(Self, String, Level, u32)> {
        validate_gain(settings.output_gain_db, -60.0, 0.0)?;
        if samples.is_empty() || samples.len() > MAX_OUTPUT_SAMPLES {
            return Err(Error::data("output PCM length is empty or exceeds 32 MiB"));
        }
        let devices = enumerate_outputs();
        let selected = resolve(&devices, settings.output_index, &settings.output_name)?;
        let (samples, added_samples) = vox::prepare(
            samples, plan, &settings.vox,
            settings.output_gain_db, MAX_OUTPUT_SAMPLES,
        )?;
        let warmup_ms = (added_samples * 1000 / SAMPLE_RATE as usize) as u32;
        let meter = level(&samples);
        crate::log_info!(
            "audio",
            "playback open device={} name={:?} samples={} duration_ms={:.3} \
             gain_db={:.1} prefix_ms={} rms_dbfs={:.1} peak_dbfs={:.1} rails={}",
            selected.id, selected.name, samples.len(),
            samples.len() as f64 * 1000.0 / SAMPLE_RATE as f64,
            settings.output_gain_db, warmup_ms,
            meter.rms_dbfs, meter.peak_dbfs, meter.rail_samples,
        );

        let mut playback = Self {
            handle: std::ptr::null_mut(),
            slot: Some(Slot::new(samples, 0)?),
            notification: Some(Notification::new(wake)),
        };
        let notification = playback.notification.as_ref().unwrap().as_ref()
            as *const Notification as usize;

        check("waveOutOpen", unsafe {
            waveOutOpen(
                &mut playback.handle, selected.id, &WaveFormat::mono_pcm(),
                completed as *const () as usize, notification, CALLBACK_FUNCTION,
            )
        })?;
        let slot = playback.slot.as_mut().unwrap();
        check("waveOutPrepareHeader", unsafe {
            waveOutPrepareHeader(playback.handle, slot.pointer(), header_size())
        })?;
        slot.prepared = true;
        check("waveOutWrite", unsafe {
            waveOutWrite(playback.handle, slot.pointer(), header_size())
        })?;

        crate::log_info!(
            "audio",
            "waveOutWrite accepted device={} buffer_bytes={}",
            selected.id,
            slot.samples.len() * 2,
        );
        playback.log_output_state();
        Ok((playback, selected.name, meter, warmup_ms))
    }

    /// Records driver-reported output identity and waveform volume.
    /// Queries are diagnostic only. The submitted buffer plays regardless of query results. Successful values describe WinMM state.
    fn log_output_state(&self) {
        let mut id = WAVE_MAPPER;
        let id_result = unsafe { waveOutGetID(self.handle, &mut id) };
        if id_result == 0 {
            crate::log_info!("audio", "opened WinMM output reports device={}", id);
        } else {
            crate::log_warn!(
                "audio", "waveOutGetID unavailable result={}", id_result,
            );
        }

        let mut volume = 0u32;
        let volume_result = unsafe { waveOutGetVolume(self.handle, &mut volume) };
        if volume_result == 0 {
            let left = volume & 0xFFFF;
            let right = volume >> 16;
            crate::log_info!(
                "audio",
                "WinMM volume left={}/65535 right={}/65535; \
                 Windows application mute and routing are separate",
                left, right,
            );
            if left == 0 && right == 0 {
                crate::log_warn!("audio", "WinMM reports zero waveform output volume");
            }
        } else {
            crate::log_warn!(
                "audio", "waveOutGetVolume unavailable result={}", volume_result,
            );
        }
    }

    fn finished(&self) -> bool {
        self.notification.as_ref().unwrap().ready.load(Ordering::Acquire) & 1 != 0
    }

    fn release(&mut self) -> Result<()> {
        if self.handle.is_null() {
            return Ok(());
        }
        check("waveOutReset", unsafe { waveOutReset(self.handle) })?;
        if let Some(slot) = &mut self.slot {
            if slot.prepared {
                check("waveOutUnprepareHeader", unsafe {
                    waveOutUnprepareHeader(self.handle, slot.pointer(), header_size())
                })?;
                slot.prepared = false;
            }
        }
        check("waveOutClose", unsafe { waveOutClose(self.handle) })?;
        self.handle = std::ptr::null_mut();
        Ok(())
    }

    fn close(mut self) -> Result<()> {
        self.release()
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            crate::log_error!("audio", "{}; retaining native output storage", error);
            if let Some(slot) = self.slot.take() {
                std::mem::forget(slot);
            }
            if let Some(notification) = self.notification.take() {
                std::mem::forget(notification);
            }
        }
    }
}

/// Nonblocking request interface and bounded PCM delivery.
/// The application drains events and chunks even while the window is minimized. A native file dialog may suspend that draining; input sequence gaps then remain visible.
pub struct Audio {
    sender: Option<mpsc::SyncSender<Command>>,
    events: mpsc::Receiver<Event>,
    chunks: mpsc::Receiver<Chunk>,
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn new(backend: AudioBackend) -> Result<Self> {
        let wake = Arc::new(Wake::new()?);
        let worker_wake = wake.clone();
        let (sender, requests) = mpsc::sync_channel(4);
        let (completed, events) = mpsc::channel();
        let (pcm, chunks) = mpsc::sync_channel(APPLICATION_BUFFERS);
        let thread = thread::Builder::new().name("bitwhistle-audio".to_string())
            .spawn(move || owner_loop(requests, completed, pcm, worker_wake))
            .map_err(|error| Error::platform(format!("audio thread: {}", error)))?;
        let audio = Self { sender: Some(sender), events, chunks, wake, thread: Some(thread) };
        audio.rescan(backend)?;
        Ok(audio)
    }

    pub fn rescan(&self, backend: AudioBackend) -> Result<()> {
        self.submit(Command::Rescan(backend))
    }

    pub fn start_input(&self, settings: &AudioSettings) -> Result<()> {
        self.submit(Command::StartInput(settings.clone()))
    }

    pub fn stop_input(&self) -> Result<()> {
        self.submit(Command::StopInput)
    }

    /// Plays generic PCM exactly as supplied, after output scaling.
    pub fn play(&self, settings: &AudioSettings, samples: Arc<[i16]>) -> Result<()> {
        self.submit(Command::Play {
            settings: settings.clone(), samples, plan: None,
        })
    }

    /// Plays identified modem PCM with the captured lead-in routing policy.
    /// This request copies settings and shares sample storage. The audio thread synthesizes the prefix and applies attenuation before opening playback.
    pub fn play_modem(
        &self,
        settings: &AudioSettings,
        samples: Arc<[i16]>,
        physical: crate::config::PhysicalMode,
        purpose: vox::Purpose,
    ) -> Result<()> {
        let routed = match purpose {
            vox::Purpose::Data => true,
            vox::Purpose::Reply => settings.vox.replies,
            vox::Purpose::Preview => settings.vox.preview,
        };
        self.submit(Command::Play {
            settings: settings.clone(),
            samples,
            plan: routed.then_some(vox::Plan::from_physical(physical)),
        })
    }

    /// Explicitly tests the configured wake signal, including an optional comb. The buffer contains wake audio only.
    pub fn test_warmup(
        &self,
        settings: &AudioSettings,
        physical: crate::config::PhysicalMode,
    ) -> Result<()> {
        self.submit(Command::TestWarmup {
            settings: settings.clone(),
            plan: vox::Plan::from_physical(physical),
        })
    }

    pub fn stop_output(&self) -> Result<()> {
        self.submit(Command::StopOutput)
    }

    fn submit(&self, command: Command) -> Result<()> {
        let sender = self.sender.as_ref()
            .ok_or_else(|| Error::platform("audio owner is closed"))?;
        sender.try_send(command).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => Error::platform("audio command queue is busy"),
            mpsc::TrySendError::Disconnected(_) => Error::platform("audio owner disconnected"),
        })?;
        self.wake.signal();
        Ok(())
    }

    pub fn event(&self) -> Result<Option<Event>> {
        receive(&self.events)
    }

    pub fn chunk(&self) -> Result<Option<Chunk>> {
        receive(&self.chunks)
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.sender.take();
        self.wake.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn receive<T>(receiver: &mpsc::Receiver<T>) -> Result<Option<T>> {
    match receiver.try_recv() {
        Ok(value) => Ok(Some(value)),
        Err(mpsc::TryRecvError::Empty) => Ok(None),
        Err(mpsc::TryRecvError::Disconnected) => {
            Err(Error::platform("audio thread terminated"))
        }
    }
}

fn failed(sender: &mpsc::Sender<Event>, operation: Operation, error: Error) {
    let name = match operation {
        Operation::Input => "capture",
        Operation::Output => "playback",
        Operation::Devices => "enumeration",
    };
    crate::log_error!("audio", "operation={} error={}", name, error);
    let _ = sender.send(Event::Failed { operation, message: error.to_string() });
}

/// Native capture resources remain on the audio owner thread.
/// WinMM preserves its callback and stable-header sequence. WASAPI owns native packet leases and publishes the same reusable application PCM blocks.
enum CapturePath {
    WinMM(Capture),
    Wasapi(wasapi::Capture),
}

impl CapturePath {
    fn open(
        settings: &AudioSettings,
        wake: Arc<Wake>,
        session: u64,
    ) -> Result<(Self, String)> {
        match settings.backend {
            AudioBackend::WinMM => Capture::open(settings, wake, session)
                .map(|(capture, name)| (Self::WinMM(capture), name)),
            AudioBackend::WasapiShared | AudioBackend::WasapiExclusive =>
                wasapi::Capture::open(settings, session)
                    .map(|(capture, name)| (Self::Wasapi(capture), name)),
        }
    }

    fn pump(&mut self, sender: &mpsc::SyncSender<Chunk>, pool: &PcmPool) -> Result<()> {
        match self {
            Self::WinMM(capture) => capture.pump(sender, pool),
            Self::Wasapi(capture) => capture.pump(sender, pool),
        }
    }

    fn close(self) -> Result<()> {
        match self {
            Self::WinMM(capture) => capture.close(),
            Self::Wasapi(capture) => capture.close(),
        }
    }

    fn uses_wasapi(&self) -> bool {
        matches!(self, Self::Wasapi(_))
    }
}

enum PlaybackPath {
    WinMM(Playback),
    Wasapi(wasapi::Playback),
}

impl PlaybackPath {
    fn open(
        settings: &AudioSettings,
        samples: &[i16],
        wake: Arc<Wake>,
        plan: Option<vox::Plan>,
    ) -> Result<(Self, String, Level, u32)> {
        match settings.backend {
            AudioBackend::WinMM => Playback::open(settings, samples, wake, plan)
                .map(|(playback, name, level, prefix)| {
                    (Self::WinMM(playback), name, level, prefix)
                }),
            AudioBackend::WasapiShared | AudioBackend::WasapiExclusive =>
                wasapi::Playback::open(settings, samples, plan)
                    .map(|(playback, name, level, prefix)| {
                        (Self::Wasapi(playback), name, level, prefix)
                    }),
        }
    }

    fn pump(&mut self) -> Result<()> {
        match self {
            Self::WinMM(_) => Ok(()),
            Self::Wasapi(playback) => playback.pump(),
        }
    }

    fn finished(&self) -> bool {
        match self {
            Self::WinMM(playback) => playback.finished(),
            Self::Wasapi(playback) => playback.finished(),
        }
    }

    fn close(self) -> Result<()> {
        match self {
            Self::WinMM(playback) => playback.close(),
            Self::Wasapi(playback) => playback.close(),
        }
    }

    fn uses_wasapi(&self) -> bool {
        matches!(self, Self::Wasapi(_))
    }
}

fn owner_loop(
    requests: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    pcm: mpsc::SyncSender<Chunk>,
    wake: Arc<Wake>,
) {
    let pcm_pool = PcmPool::new(BLOCK_SAMPLES, PCM_POOL_BUFFERS);
    let mut capture: Option<CapturePath> = None;
    let mut playback: Option<PlaybackPath> = None;
    let mut session = 0u64;

    'owner: loop {
        loop {
            let command = match requests.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break 'owner,
            };
            match command {
                Command::Rescan(backend) => {
                    if capture.is_some() || playback.is_some() {
                        failed(&events, Operation::Devices,
                            Error::platform("stop audio streams before rescanning devices"));
                    } else {
                        let devices = match backend {
                            AudioBackend::WinMM => Ok(Devices {
                                inputs: enumerate_inputs(),
                                outputs: enumerate_outputs(),
                            }),
                            AudioBackend::WasapiShared | AudioBackend::WasapiExclusive =>
                                wasapi::enumerate(),
                        };
                        match devices {
                            Ok(devices) => {
                                crate::log_info!(
                                    "audio", "enumerated backend={:?} inputs={} outputs={}",
                                    backend, devices.inputs.len(), devices.outputs.len(),
                                );
                                let _ = events.send(Event::Devices(devices));
                            }
                            Err(error) => failed(&events, Operation::Devices, error),
                        }
                    }
                }
                Command::StartInput(settings) => {
                    if capture.is_some() {
                        failed(&events, Operation::Input,
                            Error::platform("input is already open"));
                        continue;
                    }
                    session = session.wrapping_add(1).max(1);
                    match CapturePath::open(&settings, wake.clone(), session) {
                        Ok((stream, name)) => {
                            capture = Some(stream);
                            let _ = events.send(Event::InputStarted { session, name });
                        }
                        Err(error) => failed(&events, Operation::Input, error),
                    }
                }
                Command::StopInput => {
                    let result = capture.take().map(CapturePath::close).unwrap_or(Ok(()));
                    match result {
                        Ok(()) => { let _ = events.send(Event::InputStopped); }
                        Err(error) => failed(&events, Operation::Input, error),
                    }
                }
                Command::Play { settings, samples, plan } => {
                    if playback.is_some() {
                        failed(&events, Operation::Output,
                            Error::platform("output is already playing"));
                        continue;
                    }
                    match PlaybackPath::open(&settings, &samples, wake.clone(), plan) {
                        Ok((stream, name, level, warmup_ms)) => {
                            playback = Some(stream);
                            let _ = events.send(Event::OutputStarted {
                                name, level, warmup_ms,
                            });
                        }
                        Err(error) => failed(&events, Operation::Output, error),
                    }
                }
                Command::TestWarmup { settings, plan } => {
                    if capture.is_some() || playback.is_some() {
                        failed(&events, Operation::Output,
                            Error::platform("close capture and playback before VOX test"));
                        continue;
                    }

                    let signal = vox::test_signal(
                        &settings.vox, plan, settings.output_gain_db,
                    );
                    match signal {
                        Ok(samples) => {
                            let warmup_ms =
                                (samples.len() * 1000 / SAMPLE_RATE as usize) as u32;

                            // The test signal already has its final digital level. Generic playback therefore runs at 0 dB with no plan.
                            let mut native = settings;
                            native.output_gain_db = 0.0;

                            match PlaybackPath::open(&native, &samples, wake.clone(), None) {
                                Ok((stream, name, level, _)) => {
                                    playback = Some(stream);
                                    let _ = events.send(Event::OutputStarted {
                                        name, level, warmup_ms,
                                    });
                                }
                                Err(error) => failed(&events, Operation::Output, error),
                            }
                        }
                        Err(error) => failed(&events, Operation::Output, error),
                    }
                }
                Command::StopOutput => {
                    crate::log_info!(
                        "audio", "output stop requested active={}", playback.is_some(),
                    );
                    let result = playback.take().map(PlaybackPath::close).unwrap_or(Ok(()));
                    match result {
                        Ok(()) => {
                            let _ = events.send(Event::OutputStopped { completed: false });
                        }
                        Err(error) => failed(&events, Operation::Output, error),
                    }
                }
            }
        }

        if let Some(stream) = &mut capture {
            if let Err(error) = stream.pump(&pcm, &pcm_pool) {
                capture.take();
                failed(&events, Operation::Input, error);
            }
        }
        if let Some(stream) = &mut playback {
            if let Err(error) = stream.pump() {
                playback.take();
                failed(&events, Operation::Output, error);
            }
        }
        if playback.as_ref().map_or(false, PlaybackPath::finished) {
            crate::log_info!("audio", "selected native playback backend reports completion");
            let result = playback.take().unwrap().close();
            match result {
                Ok(()) => { let _ = events.send(Event::OutputStopped { completed: true }); }
                Err(error) => failed(&events, Operation::Output, error),
            }
        }
        let wait_ms = if capture.as_ref().map_or(false, CapturePath::uses_wasapi)
            || playback.as_ref().map_or(false, PlaybackPath::uses_wasapi)
        {
            2
        } else {
            20
        };
        if let Err(error) = wake.wait(wait_ms) {
            failed(&events, Operation::Input, error);
            break;
        }
    }
    if playback.is_some() {
        crate::log_info!("audio", "audio owner shutdown interrupts active playback");
    }
    drop(playback);
    drop(capture);
}

fn header_size() -> u32 {
    std::mem::size_of::<WaveHeader>() as u32
}

fn check(operation: &str, result: MmResult) -> Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(Error::with_code(
            crate::core::error::Category::Platform,
            format!("{} failed", operation), result as i64,
        ))
    }
}

fn validate_gain(value: f32, low: f32, high: f32) -> Result<()> {
    if !value.is_finite() || value < low || value > high {
        Err(Error::data("audio gain is outside its permitted dB range"))
    } else {
        Ok(())
    }
}

fn name(units: &[u16]) -> String {
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn default_device() -> DeviceInfo {
    DeviceInfo {
        id: WAVE_MAPPER, name: String::new(), endpoint: String::new(),
    }
}

fn enumerate_inputs() -> Vec<DeviceInfo> {
    let count = unsafe { waveInGetNumDevs() };
    let mut devices = vec![default_device()];
    for id in 0..count {
        let mut caps: InputCaps = unsafe { std::mem::zeroed() };
        if unsafe {
            waveInGetDevCapsW(id as usize, &mut caps, std::mem::size_of::<InputCaps>() as u32)
        } == 0 {
            devices.push(DeviceInfo {
                id, name: name(&caps.name), endpoint: String::new(),
            });
        }
    }
    devices
}

fn enumerate_outputs() -> Vec<DeviceInfo> {
    let count = unsafe { waveOutGetNumDevs() };
    let mut devices = vec![default_device()];
    for id in 0..count {
        let mut caps: OutputCaps = unsafe { std::mem::zeroed() };
        if unsafe {
            waveOutGetDevCapsW(id as usize, &mut caps, std::mem::size_of::<OutputCaps>() as u32)
        } == 0 {
            devices.push(DeviceInfo {
                id, name: name(&caps.name), endpoint: String::new(),
            });
        }
    }
    devices
}

/// Resolve the saved name and index against a current enumeration.
/// A matching index and name identifies duplicate legacy names. If indices moved, a unique name may recover the choice. Missing or ambiguous choices fail.
fn resolve(devices: &[DeviceInfo], index: i32, wanted: &str) -> Result<DeviceInfo> {
    if index == -1 && wanted.is_empty() {
        return Ok(default_device());
    }
    if let Some(device) = devices.iter()
        .find(|device| device.id as i32 == index && device.name == wanted)
    {
        return Ok(device.clone());
    }
    let matches: Vec<_> = devices.iter()
        .filter(|device| device.id != WAVE_MAPPER && device.name == wanted).collect();
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    Err(Error::platform("configured audio device is missing or its name is ambiguous"))
}

#[cfg(test)]
fn scaled(samples: &[i16], gain: f64) -> Vec<i16> {
    samples.iter().map(|sample| {
        (*sample as f64 * gain).round().clamp(-32768.0, 32767.0) as i16
    }).collect()
}

fn rails(samples: &[i16]) -> u32 {
    samples.iter().filter(|sample| **sample == i16::MIN || **sample == i16::MAX)
        .count() as u32
}

pub fn level(samples: &[i16]) -> Level {
    if samples.is_empty() {
        return Level::default();
    }
    let mut sum = 0.0f64;
    let mut peak = 0.0f64;
    for &sample in samples {
        let value = sample as f64 / 32768.0;
        sum += value * value;
        peak = peak.max(value.abs());
    }
    Level {
        rms_dbfs: (20.0 * (sum / samples.len() as f64).sqrt().max(1e-6).log10()) as f32,
        peak_dbfs: (20.0 * peak.max(1e-6).log10()) as f32,
        rail_samples: rails(samples),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_gain_does_not_change_length_and_clamps_rails() {
        assert_eq!(scaled(&[-20000, 0, 20000], 2.0), vec![i16::MIN, 0, i16::MAX]);
        assert_eq!(scaled(&[1000, -1000], 0.5), vec![500, -500]);
    }

    #[test]
    fn meters_use_normalized_pcm_and_report_rails() {
        let meter = level(&[i16::MIN, i16::MIN]);
        assert_eq!(meter.rms_dbfs, 0.0);
        assert_eq!(meter.rail_samples, 2);
        assert_eq!(level(&[0; 8]).rms_dbfs, -120.0);
    }

    #[test]
    fn device_recovery_requires_a_unique_name() {
        let devices = vec![
            default_device(),
            DeviceInfo {
                id: 0, name: "same".to_string(), endpoint: String::new(),
            },
            DeviceInfo {
                id: 1, name: "same".to_string(), endpoint: String::new(),
            },
        ];
        assert_eq!(resolve(&devices, 1, "same").unwrap().id, 1);
        assert!(resolve(&devices, 2, "same").is_err());
        assert_eq!(resolve(&devices, -1, "").unwrap().id, WAVE_MAPPER);
    }
}