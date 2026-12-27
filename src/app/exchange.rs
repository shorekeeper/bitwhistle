//! Acknowledged half-duplex audio exchanges.
//! A dedicated worker owns outbound packet or selective sessions and performs modulation. The window thread owns exchange timing and native stream commands. Each thread uses its own resources.
//! Packet sessions retain the current acknowledged fragment. Selective sessions retain the current block window and cumulative acknowledgment bitmap. Retries reuse the same session and sequence identifiers. Only an accepted acknowledgment advances the existing transport.
//! Capture is closed before any exchange waveform is submitted. Output completion comes from the native audio event. Acknowledgment reception starts only after input has reopened. The acknowledgment timeout begins at that point.
//! Selective decoding reports completion before the trailing waveform ends. A 650 ms minimum guard covers its nominal trailing symbols, fade, comb and silence for all retained profiles, with additional scheduling margin. The configured turnaround may increase that guard. Packet decoding includes its ending marker, so its next-burst delay excludes that tail.
//! Device settings, codec choices and retry policy are copied at exchange start. An active exchange keeps its copies while persistent settings are edited. When an exchange ends, its previous monitor and decoder state are restored.
//! PTT belongs to an external radio keying arrangement. Delivery counters describe acknowledged payload bytes.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::Audio;
use crate::config::{
    AppSettings, AudioSettings, LinkSettings, PhysicalMode,
    ReceiverSettings, TransportMode,
};
use crate::core::{Error, Result};
use crate::gui::layout::Style;
use crate::gui::Frame;
use crate::protocol::{self, FrameKind};
use crate::{chord, link, radio, stream, transport};

use super::audio_view::{AudioView, Signal};
use super::jobs::CodecChoice;
use super::live::LiveReceiver;

const SELECTIVE_TAIL_MS: u32 = 650;

/// Accepted receive-side information needed by the exchange controller.
/// Data notifications are emitted only when an acknowledgment was requested or a selective burst has completed. Repeat carries no identity in the retained protocol and applies to the active matching physical path.
pub enum Received {
    PacketAck { sequence: u16 },
    PacketData { sequence: u16, profile: chord::ChordProfile },
    SelectiveAck(stream::AckInfo),
    SelectiveData {
        ack: stream::AckInfo,
        physical: PhysicalMode,
        profile: chord::ChordProfile,
    },
    Repeat { physical: PhysicalMode, transport: TransportMode },
    NeedRepeat { physical: PhysicalMode, transport: TransportMode },
}

#[derive(Clone, Copy)]
enum Identity {
    Packet {
        sequence: u16,
        fragment: u16,
        count: u16,
    },
    Selective {
        session: u16,
        base: u16,
        span: u8,
        mask: u8,
    },
    Control,
}

#[derive(Clone)]
struct Transmission {
    samples: Arc<[i16]>,
    choice: CodecChoice,
    identity: Identity,
    confirmed: usize,
    total: usize,
}

impl Transmission {
    fn receiver_settings(&self) -> ReceiverSettings {
        ReceiverSettings {
            physical: self.choice.physical,
            transport: self.choice.transport,
        }
    }

    fn description(&self) -> String {
        match self.identity {
            Identity::Packet { sequence, fragment, count } => {
                let __i18n_argument_0 = &(fragment + 1);
                let __i18n_argument_1 = &(count);
                let __i18n_argument_2 = &(sequence);
                crate::i18n::format("gui.f.8c499f49c6a758d5fdd7", &[
                    format!("{}", __i18n_argument_0 ),
                    format!("{}", __i18n_argument_1 ),
                    format!("{}", __i18n_argument_2 ),
                ])
            },
            Identity::Selective { session, base, span, mask } => {
                let __i18n_argument_0 = &(session);
                let __i18n_argument_1 = &(base);
                let __i18n_argument_2 = &(span);
                let __i18n_argument_3 = &(mask);
                crate::i18n::format("gui.f.6582382f1ed895393e1e", &[
                    format!("{}", __i18n_argument_0 ),
                    format!("{}", __i18n_argument_1 ),
                    format!("{}", __i18n_argument_2 ),
                    format!("{:08b}", __i18n_argument_3 ),
                ])
            },
            Identity::Control => crate::i18n::tr("gui.s.e5e6dc3e3ad815831b39").to_string(),
        }
    }
}

enum Acknowledgment {
    Packet(u16),
    Selective(stream::AckInfo),
}

enum Outbound {
    Packet(transport::OutboundItem),
    Selective {
        burst: stream::Burst,
        acknowledged: u8,
    },
}

/// One transport session, retained only by the modulation worker.
/// Construction uses the existing transport registries. Drop closes the registry entry even when modulation fails after a session was allocated.
struct Session {
    choice: CodecChoice,
    path: Outbound,
    total: usize,
    confirmed: usize,
}

impl Session {
    #[cfg(test)]
    fn start(choice: CodecChoice, payload: &str) -> Result<Self> {
        Self::start_bytes(choice, payload.as_bytes())
    }

