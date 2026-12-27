//! Continuous reception over bounded PCM and result channels.
//! The window thread owns receiver controls and visible text. A dedicated CPU thread owns packet synchronization or the selective receiver session. Captured blocks retain their source session and sequence number.
//! Starting or stopping the decoder changes an atomic generation. Queued work from another generation is discarded. The owner checks generation between input blocks and while idle, so a stopped selective decoder releases its receiver session without waiting for another audio block.
//! A full input channel drops the new block and the audio consumer continues. The next sequence gap resets physical synchronization. Already accepted selective blocks remain in the existing transport assembly because retransmission is addressed by session and block sequence.
//! Results use a bounded channel. The decoder may wait for its consumer, while native capture proceeds independently of that result channel. Destruction disconnects both channels before joining the worker, including a worker waiting to publish a result.
//! Packet delivery uses link::observe, including its duplicate cache, fragmentation and fixed command handlers. Selective reception uses the existing stream receiver and treats command text as display data.
//! A selective burst is complete when its expected code blocks have been decoded. Its trailing waveform can still be in progress. Acknowledgment and repeat audio belong to the exchange controller.

use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{Audio, Chunk};
use crate::chord;
use crate::config::{AppSettings, PhysicalMode, ReceiverSettings, TransportMode};
use crate::core::{Error, Result};
use crate::font::FontSystem;
use crate::gui::layout::Style;
use crate::gui::text::TextEditor;
use crate::gui::{Frame, Ui};
use crate::link;
use crate::modem::{Demodulated, LiveStatus};
use crate::protocol::FrameKind;
use crate::render::DrawList;
use crate::stream::{self, BurstKind, ReceiveReport, ReceiveState};

use super::audio_view::AudioView;
use super::exchange::Received;

const PCM_QUEUE_BLOCKS: usize = 8;
const RESULT_QUEUE_ITEMS: usize = 16;
const STATUS_INTERVAL: Duration = Duration::from_millis(200);
const JOURNAL_LINES: usize = 96;
const JOURNAL_LINE_BYTES: usize = 512;

struct Job {
    generation: u64,
    settings: ReceiverSettings,
    chunk: Chunk,
}

enum Outcome {
    Packet {
        detection: Demodulated,
        receipt: link::Receipt,
    },
    Burst(ReceiveReport),
    Rejected(String),
}

enum Notice {
    Status {
        text: String,
        confidence: Option<f32>,
        progress: Option<f32>,
    },
    Outcome(Outcome),
    Gap {
        missing: u64,
        source_changed: bool,
    },
    Fault(String),
}

struct Report {
    generation: u64,
    notice: Notice,
    /// Source session and reporting-block end in nominal application samples. This is the sample position at which evidence became available.
    capture: Option<(u64, u64)>,
}

/// Selective receiver lease.
/// receiver_push removes a completed receiver from its registry. Drop remains idempotent against that removal and also closes an incomplete receiver when synchronization is reset or the native decoder is stopped.
struct StreamLease {
    id: u32,
}

impl StreamLease {
    fn new(physical: PhysicalMode) -> Result<Self> {
        let id = match physical {
            PhysicalMode::Acoustic => stream::receiver_start(chord::SAMPLE_RATE),
            PhysicalMode::Radio => stream::receiver_start_radio(chord::SAMPLE_RATE),
        }.map_err(data_error)?;
        Ok(Self { id })
    }
}

impl Drop for StreamLease {
    fn drop(&mut self) {
        stream::receiver_stop(self.id);
    }
}

enum Path {
    Packet(chord::LiveDecoder),
    Selective {
        physical: PhysicalMode,
        receiver: Option<StreamLease>,
    },
}

struct Engine {
    path: Path,
}

struct Step {
    outcome: Option<Outcome>,
    status: Option<(String, Option<f32>, Option<f32>)>,
}

impl Engine {
    fn new(settings: ReceiverSettings) -> Result<Self> {
        let path = match settings.transport {
            TransportMode::Packet => {
                if settings.physical != PhysicalMode::Acoustic {
                    return Err(Error::data(
                        crate::i18n::tr("gui.s.6cbcf8d953a2f2dec0fb"),
                    ));
                }
                Path::Packet(
                    chord::LiveDecoder::new(chord::SAMPLE_RATE).map_err(data_error)?,
                )
            }
            TransportMode::Selective => Path::Selective {
                physical: settings.physical,
                receiver: Some(StreamLease::new(settings.physical)?),
            },
        };
        Ok(Self { path })
    }

