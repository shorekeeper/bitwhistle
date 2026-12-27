//! Live audio-spectrum diagnostics and bounded physical-decoder replay.
//! AudioView remains the native input owner. This view consumes copies of already application-scaled PCM only while diagnostics are enabled. Stopping diagnostics leaves input monitoring and ordinary reception alone.
//! The window thread retains at most twenty seconds of contiguous mono PCM. Source-session changes, sequence gaps and short-block coordinate gaps clear that interval. Freezing stops admission and invalidates queued spectrum work; export and replay use an immutable copy.
//! CPU and GPU share a rational sample-clock observation schedule at 1..120 Hz. CPU uses one cached-table FFT per scheduled window. GPU batches up to eight scheduled overlapping windows, one FFT workgroup per observation. Selecting either path leaves native input and physical decoder timing alone.
//! The history texture stores frequency bins across each contiguous row. New observations upload only new rows, split at ring wrap when necessary. Full texture upload is reserved for initialization, clearing and recolouring. A delayed capture clock advances UV mapping between native blocks, independently of GUI FPS. Texture sampling interpolates fractional visual movement over the stored raster.
//! GPU completion latency includes queue scheduling and GUI polling. It is a wall-clock interval observed by the window thread. Analysis rate bounds work submissions; the application frame limit independently controls GUI pacing. Unsupported compute or invalid readback disables GPU analysis for this view and records the reason before subsequent PCM uses the CPU path.
//! Both paths use 2048-point Hann-windowed observations. Frequency bins are 23.4375 Hz apart at 48000 Hz. Bins 0 through 256 cover 0 through 6000 Hz. Magnitudes use coherent-window normalization and represent estimated sinusoidal peak dBFS.
//! The waterfall retains 256 observations independently of the twenty-second PCM history. Its nominal time span is 256 divided by the selected line rate. Texture rows form a circular buffer. Drawing splits the sampled range at ring wrap and leaves stored rows in place.
//! Input and result channels each retain at most eight jobs. They are used from application threads. A full channel drops diagnostic work and audio consumers continue. Later sequence gaps reset spectrum accumulation. Changed texture rows are queued before frame rendering as they arrive. Analysis rate and display FPS remain distinct.
//! Decoder events carry their source session and the end coordinate of the reporting PCM block. Markers indicate when evidence became available, in capture sample coordinates.
//! Replay uses existing physical decoders on frozen PCM. Packet replay checks packet CRCs. Codeword replay counts physical block events. Scan replay assembles the latest observed picture using ordinary quality-aware merges and can display its partial raster. Replay results stay in this view.
//! All Vulkan resources belong to the window-thread Renderer. The worker owns only CPU arrays and decoder state. Destruction disconnects channels before joining its finite current task; cancellation is checked between replay chunks.

use std::collections::VecDeque;
#[cfg(test)]
use std::f64::consts::TAU;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{Audio, Chunk, BLOCK_SAMPLES, SAMPLE_RATE};
use crate::chord::{CodeBlockEvent, CodeBlockStatus};
use crate::config::{AudioSettings, SignalSettings};
use crate::core::{Error, Result};
use crate::font::{FontId, FontSystem};
use crate::gui::layout::Style;
use crate::gui::{Frame, Ui};
use crate::image::bmp::Bitmap;
use crate::modem::LiveStatus;
use crate::render::{Color, DrawList, Mode, Rect, Renderer, TextureId};
use crate::scan::{phy, Picture};

use super::audio_view::AudioView;
use super::view::{FileAction, WindowActions};

const FFT_SIZE: usize = 2048;

const BINS: usize = 257;
const COLUMNS: usize = 256;
const HISTORY_SAMPLES: usize = SAMPLE_RATE as usize * 20;
const MARKERS: usize = 256;
const WATERFALL: u32 = 3201;
const SPECTRUM: u32 = 3202;
const REPLAY_IMAGE: u32 = 3203;
const GPU_BATCH: usize = 8;
const GPU_WINDOW_QUEUE: usize = 32;
/// Two capture blocks absorb native delivery granularity and asynchronous analysis latency. Rendering advances this delayed clock between captures.
const DISPLAY_DELAY: u64 = (BLOCK_SAMPLES * 2) as u64;

/// Physical evidence categories. Colours are diagnostic.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkerKind {
    Header,
    Accepted,
    Ack,
    Loss,
    Gap,
}

impl MarkerKind {
    fn color(self) -> Color {
        match self {
            Self::Header => Color::rgb(235, 205, 80),
            Self::Accepted => Color::rgb(70, 210, 150),
            Self::Ack => Color::rgb(90, 170, 255),
            Self::Loss => Color::rgb(245, 90, 100),
            Self::Gap => Color::rgb(210, 135, 255),
        }
    }
}

struct Marker {
    sample: u64,
    kind: MarkerKind,
}

/// Coordinates use native block sequence at the fixed application interface.
/// A short returned block may end before the next nominal block coordinate. Its successor then establishes another interval.
#[derive(Default)]
struct History {
    samples: VecDeque<i16>,
    session: u64,
    expected_sequence: u64,
    end: u64,
}

impl History {
    fn push(&mut self, session: u64, sequence: u64, samples: &[i16]) -> bool {
        let start = sequence.saturating_mul(BLOCK_SAMPLES as u64);
        let reset = self.session != session
            || self.expected_sequence != sequence
            || (!self.samples.is_empty() && self.end != start);

        if reset {
            self.samples.clear();
        }
        self.session = session;
        self.expected_sequence = sequence.saturating_add(1);

        if self.samples.capacity() == 0 {
            self.samples.reserve(HISTORY_SAMPLES);
        }
        for &sample in samples {
            if self.samples.len() == HISTORY_SAMPLES {
                self.samples.pop_front();
            }
            self.samples.push_back(sample);
        }
        self.end = start.saturating_add(samples.len() as u64);
        reset
    }

    fn start(&self) -> u64 {
        self.end.saturating_sub(self.samples.len() as u64)
    }