    /// Payload is raw bytes. The existing transport validates text kinds.
    fn start_bytes(choice: CodecChoice, payload: &[u8]) -> Result<Self> {
        let path = match choice.transport {
            TransportMode::Packet => {
                if choice.physical != PhysicalMode::Acoustic {
                    return Err(Error::data(crate::i18n::tr("gui.s.5701645392f2e535f1ac")));
                }
                Outbound::Packet(
                    transport::start(
                        choice.kind.frame_kind(), payload, choice.profile,
                    ).map_err(data_error)?,
                )
            }
            TransportMode::Selective => Outbound::Selective {
                burst: stream::start_send(
                    choice.kind.frame_kind(), payload, choice.profile,
                ).map_err(data_error)?,
                acknowledged: 0,
            },
        };
        Ok(Self { choice, path, total: payload.len(), confirmed: 0 })
    }

    fn audio(&self) -> Result<Transmission> {
        let (samples, identity) = match &self.path {
            Outbound::Packet(item) => {
                let packet = protocol::encode(&item.frame).map_err(data_error)?;
                let samples = chord::modulate(&packet, item.profile).map_err(data_error)?;
                (samples, Identity::Packet {
                    sequence: item.frame.sequence,
                    fragment: item.fragment_index,
                    count: item.fragment_count,
                })
            }
            Outbound::Selective { burst, .. } => {
                let samples = modulate_blocks(
                    &burst.blocks, self.choice.physical, burst.profile,
                )?;
                (samples, Identity::Selective {
                    session: burst.session_id,
                    base: burst.base,
                    span: burst.span,
                    mask: burst.mask,
                })
            }
        };

        Ok(Transmission {
            samples: Arc::from(samples),
            choice: self.choice,
            identity,
            confirmed: self.confirmed,
            total: self.total,
        })
    }

    fn acknowledge(&mut self, acknowledgment: Acknowledgment) -> Result<Update> {
        match (&mut self.path, acknowledgment) {
            (Outbound::Packet(item), Acknowledgment::Packet(sequence)) => {
                if sequence != item.frame.sequence {
                    return Ok(Update::Ignored);
                }

                let payload = transport::decode_fragment(&item.frame.payload)
                    .map_err(data_error)?
                    .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.ef6f65c87061e9f6d63d")))?;
                self.confirmed = (self.confirmed + payload.data.len()).min(self.total);

                match transport::advance(item.transfer_id).map_err(data_error)? {
                    Some(next) => *item = next,
                    None => return Ok(Update::Complete { confirmed: self.confirmed }),
                }
            }
            (
                Outbound::Selective { burst, acknowledged },
                Acknowledgment::Selective(ack),
            ) => {
                if ack.session_id != burst.session_id
                    || ack.base != burst.base
                    || ack.span != burst.span
                {
                    return Ok(Update::Ignored);
                }

                let valid = if ack.span == 8 {
                    u8::MAX
                } else {
                    ((1u16 << ack.span) - 1) as u8
                };
                if ack.mask & !valid != 0 {
                    return Ok(Update::Ignored);
                }

                let new = ack.mask & !*acknowledged;

                // The final source block may contain fewer than DATA_BYTES. Acknowledgment bits identify blocks; byte counts come from the message length.
                for offset in 0..ack.span as usize {
                    if new & (1u8 << offset) != 0 {
                        let sequence = ack.base as usize + offset;
                        let bytes = self.total
                            .saturating_sub(sequence * stream::DATA_BYTES)
                            .min(stream::DATA_BYTES);
                        self.confirmed += bytes;
                    }
                }
                self.confirmed = self.confirmed.min(self.total);
                *acknowledged |= ack.mask;

                match stream::apply_ack(ack).map_err(data_error)? {
                    stream::SendStep::Complete => {
                        return Ok(Update::Complete { confirmed: self.confirmed });
                    }
                    stream::SendStep::Burst(next) => {
                        if next.base != burst.base {
                            *acknowledged = 0;
                        }
                        *burst = next;
                    }
                    stream::SendStep::Ignored => return Ok(Update::Ignored),
                }
            }
            _ => return Ok(Update::Ignored),
        }
        Ok(Update::Audio(self.audio()?))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        match &self.path {
            Outbound::Packet(item) => { transport::close(item.transfer_id); }
            Outbound::Selective { burst, .. } => { stream::close_send(burst.session_id); }
        }
    }
}

enum Work {
    Start { choice: CodecChoice, payload: Vec<u8> },
    Retry,
    Ack(Acknowledgment),
    Reply(Received),
}

struct Task {
    generation: u64,
    work: Work,
}

enum Update {
    Audio(Transmission),
    Complete { confirmed: usize },
    Ignored,
}

struct Completion {
    generation: u64,
    result: Result<Update>,
}