    /// Consumes one contiguous PCM block.
    /// Packet rearming starts after the chunk that completed or rejected the frame. Selective rearming starts with the next chunk after the completed code-block burst. Trailing markers may therefore enter the new search buffer; only the existing start detector establishes another lock.
    fn push(&mut self, samples: &[i16]) -> Result<Step> {
        match &mut self.path {
            Path::Packet(decoder) => {
                let state = decoder.push(samples).map_err(data_error)?;
                match state {
                    LiveStatus::Listening { buffered_ms } => Ok(Step {
                        outcome: None,
                        status: Some((
                            {
                                let __i18n_argument_0 = &(buffered_ms);
                                crate::i18n::format("gui.f.befc5cfe1e952154cb6c", &[
                                    format!("{}", __i18n_argument_0 ),
                                ])
                            },
                            None,
                            None,
                        )),
                    }),
                    LiveStatus::Synchronized { confidence, progress } => Ok(Step {
                        outcome: None,
                        status: Some((
                            crate::i18n::tr("gui.s.8d6ba8ff37166fdca0f2").to_string(),
                            Some(confidence),
                            Some(progress),
                        )),
                    }),
                    LiveStatus::Rejected { reason, .. } => {
                        *decoder = chord::LiveDecoder::new(chord::SAMPLE_RATE)
                            .map_err(data_error)?;
                        Ok(Step {
                            outcome: Some(Outcome::Rejected(reason.to_string())),
                            status: None,
                        })
                    }
                    LiveStatus::Frame(detection) => {
                        *decoder = chord::LiveDecoder::new(chord::SAMPLE_RATE)
                            .map_err(data_error)?;
                        let receipt = link::observe(&detection.frame)
                            .map_err(data_error)?;
                        Ok(Step {
                            outcome: Some(Outcome::Packet { detection, receipt }),
                            status: None,
                        })
                    }
                }
            }
            Path::Selective { physical, receiver } => {
                if receiver.is_none() {
                    *receiver = Some(StreamLease::new(*physical)?);
                }
                let id = receiver.as_ref().unwrap().id;
                match stream::receiver_push(id, samples).map_err(data_error)? {
                    ReceiveState::Listening { buffered_ms } => {
                        let diagnostics = stream::receiver_diagnostics(id);
                        Ok(Step {
                            outcome: None,
                            status: Some((
                                match diagnostics {
                                    Some(details) => {
                                        let __i18n_argument_0 = &(buffered_ms);
                                        let __i18n_argument_1 = &(details);
                                        crate::i18n::format("gui.f.daa61f9170935180b8d3", &[
                                            format!("{}", __i18n_argument_0 ),
                                            format!("{}", __i18n_argument_1 ),
                                        ])
                                    },
                                    None => {
                                        let __i18n_argument_0 = &(buffered_ms);
                                        crate::i18n::format("gui.f.befc5cfe1e952154cb6c", &[
                                            format!("{}", __i18n_argument_0 ),
                                        ])
                                    },
                                },
                                None,
                                None,
                            )),
                        })
                    }
                    ReceiveState::Synchronized { profile, confidence, progress } => {
                        Ok(Step {
                            outcome: None,
                            status: Some((
                                {
                                    let __i18n_argument_0 = &(profile.name());
                                    crate::i18n::format("gui.f.0fc03e1a3e899e652e9e", &[
                                        format!("{}", __i18n_argument_0 ),
                                    ])
                                },
                                Some(confidence),
                                Some(progress),
                            )),
                        })
                    }
                    ReceiveState::Update(report) => {
                        if report.burst_complete {
                            receiver.take();
                        }
                        Ok(Step {
                            outcome: Some(Outcome::Burst(report)),
                            status: None,
                        })
                    }
                }
            }
        }
    }
}

fn data_error(error: impl std::fmt::Display) -> Error {
    Error::data(error.to_string())
}

/// Private receiver pipeline.
/// One atomic generation is shared with the worker. PCM jobs and reports carry that same generation so only the current decoder's completions reach visible state.
struct Pipeline {
    sender: Option<mpsc::SyncSender<Job>>,
    reports: Option<mpsc::Receiver<Report>>,
    generation: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Pipeline {
    fn new() -> Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = generation.clone();
        let (sender, jobs) = mpsc::sync_channel(PCM_QUEUE_BLOCKS);
        let (completed, reports) = mpsc::sync_channel(RESULT_QUEUE_ITEMS);
        let thread = thread::Builder::new()
            .name("bitwhistle-decoder".to_string())
            .spawn(move || decoder_loop(jobs, completed, worker_generation))
            .map_err(|error| Error::platform({
                let __i18n_argument_0 = &(error);
                crate::i18n::format("gui.f.1419b04c0663b76cbbce", &[
                    format!("{}", __i18n_argument_0 ),
                ])
            }))?;
        Ok(Self {
            sender: Some(sender),
            reports: Some(reports),
            generation,
            thread: Some(thread),
        })
    }