    fn snapshot(&self) -> Option<Arc<[i16]>> {
        if self.samples.is_empty() {
            return None;
        }
        Some(Arc::from(self.samples.iter().copied().collect::<Vec<_>>()))
    }
}

use super::signal_spectrum::{Analyzer, Observation, Spectrum};

#[derive(Clone, Copy)]
enum ReplayMode {
    Scan,
    Radio,
    Packet,
    AcousticBlocks,
}

impl ReplayMode {
    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Radio,
            2 => Self::Packet,
            3 => Self::AcousticBlocks,
            _ => Self::Scan,
        }
    }
}

#[derive(Default)]
struct ReplayResult {
    processed: usize,
    accepted: usize,
    rejected: usize,
    headers: usize,
    observations: usize,
    corrected: usize,
    bitmap: Option<Bitmap>,
}

fn replay(
    samples: &[i16],
    mode: ReplayMode,
    generation: u64,
    enabled: &AtomicU64,
) -> Result<Option<ReplayResult>> {
    let mut result = ReplayResult::default();
    let cancelled = || enabled.load(Ordering::Acquire) != generation;

    match mode {
        ReplayMode::Scan => {
            let mut decoder = phy::Decoder::default();
            let mut picture: Option<Picture> = None;
            for chunk in samples.chunks(BLOCK_SAMPLES) {
                if cancelled() {
                    return Ok(None);
                }
                result.processed += chunk.len();
                for event in decoder.push(chunk) {
                    match event {
                        phy::Decoded::Header(header) => {
                            result.headers += 1;
                            if picture.as_ref().map_or(true, |picture| {
                                picture.id != header.id
                                    || picture.width != header.width
                                    || picture.height != header.height
                                    || picture.mode != header.mode
                                    || picture.pixel_us != header.pixel_us
                            }) {
                                picture = Some(Picture::new(header));
                            }
                        }
                        phy::Decoded::Row(row) => {
                            result.accepted += 1;
                            result.observations += row.usable.iter()
                                .filter(|usable| **usable).count();
                            if let Some(picture) = &mut picture {
                                picture.merge(&row)?;
                            }
                        }
                        phy::Decoded::Lost { .. } => result.rejected += 1,
                    }
                }
            }
            result.bitmap = picture.map(|picture| picture.bitmap());
        }
        ReplayMode::Radio | ReplayMode::AcousticBlocks => {
            let radio = matches!(mode, ReplayMode::Radio);
            let mut decoder = BlockPath::new(radio)?;
            for chunk in samples.chunks(BLOCK_SAMPLES) {
                if cancelled() {
                    return Ok(None);
                }
                result.processed += chunk.len();
                if let CodeBlockStatus::Events { events, burst_complete, .. } =
                    decoder.push(chunk)?
                {
                    for event in events {
                        match event {
                            CodeBlockEvent::Accepted { index, corrected_bytes, .. } => {
                                result.accepted += 1;
                                result.headers += usize::from(index == 0);
                                result.corrected += corrected_bytes;
                            }
                            CodeBlockEvent::Rejected { .. } => result.rejected += 1,
                        }
                    }
                    if burst_complete {
                        decoder = BlockPath::new(radio)?;
                    }
                }
            }
        }
        ReplayMode::Packet => {
            let mut decoder = crate::chord::LiveDecoder::new(SAMPLE_RATE)
                .map_err(|error| Error::data(error.to_string()))?;
            for chunk in samples.chunks(BLOCK_SAMPLES) {
                if cancelled() {
                    return Ok(None);
                }
                result.processed += chunk.len();
                match decoder.push(chunk)
                    .map_err(|error| Error::data(error.to_string()))?
                {
                    LiveStatus::Frame(frame) => {
                        result.accepted += 1;
                        result.corrected += frame.corrected_codewords;
                        decoder = crate::chord::LiveDecoder::new(SAMPLE_RATE)
                            .map_err(|error| Error::data(error.to_string()))?;
                    }
                    LiveStatus::Rejected { .. } => {
                        result.rejected += 1;
                        decoder = crate::chord::LiveDecoder::new(SAMPLE_RATE)
                            .map_err(|error| Error::data(error.to_string()))?;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(Some(result))
}

enum BlockPath {
    Radio(crate::radio::CodeBlockDecoder),
    Acoustic(crate::chord::CodeBlockDecoder),
}

impl BlockPath {
    fn new(radio: bool) -> Result<Self> {
        if radio {
            crate::radio::CodeBlockDecoder::new(SAMPLE_RATE)
                .map(Self::Radio).map_err(|error| Error::data(error.to_string()))
        } else {
            crate::chord::CodeBlockDecoder::new(SAMPLE_RATE)
                .map(Self::Acoustic).map_err(|error| Error::data(error.to_string()))
        }
    }

    fn push(&mut self, samples: &[i16]) -> Result<CodeBlockStatus> {
        match self {
            Self::Radio(decoder) => decoder.push(samples),
            Self::Acoustic(decoder) => decoder.push(samples),
        }.map_err(|error| Error::data(error.to_string()))
    }
}

enum Request {
    Analyze {
        generation: u64,
        session: u64,
        sequence: u64,
        samples: Vec<i16>,
        rate: u32,
        gpu: bool,
    },
    Replay {
        generation: u64,
        samples: Arc<[i16]>,
        mode: ReplayMode,
    },
}

enum Reply {
    Windows {
        generation: u64,
        session: u64,
        frames: Vec<Observation>,
    },
    Spectra {
        generation: u64,
        session: u64,
        frames: Vec<Spectrum>,
        work_ms: f64,
        pcm_ms: f64,
    },
    Replayed {
        generation: u64,
        result: Result<ReplayResult>,
    },
}

struct Worker {
    sender: Option<mpsc::SyncSender<Request>>,
    replies: Option<mpsc::Receiver<Reply>>,
    enabled: Arc<AtomicU64>,
    result_drops: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new() -> Result<Self> {
        let (sender, requests) = mpsc::sync_channel::<Request>(8);
        let (completed, replies) = mpsc::sync_channel::<Reply>(8);
        let enabled = Arc::new(AtomicU64::new(0));
        let active = enabled.clone();
        let result_drops = Arc::new(AtomicU64::new(0));
        let drops = result_drops.clone();

        let thread = thread::Builder::new()
            .name("bitwhistle-signal".to_string())
            .spawn(move || {
                let mut analyzer = Analyzer::new();
                let mut current = 0u64;
                while let Ok(request) = requests.recv() {
                    let generation = match &request {
                        Request::Analyze { generation, .. }
                            | Request::Replay { generation, .. } => *generation,
                    };
                    if generation == 0 || active.load(Ordering::Acquire) != generation {
                        continue;
                    }
                    if current != generation {
                        analyzer = Analyzer::new();
                        current = generation;
                    }

                    let reply = match request {
                        Request::Analyze {
                            generation, session, sequence, samples, rate, gpu,
                        } => {
                            let started = Instant::now();
                            let observations = analyzer.windows(
                                session, sequence, &samples, rate,
                            );
                            if gpu {
                                Reply::Windows {
                                    generation, session, frames: observations,
                                }
                            } else {
                                let frames = observations.iter()
                                    .map(|observation| analyzer.measure(observation))
                                    .collect();
                                Reply::Spectra {
                                    generation,
                                    session,
                                    frames,
                                    work_ms: started.elapsed().as_secs_f64() * 1000.0,
                                    pcm_ms: samples.len() as f64 * 1000.0 / SAMPLE_RATE as f64,
                                }
                            }
                        }
                        Request::Replay { generation, samples, mode } => {
                            let result = match replay(&samples, mode, generation, &active) {
                                Ok(Some(result)) => Ok(result),
                                Ok(None) => continue,
                                Err(error) => Err(error),
                            };
                            Reply::Replayed { generation, result }
                        }
                    };
                    if active.load(Ordering::Acquire) != generation {
                        continue;
                    }

                    match completed.try_send(reply) {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(reply)) => {
                            if matches!(&reply, Reply::Replayed { .. }) {
                                if completed.send(reply).is_err() {
                                    break;
                                }
                            } else {
                                drops.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                }
            })
            .map_err(|error| Error::platform(format!("signal worker: {}", error)))?;

        Ok(Self {
            sender: Some(sender),
            replies: Some(replies),
            enabled,
            result_drops,
            thread: Some(thread),
        })
    }

    fn activate(&self, generation: u64) {
        self.enabled.store(generation, Ordering::Release);
    }

    fn submit(&self, request: Request) -> Result<bool> {
        match self.sender.as_ref().unwrap().try_send(request) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(Error::platform("signal worker disconnected"))
            }
        }
    }

    fn poll(&self) -> Result<Option<Reply>> {
        match self.replies.as_ref().unwrap().try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::platform("signal worker terminated"))
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.activate(0);
        self.sender.take();
        self.replies.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Sample-time identities for one asynchronous GPU FFT batch.
struct GpuTicket {
    ticket: u64,
    generation: u64,
    session: u64,
    ends: Vec<u64>,
    submitted: Instant,
}

pub(super) struct SignalView {
    worker: Worker,
    enabled: bool,
    frozen: bool,
    settings: SignalSettings,
    gpu_failed: bool,
    gpu_pending: Option<GpuTicket>,
    next_ticket: u64,
    gpu_windows: VecDeque<Observation>,
    gpu_window_drops: u64,
    clock_end: u64,
    clock_at: Instant,
    paused_end: Option<u64>,
    metric_started: Instant,
    metric_spectra: u64,
    metric_gpu_batches: u64,
    generation: u64,
    next_generation: u64,
    history: History,
    markers: VecDeque<Marker>,
    spectra: VecDeque<Spectrum>,
    latest: [f32; BINS],
    raster: Vec<u8>,
    column: usize,
    floor: f32,
    ceiling: f32,
    texture: Option<TextureId>,
    /// True requests a full upload after reset or recolouring only.
    dirty: bool,
    changed_rows: usize,
    input_drops: u64,
    gaps: u64,
    work_ms: f64,
    pcm_ms: f64,
    replay_mode: usize,
    replay_busy: bool,
    replay_result: Option<ReplayResult>,
    replay_texture: Option<TextureId>,
    replay_dirty: bool,
    pub notice: Option<String>,
}

impl SignalView {
    pub fn new(settings: SignalSettings) -> Result<Self> {
        Ok(Self {
            worker: Worker::new()?,
            enabled: false,
            frozen: false,
            settings,
            gpu_failed: false,
            gpu_pending: None,
            next_ticket: 0,
            gpu_windows: VecDeque::with_capacity(GPU_WINDOW_QUEUE),
            gpu_window_drops: 0,
            clock_end: 0,
            clock_at: Instant::now(),
            paused_end: None,
            metric_started: Instant::now(),
            metric_spectra: 0,
            metric_gpu_batches: 0,
            generation: 0,
            next_generation: 0,
            history: History::default(),
            markers: VecDeque::with_capacity(MARKERS),
            spectra: VecDeque::with_capacity(COLUMNS),
            latest: [-120.0; BINS],
            raster: vec![0; COLUMNS * BINS * 4],
            column: 0,
            floor: -90.0,
            ceiling: -10.0,
            texture: None,
            dirty: true,
            changed_rows: 0,
            input_drops: 0,
            gaps: 0,
            work_ms: 0.0,
            pcm_ms: 0.0,
            replay_mode: 0,
            replay_busy: false,
            replay_result: None,
            replay_texture: None,
            replay_dirty: false,
            notice: None,
        })
    }

    fn activate(&mut self) {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.generation = self.next_generation;
        self.gpu_windows.clear();
        self.worker.activate(self.generation);
    }

    fn clear_waterfall(&mut self) {
        self.spectra.clear();
        self.column = 0;
        self.latest = [-120.0; BINS];
        self.raster.fill(0);
        self.gpu_windows.clear();
        self.changed_rows = 0;
        self.paused_end = None;
        self.dirty = true;
    }

    /// Retains contiguous scaled PCM even if the diagnostic analysis queue fills. The audio consumer returns immediately.
    pub fn feed(&mut self, chunk: &Chunk) -> Result<()> {
        if !self.enabled || self.frozen {
            return Ok(());
        }

        let had_source = self.history.session != 0;
        if self.history.push(chunk.session, chunk.sequence, &chunk.samples) {
            self.markers.clear();
            self.clear_waterfall();
            self.activate();
            if had_source {
                self.gaps = self.gaps.saturating_add(1);
                self.mark(
                    Some((chunk.session, self.history.start())),
                    MarkerKind::Gap,
                );
            }
        }

        while self.markers.front().map_or(false, |marker| {
            marker.sample < self.history.start()
        }) {
            self.markers.pop_front();
        }

        self.clock_end = self.history.end;
        self.clock_at = Instant::now();

        if !self.worker.submit(Request::Analyze {
            generation: self.generation,
            session: chunk.session,
            sequence: chunk.sequence,
            samples: chunk.samples.to_vec(),
            rate: self.settings.spectra_per_second,
            gpu: self.settings.gpu_spectrum && !self.gpu_failed,
        })? {
            self.input_drops = self.input_drops.saturating_add(1);
        }
        Ok(())
    }

    /// Admits only markers belonging to the currently retained capture interval. Decoder generations and native session IDs prevent stale result placement.
    pub fn mark(&mut self, capture: Option<(u64, u64)>, kind: MarkerKind) {
        if !self.enabled || self.frozen {
            return;
        }
        let Some((session, sample)) = capture else {
            return;
        };
        if session != self.history.session
            || sample < self.history.start() || sample > self.history.end
        {
            return;
        }
        if self.markers.back().map_or(false, |previous| {
            previous.sample == sample && previous.kind == kind
        }) {
            return;
        }
        if self.markers.len() == MARKERS {
            self.markers.pop_front();
        }
        self.markers.push_back(Marker { sample, kind });
    }

    pub fn samples(&self) -> Option<Arc<[i16]>> {
        self.history.snapshot()
    }

    pub fn poll(&mut self) -> Result<()> {
        while let Some(reply) = self.worker.poll()? {
            match reply {
                Reply::Windows { generation, session, frames } => {
                    if generation != self.generation || session != self.history.session
                        || !self.enabled || self.frozen
                        || !self.settings.gpu_spectrum || self.gpu_failed
                    {
                        continue;
                    }

                    for frame in frames {
                        if frame.end < self.history.start() || frame.end > self.history.end {
                            continue;
                        }
                        if self.gpu_windows.len() == GPU_WINDOW_QUEUE {
                            self.gpu_windows.pop_front();
                            self.gpu_window_drops = self.gpu_window_drops.saturating_add(1);
                        }
                        self.gpu_windows.push_back(frame);
                    }
                }
                Reply::Spectra { generation, session, frames, work_ms, pcm_ms } => {
                    if generation != self.generation || self.frozen
                        || !self.enabled || session != self.history.session
                    {
                        continue;
                    }
                    self.work_ms = work_ms;
                    self.pcm_ms = pcm_ms;
                    for frame in frames {
                        if frame.end < self.history.start() || frame.end > self.history.end {
                            continue;
                        }
                        self.accept_spectrum(frame);
                    }
                }
                Reply::Replayed { generation, result } => {
                    if generation != self.generation || !self.replay_busy {
                        continue;
                    }
                    self.replay_busy = false;
                    match result {
                        Ok(result) => {
                            crate::log_info!(
                                "signal",
                                "replay mode={} samples={} accepted={} rejected={} \
                                 headers={} observations={} corrected={}",
                                self.replay_mode, result.processed,
                                result.accepted, result.rejected, result.headers,
                                result.observations, result.corrected,
                            );
                            self.replay_dirty = true;
                            self.replay_result = Some(result);
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
            }
        }
        Ok(())
    }

    fn accept_spectrum(&mut self, frame: Spectrum) {
        self.paint_column(self.column, &frame.levels);
        self.column = (self.column + 1) % COLUMNS;
        self.latest = frame.levels;
        if self.spectra.len() == COLUMNS {
            self.spectra.pop_front();
        }
        self.spectra.push_back(frame);
        self.changed_rows = (self.changed_rows + 1).min(COLUMNS);
        self.metric_spectra = self.metric_spectra.saturating_add(1);
    }

    fn gpu_failure(&mut self, error: Error) {
        crate::log_error!("signal", "GPU spectrum disabled; CPU fallback: {}", error);
        self.gpu_failed = true;
        self.gpu_pending = None;
        if self.enabled && !self.frozen {
            self.activate();
        }
        self.notice = Some(crate::i18n::format("gui.f.signal_gpu_failure", &[
            error.to_string(),
        ]));
    }

    /// Polls the renderer's one outstanding job and admits only current evidence.
    /// GPU completion latency includes shared queue scheduling and frame polling. Fences are polled with zero timeout. PCM admission replaces stale unsubmitted observations with the latest complete window rather than growing backlog.
    fn update_gpu(&mut self, renderer: &mut Renderer) {
        match renderer.poll_signal_spectrum() {
            Ok(Some((ticket, spectra))) => {
                if let Some(pending) = self.gpu_pending.take() {
                    if pending.ticket == ticket
                        && pending.generation == self.generation
                        && pending.session == self.history.session
                        && self.enabled && !self.frozen
                        && self.settings.gpu_spectrum && !self.gpu_failed
                    {
                        if spectra.len() != pending.ends.len() {
                            self.gpu_failure(Error::data(
                                "GPU FFT batch result count differs from submitted windows",
                            ));
                            return;
                        }

                        self.work_ms = pending.submitted.elapsed().as_secs_f64() * 1000.0;
                        self.pcm_ms = FFT_SIZE as f64 * 1000.0 / SAMPLE_RATE as f64;
                        for (end, levels) in pending.ends.into_iter().zip(spectra) {
                            if end >= self.history.start() && end <= self.history.end {
                                self.accept_spectrum(Spectrum { end, levels });
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                if !self.gpu_failed {
                    self.gpu_failure(error);
                }
                return;
            }
        }

        if !self.enabled || self.frozen || !self.settings.gpu_spectrum
            || self.gpu_failed || self.gpu_pending.is_some()
            || self.gpu_windows.is_empty()
        {
            return;
        }

        let count = self.gpu_windows.len().min(GPU_BATCH);
        let mut samples = Vec::with_capacity(count * FFT_SIZE);
        let mut ends = Vec::with_capacity(count);
        for observation in self.gpu_windows.iter().take(count) {
            samples.extend_from_slice(observation.samples.as_ref());
            ends.push(observation.end);
        }

        self.next_ticket = self.next_ticket.wrapping_add(1).max(1);
        let ticket = self.next_ticket;
        match renderer.submit_signal_spectrum(ticket, &samples) {
            Ok(true) => {
                self.gpu_windows.drain(..count);
                self.metric_gpu_batches = self.metric_gpu_batches.saturating_add(1);
                self.gpu_pending = Some(GpuTicket {
                    ticket,
                    generation: self.generation,
                    session: self.history.session,
                    ends,
                    submitted: Instant::now(),
                });
            }
            Ok(false) => {}
            Err(error) => self.gpu_failure(error),
        }
    }

    /// Delayed capture clock used only for visual scrolling.
    /// Between native blocks, elapsed time advances the picture continuously. Extrapolation is capped to one block and the most recent analyzed window. A two-block delay lets overlapping observations arrive before drawing reaches them. Scrolling stops at the latest analyzed window.
    fn display_end(&self) -> u64 {
        let latest = self.spectra.back().map_or(0, |spectrum| spectrum.end);
        if let Some(paused) = self.paused_end {
            return paused.min(latest);
        }

        let extrapolated = if self.enabled && !self.frozen {
            (self.clock_at.elapsed().as_secs_f64() * SAMPLE_RATE as f64)
                .min(BLOCK_SAMPLES as f64) as u64
        } else {
            0
        };
        self.clock_end.saturating_add(extrapolated)
            .saturating_sub(DISPLAY_DELAY).min(latest)
    }

    fn paint_column(&mut self, column: usize, levels: &[f32; BINS]) {
        let span = (self.ceiling - self.floor).max(1.0);
        for (bin, level) in levels.iter().enumerate() {
            let amount = ((*level - self.floor) / span).clamp(0.0, 1.0);
            let offset = (column * BINS + bin) * 4;
            self.raster[offset..offset + 4].copy_from_slice(&[
                (8.0 + 240.0 * amount.powi(3)) as u8,
                (12.0 + 220.0 * amount.powi(2)) as u8,
                (20.0 + 210.0 * amount) as u8,
                255,
            ]);
        }
    }

    fn recolor(&mut self) {
        let columns: Vec<_> = self.spectra.iter().enumerate().map(|(index, spectrum)| {
            let column = if self.spectra.len() == COLUMNS {
                (self.column + index) % COLUMNS
            } else {
                index
            };
            (column, spectrum.levels)
        }).collect();
        for (column, levels) in columns {
            self.paint_column(column, &levels);
        }
        self.dirty = true;
    }

    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AudioSettings,
        analysis_settings: &mut SignalSettings,
        frame_limit: &mut u32,
        monitor: &mut AudioView,
        audio: &Audio,
        actions: &mut WindowActions,
        file_busy: bool,
    ) {
        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));
        frame.begin_panel(
            "gui.s.signal_controls",
            Style::column().width_px(frame.ui.m(310.0)).shrink(0.0),
        );
        frame.begin_scroll(
            "signal.controls",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(310.0);

        let can_open = monitor.input_ready()
            || (!monitor.managed() && monitor.exchange_ready()
                && monitor.can_start_input());
        frame.begin_disabled(
            self.replay_busy || (!self.enabled && (!can_open || file_busy)),
        );
        if frame.button(if self.enabled {
            "gui.s.signal_stop"
        } else {
            "gui.s.signal_start"
        }) {
            if self.enabled {
                self.paused_end = Some(self.display_end());
                self.enabled = false;
                self.worker.activate(0);
                crate::log_info!("signal", "diagnostics stopped; PCM history retained");
            } else {
                let result = if monitor.input_ready() {
                    Ok(())
                } else {
                    monitor.ensure_input(settings, audio)
                };
                match result {
                    Ok(()) => {
                        self.enabled = true;
                        self.frozen = false;
                        self.paused_end = None;
                        self.activate();
                        crate::log_info!("signal", "diagnostics enabled generation={}", self.generation);
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
        }
        frame.end_disabled();

        frame.begin_disabled(!self.enabled || self.replay_busy);
        if frame.button(if self.frozen {
            "gui.s.signal_resume"
        } else {
            "gui.s.signal_freeze"
        }) {
            let position = self.display_end();
            self.frozen = !self.frozen;
            if self.frozen {
                self.paused_end = Some(position);
                self.worker.activate(0);
            } else {
                self.paused_end = None;
                self.activate();
            }
        }
        frame.end_disabled();

        frame.begin_disabled(file_busy || self.history.samples.is_empty());
        if frame.button("gui.s.signal_export") {
            actions.file = Some(FileAction::SaveSignalWave);
        }
        frame.end_disabled();

        frame.begin_disabled(self.replay_busy);
        frame.combo(
            "gui.s.signal_replay_mode", &mut self.replay_mode,
            &["gui.s.signal_replay_scan", "gui.s.signal_replay_radio",
              "gui.s.signal_replay_packet", "gui.s.signal_replay_blocks"],
        );
        frame.end_disabled();
        frame.begin_disabled(
            self.replay_busy || self.history.samples.is_empty()
                || (self.enabled && !self.frozen),
        );
        if frame.button("gui.s.signal_replay") {
            if let Some(samples) = self.samples() {
                self.activate();
                match self.worker.submit(Request::Replay {
                    generation: self.generation,
                    samples,
                    mode: ReplayMode::from_index(self.replay_mode),
                }) {
                    Ok(true) => self.replay_busy = true,
                    Ok(false) => {
                        self.worker.activate(0);
                        self.notice = Some(crate::i18n::tr("gui.s.signal_busy").to_string());
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
        }
        frame.end_disabled();

        frame.separator();
        frame.begin_disabled(self.replay_busy);
        let backend_changed = frame.checkbox(
            "gui.s.signal_gpu", &mut analysis_settings.gpu_spectrum,
        );
        let rate_changed = frame.slider_u32(
            "gui.s.signal_rate", &mut analysis_settings.spectra_per_second,
            1, 120, "Hz",
        );
        frame.end_disabled();

        frame.slider_u32(
            "gui.s.signal_frame_limit", frame_limit, 0, 240, "FPS",
        );
        if backend_changed || rate_changed {
            self.settings = *analysis_settings;
            if backend_changed {
                self.gpu_failed = false;
            }
            self.clear_waterfall();
            if self.enabled && !self.frozen {
                self.activate();
            }
        }

        frame.readout(
            "gui.s.signal_backend",
            crate::i18n::tr(if self.settings.gpu_spectrum && !self.gpu_failed {
                "gui.s.signal_backend_gpu"
            } else if self.gpu_failed {
                "gui.s.signal_backend_fallback"
            } else {
                "gui.s.signal_backend_cpu"
            }),
        );
        frame.hint("gui.s.signal_gpu_budget_hint");

        frame.separator();
        let mut recolor = frame.slider(
            "gui.s.signal_floor", &mut self.floor, -110.0, -20.0, 0, "dBFS",
        );
        recolor |= frame.slider(
            "gui.s.signal_ceiling", &mut self.ceiling, -30.0, 0.0, 0, "dBFS",
        );
        self.ceiling = self.ceiling.max(self.floor + 6.0);
        if recolor {
            self.recolor();
        }

        frame.readout("gui.s.signal_input", &monitor.input_summary());
        frame.readout("gui.s.signal_headroom", &monitor.headroom_summary());
        frame.readout(
            "gui.s.signal_history",
            &crate::i18n::format("gui.f.signal_history", &[
                format!("{:.2}", self.history.samples.len() as f64 / SAMPLE_RATE as f64),
            ]),
        );
        frame.readout(
            if self.settings.gpu_spectrum && !self.gpu_failed {
                "gui.s.signal_gpu_latency"
            } else {
                "gui.s.signal_work"
            },
            &crate::i18n::format("gui.f.signal_work", &[
                format!("{:.2}", self.work_ms), format!("{:.2}", self.pcm_ms),
            ]),
        );
        frame.readout(
            "gui.s.signal_drops",
            &crate::i18n::format("gui.f.signal_drops", &[
                self.input_drops.to_string(),
                self.worker.result_drops.load(Ordering::Relaxed).to_string(),
                self.gaps.to_string(),
            ]),
        );

        if self.replay_busy {
            frame.label_dim("gui.s.signal_replaying");
        }
        if let Some(result) = &self.replay_result {
            frame.readout(
                "gui.s.signal_replay_result",
                &crate::i18n::format("gui.f.signal_replay_result", &[
                    result.accepted.to_string(), result.rejected.to_string(),
                    result.headers.to_string(), result.corrected.to_string(),
                ]),
            );
            frame.readout(
                "gui.s.signal_observations",
                &result.observations.to_string(),
            );
        }

        frame.hint("gui.s.signal_scaled_hint");
        frame.hint("gui.s.signal_replay_hint");
        frame.hint("gui.s.signal_stop_hint");
        frame.end_scroll();
        frame.end_panel();

        frame.begin(Style::column().grow(1.0).shrink(1.0).gap(gap));
        frame.begin_panel(
            "gui.s.signal_waterfall",
            Style::column().grow(2.0).shrink(1.0),
        );
        frame.custom(WATERFALL, Style::column().grow(1.0).shrink(1.0));
        frame.end_panel();

        frame.begin_panel(
            "gui.s.signal_spectrum",
            Style::column().height_px(frame.ui.m(170.0)).shrink(1.0),
        );
        frame.custom(SPECTRUM, Style::column().grow(1.0).shrink(1.0));
        frame.end_panel();

        if self.replay_result.as_ref().and_then(|result| result.bitmap.as_ref()).is_some() {
            frame.begin_panel(
                "gui.s.signal_replay_image",
                Style::column().height_px(frame.ui.m(180.0)).shrink(1.0),
            );
            frame.custom(REPLAY_IMAGE, Style::column().grow(1.0).shrink(1.0));
            frame.end_panel();
        }
        frame.end();
        frame.end();
    }

    pub fn upload(&mut self, renderer: &mut Renderer) -> Result<()> {
        self.update_gpu(renderer);

        if self.texture.is_none() {
            self.texture = Some(renderer.create_texture_rgba8(
                BINS as u32, COLUMNS as u32, &self.raster, false,
            )?);
            self.dirty = false;
            self.changed_rows = 0;
        } else if self.dirty {
            renderer.queue_texture_update(
                self.texture.unwrap(), 0, 0,
                BINS as u32, COLUMNS as u32, &self.raster,
            )?;
            self.dirty = false;
            self.changed_rows = 0;
        } else if self.changed_rows != 0 {
            let rows = self.changed_rows;
            let first = (self.column + COLUMNS - rows) % COLUMNS;
            let first_count = rows.min(COLUMNS - first);
            let row_bytes = BINS * 4;

            renderer.queue_texture_update(
                self.texture.unwrap(),
                0, first as u32, BINS as u32, first_count as u32,
                &self.raster[first * row_bytes..(first + first_count) * row_bytes],
            )?;
            let remaining = rows - first_count;
            if remaining != 0 {
                renderer.queue_texture_update(
                    self.texture.unwrap(),
                    0, 0, BINS as u32, remaining as u32,
                    &self.raster[..remaining * row_bytes],
                )?;
            }
            self.changed_rows = 0;
        }

        if self.enabled && self.metric_started.elapsed() >= Duration::from_secs(5) {
            let elapsed = self.metric_started.elapsed().as_secs_f64();
            crate::log_info!(
                "signal",
                "spectrum requested_hz={} observed_hz={:.2} gpu={} batches={} \
                 queued_windows={} window_drops={} input_drops={} result_drops={}",
                self.settings.spectra_per_second,
                self.metric_spectra as f64 / elapsed.max(0.001),
                self.settings.gpu_spectrum && !self.gpu_failed,
                self.metric_gpu_batches,
                self.gpu_windows.len(),
                self.gpu_window_drops,
                self.input_drops,
                self.worker.result_drops.load(Ordering::Relaxed),
            );
            self.metric_spectra = 0;
            self.metric_gpu_batches = 0;
            self.metric_started = Instant::now();
        }

        if self.replay_dirty {
            if let Some(bitmap) = self.replay_result.as_ref()
                .and_then(|result| result.bitmap.as_ref())
            {
                let mut canvas = [10, 10, 12, 255].repeat(256 * 256);
                for y in 0..bitmap.height {
                    let input = y * bitmap.width * 4;
                    let output = y * 256 * 4;
                    canvas[output..output + bitmap.width * 4]
                        .copy_from_slice(&bitmap.rgba[input..input + bitmap.width * 4]);
                }
                match self.replay_texture {
                    Some(texture) => renderer.queue_texture_update(
                        texture, 0, 0, 256, 256, &canvas,
                    )?,
                    None => {
                        self.replay_texture = Some(renderer.create_texture_rgba8(
                            256, 256, &canvas, true,
                        )?);
                    }
                }
            }
            self.replay_dirty = false;
        }
        Ok(())
    }

    pub fn draw(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        if let Some(rect) = ui.custom_rect(WATERFALL) {
            self.draw_waterfall(ui, fonts, list, rect);
        }
        if let Some(rect) = ui.custom_rect(SPECTRUM) {
            self.draw_spectrum(ui, fonts, list, rect);
        }
        if let Some(rect) = ui.custom_rect(REPLAY_IMAGE) {
            let (Some(bitmap), Some(texture)) = (
                self.replay_result.as_ref().and_then(|result| result.bitmap.as_ref()),
                self.replay_texture,
            ) else {
                return;
            };
            let room = rect.inset(8.0);
            if room.is_empty() {
                return;
            }
            let scale = (room.w / bitmap.width as f32).min(room.h / bitmap.height as f32);
            let width = bitmap.width as f32 * scale;
            let height = bitmap.height as f32 * scale;
            list.image(
                Rect::new(
                    room.x + (room.w - width) * 0.5,
                    room.y + (room.h - height) * 0.5,
                    width, height,
                ),
                texture, [0.0, 0.0],
                [bitmap.width as f32 / 256.0, bitmap.height as f32 / 256.0],
                Color::rgb(255, 255, 255), Mode::Rgba,
            );
        }
    }

    fn draw_waterfall(
        &self,
        ui: &Ui,
        fonts: &mut FontSystem,
        list: &mut DrawList,
        rect: Rect,
    ) {
        list.fill_rect(rect, ui.theme.data_background);
        let plot = Rect::new(
            rect.x + ui.m(8.0), rect.y + ui.m(8.0),
            (rect.w - ui.m(16.0)).max(0.0),
            (rect.h - ui.m(58.0)).max(0.0),
        );
        if plot.is_empty() {
            return;
        }

        let interval = SAMPLE_RATE as f64
            / self.settings.spectra_per_second.clamp(1, 120) as f64;
        let end = self.display_end() as f64;
        let duration = COLUMNS as f64 * interval;
        let start = end - duration;

        list.push_clip(plot);
        if let (Some(texture), Some(first)) = (self.texture, self.spectra.front()) {
            // Every texture row describes one scheduled sample interval. Rational sample hops differ by at most one sample, so this continuous row mapping stays within one PCM sample of evidence.
            let data_start = first.end as f64 - interval;
            let logical_end = (end - data_start) / interval;
            let low = (logical_end - COLUMNS as f64).max(0.0);
            let high = logical_end.min(self.spectra.len() as f64);
            let oldest = if self.spectra.len() == COLUMNS { self.column } else { 0 };

            let mut position = low;
            while position < high {
                let physical = (oldest as f64 + position).rem_euclid(COLUMNS as f64);
                let length = (high - position).min(COLUMNS as f64 - physical);
                if length <= 0.0 {
                    break;
                }

                let top = plot.y + (
                    (data_start + position * interval - start) / duration
                ) as f32 * plot.h;
                let bottom = plot.y + (
                    (data_start + (position + length) * interval - start) / duration
                ) as f32 * plot.h;

                list.image(
                    Rect::new(plot.x, top, plot.w, bottom - top),
                    texture,
                    [0.0, (physical / COLUMNS as f64) as f32],
                    [1.0, ((physical + length) / COLUMNS as f64) as f32],
                    Color::rgb(255, 255, 255),
                    Mode::Rgba,
                );
                position += length;
            }

            for marker in &self.markers {
                let sample = marker.sample as f64;
                if sample < start || sample > end {
                    continue;
                }
                let y = plot.y + ((sample - start) / duration) as f32 * plot.h;
                list.hline(
                    plot.x, plot.right(), y,
                    ui.line(1.0), marker.kind.color().with_alpha(0.75),
                );
            }
        }

        for frequency in (0..=6000).step_by(1000) {
            let x = plot.x + plot.w * frequency as f32 / 6000.0;
            list.vline(
                x, plot.y, plot.bottom(),
                1.0, ui.theme.grid_major.with_alpha(0.35),
            );
        }
        list.pop_clip();

        list.push_clip(rect);
        for frequency in (0..=6000).step_by(1000) {
            let x = plot.x + plot.w * frequency as f32 / 6000.0;
            let text = frequency.to_string();
            let width = fonts.measure(&text, FontId::Mono, ui.m(10.0));
            fonts.draw_text(
                list,
                (x - width * 0.5).clamp(plot.x, (plot.right() - width).max(plot.x)),
                plot.bottom() + ui.m(15.0),
                &text, FontId::Mono, ui.m(10.0), ui.theme.text_dim,
            );
        }

        let caption = crate::i18n::format("gui.f.signal_scroll_axis", &[
            format!("{:.2}", duration / SAMPLE_RATE as f64),
            self.settings.spectra_per_second.to_string(),
        ]);
        fonts.draw_text(
            list, plot.x, plot.bottom() + ui.m(31.0), &caption,
            FontId::Mono, ui.m(10.0), ui.theme.text_dim,
        );
        fonts.draw_text(
            list, plot.x, plot.bottom() + ui.m(47.0),
            crate::i18n::tr("gui.s.signal_marker_legend"),
            FontId::Ui, ui.m(10.0), ui.theme.text_dim,
        );
        list.pop_clip();
    }

    fn draw_spectrum(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList, rect: Rect) {
        list.fill_rect(rect, ui.theme.data_background);
        let plot = Rect::new(
            rect.x + ui.m(40.0), rect.y + ui.m(10.0),
            (rect.w - ui.m(50.0)).max(0.0),
            (rect.h - ui.m(35.0)).max(0.0),
        );
        if plot.is_empty() {
            return;
        }
        list.push_clip(rect);

        for level in [-100, -80, -60, -40, -20, 0] {
            let y = plot.bottom() - plot.h * (level as f32 + 120.0) / 120.0;
            list.hline(plot.x, plot.right(), y, 1.0, ui.theme.grid_major);
            fonts.draw_text(
                list, rect.x + ui.m(3.0), y + ui.m(4.0),
                &level.to_string(), FontId::Mono, ui.m(9.0), ui.theme.text_dim,
            );
        }

        let mut previous = None;
        for (index, level) in self.latest.iter().enumerate() {
            let x = plot.x + plot.w * index as f32 / (BINS - 1) as f32;
            let y = plot.bottom() - plot.h * (*level + 120.0) / 120.0;
            if let Some((px, py)) = previous {
                list.line(px, py, x, y, ui.line(1.0), ui.theme.accent);
            }
            previous = Some((x, y));
        }
        fonts.draw_text(
            list, plot.x, plot.bottom() + ui.m(17.0),
            crate::i18n::tr("gui.s.signal_spectrum_axis"),
            FontId::Mono, ui.m(10.0), ui.theme.text_dim,
        );
        list.pop_clip();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_rejects_splicing_across_missing_blocks() {
        let mut history = History::default();
        history.push(1, 0, &[1; BLOCK_SAMPLES]);
        history.push(1, 1, &[2; BLOCK_SAMPLES]);
        assert_eq!(history.samples.len(), BLOCK_SAMPLES * 2);

        assert!(history.push(1, 3, &[3; BLOCK_SAMPLES]));
        assert_eq!(history.samples.len(), BLOCK_SAMPLES);
        assert_eq!(history.start(), (BLOCK_SAMPLES * 3) as u64);
        assert!(history.snapshot().unwrap().iter().all(|sample| *sample == 3));
    }

    #[test]
    fn history_does_not_join_native_sessions_or_short_block_coordinates() {
        let mut history = History::default();
        history.push(1, 0, &[1; 100]);
        assert!(history.push(1, 1, &[2; BLOCK_SAMPLES]));
        assert_eq!(history.samples.len(), BLOCK_SAMPLES);
        assert!(history.push(2, 0, &[3; BLOCK_SAMPLES]));
        assert_eq!(history.session, 2);
        assert_eq!(history.start(), 0);
    }

    #[test]
    fn pcm_storage_is_bounded_to_twenty_seconds() {
        let mut history = History::default();
        for sequence in 0..600 {
            history.push(7, sequence, &[0; BLOCK_SAMPLES]);
        }
        assert_eq!(history.samples.len(), HISTORY_SAMPLES);
        assert_eq!(history.end - history.start(), HISTORY_SAMPLES as u64);
    }

    #[test]
    fn hann_spectrum_has_the_expected_sinusoidal_peak_units() {
        let samples: Vec<i16> = (0..BLOCK_SAMPLES).map(|index| {
            (32768.0 * 0.2 * (TAU * 64.0 * index as f64 / FFT_SIZE as f64).sin())
                .round() as i16
        }).collect();
        let frames = Analyzer::new().push(1, 0, &samples, 40);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].end, FFT_SIZE as u64);
        assert!((frames[0].levels[64] - (-13.9794)).abs() < 0.1);
    }

    #[test]
    fn silence_spectrum_remains_finite() {
        let frames = Analyzer::new().push(1, 0, &[0; BLOCK_SAMPLES], 40);
        assert!(frames[0].levels.iter().all(|level| {
            level.is_finite() && *level == -120.0
        }));
    }

    #[test]
    fn CPU_observation_rate_does_not_compute_every_available_window() {
        let mut analyzer = Analyzer::new();
        let mut count = 0usize;
        for sequence in 0..48 {
            count += analyzer.push(
                1, sequence, &[0; BLOCK_SAMPLES], 5,
            ).len();
        }
        assert!((9..=11).contains(&count));
        assert!(analyzer.pending.len() < FFT_SIZE);
    }

    #[test]
    fn cancelled_replay_does_not_dispatch_or_produce_a_result() {
        let active = AtomicU64::new(0);
        assert!(replay(
            &[0; BLOCK_SAMPLES], ReplayMode::Scan, 1, &active,
        ).unwrap().is_none());
    }
}