/// Finite modulation tasks with generation-based cancellation.
/// An active modulation call runs to its end. Cancellation invalidates its completion and closes its retained session when the worker returns to its loop. The result receiver is disconnected before joining on destruction, which releases a worker blocked while publishing.
struct Modulator {
    sender: Option<mpsc::SyncSender<Task>>,
    completed: Option<mpsc::Receiver<Completion>>,
    generation: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Modulator {
    fn new() -> Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = generation.clone();
        let (sender, tasks) = mpsc::sync_channel::<Task>(4);
        let (results, completed) = mpsc::sync_channel::<Completion>(4);

        let thread = thread::Builder::new()
            .name("bitwhistle-transfer".to_string())
            .spawn(move || {
                let mut active = 0;
                let mut session: Option<Session> = None;

                loop {
                    let current = worker_generation.load(Ordering::Acquire);
                    if current != active {
                        session.take();
                        active = current;
                    }

                    let task = match tasks.recv_timeout(Duration::from_millis(50)) {
                        Ok(task) => task,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if task.generation == 0
                        || task.generation != worker_generation.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if active != task.generation {
                        session.take();
                        active = task.generation;
                    }

                    let result = match task.work {
                        Work::Start { choice, payload } => {
                            match Session::start_bytes(choice, &payload) {
                                Ok(next) => {
                                    session = Some(next);
                                    session.as_ref().unwrap().audio().map(Update::Audio)
                                }
                                Err(error) => Err(error),
                            }
                        }
                        Work::Retry => session.as_ref()
                            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.ecfdc73e8050496b85c4")))
                            .and_then(Session::audio).map(Update::Audio),
                        Work::Ack(ack) => session.as_mut()
                            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.ecfdc73e8050496b85c4")))
                            .and_then(|session| session.acknowledge(ack)),
                        Work::Reply(control) => control_audio(control).map(Update::Audio),
                    };

                    if task.generation != worker_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    if results.send(Completion {
                        generation: task.generation, result,
                    }).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| Error::platform({
                let __i18n_argument_0 = &(error);
                crate::i18n::format("gui.f.8a29e24d8efb852f87f1", &[
                    format!("{}", __i18n_argument_0 ),
                ])
            }))?;

        Ok(Self {
            sender: Some(sender),
            completed: Some(completed),
            generation,
            thread: Some(thread),
        })
    }

    fn activate(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
    }

    fn submit(&self, generation: u64, work: Work) -> Result<()> {
        self.sender.as_ref()
            .ok_or_else(|| Error::platform(crate::i18n::tr("gui.s.650e4eb05b18ca37aed9")))?
            .try_send(Task { generation, work })
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => Error::data(crate::i18n::tr("gui.s.78510d9713b96d8418ae")),
                mpsc::TrySendError::Disconnected(_) => {
                    Error::platform(crate::i18n::tr("gui.s.36d0d4510fb366df92b8"))
                }
            })
    }

    fn poll(&self) -> Result<Option<Completion>> {
        match self.completed.as_ref().unwrap().try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::platform(crate::i18n::tr("gui.s.b5f20ebc3364723c2fe1")))
            }
        }
    }
}