    fn activate(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
    }

    /// Returns false when this block could not enter the bounded queue. Sequence numbers retained on later blocks expose the resulting gap.
    fn feed(&self, job: Job) -> Result<bool> {
        let sender = self.sender.as_ref()
            .ok_or_else(|| Error::platform(crate::i18n::tr("gui.s.c1e522f8640d934b930e")))?;
        match sender.try_send(job) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(Error::platform(crate::i18n::tr("gui.s.3cb5e51eeae0ba79dd1e")))
            }
        }
    }

    fn poll(&self) -> Result<Option<Report>> {
        let reports = self.reports.as_ref()
            .ok_or_else(|| Error::platform(crate::i18n::tr("gui.s.d2894de90153c24b80c1")))?;
        match reports.try_recv() {
            Ok(report) => Ok(Some(report)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::platform(crate::i18n::tr("gui.s.5b326510faa0838a8814")))
            }
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.generation.store(0, Ordering::Release);
        self.sender.take();
        self.reports.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn publish(
    sender: &mpsc::SyncSender<Report>,
    generation: u64,
    notice: Notice,
) -> bool {
    sender.send(Report { generation, notice, capture: None }).is_ok()
}

fn publish_capture(
    sender: &mpsc::SyncSender<Report>,
    generation: u64,
    notice: Notice,
    chunk: &Chunk,
) -> bool {
    let end = chunk.sequence.saturating_mul(crate::audio::BLOCK_SAMPLES as u64)
        .saturating_add(chunk.samples.len() as u64);
    sender.send(Report {
        generation,
        notice,
        capture: Some((chunk.session, end)),
    }).is_ok()
}

fn decoder_loop(
    jobs: mpsc::Receiver<Job>,
    reports: mpsc::SyncSender<Report>,
    enabled: Arc<AtomicU64>,
) {
    let mut generation = 0u64;
    let mut source = None;
    let mut expected_sequence = 0u64;
    let mut engine: Option<Engine> = None;
    let mut last_status = Instant::now();
    let mut metrics_started = Instant::now();
    let mut metric_blocks = 0u64;
    let mut metric_work_ms = 0.0f64;
    let mut metric_pcm_ms = 0.0f64;
    let mut metric_max_ms = 0.0f64;
    let mut metric_overruns = 0u64;

    loop {
        let current = enabled.load(Ordering::Acquire);
        if current != generation {
            engine.take();
            generation = current;
            source = None;
            expected_sequence = 0;
        }

        let job = match jobs.recv_timeout(Duration::from_millis(50)) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if job.generation == 0
            || enabled.load(Ordering::Acquire) != job.generation
        {
            continue;
        }
        if generation != job.generation {
            engine.take();
            generation = job.generation;
            source = None;
        }

        let changed = source != Some(job.chunk.session);
        let gap = !changed && job.chunk.sequence != expected_sequence;
        if changed || gap {
            engine.take();
            let missing = if changed {
                // The first delivered block establishes this source baseline. Earlier monitor blocks precede decoder activation and count as zero missing blocks.
                0
            } else {
                job.chunk.sequence.saturating_sub(expected_sequence)
            };
            source = Some(job.chunk.session);
            if !publish(&reports, generation, Notice::Gap {
                missing,
                source_changed: changed,
            }) {
                break;
            }
        }
        expected_sequence = job.chunk.sequence.saturating_add(1);

        if engine.is_none() {
            match Engine::new(job.settings) {
                Ok(next) => engine = Some(next),
                Err(error) => {
                    let _ = enabled.compare_exchange(
                        generation, 0, Ordering::AcqRel, Ordering::Acquire,
                    );
                    if !publish(&reports, generation, Notice::Fault(error.to_string())) {
                        break;
                    }
                    continue;
                }
            }
        }

        // Measure CPU work separately from bounded result publication. A processing interval longer than the supplied PCM duration can accumulate backlog even when capture itself continues normally.
        let processing_started = Instant::now();
        let decoded = engine.as_mut().unwrap().push(&job.chunk.samples);
        let processing_ms = processing_started.elapsed().as_secs_f64() * 1000.0;
        let pcm_ms = job.chunk.samples.len() as f64 * 1000.0
            / crate::audio::SAMPLE_RATE as f64;

        metric_blocks = metric_blocks.saturating_add(1);
        metric_work_ms += processing_ms;
        metric_pcm_ms += pcm_ms;
        metric_max_ms = metric_max_ms.max(processing_ms);
        metric_overruns += u64::from(processing_ms > pcm_ms);

        if metrics_started.elapsed() >= Duration::from_secs(5) {
            crate::log_info!(
                "receive",
                "DSP generation={} session={} blocks={} work_ms={:.2} pcm_ms={:.2} \
                 max_block_ms={:.2} overruns={} raw_rms_dbfs={:.1} \
                 raw_peak_dbfs={:.1} raw_rails={} scaled_rails={}",
                generation, job.chunk.session, metric_blocks,
                metric_work_ms, metric_pcm_ms, metric_max_ms, metric_overruns,
                job.chunk.raw_level.rms_dbfs, job.chunk.raw_level.peak_dbfs,
                job.chunk.raw_rail_samples, job.chunk.level.rail_samples,
            );
            metric_blocks = 0;
            metric_work_ms = 0.0;
            metric_pcm_ms = 0.0;
            metric_max_ms = 0.0;
            metric_overruns = 0;
            metrics_started = Instant::now();
        }

        match decoded {
            Ok(step) => {
                if let Some(outcome) = step.outcome {
                    if !publish_capture(
                        &reports, generation, Notice::Outcome(outcome), &job.chunk,
                    ) {
                        break;
                    }
                }
                if last_status.elapsed() >= STATUS_INTERVAL {
                    if let Some((text, confidence, progress)) = step.status {
                        if !publish(&reports, generation, Notice::Status {
                            text: {
                                let __i18n_argument_0 = &(processing_ms);
                                let __i18n_argument_1 = &(pcm_ms);
                                let __i18n_argument_2 = &(text);
                                crate::i18n::format("gui.f.151a51fc95ae86d16cc9", &[
                                    format!("{:.2}", __i18n_argument_0 ),
                                    format!("{:.2}", __i18n_argument_1 ),
                                    format!("{}", __i18n_argument_2 ),
                                ])
                            },
                            confidence,
                            progress,
                        }) {
                            break;
                        }
                        last_status = Instant::now();
                    }
                }
            }
            Err(error) => {
                engine.take();
                if !publish(
                    &reports, generation, Notice::Outcome(
                        Outcome::Rejected(error.to_string()),
                    ),
                ) {
                    break;
                }
            }
        }
    }
}

/// Window-thread reception controls, counters and bounded journal.
/// Decoder settings are copied when reception starts. The visible document receives only accepted payloads or confirmed selective prefixes. Status changes and duplicate receipts go to the journal.
pub struct LiveReceiver {
    pipeline: Pipeline,
    generation: u64,
    next_generation: u64,
    settings: ReceiverSettings,
    status: String,
    confidence: Option<f32>,
    progress: Option<f32>,
    packets: u64,
    blocks: u64,
    rejected: u64,
    duplicates: u64,
    input_gaps: u64,
    queue_drops: u64,
    latest: Option<String>,
    controls: VecDeque<Received>,
    last_selective_text: String,
    journal_lines: VecDeque<String>,
    journal: TextEditor,
    journal_widget: u64,
    journal_dirty: bool,
    epoch: Instant,
}

impl LiveReceiver {
    pub fn new() -> Result<Self> {
        Ok(Self {
            pipeline: Pipeline::new()?,
            generation: 0,
            next_generation: 0,
            settings: ReceiverSettings::default(),
            status: crate::i18n::tr("gui.s.91281462668071a31d9a").to_string(),
            confidence: None,
            progress: None,
            packets: 0,
            blocks: 0,
            rejected: 0,
            duplicates: 0,
            input_gaps: 0,
            queue_drops: 0,
            latest: None,
            controls: VecDeque::with_capacity(16),
            last_selective_text: String::new(),
            journal_lines: VecDeque::with_capacity(JOURNAL_LINES),
            journal: TextEditor::new(65536, true),
            journal_widget: 0,
            journal_dirty: false,
            epoch: Instant::now(),
        })
    }

    pub fn running(&self) -> bool {
        self.generation != 0
    }

    pub fn active_settings(&self) -> Option<ReceiverSettings> {
        self.running().then_some(self.settings)
    }

    pub fn take_control(&mut self) -> Option<Received> {
        self.controls.pop_front()
    }

    /// Invalidates queued decoding and clears controls from that generation. Native input ownership remains with AudioView.
    pub fn suspend(&mut self, reason: &str) {
        self.controls.clear();
        self.stop(reason);
    }

    pub fn resume(&mut self, settings: ReceiverSettings) {
        self.start(settings);
    }

    fn start(&mut self, settings: ReceiverSettings) {
        self.controls.clear();
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.generation = self.next_generation;
        self.settings = settings;
        self.confidence = None;
        self.progress = None;
        self.last_selective_text.clear();
        self.latest = None;
        self.status = crate::i18n::tr("gui.s.2f27d15223b223ebf0b8").to_string();
        self.pipeline.activate(self.generation);
        self.log({
            let __i18n_argument_0 = &(settings.physical);
            let __i18n_argument_1 = &(settings.transport);
            crate::i18n::format("gui.f.3bc1e9c238c478b84134", &[
                format!("{:?}", __i18n_argument_0 ),
                format!("{:?}", __i18n_argument_1 ),
            ])
        });
    }

    fn stop(&mut self, reason: &str) {
        if !self.running() {
            return;
        }
        self.pipeline.activate(0);
        self.generation = 0;
        self.confidence = None;
        self.progress = None;
        self.status = reason.to_string();
        self.log(reason.to_string());
    }

    /// Native input closure invalidates queued PCM and results. An operator must explicitly start reception after opening another source.
    pub fn source_closed(&mut self, reason: &str) {
        self.stop(reason);
    }

    /// Accepts ownership of the captured block after monitor measurement.
    pub fn feed(&mut self, chunk: Chunk) -> Result<()> {
        if !self.running() {
            return Ok(());
        }
        if !self.pipeline.feed(Job {
            generation: self.generation,
            settings: self.settings,
            chunk,
        })? {
            self.queue_drops = self.queue_drops.saturating_add(1);
            if self.queue_drops == 1 || self.queue_drops % 32 == 0 {
                crate::log_warn!(
                    "receive", "PCM queue full generation={} dropped_blocks={}",
                    self.generation, self.queue_drops,
                );
            }
        }
        Ok(())
    }

    pub fn take_text(&mut self) -> Option<String> {
        self.latest.take()
    }

    pub fn poll(&mut self, signal: &mut super::signal_view::SignalView) -> Result<()> {
        while let Some(report) = self.pipeline.poll()? {
            if report.generation != self.generation || self.generation == 0 {
                continue;
            }
            match report.notice {
                Notice::Status { text, confidence, progress } => {
                    self.status = text;
                    self.confidence = confidence;
                    self.progress = progress;
                }
                Notice::Gap { missing, source_changed } => {
                    self.input_gaps = self.input_gaps.saturating_add(missing);
                    self.confidence = None;
                    self.progress = None;
                    self.log(if source_changed {
                        crate::i18n::tr("gui.s.5a5ad96d5578dfa3e8cc").to_string()
                    } else {
                        {
                            let __i18n_argument_0 = &(missing);
                            crate::i18n::format("gui.f.0a4c9c0f4ae76f0af572", &[
                                format!("{}", __i18n_argument_0 ),
                            ])
                        }
                    });
                }
                Notice::Fault(message) => {
                    self.stop(crate::i18n::tr("gui.s.8669f2d07f657b5b9ddc"));
                    self.status = message.clone();
                    self.log(message);
                }
                Notice::Outcome(outcome) => {
                    use super::signal_view::MarkerKind;
                    let kind = match &outcome {
                        Outcome::Rejected(_) => MarkerKind::Loss,
                        Outcome::Packet { detection, .. }
                            if detection.frame.kind == FrameKind::Ack => MarkerKind::Ack,
                        Outcome::Burst(burst) if burst.kind == BurstKind::Ack => MarkerKind::Ack,
                        Outcome::Burst(burst) if burst.rejected_blocks != 0 => MarkerKind::Loss,
                        _ => MarkerKind::Accepted,
                    };
                    signal.mark(report.capture, kind);
                    self.accept(outcome);
                }
            }
        }

        if self.journal_dirty {
            let text = self.journal_lines.iter()
                .map(String::as_str).collect::<Vec<_>>().join("\n");
            self.journal.publish_text(&text)?;
            self.journal_dirty = false;
        }
        Ok(())
    }

    fn accept(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Rejected(reason) => {
                self.rejected = self.rejected.saturating_add(1);
                self.confidence = None;
                self.progress = None;
                self.status = {
                    let __i18n_argument_0 = &(reason);
                    crate::i18n::format("gui.f.3ba1300fbc9f8cf04669", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                };
                self.log(self.status.clone());
                self.controls.push_back(Received::NeedRepeat {
                    physical: self.settings.physical,
                    transport: self.settings.transport,
                });
            }
            Outcome::Packet { detection, receipt } => {
                match detection.frame.kind {
                    FrameKind::Ack => {
                        self.controls.push_back(Received::PacketAck {
                            sequence: detection.frame.sequence,
                        });
                        if !detection.frame.payload.is_empty() {
                            self.latest = Some(
                                String::from_utf8_lossy(&detection.frame.payload).into_owned(),
                            );
                        }
                    }
                    FrameKind::Repeat => {
                        self.controls.push_back(Received::Repeat {
                            physical: PhysicalMode::Acoustic,
                            transport: TransportMode::Packet,
                        });
                    }
                    _ if receipt.ack_requested => {
                        if let Some(profile) =
                            chord::ChordProfile::from_code(detection.speed_profile)
                        {
                            self.controls.push_back(Received::PacketData {
                                sequence: detection.frame.sequence,
                                profile,
                            });
                        }
                    }
                    _ => {}
                }

                self.packets = self.packets.saturating_add(1);
                self.duplicates += u64::from(receipt.duplicate);
                self.confidence = Some(detection.confidence);
                self.progress = Some(1.0);
                self.status = {
                    let __i18n_argument_0 = &(detection.frame.kind.name());
                    let __i18n_argument_1 = &(detection.frame.sequence);
                    let __i18n_argument_2 = &(detection.corrected_codewords);
                    crate::i18n::format("gui.f.c7e146a94a8d3bbc6bac", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                    ])
                };
                self.log({
                    let __i18n_argument_0 = &(detection.frame.kind.name());
                    let __i18n_argument_1 = &(detection.frame.sequence);
                    let __i18n_argument_2 = &(detection.frame.payload.len());
                    let __i18n_argument_3 = &(detection.speed_profile);
                    let __i18n_argument_4 = &(detection.confidence);
                    let __i18n_argument_5 = &(detection.corrected_codewords);
                    let __i18n_argument_6 = &(detection.frequency_offset_hz);
                    let __i18n_argument_7 = &(detection.timing_drift_ppm);
                    let __i18n_argument_8 = &(detection.end_marker_verified);
                    let __i18n_argument_9 = &(receipt.duplicate);
                    let __i18n_argument_10 = &(receipt.ack_requested);
                    crate::i18n::format("gui.f.a633fa4b7fc2821deb14", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                        format!("{}", __i18n_argument_3 ),
                        format!("{:.3}", __i18n_argument_4 ),
                        format!("{}", __i18n_argument_5 ),
                        format!("{:.1}", __i18n_argument_6 ),
                        format!("{:.1}", __i18n_argument_7 ),
                        format!("{}", __i18n_argument_8 ),
                        format!("{}", __i18n_argument_9 ),
                        format!("{}", __i18n_argument_10 ),
                    ])
                });

                if let Some(delivery) = receipt.delivery {
                        match String::from_utf8(delivery.payload) {
                            Ok(text) => self.latest = Some(text),
                            Err(error) => {
                                self.rejected = self.rejected.saturating_add(1);
                                self.log({
                                    let __i18n_argument_0 = &(error);
                                    crate::i18n::format("gui.f.7f7560ae1d0b2b27ea12", &[
                                        format!("{}", __i18n_argument_0 ),
                                    ])
                                });
                            }
                        }
                } else if matches!(
                    detection.frame.kind, FrameKind::Ack | FrameKind::Repeat,
                ) {
                    self.log(crate::i18n::tr("gui.s.028c989a804998b27913").to_string());
                } else if !receipt.duplicate {
                    self.log({
                        let __i18n_argument_0 = &(receipt.fragment_index);
                        let __i18n_argument_1 = &(receipt.fragment_count);
                        crate::i18n::format("gui.f.52060166cce2751936b8", &[
                            format!("{:?}", __i18n_argument_0 ),
                            format!("{:?}", __i18n_argument_1 ),
                        ])
                    });
                }
            }
            Outcome::Burst(report) => {
                if report.burst_complete {
                    let ack = stream::AckInfo {
                        session_id: report.session_id,
                        base: report.base,
                        span: report.span,
                        mask: report.mask,
                        complete: report.message_complete,
                    };
                    match report.kind {
                        BurstKind::Data => {
                            self.controls.push_back(Received::SelectiveData {
                                ack,
                                physical: self.settings.physical,
                                profile: report.profile,
                            });
                        }
                        BurstKind::Ack => {
                            self.controls.push_back(Received::SelectiveAck(ack));
                        }
                        BurstKind::Repeat => {
                            self.controls.push_back(Received::Repeat {
                                physical: self.settings.physical,
                                transport: TransportMode::Selective,
                            });
                        }
                        BurstKind::Unknown if report.rejected_blocks != 0 => {
                            self.controls.push_back(Received::NeedRepeat {
                                physical: self.settings.physical,
                                transport: TransportMode::Selective,
                            });
                        }
                        _ => {}
                    }
                }
                self.blocks = self.blocks.saturating_add(report.accepted_blocks as u64);
                self.rejected = self.rejected.saturating_add(report.rejected_blocks as u64);
                self.status = {
                    let __i18n_argument_0 = &(report.kind.name());
                    let __i18n_argument_1 = &(report.accepted_blocks);
                    let __i18n_argument_2 = &(report.rejected_blocks);
                    crate::i18n::format("gui.f.7e12255d291ca312431d", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                    ])
                };
                self.log({
                    let __i18n_argument_0 = &(report.kind.name());
                    let __i18n_argument_1 = &(report.session_id);
                    let __i18n_argument_2 = &(report.base);
                    let __i18n_argument_3 = &(report.span);
                    let __i18n_argument_4 = &(report.mask);
                    let __i18n_argument_5 = &(report.accepted_blocks);
                    let __i18n_argument_6 = &(report.rejected_blocks);
                    let __i18n_argument_7 = &(report.burst_complete);
                    let __i18n_argument_8 = &(report.message_complete);
                    crate::i18n::format("gui.f.f01ccf6b01cbc43ff9cd", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                        format!("{}", __i18n_argument_3 ),
                        format!("{:08b}", __i18n_argument_4 ),
                        format!("{}", __i18n_argument_5 ),
                        format!("{}", __i18n_argument_6 ),
                        format!("{}", __i18n_argument_7 ),
                        format!("{}", __i18n_argument_8 ),
                    ])
                });

                if !report.physical_detail.is_empty() {
                    // Preserve individual diagnostic lines within the journal's bounded line length. This includes a rejected first header.
                    for line in report.physical_detail.lines() {
                        self.log(line.to_string());
                    }
                }

                if report.kind == BurstKind::Data {
                    if report.visible_text != self.last_selective_text {
                        self.last_selective_text = report.visible_text.clone();
                        self.latest = Some(report.visible_text);
                    } else if report.message_complete {
                        self.latest = Some(report.visible_text);
                    }
                }
                if report.burst_complete {
                    self.progress = Some(1.0);
                    if matches!(report.kind, BurstKind::Ack | BurstKind::Repeat) {
                        self.log(crate::i18n::tr("gui.s.eccb84b1bf4e46725e56").to_string());
                    }
                }
            }
        }
    }

    /// Journal bounds apply before insertion. Truncation respects UTF-8 boundaries because native error strings and names may contain Unicode.
    fn log(&mut self, message: String) {
        crate::log_info!("receive", "{}", message);
        let mut line = format!("{:9.3}  {}", self.epoch.elapsed().as_secs_f64(), message);
        if line.len() > JOURNAL_LINE_BYTES {
            let mut end = JOURNAL_LINE_BYTES;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
        }
        if self.journal_lines.len() == JOURNAL_LINES {
            self.journal_lines.pop_front();
        }
        self.journal_lines.push_back(line);
        self.journal_dirty = true;
    }

    pub fn controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut AppSettings,
        monitor: &mut AudioView,
        audio: &Audio,
    ) {
        frame.begin_disabled(self.running() || monitor.managed());
        frame.enum_combo("gui.s.1f2a83917ff36df845ee", &mut settings.receiver.physical);
        if settings.receiver.physical == PhysicalMode::Radio {
            settings.receiver.transport = TransportMode::Selective;
        }
        frame.begin_disabled(settings.receiver.physical == PhysicalMode::Radio);
        frame.enum_combo("gui.s.696a153ef2a6319d0993", &mut settings.receiver.transport);
        frame.end_disabled();
        frame.end_disabled();

        frame.begin_disabled(
            monitor.managed() || (!self.running() && !monitor.can_start_input()),
        );
        if frame.button(if self.running() { "gui.s.3c2a41e0fa163d584fd6" } else { "gui.s.dfb9491fa4b1204f4590" }) {
            if self.running() {
                self.stop(crate::i18n::tr("gui.s.b5c35b64ecd2f04864a8"));
            } else {
                match monitor.ensure_input(&settings.audio, audio) {
                    Ok(()) => self.start(settings.receiver),
                    Err(error) => {
                        self.status = error.to_string();
                        self.log(self.status.clone());
                    }
                }
            }
        }
        frame.end_disabled();

        frame.readout("gui.s.c9a2f208f5f6aae45e2c", &monitor.input_summary());
        frame.readout("gui.s.529420756dbf0a7743d3", &monitor.headroom_summary());
        frame.readout("gui.s.9d5120f5a10f9e3b8484", &self.status);
        let quality = match (self.confidence, self.progress) {
            (Some(confidence), Some(progress)) => {
                {
                    let __i18n_argument_0 = &(confidence);
                    let __i18n_argument_1 = &(progress * 100.0);
                    crate::i18n::format("gui.f.67516880b81d6685928b", &[
                        format!("{:.3}", __i18n_argument_0 ),
                        format!("{:.0}", __i18n_argument_1 ),
                    ])
                }
            }
            _ => crate::i18n::tr("gui.s.540c053072e3b090f847").to_string(),
        };
        frame.readout("gui.s.6787670733f82dafa12b", &quality);
        frame.readout("gui.s.9b43dda482aa38393ff6", &{
    let __i18n_argument_0 = &(self.packets);
    let __i18n_argument_1 = &(self.blocks);
    let __i18n_argument_2 = &(self.rejected);
    let __i18n_argument_3 = &(self.duplicates);
    crate::i18n::format("gui.f.7b8ff69c667c8e8f70c0", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
        format!("{}", __i18n_argument_2 ),
        format!("{}", __i18n_argument_3 ),
    ])
});
        frame.readout("gui.s.cf329deea8ac6347bc2e", &{
    let __i18n_argument_0 = &(self.input_gaps);
    let __i18n_argument_1 = &(self.queue_drops);
    crate::i18n::format("gui.f.6671059ac7573c9a750f", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
    }

    pub fn journal_panel(&mut self, frame: &mut Frame<'_>, owner: *mut std::ffi::c_void) {
        frame.begin_panel(
            "gui.s.584f61d7f75fe7b13cc4",
            Style::column().grow(1.0).shrink(1.0),
        );
        let gap = frame.ui.m(8.0);
        frame.begin(
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.begin(Style::row().gap(gap));
        if frame.button("gui.s.6864f91d0c7d0f6b16a2") {
            self.journal_lines.clear();
            self.journal_dirty = true;
            let _ = self.journal.set_text("");
        }
        frame.readout("gui.s.85a76bb29bc57ef8a0e6", &{
    let __i18n_argument_0 = &(self.journal_lines.len());
    let __i18n_argument_1 = &(JOURNAL_LINES);
    crate::i18n::format("gui.f.38ef6d3954fe3a5b5893", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
        frame.end();
        self.journal_widget = frame.text_area(
            "receiver.journal", &mut self.journal,
            Style::column().grow(1.0).shrink(1.0),
            owner,
        );
        frame.end();
        frame.end_panel();
    }

    pub fn draw_journal(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        self.journal.draw(
            ui, fonts, list, ui.widget_rect(self.journal_widget),
            ui.widget_focused(self.journal_widget), ui.text_px(), ui.frame_time(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_engine_delivers_a_complete_utf8_message() {
        let frame = crate::protocol::Frame::new(
            FrameKind::Text, 0, 53001, b"native receiver".to_vec(),
        ).unwrap();
        let packet = crate::protocol::encode(&frame).unwrap();
        let samples = chord::modulate(&packet, chord::ChordProfile::Fast).unwrap();
        let mut engine = Engine::new(ReceiverSettings::default()).unwrap();
        let mut delivered = None;

        for chunk in samples.chunks(2048) {
            if let Some(Outcome::Packet { receipt, .. }) =
                engine.push(chunk).unwrap().outcome
            {
                delivered = receipt.delivery.map(|delivery| delivery.payload);
            }
        }
        assert_eq!(delivered, Some(b"native receiver".to_vec()));
    }

    #[test]
    fn selective_engine_retains_confirmed_message_text() {
        let burst = stream::start_send(
            FrameKind::Text, b"selective native",
            chord::ChordProfile::Fast,
        ).unwrap();
        let samples = crate::radio::modulate_code_blocks(
            &burst.blocks, burst.profile,
        ).unwrap();
        stream::close_send(burst.session_id);

        let mut engine = Engine::new(ReceiverSettings {
            physical: PhysicalMode::Radio,
            transport: TransportMode::Selective,
        }).unwrap();
        let mut completed = None;
        for chunk in samples.chunks(2048) {
            if let Some(Outcome::Burst(report)) = engine.push(chunk).unwrap().outcome {
                if report.message_complete {
                    completed = Some(report.visible_text);
                }
            }
        }
        assert_eq!(completed.as_deref(), Some("selective native"));
    }

    #[test]
    fn radio_packet_pair_is_rejected() {
        assert!(Engine::new(ReceiverSettings {
            physical: PhysicalMode::Radio,
            transport: TransportMode::Packet,
        }).is_err());
    }
}