impl Drop for Modulator {
    fn drop(&mut self) {
        self.activate(0);
        self.sender.take();
        self.completed.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn data_error(error: impl std::fmt::Display) -> Error {
    Error::data(error.to_string())
}

fn modulate_blocks(
    blocks: &[[u8; chord::RS_DATA_BYTES]],
    physical: PhysicalMode,
    profile: chord::ChordProfile,
) -> Result<Vec<i16>> {
    match physical {
        PhysicalMode::Acoustic => chord::modulate_code_blocks(blocks, profile),
        PhysicalMode::Radio => radio::modulate_code_blocks(blocks, profile),
    }.map_err(data_error)
}

/// Builds an existing protocol control directly from its record.
/// Packet acknowledgments obtain their retained command reply from link. Selective acknowledgments retain the cumulative receiver bitmap and complete flag. Repeat requests use the robust speed profile.
fn control_audio(control: Received) -> Result<Transmission> {
    let (samples, physical, transport, profile) = match control {
        Received::PacketData { sequence, profile } => {
            let frame = link::acknowledgment(sequence).map_err(data_error)?;
            let packet = protocol::encode(&frame).map_err(data_error)?;
            (
                chord::modulate(&packet, profile).map_err(data_error)?,
                PhysicalMode::Acoustic,
                TransportMode::Packet,
                profile,
            )
        }
        Received::SelectiveData { ack, physical, profile } => {
            let burst = stream::make_ack_burst(ack, profile).map_err(data_error)?;
            (
                modulate_blocks(&burst.blocks, physical, profile)?,
                physical,
                TransportMode::Selective,
                profile,
            )
        }
        Received::NeedRepeat { physical, transport } => {
            let profile = chord::ChordProfile::Robust;
            let samples = match transport {
                TransportMode::Packet => {
                    if physical != PhysicalMode::Acoustic {
                        return Err(Error::data(crate::i18n::tr("gui.s.67f55cbcc68d25c0ef1f")));
                    }
                    let frame = protocol::Frame::new(
                        FrameKind::Repeat, 0, 0, Vec::new(),
                    ).map_err(data_error)?;
                    let packet = protocol::encode(&frame).map_err(data_error)?;
                    chord::modulate(&packet, profile).map_err(data_error)?
                }
                TransportMode::Selective => {
                    let burst = stream::make_repeat_burst(profile).map_err(data_error)?;
                    modulate_blocks(&burst.blocks, physical, profile)?
                }
            };
            (samples, physical, transport, profile)
        }
        _ => return Err(Error::data(crate::i18n::tr("gui.s.b45392c4df1adb377137"))),
    };

    Ok(Transmission {
        samples: Arc::from(samples),
        choice: CodecChoice {
            physical, transport, profile,
            kind: crate::config::MessageKind::Text,
        },
        identity: Identity::Control,
        confirmed: 0,
        total: 0,
    })
}

/// Checks consecutive transmissions without newly acknowledged payload bytes.
/// No previous transmission means initial admission. Progress clears the limit even when the preceding burst needed several attempts. This applies equally to timeouts and valid but unchanged ACK bitmaps.
fn no_progress_limit(
    previous: Option<usize>,
    confirmed: usize,
    attempts: u32,
    limit: u32,
) -> bool {
    previous.map_or(false, |previous| {
        confirmed <= previous && attempts >= limit
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Working,
    ClosingInput,
    Guard,
    Playing,
    OpeningInput,
    WaitingAck,
    Paused,
    Restoring,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Data,
    Reply,
}

/// Window-thread exchange state machine.
/// A paused data session remains retained for manual retry. Cancellation and completion invalidate worker results and enter restoration. Restoration waits for each native stream transition before issuing the next command.
pub struct Exchange {
    worker: Modulator,
    generation: u64,
    next_generation: u64,
    phase: Phase,
    purpose: Purpose,
    native: AudioSettings,
    policy: LinkSettings,
    restore_receiver: Option<ReceiverSettings>,
    restore_input: bool,
    current: Option<Transmission>,
    not_before: Instant,
    ack_deadline: Instant,
    started: Instant,
    attempts: u32,
    bursts: u64,
    retries: u64,
    acknowledgments: u64,
    confirmed: usize,
    total: usize,
    status: String,
    pub notice: Option<String>,
}

impl Exchange {
    pub fn new() -> Result<Self> {
        let now = Instant::now();
        Ok(Self {
            worker: Modulator::new()?,
            generation: 0,
            next_generation: 0,
            phase: Phase::Idle,
            purpose: Purpose::Data,
            native: AudioSettings::default(),
            policy: LinkSettings::default(),
            restore_receiver: None,
            restore_input: false,
            current: None,
            not_before: now,
            ack_deadline: now,
            started: now,
            attempts: 0,
            bursts: 0,
            retries: 0,
            acknowledgments: 0,
            confirmed: 0,
            total: 0,
            status: crate::i18n::tr("gui.s.f8714ed0dfcc9435c3e8").to_string(),
            notice: None,
        })
    }

    pub fn managed(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// Reports existing transport progress and controller deadlines.
    /// Confirmed bytes are cumulative acknowledged payload bytes. Waiting ACK starts only after the established native input reopening sequence.
    pub(super) fn session_state(&self) -> super::session_view::State {
        let stage = match self.phase {
            Phase::Idle => "gui.s.session_idle",
            Phase::Working => "gui.s.session_preparing",
            Phase::ClosingInput => "gui.s.session_closing_input",
            Phase::Guard => "gui.s.session_turnaround",
            Phase::Playing => "gui.s.session_transmitting",
            Phase::OpeningInput => "gui.s.session_opening_input",
            Phase::WaitingAck => "gui.s.session_wait_ack",
            Phase::Paused => "gui.s.session_paused",
            Phase::Restoring => "gui.s.session_restoring",
        };

        super::session_view::State {
            stage,
            marker: self.bursts,
            active: self.managed(),
            detail: self.status.clone(),
            counters: crate::i18n::format("gui.f.session_exchange_counters", &[
                self.bursts.to_string(),
                self.retries.to_string(),
                self.acknowledgments.to_string(),
                self.attempts.to_string(),
            ]),
            progress: if self.purpose == Purpose::Data && self.total != 0 {
                Some((self.confirmed as u64, self.total as u64))
            } else {
                None
            },
            progress_label: "gui.s.session_confirmed_bytes",
            deadline: match self.phase {
                Phase::WaitingAck => Some(self.ack_deadline),
                Phase::Guard => Some(self.not_before),
                _ => None,
            },
        }
    }

    /// Requests the existing restoration path from the unified workspace. Native commands follow that path's sequencing.
    pub(super) fn session_stop_control(
        &mut self,
        frame: &mut Frame<'_>,
        receiver: &mut LiveReceiver,
    ) {
        if !self.managed() {
            return;
        }
        frame.begin_disabled(self.phase == Phase::Restoring);
        if frame.button("gui.s.session_stop_transfer") {
            self.status = crate::i18n::tr("gui.s.session_cancelled").to_string();
            self.restore(receiver);
        }
        frame.end_disabled();
    }

    fn begin(
        &mut self,
        work: Work,
        purpose: Purpose,
        settings: &AppSettings,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        delay_ms: u32,
    ) -> Result<()> {
        if self.managed() || !monitor.exchange_ready() {
            return Err(Error::data(crate::i18n::tr("gui.s.d1c7615e0149365e3f0b")));
        }

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.worker.activate(generation);
        if let Err(error) = self.worker.submit(generation, work) {
            self.worker.activate(0);
            return Err(error);
        }

        self.generation = generation;
        self.purpose = purpose;
        self.native = settings.audio.clone();
        self.policy = settings.link;
        self.restore_receiver = receiver.active_settings();
        self.restore_input = monitor.input_ready();
        self.current = None;
        self.attempts = 0;
        self.not_before = Instant::now() + Duration::from_millis(delay_ms as u64);
        self.phase = Phase::Working;
        monitor.set_managed(true);
        receiver.suspend(crate::i18n::tr("gui.s.606a2d452d9eb2737186"));

        if purpose == Purpose::Data {
            self.started = Instant::now();
            self.confirmed = 0;
            self.total = 0;
            self.bursts = 0;
            self.retries = 0;
            self.acknowledgments = 0;
        }
        self.status = if purpose == Purpose::Data {
            crate::i18n::tr("gui.s.c12b55e3b80b94f299aa").to_string()
        } else {
            crate::i18n::tr("gui.s.dbd79b7b19ebf313aab6").to_string()
        };
        Ok(())
    }

    fn request_retry(&mut self, receiver: &mut LiveReceiver, manual: bool) -> Result<()> {
        if self.purpose != Purpose::Data || self.current.is_none() {
            return Err(Error::data(crate::i18n::tr("gui.s.fd86d40a0117b9e5457c")));
        }
        if manual {
            self.attempts = 0;
        } else if self.attempts >= self.policy.max_attempts {
            self.phase = Phase::Paused;
            receiver.suspend(crate::i18n::tr("gui.s.7f2f2c2d6aff8f0ab12d"));
            self.status = crate::i18n::tr("gui.s.7af293e7dc7955d9f74a").to_string();
            self.notice = Some(self.status.clone());
            return Ok(());
        }

        self.worker.submit(self.generation, Work::Retry)?;
        receiver.suspend(crate::i18n::tr("gui.s.b7152d1e7aaf98d053e6"));
        self.not_before = Instant::now() + Duration::from_millis(
            self.policy.turnaround_ms.max(SELECTIVE_TAIL_MS) as u64,
        );
        self.phase = Phase::Working;
        self.status = crate::i18n::tr("gui.s.fe4c2c4937794b0efe1a").to_string();
        Ok(())
    }

    fn restore(&mut self, receiver: &mut LiveReceiver) {
        self.worker.activate(0);
        self.generation = 0;
        receiver.suspend(crate::i18n::tr("gui.s.db9d987e563c741c35d0"));
        self.phase = Phase::Restoring;
    }

    fn fault(&mut self, error: Error, receiver: &mut LiveReceiver) {
        self.status = error.to_string();
        self.notice = Some(self.status.clone());
        receiver.suspend(crate::i18n::tr("gui.s.42e88c0e15dabc53c78a"));
        if self.purpose == Purpose::Data && self.current.is_some() {
            self.phase = Phase::Paused;
        } else {
            self.restore(receiver);
        }
    }

    /// Handles already-published native events before new PCM is forwarded.
    /// OpeningInput starts a fresh decoder generation before the first block from that newly opened input session reaches its bounded queue.
    pub fn tick(
        &mut self,
        settings: &AppSettings,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
    ) -> Result<()> {
        while let Some(signal) = monitor.take_signal() {
            match signal {
                Signal::OutputStopped { completed } if self.phase == Phase::Playing => {
                    if completed {
                        if self.purpose == Purpose::Data {
                            self.phase = Phase::OpeningInput;
                            self.status = crate::i18n::tr("gui.s.1d37ea16bd8371b5887d").to_string();
                        } else {
                            self.restore(receiver);
                        }
                    } else {
                        self.fault(Error::platform(crate::i18n::tr("gui.s.ba3c97432634e6c60073")), receiver);
                    }
                }
                Signal::InputStopped if self.phase == Phase::WaitingAck => {
                    self.fault(Error::platform(crate::i18n::tr("gui.s.f22eba1305ba7776dfeb")), receiver);
                }
                Signal::Failed { operation, message } if self.managed() => {
                    if self.phase == Phase::Restoring {
                        // A failed restoration open ends the restoration attempt.
                        self.restore_input = false;
                        self.restore_receiver = None;
                        self.notice = Some(message);
                    } else if !matches!(operation, crate::audio::Operation::Devices) {
                        self.fault(Error::platform(message), receiver);
                    }
                }
                _ => {}
            }
        }

        while let Some(completion) = self.worker.poll()? {
            if completion.generation != self.generation || self.generation == 0 {
                continue;
            }
            match completion.result {
                Ok(Update::Audio(transmission)) => {
                    let previous = if self.purpose == Purpose::Data {
                        self.current.as_ref().map(|current| current.confirmed)
                    } else {
                        None
                    };
                    let exhausted = no_progress_limit(
                        previous,
                        transmission.confirmed,
                        self.attempts,
                        self.policy.max_attempts,
                    );

                    if transmission.confirmed > self.confirmed {
                        self.attempts = 0;
                    }
                    self.confirmed = transmission.confirmed;
                    if self.purpose == Purpose::Data {
                        self.total = transmission.total;
                    }

                    self.status = transmission.description();
                    self.current = Some(transmission);

                    if exhausted {
                        // The transport session remains retained for manual retry. Progress requires newly acknowledged bytes.
                        self.phase = Phase::Paused;
                        receiver.suspend(
                            crate::i18n::tr("gui.s.7d57bdc106fcd77c9454"),
                        );
                        self.status = {
                            let __i18n_argument_0 = &(self.attempts);
                            crate::i18n::format("gui.f.db6cc34ad63374d425de", &[
                                format!("{}", __i18n_argument_0 ),
                            ])
                        };
                        self.notice = Some(self.status.clone());
                    } else {
                        self.phase = Phase::ClosingInput;
                    }
                }
                Ok(Update::Complete { confirmed }) => {
                    self.confirmed = confirmed;
                    let seconds = self.started.elapsed().as_secs_f64().max(0.001);
                    self.status = {
                        let __i18n_argument_0 = &(confirmed);
                        let __i18n_argument_1 = &(confirmed as f64 / seconds);
                        crate::i18n::format("gui.f.c50ca681b75ae33b7dbf", &[
                            format!("{}", __i18n_argument_0 ),
                            format!("{:.2}", __i18n_argument_1 ),
                        ])
                    };
                    self.notice = Some(self.status.clone());
                    self.restore(receiver);
                }
                Ok(Update::Ignored) => {
                    self.phase = Phase::OpeningInput;
                    self.status = crate::i18n::tr("gui.s.977e20b2c2af7272a446").to_string();
                }
                Err(error) => self.fault(error, receiver),
            }
        }

        while let Some(control) = receiver.take_control() {
            if self.phase == Phase::WaitingAck {
                self.receive_ack(control, receiver)?;
            } else if self.phase == Phase::Idle
                && settings.link.auto_reply
                && monitor.exchange_ready()
            {
                let requested = matches!(
                    control,
                    Received::PacketData { .. }
                        | Received::SelectiveData { .. }
                        | Received::NeedRepeat { .. }
                );
                if requested {
                    let delay = settings.link.turnaround_ms.max(SELECTIVE_TAIL_MS);
                    if let Err(error) = self.begin(
                        Work::Reply(control), Purpose::Reply,
                        settings, monitor, receiver, delay,
                    ) {
                        self.notice = Some(error.to_string());
                    }
                }
            }
        }

        if let Err(error) = self.advance_native(monitor, receiver, audio) {
            self.fault(error, receiver);
        }
        Ok(())
    }

    fn receive_ack(&mut self, control: Received, receiver: &mut LiveReceiver) -> Result<()> {
        let current = match &self.current {
            Some(current) => current,
            None => return Ok(()),
        };

        let acknowledgment = match (current.identity, control) {
            (
                Identity::Packet { sequence, .. },
                Received::PacketAck { sequence: received },
            ) if sequence == received => Some(Acknowledgment::Packet(received)),
            (
                Identity::Selective { session, base, span, .. },
                Received::SelectiveAck(ack),
            ) if ack.session_id == session && ack.base == base && ack.span == span => {
                Some(Acknowledgment::Selective(ack))
            }
            (_, Received::Repeat { physical, transport })
                if physical == current.choice.physical
                    && transport == current.choice.transport =>
            {
                return self.request_retry(receiver, false);
            }
            _ => None,
        };
        if let Some(acknowledgment) = acknowledgment {
            let selective = current.choice.transport == TransportMode::Selective;
            self.worker.submit(self.generation, Work::Ack(acknowledgment))?;
            self.acknowledgments = self.acknowledgments.saturating_add(1);
            receiver.suspend(crate::i18n::tr("gui.s.d8e87f520d8e87ddbca1"));

            let delay = if selective {
                self.policy.next_burst_ms.max(SELECTIVE_TAIL_MS)
            } else {
                self.policy.next_burst_ms
            };
            self.not_before = Instant::now() + Duration::from_millis(delay as u64);
            self.phase = Phase::Working;
            self.status = crate::i18n::tr("gui.s.1fa51ef66164813e816f").to_string();
        }
        Ok(())
    }

    fn advance_native(
        &mut self,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
    ) -> Result<()> {
        match self.phase {
            Phase::ClosingInput => {
                if monitor.close_input(audio)? {
                    self.phase = Phase::Guard;
                }
            }
            Phase::Guard if Instant::now() >= self.not_before => {
                let current = self.current.as_ref()
                    .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.7440abdd79151bd72276")))?;
                monitor.play_managed(
                    &self.native,
                    current.samples.clone(),
                    audio,
                    current.choice.physical,
                    if self.purpose == Purpose::Reply {
                        crate::audio::vox::Purpose::Reply
                    } else {
                        crate::audio::vox::Purpose::Data
                    },
                )?;
                if self.purpose == Purpose::Data {
                    self.bursts = self.bursts.saturating_add(1);
                    if self.attempts != 0 {
                        self.retries = self.retries.saturating_add(1);
                    }
                    self.attempts += 1;
                }
                self.phase = Phase::Playing;
                self.status = {
                    let __i18n_argument_0 = &(current.description());
                    crate::i18n::format("gui.f.3796ee037db1d90c755c", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                };
            }
            Phase::OpeningInput => {
                if !monitor.input_pending() {
                    if monitor.input_ready() {
                        let current = self.current.as_ref()
                            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.399084500c55a7416230")))?;
                        receiver.resume(current.receiver_settings());
                        self.ack_deadline = Instant::now() + Duration::from_millis(
                            self.policy.ack_timeout_ms as u64,
                        );
                        self.phase = Phase::WaitingAck;
                        self.status = crate::i18n::tr("gui.s.57351b6b06bbca2f781e").to_string();
                    } else {
                        monitor.ensure_input(&self.native, audio)?;
                    }
                }
            }
            Phase::WaitingAck if Instant::now() >= self.ack_deadline => {
                self.request_retry(receiver, false)?;
            }
            Phase::Restoring => {
                if !monitor.close_output(audio)? || monitor.input_pending() {
                    return Ok(());
                }
                if self.restore_input {
                    if !monitor.input_ready() {
                        monitor.ensure_input(&self.native, audio)?;
                        return Ok(());
                    }
                    if let Some(settings) = self.restore_receiver.take() {
                        receiver.resume(settings);
                    }
                } else if !monitor.close_input(audio)? {
                    return Ok(());
                }
                monitor.set_managed(false);
                self.phase = Phase::Idle;
                if self.purpose == Purpose::Reply {
                    self.status =
                        crate::i18n::tr("gui.s.452d2f713880756abdf9").to_string();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Text workspace entry. Transport validation still enforces UTF-8 kinds.
    pub fn controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AppSettings,
        payload: &str,
        file_busy: bool,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) {
        let choice = CodecChoice {
            physical: settings.physical,
            transport: settings.transport,
            profile: settings.profile,
            kind: settings.kind,
        };
        self.payload_controls(
            frame, settings, choice, payload.as_bytes(),
            file_busy, monitor, receiver,
        );
    }

    fn payload_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &AppSettings,
        choice: CodecChoice,
        payload: &[u8],
        file_busy: bool,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) {
        let gap = frame.ui.m(4.0);
        frame.begin(Style::row().gap(gap).wrap());

        frame.begin_disabled(
            self.managed() || file_busy || !monitor.exchange_ready() || payload.is_empty(),
        );
        if frame.button("gui.s.fb951e29bd096d039fcd") {

            if let Err(error) = self.begin(
                Work::Start { choice, payload: payload.to_vec() },
                Purpose::Data, settings, monitor, receiver, 0,
            ) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();

        frame.begin_disabled(
            self.purpose != Purpose::Data
                || !matches!(self.phase, Phase::Paused | Phase::WaitingAck),
        );
        if frame.button("gui.s.05f77958d7984f00677b") {
            if let Err(error) = self.request_retry(receiver, true) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();

        frame.begin_disabled(!self.managed() || self.phase == Phase::Restoring);
        if frame.button("gui.s.891eb5d91c82e648d4b0") {
            self.status = crate::i18n::tr("gui.s.22a4db136037ff7f0e7c").to_string();
            self.notice = Some(self.status.clone());
            self.restore(receiver);
        }
        frame.end_disabled();
        frame.end();

        frame.readout("gui.s.4e870c5b29f41979e187", &self.status);
        frame.readout("gui.s.b2a1e61b8fcec3fd89a0", &{
    let __i18n_argument_0 = &(self.confirmed);
    let __i18n_argument_1 = &(self.total);
    crate::i18n::format("gui.f.27c6602d03b1874604ba", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
        frame.readout("gui.s.285725b6c860b1f73691", &{
    let __i18n_argument_0 = &(self.bursts);
    let __i18n_argument_1 = &(self.retries);
    let __i18n_argument_2 = &(self.acknowledgments);
    crate::i18n::format("gui.f.6b0817d00c3a18cde82a", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
        format!("{}", __i18n_argument_2 ),
    ])
});
        frame.hint("gui.s.c2a710539789c599bae0");
    }

    pub fn settings(&self, frame: &mut Frame<'_>, settings: &mut LinkSettings) {
        let open = frame.begin_group("gui.s.198fe5fe5d24adc2dabd");
        if open {
            frame.toggle("gui.s.25bec45ca148db74753e", &mut settings.auto_reply);
            frame.slider_u32(
                "gui.s.23f482d844c6ae016ae5", &mut settings.ack_timeout_ms, 8000, 60000, "gui.s.f7041ef34a2f4fb989e2",
            );
            frame.slider_u32(
                "gui.s.0fc5dce056d9f356a878", &mut settings.turnaround_ms, 650, 5000, "gui.s.f7041ef34a2f4fb989e2",
            );
            frame.slider_u32(
                "gui.s.4e7ad0f64ee05fe17c63", &mut settings.next_burst_ms, 0, 5000, "gui.s.f7041ef34a2f4fb989e2",
            );
            frame.slider_u32(
                "gui.s.935a490a678686b099c1", &mut settings.max_attempts, 1, 12, "",
            );
            frame.hint("gui.s.a34d2e3188fb9163a20c");
        }
        frame.end_group();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(transport: TransportMode) -> CodecChoice {
        CodecChoice {
            physical: if transport == TransportMode::Packet {
                PhysicalMode::Acoustic
            } else {
                PhysicalMode::Radio
            },
            transport,
            profile: chord::ChordProfile::Fast,
            kind: crate::config::MessageKind::Text,
        }
    }

    #[test]
    fn packet_session_advances_only_for_its_current_sequence() {
        let mut session = Session::start(
            choice(TransportMode::Packet), &"x".repeat(193),
        ).unwrap();
        let sequence = match &session.path {
            Outbound::Packet(item) => item.frame.sequence,
            _ => unreachable!(),
        };
        assert!(matches!(
            session.acknowledge(Acknowledgment::Packet(sequence.wrapping_add(1))).unwrap(),
            Update::Ignored,
        ));
        assert_eq!(session.confirmed, 0);

        assert!(matches!(
            session.acknowledge(Acknowledgment::Packet(sequence)).unwrap(),
            Update::Audio(_),
        ));
        assert_eq!(session.confirmed, 192);
        let sequence = match &session.path {
            Outbound::Packet(item) => item.frame.sequence,
            _ => unreachable!(),
        };
        assert!(matches!(
            session.acknowledge(Acknowledgment::Packet(sequence)).unwrap(),
            Update::Complete { confirmed: 193 },
        ));
    }

    #[test]
    fn unchanged_ack_progress_obeys_the_attempt_limit() {
        assert!(!no_progress_limit(None, 0, 3, 3));
        assert!(!no_progress_limit(Some(33), 33, 2, 3));
        assert!(no_progress_limit(Some(33), 33, 3, 3));
        assert!(!no_progress_limit(Some(33), 48, 3, 3));
    }

    #[test]
    fn selective_ack_counts_the_short_final_block_exactly() {
        let mut session = Session::start(
            choice(TransportMode::Selective), &"x".repeat(48),
        ).unwrap();
        let (id, base, span) = match &session.path {
            Outbound::Selective { burst, .. } => {
                (burst.session_id, burst.base, burst.span)
            }
            _ => unreachable!(),
        };
        let partial = stream::AckInfo {
            session_id: id,
            base,
            span,
            mask: 0b1110,
            complete: false,
        };

        match session.acknowledge(
            Acknowledgment::Selective(partial),
        ).unwrap() {
            Update::Audio(audio) => {
                assert_eq!(audio.confirmed, 33);
                assert!(matches!(
                    audio.identity,
                    Identity::Selective { mask: 0b0001, .. },
                ));
            }
            _ => panic!("remaining first block expected"),
        }

        // A repeated cumulative ACK leaves the payload count unchanged.
        match session.acknowledge(
            Acknowledgment::Selective(partial),
        ).unwrap() {
            Update::Audio(audio) => assert_eq!(audio.confirmed, 33),
            _ => panic!("unchanged acknowledgment retains the missing block"),
        }

        let complete = stream::AckInfo {
            mask: 0b1111,
            complete: true,
            ..partial
        };
        assert!(matches!(
            session.acknowledge(
                Acknowledgment::Selective(complete),
            ).unwrap(),
            Update::Complete { confirmed: 48 },
        ));
    }

    #[test]
    fn selective_acknowledgments_retain_only_missing_blocks() {
        let mut session = Session::start(
            choice(TransportMode::Selective), &"x".repeat(45),
        ).unwrap();
        let (id, base, span) = match &session.path {
            Outbound::Selective { burst, .. } => (burst.session_id, burst.base, burst.span),
            _ => unreachable!(),
        };
        let ack = stream::AckInfo {
            session_id: id, base, span, mask: 0b010, complete: false,
        };
        let update = session.acknowledge(Acknowledgment::Selective(ack)).unwrap();
        match update {
            Update::Audio(audio) => {
                assert_eq!(audio.confirmed, 15);
                assert!(matches!(
                    audio.identity, Identity::Selective { mask: 0b101, .. },
                ));
            }
            _ => panic!("missing-block waveform expected"),
        }
        let complete = stream::AckInfo { mask: 0b111, complete: true, ..ack };
        assert!(matches!(
            session.acknowledge(Acknowledgment::Selective(complete)).unwrap(),
            Update::Complete { confirmed: 45 },
        ));
    }
}