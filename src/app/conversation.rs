//! Addressed Radio conversations, retained composers and native turn scheduling.
//! The window thread owns message history, outbox admission, channel selection, recovery state, editors and audio requests. One bounded CPU worker owns physical decoding, waveform generation, message files and channel draft I/O. Worker requests and replies each retain at most thirty-two items.
//! Terminal activation freezes source identity, native endpoints, gains, VOX settings, Radio profile and retry policy. Each queued message captures its destination, callsigns, reply field, identity, payload and ANI1 wire allocation. The composer remains editable throughout terminal-owned transmission phases.
//! The outbox retains sixteen waiting messages in FIFO order. Complete-message storage opens each entry's departure gate. Failed storage retains its place for explicit retry or removal. The active outgoing window has separate state. Restored queued files wait for explicit terminal activation before departure.
//! Automatic departure requires native capture readiness, an available listening turn, released physical acquisition and completed recovery. Received burst completion supplies the 650 ms trailing-waveform guard. Native input closes before output admission; native output completion governs capture reopening. ACK deadlines begin after capture has reopened.
//! Sender windows contain up to eight nine-byte payload records. Matching ACK masks advance committed delivery progress and select missing records for retransmission. Progress resets the bounded attempt count. An exhausted outgoing window remains paused for continuation. Broadcast advances after native output completion and uses explicit whole-message receive recovery.
//! Receive assemblies retain eight protected source/message identities. Sparse admitted records survive native reopening, receiver reactivation and checked exchange-file restoration. Prospective windows are validated before assembly commit. A verified successor preamble replaces an unfinished physical burst.
//! Incomplete messages retain one local history ID and first-observation time. Whole-envelope validation completes that same entry and schedules its message file. Restored incomplete entries display Interrupted. Explicit reception and Complete message continue their original sparse assemblies.
//! Up to sixteen unfinished outgoing messages retain acknowledged window state. Checkpoints bind local ID, routing geometry and encoded wire checksum. Resume validates the complete retained message, restores its current mask, reconstructs acknowledged wire-byte progress and restarts the attempt count. Confirmed earlier windows are skipped. Completed sends remove their checkpoint.
//! Exchange mutations are coalesced into complete snapshots at 500 ms intervals. One worker save is outstanding at a time. A newer revision remains pending while storage finishes. Shutdown submits final drafts and exchange state after preceding storage jobs. Protected replacement commits each complete file.
//! Saved checkpoint messages remain eligible beyond recent completed history. The working set protects their history records. Sixteen retained outgoing identities hold new queue departure until one completes or its progress is explicitly discarded. Queue content and saved message payload remain retained.
//! Whole-message recovery selects missing windows after one operator admission. Newly committed bytes reset its progress limit. Recovery pauses after bounded attempts and uses the established native capture and trailing-waveform guard.

//! Each channel retains its own UTF-8 composer. Empty text removes its stored draft. Up to sixty-four drafts are saved in a checked profile-local BWD1 file. Autosave coalesces changes for 700 ms with one outstanding job. Destruction admits the latest unsaved snapshot after preceding storage jobs and joins the worker after its final write.
//! Complete-message files retain local history identity, delivery state, routing, payload and first-observation timestamp. BWM2 timestamps use Unix milliseconds and display UTC time of day. Older BWM1 entries display unknown time. Queued records remain eligible when newer completed files exceed history size.
//! The visible history working set retains 128 records. Pending outgoing and receiving entries remain protected while completed entries supply reclaimable space. Transcript capacity is 60000 UTF-8 bytes and contains complete newest entries in chronological order. Capacity trimming removes whole older entries. The selected-message editor publishes complete retained text independently.
//! A single leading slash opens local command completion. To captures one addressed message from recipient plus complete payload text. Reply captures one message with a selected received reference, or the latest complete incoming reference in the current channel. Chat changes channel selection; All selects broadcast. Two leading slashes retain one slash in queued text.
//! Completion uses the composer caret and replaces only a command or target token. Existing payload suffixes remain intact. At-sign mentions use known callsigns or eight-digit numeric fallbacks. Unique known mentions receive sender colors and hover details in composers and retained message documents.
//! Presence retains the latest admitted incoming routing or control record for each remote terminal. A configurable 30..3600-second monotonic age determines online display, with 180 seconds as default. The local terminal follows its active ownership state. Presence entries are process-local and bounded to 128 identities; capacity pressure reclaims the oldest observation.
//! Online-only filtering applies to terminal and mention completion choices. Historical mentions retain known identity lookup after presence expiry. Tooltips display numeric identity, current presence and observation age.
//! Terminal completion publishes numeric IDs with friendly captions. Reply completion publishes local history IDs with sender, payload preview and UTC observation time. An omitted reply reference selects the latest complete incoming message in the current channel. Payload text is required for each one-shot send. Ordinary channel drafts remain retained during command entry.
//! Queue retry, recovery and cancellation act on the selected history entry. Local search cycles through matching retained text in the current channel and opens its complete-message document. Help uses an independent read-only editor. Command composition preserves ordinary per-channel drafts.
//! Profile-local contacts retain numeric identity, callsign and a local label. Saved labels participate in command target search and conversation captions. Known numeric IDs continue to govern immutable queued destinations. Contact editing coalesces storage at 300 ms with one pending snapshot.
//! A separate library thread owns contact files and complete-directory archive queries. Its request and result queues retain four items each. Query tickets include source identity and channel; channel navigation invalidates old results.
//! Archive pages contain the newest thirty-two complete message files before an exclusive local-ID boundary. Older-page admission protects pending transport entries and reclaims newest completed working-set records at the 128-entry bound. Recent-page admission reloads the newest saved channel entries.
//! Find searches complete saved text files in the current channel. Selection advances after the current local ID and wraps to the oldest match. Results enter the bounded working set and open the complete selected-message document. Directory queries stream file paths and retain bounded decoded candidates.
//! Transcript settings select sender colors, states, wire progress, identifiers, reply captions, timestamp placement, synthetic italic text and the complete selected-message pane. Font advances govern wrapping and selection geometry. Renderer owns image textures; worker-decoded rasters remain immutable CPU data.

use std::collections::{BTreeMap, VecDeque};

use super::conversation_queue::{Outbox, LIMIT as OUTBOX_LIMIT};
use super::conversation_commands::{self as commands, Command};
use super::conversation_tags as tags;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{Audio, Chunk, SAMPLE_RATE};
use crate::chord::{ChordProfile, CodeBlockEvent, CodeBlockStatus};
use crate::config::{AudioSettings, LinkSettings, ReceiverSettings, TerminalSettings};
use crate::core::{Error, Result};
use crate::font::{FontSystem, TextStyle};
use crate::gui::layout::Style;
use crate::gui::text::TextEditor;
use crate::gui::{Frame, Ui};
use crate::render::{Color, DrawList};
use crate::terminal::{
    self, Ack, Assembly, Data, Delivery, Header, Kind, Message, RepeatRequest,
    DATA_BYTES, MAX_PAYLOAD,
};

use super::audio_view::{AudioView, Signal};
use super::live::LiveReceiver;

const HISTORY: usize = 128;
const ASSEMBLIES: usize = 8;
const TAIL_MS: u32 = 650;
const TRANSCRIPT_BYTES: usize = 60000;

/// Adds one complete entry or stops before exceeding the transcript byte bound.
/// The separator contributes to the bound. Callers enumerate newest entries first, then reverse the admitted list for chronological publication.
fn transcript_fits(retained: usize, entry: usize, has_entries: bool) -> bool {
    retained.saturating_add(entry)
        .saturating_add(usize::from(has_entries)) <= TRANSCRIPT_BYTES
}

/// Unix milliseconds of this application's first observation of an entry.
fn observed_milliseconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u64::MAX as u128) as u64
        })
}

/// UTC time of day. Zero denotes history without an observation timestamp.
fn transcript_time(at: u64) -> String {
    if at == 0 {
        return crate::i18n::tr("gui.s.chat_time_unknown").to_string();
    }
    let seconds = at / 1000 % 86400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600, seconds / 60 % 60, seconds % 60,
    )
}

/// A sender's stable color derives from the terminal ID.
fn sender_color(id: u32) -> Color {
    const COLORS: [u32; 8] = [
        0x78C8FF, 0xA7D978, 0xE6B76A, 0xCC9FE8,
        0x76D9C5, 0xE59CA7, 0xB8BDF4, 0xD1CC80,
    ];
    let mixed = id ^ id.rotate_left(13) ^ id.rotate_right(7);
    Color::hex(COLORS[mixed as usize % COLORS.len()])
}

fn transcript_piece(
    text: &mut String,
    styles: &mut Vec<TextStyle>,
    value: &str,
    color: Option<Color>,
    italic: bool,
) {
    if value.is_empty() {
        return;
    }
    let start = text.len();
    text.push_str(value);
    styles.push(TextStyle { start, end: text.len(), color, italic });
}

/// Bounds visible payload after expanding LF continuation indentation.
/// Every included scalar is complete. The byte budget includes indentation and the truncation marker. Payload bytes and persisted content are unchanged.
#[cfg(test)]
fn transcript_body(value: &str, budget: usize) -> String {
    let mut text = String::new();
    let limit = budget.saturating_sub(3);
    let mut truncated = false;

    for ch in value.chars().filter(|ch| *ch != '\r') {
        let bytes = if ch == '\n' { 5 } else { ch.len_utf8() };
        if text.len() + bytes > limit {
            truncated = true;
            break;
        }
        if ch == '\n' {
            text.push_str("\n    ");
        } else {
            text.push(ch);
        }
    }
    if truncated && budget >= 3 {
        text.push_str("...");
    }
    text
}

/// One operator-admitted recovery of an entire retained incoming message.
/// Each request identifies one missing window. The coordinator selects later windows automatically, preserves admitted records, and bounds transmissions without progress. deadline is armed only after native capture is available. A paused recovery remains selectable for continuation or cancellation.
struct Recovery {
    source: u32,
    message: u32,
    received: usize,
    attempts: u32,
    deadline: Option<Instant>,
    paused: bool,
}

/// A callsign is the display nickname; its hexadecimal ID is the fallback.
impl Drop for Conversation {
    fn drop(&mut self) {
        if !self.contacts_loading && self.contacts_revision != self.contacts_saved {
            let entries = self.contacts.values().cloned().collect();
            if let Err(error) = self.library.finish(entries) {
                crate::log_error!("dialog", "contact shutdown: {}", error);
            }
        }
        if !self.loading {
            self.remember_draft();
            self.capture_send_checkpoint();
            if self.draft_revision != self.draft_saved
                || self.exchange_revision != self.exchange_saved
            {
                if let Err(error) = self.worker.finish_state(
                    self.draft_snapshot(), self.exchange_snapshot(),
                ) {
                    crate::log_error!("dialog", "state shutdown: {}", error);
                }
            }
        }
    }
}

fn nickname(id: u32, callsign: &str) -> String {
    if callsign.is_empty() {
        format!("{:08X}", id)
    } else {
        callsign.to_string()
    }
}

/// Broadcast occupies channel zero. Direct channels identify the remote party.
fn remote_terminal(message: &Message, own: u32) -> u32 {
    if message.destination == 0 {
        0
    } else if message.source == own {
        message.destination
    } else {
        message.source
    }
}

fn belongs_to_channel(message: &Message, own: u32, channel: u32) -> bool {
    remote_terminal(message, own) == channel
}

#[cfg(test)]
#[path = "conversation_receive_tests.rs"]
mod receive_tests;

#[cfg(test)]
#[path = "conversation_display_tests.rs"]
mod display_tests;

#[cfg(test)]
mod channel_tests {
    use super::*;

    fn message(source: u32, destination: u32) -> Message {
        Message {
            local: 1, source, destination, id: 17, reply: 0,
            source_call: "ONE".to_string(),
            destination_call: "TWO".to_string(),
            kind: Kind::Text,
            payload: Arc::from(&b"test"[..]),
            delivery: Delivery::Received,
        }
    }

    #[test]
    fn direct_messages_in_both_directions_share_the_remote_channel() {
        assert!(belongs_to_channel(&message(1, 2), 1, 2));
        assert!(belongs_to_channel(&message(2, 1), 1, 2));
        assert!(!belongs_to_channel(&message(3, 1), 1, 2));
    }

    #[test]
    fn broadcast_has_an_independent_conversation() {
        assert!(belongs_to_channel(&message(1, 0), 1, 0));
        assert!(belongs_to_channel(&message(2, 0), 1, 0));
        assert!(!belongs_to_channel(&message(2, 0), 1, 2));
        assert!(!belongs_to_channel(&message(2, 1), 1, 0));
    }

    #[test]
    fn nickname_uses_ID_only_when_callsign_is_empty() {
        assert_eq!(nickname(0x12345678, "ONE/A"), "ONE/A");
        assert_eq!(nickname(0x12345678, ""), "12345678");
    }
}

struct Burst {
    header: Option<Header>,
    chunks: Vec<Data>,
    ack: Option<Ack>,
    request: Option<RepeatRequest>,
    profile: ChordProfile,
    rejected: usize,
    complete: bool,
}

/// Physical decoder telemetry is published at bounded intervals.
/// confidence and progress belong to the current Radio lock. Block counters describe cumulative evidence within the current receive worker identity.
struct DecoderReport {
    session: u64,
    busy: bool,
    stage: &'static str,
    confidence: Option<f32>,
    progress: Option<f32>,
    accepted: usize,
    rejected: usize,
    work_ms: f64,
}

enum Work {
    Load,
    Save(Message, u64),
    SaveDrafts {
        revision: u64,
        drafts: Vec<(u32, String)>,
    },
    SaveExchange {
        revision: u64,
        state: terminal::checkpoint::State,
    },
    FinishState {
        drafts: Vec<(u32, String)>,
        state: terminal::checkpoint::State,
    },
    BuildData {
        generation: u64,
        header: Header,
        wire: Arc<[u8]>,
        mask: u8,
        profile: ChordProfile,
    },
    BuildAck {
        generation: u64,
        ack: Ack,
        profile: ChordProfile,
    },
    BuildRequest {
        generation: u64,
        request: RepeatRequest,
        profile: ChordProfile,
    },
    Receive {
        generation: u64,
        session: u64,
        sequence: u64,
        samples: Vec<i16>,
    },
}

enum Reply {
    Decoder {
        generation: u64,
        report: DecoderReport,
    },
    Loaded(Result<terminal::store::Loaded>),
    Saved {
        local: u64,
        result: Result<()>,
    },
    DraftsSaved {
        revision: u64,
        result: Result<()>,
    },
    ExchangeSaved {
        revision: u64,
        result: Result<()>,
    },
    Pcm {
        generation: u64,
        result: Result<Arc<[i16]>>,
    },
    Burst {
        generation: u64,
        burst: Burst,
    },
    Gap {
        generation: u64,
    },
}

struct Worker {
    sender: Option<mpsc::SyncSender<Work>>,
    replies: Option<mpsc::Receiver<Reply>>,
    enabled: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new(directory: PathBuf) -> Result<Self> {
        let (sender, jobs) = mpsc::sync_channel::<Work>(32);
        let (completed, replies) = mpsc::sync_channel::<Reply>(32);
        let enabled = Arc::new(AtomicU64::new(0));
        let active = enabled.clone();

        let thread = thread::Builder::new()
            .name("bitwhistle-dialog".to_string())
            .spawn(move || {
                let mut identity = None;
                let mut next_sequence = 0u64;
                let mut decoder: Option<crate::radio::CodeBlockDecoder> = None;
                let mut header = None;
                let mut chunks = Vec::new();
                let mut ack = None;
                let mut request = None;
                let mut rejected = 0usize;
                let mut decoder_report_at = Instant::now();
                let mut decoded_blocks = 0usize;
                let mut rejected_blocks = 0usize;

                while let Ok(job) = jobs.recv() {
                    let reply = match job {
                        Work::Load => Reply::Loaded(terminal::store::load(&directory)),
                        Work::Save(message, at) => Reply::Saved {
                            local: message.local,
                            result: terminal::store::save_at(&directory, &message, at),
                        },
                        Work::SaveDrafts { revision, drafts } => Reply::DraftsSaved {
                            revision,
                            result: terminal::store::save_drafts(&directory, &drafts),
                        },
                        Work::SaveExchange { revision, state } => Reply::ExchangeSaved {
                            revision,
                            result: terminal::checkpoint::save(&directory, &state),
                        },
                        Work::FinishState { drafts, state } => {
                            if let Err(error) =
                                terminal::store::save_drafts(&directory, &drafts)
                            {
                                crate::log_error!("dialog", "final draft save: {}", error);
                            }
                            if let Err(error) =
                                terminal::checkpoint::save(&directory, &state)
                            {
                                crate::log_error!("dialog", "final exchange save: {}", error);
                            }
                            break;
                        }
                        Work::BuildData { generation, header, wire, mask, profile } => {
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            let mut records = Vec::with_capacity(9);
                            records.push(header.encode(mask));
                            for offset in 0..header.span as usize {
                                if mask & (1 << offset) == 0 {
                                    continue;
                                }
                                let sequence = header.base as usize + offset;
                                let first = sequence * DATA_BYTES;
                                let last = (first + DATA_BYTES).min(wire.len());
                                records.push(terminal::data_record(
                                    header, sequence, &wire[first..last],
                                ));
                            }
                            Reply::Pcm {
                                generation,
                                result: crate::radio::modulate_code_blocks(&records, profile)
                                    .map(Arc::from)
                                    .map_err(|error| Error::data(error.to_string())),
                            }
                        }
                        Work::BuildAck { generation, ack, profile } => {
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            Reply::Pcm {
                                generation,
                                result: crate::radio::modulate_code_blocks(
                                    &[ack.encode()], profile,
                                ).map(Arc::from).map_err(|error| Error::data(error.to_string())),
                            }
                        }
                        Work::BuildRequest { generation, request, profile } => {
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            Reply::Pcm {
                                generation,
                                result: crate::radio::modulate_code_blocks(
                                    &[request.encode()], profile,
                                ).map(Arc::from)
                                    .map_err(|error| Error::data(error.to_string())),
                            }
                        }
                        Work::Receive { generation, session, sequence, samples } => {
                            if generation == 0
                                || active.load(Ordering::Acquire) != generation
                            {
                                continue;
                            }

                            let changed = identity != Some((generation, session));
                            let generation_changed = identity.map_or(
                                true, |(previous, _)| previous != generation,
                            );
                            let gap = !changed && sequence != next_sequence;
                            if changed || gap {
                                decoder = None;
                                header = None;
                                chunks.clear();
                                ack = None;
                                request = None;
                                rejected = 0;
                                identity = Some((generation, session));
                                if generation_changed {
                                    decoded_blocks = 0;
                                    rejected_blocks = 0;
                                }
                                decoder_report_at = Instant::now()
                                    - Duration::from_millis(250);
                            }
                            next_sequence = sequence.saturating_add(1);
                            if gap && completed.send(Reply::Gap { generation }).is_err() {
                                break;
                            }

                            if decoder.is_none() {
                                decoder = Some(
                                    crate::radio::CodeBlockDecoder::new(SAMPLE_RATE)
                                        .expect("fixed Radio interface rate is supported"),
                                );
                            }
                            let processing_started = Instant::now();
                            let decoded = decoder.as_mut().unwrap().push(&samples);
                            let work_ms = processing_started.elapsed().as_secs_f64() * 1000.0;
                            let busy = match &decoded {
                                Ok(CodeBlockStatus::Synchronized { .. }) => true,
                                Ok(CodeBlockStatus::Events { burst_complete, .. }) =>
                                    !*burst_complete,
                                _ => false,
                            };
                            let (stage, confidence, progress) = match &decoded {
                                Ok(CodeBlockStatus::Listening { .. }) =>
                                    ("gui.s.dialog_decoder_search", None, None),
                                Ok(CodeBlockStatus::Synchronized {
                                    confidence, progress, ..
                                }) => (
                                    "gui.s.dialog_decoder_locked",
                                    Some(*confidence), Some(*progress),
                                ),
                                Ok(CodeBlockStatus::Events { events, .. }) => {
                                    for event in events {
                                        match event {
                                            CodeBlockEvent::Accepted { .. } =>
                                                decoded_blocks += 1,
                                            CodeBlockEvent::Rejected { .. } =>
                                                rejected_blocks += 1,
                                        }
                                    }
                                    ("gui.s.dialog_decoder_blocks", None, None)
                                }
                                Err(_) => {
                                    rejected_blocks += 1;
                                    ("gui.s.dialog_decoder_rejected", None, None)
                                }
                            };

                            // Block outcomes are finite burst evidence. Publish them immediately so a rejected first record is visible before tail closure.
                            let block_evidence = matches!(
                                &decoded, Ok(CodeBlockStatus::Events { .. }) | Err(_),
                            );
                            if block_evidence
                                || decoder_report_at.elapsed() >= Duration::from_millis(250)
                            {
                                let _ = completed.try_send(Reply::Decoder {
                                    generation,
                                    report: DecoderReport {
                                        session, busy,
                                        stage, confidence, progress,
                                        accepted: decoded_blocks,
                                        rejected: rejected_blocks,
                                        work_ms,
                                    },
                                });
                                decoder_report_at = Instant::now();
                            }

                            match decoded {
                                Ok(CodeBlockStatus::Events {
                                    profile, events, burst_complete,
                                }) => {
                                    // Physical decoding owns acquisition and burst boundaries. Replies and logical assemblies require identified records.
                                    for event in events {
                                        match event {
                                            CodeBlockEvent::Accepted { index, data, .. } => {
                                                if index == 0 {
                                                    // A verified successor may follow an unknown failed burst while input stays open.
                                                    chunks.clear();
                                                    rejected = 0;
                                                    header = Header::read(&data);
                                                    ack = Ack::read(&data);
                                                    request = RepeatRequest::read(&data);
                                                    if header.is_none() && ack.is_none()
                                                        && request.is_none()
                                                    {
                                                        rejected += 1;
                                                        crate::log_warn!(
                                                            "dialog",
                                                            "first protected record is not a terminal \
                                                             header or control; following={} tag={:02X}",
                                                            data[1], data[0],
                                                        );
                                                    }
                                                } else if let Some(header) = header {
                                                    match terminal::read_data(&data, header) {
                                                        Some(data) => chunks.push(data),
                                                        None => rejected += 1,
                                                    }
                                                } else {
                                                    rejected += 1;
                                                }
                                            }
                                            CodeBlockEvent::Rejected { index } => {
                                                rejected += 1;
                                                crate::log_warn!(
                                                    "dialog", "physical record rejected index={}", index,
                                                );
                                            }
                                        }
                                    }
                                    if burst_complete {
                                        decoder = None;
                                        let burst = Burst {
                                            header: header.take(),
                                            chunks: std::mem::take(&mut chunks),
                                            ack: ack.take(),
                                            request: request.take(),
                                            profile,
                                            rejected,
                                            complete: true,
                                        };
                                        rejected = 0;
                                        Reply::Burst { generation, burst }
                                    } else {
                                        Reply::Burst {
                                            generation,
                                            burst: Burst {
                                                header,
                                                chunks: chunks.clone(),
                                                ack,
                                                request,
                                                profile,
                                                rejected,
                                                complete: false,
                                            },
                                        }
                                    }
                                }
                                Err(error) => {
                                    crate::log_warn!("dialog", "Radio decoder reset: {}", error);
                                    decoder = None;
                                    header = None;
                                    chunks.clear();
                                    ack = None;
                                    request = None;
                                    rejected = 0;
                                    continue;
                                }
                                _ => continue,
                            }
                        }
                    };
                    if completed.send(reply).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| Error::platform(format!("dialog worker: {}", error)))?;

        let worker = Self {
            sender: Some(sender), replies: Some(replies), enabled, thread: Some(thread),
        };
        worker.submit(Work::Load)?;
        Ok(worker)
    }

    fn activate(&self, generation: u64) {
        self.enabled.store(generation, Ordering::Release);
    }

    /// Places the final owned state after already admitted storage jobs.
    /// Obsolete receive jobs are invalidated first. Draining replies releases bounded publication pressure while the final job waits for queue capacity. The worker writes both checked files and exits; destruction joins it.
    fn finish_state(
        &self,
        drafts: Vec<(u32, String)>,
        state: terminal::checkpoint::State,
    ) -> Result<()> {
        self.activate(0);
        let mut work = Work::FinishState { drafts, state };

        loop {
            match self.sender.as_ref().unwrap().try_send(work) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(Error::platform(
                        "dialog worker disconnected during state flush",
                    ));
                }
                Err(mpsc::TrySendError::Full(returned)) => work = returned,
            }
            while self.replies.as_ref().unwrap().try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn submit(&self, work: Work) -> Result<()> {
        self.sender.as_ref().unwrap().try_send(work).map_err(|error| {
            match error {
                mpsc::TrySendError::Full(_) => Error::data("dialog worker queue is busy"),
                mpsc::TrySendError::Disconnected(_) =>
                    Error::platform("dialog worker disconnected"),
            }
        })
    }

    fn feed(&self, work: Work) -> Result<bool> {
        match self.sender.as_ref().unwrap().try_send(work) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) =>
                Err(Error::platform("dialog worker disconnected")),
        }
    }

    fn poll(&self) -> Result<Option<Reply>> {
        match self.replies.as_ref().unwrap().try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) =>
                Err(Error::platform("dialog worker terminated")),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Listening,
    Building,
    ClosingInput,
    Guard,
    Starting,
    Playing,
    OpeningInput,
    WaitingAck,
    Paused,
    Restoring,
}

impl Phase {
    fn key(self) -> &'static str {
        match self {
            Self::Idle => "gui.s.session_idle",
            Self::Listening => "gui.s.session_receiving",
            Self::Building => "gui.s.session_preparing",
            Self::ClosingInput => "gui.s.session_closing_input",
            Self::Guard => "gui.s.session_turnaround",
            Self::Starting => "gui.s.session_audio_output_pending",
            Self::Playing => "gui.s.session_transmitting",
            Self::OpeningInput => "gui.s.session_opening_input",
            Self::WaitingAck => "gui.s.session_wait_ack",
            Self::Paused => "gui.s.session_paused",
            Self::Restoring => "gui.s.session_restoring",
        }
    }
}

struct Outbound {
    local: u64,
    wire: Arc<[u8]>,
    header: Header,
    acknowledged: u8,
    attempts: u32,
    confirmed: usize,
}

/// Latest admitted logical window, independently of physical burst numbering.
/// admitted and missing use logical offsets from base. A selective retransmit can contain fewer physical records than span. rejected counts physical or record-parse rejection evidence within that received burst. closed means physical burst completion was observed.
#[derive(Clone, Copy)]
struct WindowEvidence {
    base: u16,
    span: u8,
    admitted: u8,
    rejected: usize,
    closed: bool,
}

impl WindowEvidence {
    fn missing(self) -> u8 {
        (((1u16 << self.span) - 1) as u8) & !self.admitted
    }

    fn description(self) -> String {
        crate::i18n::format("gui.f.dialog_window_evidence", &[
            self.base.to_string(),
            self.span.to_string(),
            format!("{:08b}", self.admitted),
            format!("{:08b}", self.missing()),
            self.rejected.to_string(),
            crate::i18n::tr(if self.closed {
                "gui.s.dialog_window_closed"
            } else {
                "gui.s.dialog_window_open"
            }).to_string(),
        ])
    }
}

struct Retained {
    message: Message,
    at: u64,
    window: Option<WindowEvidence>,
    /// Admitted wire bytes, known total wire bytes and visible payload bytes. The live prefix is replaced by a validated complete message.
    receive_progress: Option<(usize, Option<usize>, usize)>,
}

pub(super) struct Conversation {
    worker: Worker,
    library: super::conversation_library::Worker,
    contacts: BTreeMap<u32, terminal::contacts::Contact>,
    contacts_loading: bool,
    contacts_revision: u64,
    contacts_saved: u64,
    contacts_pending: Option<u64>,
    contacts_due: Instant,
    contact_channel: u32,
    contact_id_text: String,
    contact_call: String,
    contact_label: String,
    history_ticket: u64,
    history_pending: Option<u64>,
    history_more: bool,
    phase: Phase,
    generation: u64,
    next_generation: u64,
    identity: TerminalSettings,
    native: AudioSettings,
    policy: LinkSettings,
    profile: ChordProfile,
    restore_input: bool,
    restore_receiver: Option<ReceiverSettings>,
    due: Instant,
    deadline: Option<Instant>,
    pcm: Option<Arc<[i16]>>,
    replying_ack: bool,
    /// A repair plays one requested window without assigning delivery progress.
    repairing: bool,
    outbound: Option<Outbound>,
    assemblies: VecDeque<Assembly>,
    history: Vec<Retained>,
    latest_received: Option<Message>,
    selected: usize,
    /// Zero selects broadcast. Other values select one remote terminal.
    channel: u32,
    follow_tail: bool,
    word_wrap: bool,
    display: crate::config::file::ChatSettings,
    recovery: Option<Recovery>,
    outbox: Outbox,
    send_checkpoints: BTreeMap<u64, terminal::checkpoint::SendProgress>,
    exchange_revision: u64,
    exchange_saved: u64,
    exchange_pending: Option<u64>,
    exchange_due: Instant,
    receive_busy: bool,
    /// Latest admitted incoming record per known remote identity. Instant supplies expiry independently of wall-clock changes and saved history.
    presence: BTreeMap<u32, Instant>,
    next_send_at: Instant,
    drafts: BTreeMap<u32, String>,
    draft_revision: u64,
    draft_saved: u64,
    draft_pending: Option<u64>,
    draft_due: Instant,
    decoder_report: Option<DecoderReport>,
    last_local: u64,
    loading: bool,
    own_text: String,
    peer_text: String,
    reply_to: u32,
    reply_sender: u32,
    text: TextEditor,
    document: TextEditor,
    selected_document: TextEditor,
    command_query: String,
    command_dismissed: Option<String>,
    command_rows: Vec<crate::gui::command_menu::Row>,
    command_choices: Vec<(std::ops::Range<usize>, String)>,
    command_selected: usize,
    help_open: bool,
    help_target: Option<Command>,
    help_document: TextEditor,
    help_widget: u64,
    text_widget: u64,
    document_widget: u64,
    selected_widget: u64,
    gaps: u64,
    queue_drops: u64,
    pub notice: Option<String>,
}

impl Conversation {
    pub fn new(settings: &TerminalSettings, configuration: &Path) -> Result<Self> {
        Ok(Self {
            worker: Worker::new(terminal::store::directory(configuration))?,
            library: super::conversation_library::Worker::new(
                terminal::store::directory(configuration),
            )?,
            contacts: BTreeMap::new(),
            contacts_loading: true,
            contacts_revision: 0,
            contacts_saved: 0,
            contacts_pending: None,
            contacts_due: Instant::now(),
            contact_channel: settings.peer,
            contact_id_text: format!("{:08X}", settings.peer),
            contact_call: settings.peer_callsign.clone(),
            contact_label: String::new(),
            history_ticket: 0,
            history_pending: None,
            history_more: true,
            phase: Phase::Idle,
            generation: 0,
            next_generation: 0,
            identity: settings.clone(),
            native: AudioSettings::default(),
            policy: LinkSettings::default(),
            profile: ChordProfile::Normal,
            restore_input: false,
            restore_receiver: None,
            due: Instant::now(),
            deadline: None,
            pcm: None,
            replying_ack: false,
            repairing: false,
            outbound: None,
            assemblies: VecDeque::with_capacity(ASSEMBLIES),
            history: Vec::new(),
            latest_received: None,
            selected: 0,
            channel: settings.peer,
            follow_tail: true,
            word_wrap: true,
            display: settings.chat,
            recovery: None,
            outbox: Outbox::default(),
            send_checkpoints: BTreeMap::new(),
            exchange_revision: 0,
            exchange_saved: 0,
            exchange_pending: None,
            exchange_due: Instant::now(),
            receive_busy: false,
            presence: BTreeMap::new(),
            next_send_at: Instant::now(),
            drafts: BTreeMap::new(),
            draft_revision: 0,
            draft_saved: 0,
            draft_pending: None,
            draft_due: Instant::now(),
            decoder_report: None,
            last_local: 0,
            loading: true,
            own_text: format!("{:08X}", settings.id),
            peer_text: format!("{:08X}", settings.peer),
            reply_to: 0,
            reply_sender: 0,
            text: {
                let mut editor = TextEditor::new(MAX_PAYLOAD, false);
                editor.set_enter_submits(true);
                editor
            },
            document: TextEditor::new(65536, true),
            selected_document: TextEditor::new(65536, true),
            command_query: String::new(),
            command_dismissed: None,
            command_rows: Vec::new(),
            command_choices: Vec::new(),
            command_selected: 0,
            help_open: false,
            help_target: None,
            help_document: TextEditor::new(65536, true),
            help_widget: 0,
            text_widget: 0,
            document_widget: 0,
            selected_widget: 0,
            gaps: 0,
            queue_drops: 0,
            notice: None,
        })
    }

    pub fn managed(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// Starts terminal ownership or reuses an established listening session.
    /// A listening session retains its source ID, callsign, native endpoint, gains, VOX policy and retry settings. Destination fields are copied for each new message. Receive assemblies remain available across replies.
    /// Initial admission captures the previous monitor and ordinary receiver state. Explicit stopping restores that state through the native owner.
    fn claim(
        &mut self,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        if self.loading || settings.id == 0
            || !terminal::valid_call(&settings.callsign)
            || !terminal::valid_call(&settings.peer_callsign)
        {
            return Err(Error::data("terminal identity or history is unavailable"));
        }

        if self.phase == Phase::Listening {
            if settings.id != self.identity.id
                || settings.callsign.to_ascii_uppercase()
                    != self.identity.callsign.to_ascii_uppercase()
            {
                return Err(Error::data("active receiver source identity differs"));
            }

            self.identity.peer = settings.peer;
            self.identity.peer_callsign = settings.peer_callsign.clone();
            self.deadline = None;
            self.pcm = None;
            self.replying_ack = false;
            self.repairing = false;
            self.outbound = None;
            return Ok(());
        }

        if self.managed() || !monitor.exchange_ready() {
            return Err(Error::data("another audio activity owns the terminal"));
        }

        self.identity = settings.clone();
        self.native = native.clone();
        self.policy = policy;
        self.profile = profile;
        self.restore_input = monitor.input_ready();
        self.restore_receiver = receiver.active_settings();
        receiver.suspend(crate::i18n::tr("gui.s.dialog_decoder_suspended"));
        monitor.set_managed(true);

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.generation = self.next_generation;
        self.worker.activate(self.generation);
        self.deadline = None;
        self.pcm = None;
        self.replying_ack = false;
        self.repairing = false;
        self.outbound = None;
        // Sparse records have their own protected routing identities. Native reactivation invalidates PCM; admitted message bytes stay. Admission still rejects destinations differing from this activation's own ID.
        self.recovery = None;
        self.receive_busy = false;
        self.next_send_at = Instant::now()
            + Duration::from_millis(TAIL_MS as u64);
        self.decoder_report = None;
        Ok(())
    }

    fn local_id(&mut self) -> u64 {
        self.last_local = self.last_local.saturating_add(1).max(1);
        self.last_local
    }

    fn save(&mut self, local: u64) {
        if let Some(record) = self.history.iter().find(|record| record.message.local == local) {
            if record.receive_progress.is_some() {
                return;
            }
            if let Err(error) = self.worker.submit(Work::Save(
                record.message.clone(), record.at,
            )) {
                self.notice = Some(error.to_string());
            }
        }
    }

    fn delivery(&mut self, local: u64, state: Delivery) {
        if let Some(record) = self.history.iter_mut().find(|record| record.message.local == local) {
            record.message.delivery = state;
        }
        self.save(local);
        if let Err(error) = self.rebuild() {
            self.notice = Some(error.to_string());
        }
    }

    fn admit(&mut self, mut message: Message) -> Result<u64> {
        if let Some(index) = self.history.iter().position(|record| {
            record.message.source == message.source && record.message.id == message.id
        }) {
            let previous = &self.history[index].message;
            if previous.destination != message.destination
                || previous.reply != message.reply
                || previous.kind != message.kind
            {
                return Err(Error::data("received message identity conflicts with retained metadata"));
            }

            if previous.delivery == Delivery::Receiving
                || (previous.source != self.identity.id
                    && previous.delivery == Delivery::Interrupted)
            {
                message.local = previous.local;
                let local = message.local;
                crate::log_info!(
                    "dialog",
                    "message complete local={:016X} source={:08X} call={} \
                     destination={:08X} message={:08X} reply={:08X} bytes={}\n{}",
                    local, message.source, message.source_call,
                    message.destination, message.id, message.reply,
                    message.payload.len(),
                    if message.kind == Kind::Text {
                        String::from_utf8_lossy(&message.payload).into_owned()
                    } else {
                        String::new()
                    },
                );
                self.latest_received = Some(message.clone());
                self.history[index].message = message;
                self.history[index].receive_progress = None;
                self.save(local);
                self.rebuild()?;
                return Ok(local);
            }

            if previous.payload != message.payload {
                return Err(Error::data("received duplicate differs from retained content"));
            }
            return Ok(previous.local);
        }

        message.local = self.local_id();
        let local = message.local;
        if message.kind == Kind::Text {
            crate::log_info!(
                "dialog",
                "message local={:016X} source={:08X} call={} destination={:08X} \
                 destination_call={} message={:08X} reply={:08X} state={:?}\n{}",
                local, message.source, message.source_call,
                message.destination, message.destination_call,
                message.id, message.reply, message.delivery,
                String::from_utf8_lossy(&message.payload),
            );
        } else {
            crate::log_info!(
                "dialog",
                "image local={:016X} source={:08X} call={} destination={:08X} \
                 message={:08X} reply={:08X} bytes={} state={:?}",
                local, message.source, message.source_call,
                message.destination, message.id, message.reply,
                message.payload.len(), message.delivery,
            );
        }

        self.make_history_room();
        if message.delivery == Delivery::Received {
            self.latest_received = Some(message.clone());
        }
        self.history.push(Retained {
            message, at: observed_milliseconds(),
            window: None, receive_progress: None,
        });
        let index = self.history.len() - 1;
        if belongs_to_channel(
            &self.history[index].message, self.identity.id, self.channel,
        ) {
            self.selected = index;
        } else {
            self.selected = self.selected.min(index);
        }
        self.save(local);
        self.rebuild()?;
        Ok(local)
    }

    /// Reclaims a completed history entry while retaining pending transport data.
    /// The outbox holds at most sixteen entries, transmission holds one, and receive assembly capacity is eight. Completed records supply reclaimable history space when the 128-entry display working set is full.
    fn make_history_room(&mut self) {
        if self.history.len() < HISTORY {
            return;
        }
        let index = self.history.iter().position(|record| {
            record.receive_progress.is_none()
                && !self.outbox.contains(record.message.local)
                && !self.send_checkpoints.contains_key(&record.message.local)
                && !self.outbound.as_ref().is_some_and(|outbound| {
                    outbound.local == record.message.local
                })
        }).expect("bounded pending transport leaves completed history reclaimable");
        self.history.remove(index);
        if self.selected >= index {
            self.selected = self.selected.saturating_sub(1);
        }
    }

    /// Captures the current cumulative window state before publication.
    /// Complete message files supply payload ownership. The checkpoint binds their deterministic wire image and current protected routing geometry. At most sixteen unfinished outgoing identities retain progress.
    fn capture_send_checkpoint(&mut self) {
        if let Some(outbound) = &self.outbound {
            let progress = terminal::checkpoint::SendProgress::capture(
                outbound.local, outbound.header, &outbound.wire,
                outbound.acknowledged,
            );
            self.send_checkpoints.insert(outbound.local, progress);
        }
    }

    fn exchange_changed(&mut self) {
        self.capture_send_checkpoint();
        if self.exchange_revision == self.exchange_saved {
            self.exchange_due = Instant::now() + Duration::from_millis(500);
        }
        self.exchange_revision = self.exchange_revision.wrapping_add(1).max(1);
    }

    /// Creates a bounded snapshot of admitted sparse records and outgoing masks.
    /// Each retained receive entry keeps its original local history identity and first-observation timestamp. Completed receive identities remain available while their corresponding history entries belong to the working set.
    fn exchange_snapshot(&self) -> terminal::checkpoint::State {
        let received = self.assemblies.iter().filter_map(|assembly| {
            self.history.iter().find(|record| {
                record.message.source == assembly.header.source
                    && record.message.id == assembly.header.message
            }).map(|record| terminal::checkpoint::ReceiveProgress {
                local: record.message.local,
                at: record.at,
                assembly: assembly.clone(),
            })
        }).collect();

        let outgoing = self.send_checkpoints.values().copied().collect();
        terminal::checkpoint::State { received, outgoing }
    }

    /// Coalesces progress writes with one outstanding worker snapshot.
    /// The first unsaved mutation opens a 500 ms publication interval. Later mutations share it. Changes arriving during worker storage remain pending under a newer revision and produce another complete snapshot.
    fn exchange_tick(&mut self) {
        if self.loading || self.exchange_revision == self.exchange_saved
            || self.exchange_pending.is_some()
            || Instant::now() < self.exchange_due
        {
            return;
        }
        let revision = self.exchange_revision;
        match self.worker.submit(Work::SaveExchange {
            revision,
            state: self.exchange_snapshot(),
        }) {
            Ok(()) => self.exchange_pending = Some(revision),
            Err(error) => {
                self.exchange_due = Instant::now() + Duration::from_secs(1);
                self.notice = Some(error.to_string());
            }
        }
    }

    /// Recreates stopped receive entries and checked outgoing progress.
    /// Local IDs advance past every admitted restored checkpoint. Incoming prefixes retain Interrupted delivery until explicit receive activation supplies another matching window. Complete messages stay in history. Each outgoing checkpoint is checked against its retained encoded content.
    fn restore_exchanges(&mut self, state: terminal::checkpoint::State) -> Result<()> {
        for progress in state.outgoing {
            let Some(message) = self.history.iter().find(|record| {
                record.message.local == progress.local
                    && record.message.source == self.identity.id
                    && matches!(
                        record.message.delivery,
                        Delivery::Interrupted | Delivery::Preparing | Delivery::Sending,
                    )
            }).map(|record| &record.message) else {
                crate::log_warn!(
                    "dialog", "outgoing checkpoint has no retained message local={}",
                    progress.local,
                );
                continue;
            };
            let wire = terminal::encode(message)?;
            if let Err(error) = progress.resume(message, &wire) {
                crate::log_warn!("dialog", "outgoing checkpoint refused: {}", error);
                continue;
            }
            self.last_local = self.last_local.max(progress.local);
            self.send_checkpoints.insert(progress.local, progress);
        }

        for progress in state.received {
            let header = progress.assembly.header;
            self.last_local = self.last_local.max(progress.local);

            let existing = self.history.iter().position(|record| {
                record.message.source == header.source
                    && record.message.id == header.message
            });
            if let Some(index) = existing {
                let message = &self.history[index].message;
                if message.destination != header.destination
                    || message.reply != header.reply
                    || message.kind != header.kind
                {
                    crate::log_warn!(
                        "dialog", "receive checkpoint conflicts with retained history local={}",
                        progress.local,
                    );
                    continue;
                }
            } else if !progress.completed() {
                if self.history.iter().any(|record| {
                    record.message.local == progress.local
                }) {
                    crate::log_warn!(
                        "dialog", "receive checkpoint local identity occupied local={}",
                        progress.local,
                    );
                    continue;
                }

                let preview = progress.assembly.preview(header)?;
                let mut message = preview.message;
                message.local = progress.local;
                message.delivery = Delivery::Interrupted;
                let payload = message.payload.len();
                self.make_history_room();
                self.history.push(Retained {
                    message,
                    at: progress.at,
                    window: Some(WindowEvidence {
                        base: header.base,
                        span: header.span,
                        admitted: progress.mask(),
                        rejected: 0,
                        closed: true,
                    }),
                    receive_progress: Some((preview.received, preview.total, payload)),
                });
            }

            self.assemblies.push_back(progress.assembly);
        }

        self.selected = self.history.len().saturating_sub(1);
        self.exchange_changed();
        self.rebuild()
    }

    fn selected_checkpoint(&self) -> Option<terminal::checkpoint::SendProgress> {
        let message = self.selected_message()?;
        if message.source != self.identity.id
            || self.outbox.contains(message.local)
            || self.outbound.as_ref().is_some_and(|outbound| {
                outbound.local == message.local
            })
        {
            return None;
        }
        self.send_checkpoints.get(&message.local).copied()
    }

    /// Resumes the selected message at its retained acknowledged window.
    /// Message content, source identity and current geometry are validated before terminal ownership changes. Attempts restart at zero. A stored fully acknowledged current window advances through the ordinary sender.
    fn resume_checkpoint(
        &mut self,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        if !matches!(self.phase, Phase::Idle | Phase::Listening)
            || self.loading || self.recovery.is_some()
        {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_resume_unavailable")));
        }
        if self.phase == Phase::Listening && self.receive_busy {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_resume_receiving")));
        }

        let progress = self.selected_checkpoint()
            .ok_or_else(|| Error::data(
                crate::i18n::tr("gui.s.chat_resume_unavailable"),
            ))?;
        let message = self.selected_message().unwrap().clone();
        if message.source != settings.id {
            return Err(Error::data("saved message source differs from terminal identity"));
        }
        let wire = terminal::encode(&message)?;
        let (header, acknowledged, confirmed) = progress.resume(&message, &wire)?;

        self.claim(settings, native, policy, profile, monitor, receiver)?;
        self.outbound = Some(Outbound {
            local: message.local,
            wire,
            header,
            acknowledged,
            attempts: 0,
            confirmed,
        });
        self.delivery(message.local, Delivery::Preparing);

        let result = if acknowledged == header.mask() {
            self.advance_message()
        } else {
            self.build_window(self.policy.turnaround_ms.max(TAIL_MS))
        };
        if let Err(error) = result {
            self.fail(error.clone());
            return Err(error);
        }
        self.exchange_changed();
        Ok(())
    }

    fn checkpoint_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        unavailable: bool,
    ) {
        let Some(progress) = self.selected_checkpoint() else {
            return;
        };

        frame.readout(
            "gui.s.chat_saved_window",
            &format!("{} / {:08b}", progress.header.base, progress.acknowledged),
        );
        frame.begin_disabled(
            unavailable || self.loading || self.recovery.is_some()
                || !matches!(self.phase, Phase::Idle | Phase::Listening)
                || (self.phase == Phase::Listening && self.receive_busy),
        );
        if frame.button("gui.s.chat_resume_message") {
            if let Err(error) = self.resume_checkpoint(
                settings, native, policy, profile, monitor, receiver,
            ) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();

        frame.begin_disabled(unavailable);
        if frame.button("gui.s.chat_discard_progress") {
            self.send_checkpoints.remove(&progress.local);
            self.exchange_changed();
        }
        frame.end_disabled();
    }

    /// Retains the current channel's composer after an actual text change.
    /// Empty text removes that channel's persisted draft. Autosave is coalesced for 700 ms and permits one storage job at a time. Switching channels captures the outgoing composer before publishing the destination draft.
    fn remember_draft(&mut self) {
        let text = self.text.text();
        if commands::is_command(text) {
            return;
        }
        let previous = self.drafts.get(&self.channel)
            .map_or("", String::as_str);
        if previous == text {
            return;
        }

        if text.is_empty() {
            self.drafts.remove(&self.channel);
        } else {
            if !self.drafts.contains_key(&self.channel)
                && self.drafts.len() >= terminal::store::DRAFT_LIMIT
            {
                self.notice = Some(
                    crate::i18n::tr("gui.s.chat_draft_limit").to_string(),
                );
                return;
            }
            self.drafts.insert(self.channel, text.to_string());
        }

        self.draft_revision = self.draft_revision.wrapping_add(1).max(1);
        self.draft_due = Instant::now() + Duration::from_millis(700);
    }

    fn draft_snapshot(&self) -> Vec<(u32, String)> {
        self.drafts.iter().map(|(&channel, text)| {
            (channel, text.clone())
        }).collect()
    }

    fn switch_draft(&mut self, channel: u32) {
        self.remember_draft();
        let text = self.drafts.get(&channel).cloned().unwrap_or_default();
        self.text.set_text(&text)
            .expect("validated channel draft fits the composer");
        self.channel = channel;
    }

    fn draft_tick(&mut self) {
        if self.loading {
            return;
        }
        self.remember_draft();
        if self.draft_revision == self.draft_saved
            || self.draft_pending.is_some()
            || Instant::now() < self.draft_due
        {
            return;
        }

        let revision = self.draft_revision;
        let work = Work::SaveDrafts {
            revision,
            drafts: self.draft_snapshot(),
        };
        match self.worker.submit(work) {
            Ok(()) => self.draft_pending = Some(revision),
            Err(error) => {
                self.draft_due = Instant::now() + Duration::from_secs(1);
                self.notice = Some(error.to_string());
            }
        }
    }

    /// Retains an outgoing message before scheduling its first waveform.
    /// A message captures destination, reply field, source callsigns, identity and encoded content at admission. Successful worker storage opens its departure gate. Active terminal ownership retains audio and retry policy.
    fn enqueue_message(&mut self, mut message: Message, wire: Arc<[u8]>) -> Result<()> {
        if self.outbox.len() >= OUTBOX_LIMIT {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_queue_full")));
        }
        if self.outbox.contains(message.local)
            || self.outbound.as_ref().is_some_and(|outbound| {
                message.local != 0 && outbound.local == message.local
            })
        {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_already_pending")));
        }

        message.delivery = Delivery::Queued;
        let local = self.admit(message.clone())?;
        message.local = local;
        self.outbox.insert(message, wire, false)?;

        if let Some(record) = self.history.iter_mut().find(|record| {
            record.message.local == local
        }) {
            record.message.delivery = Delivery::Queued;
        }
        self.save(local);
        self.rebuild()
    }

    /// Starts the oldest durably stored message during an available listening turn.
    /// Physical acquisition and active whole-message recovery hold the queue. A completed received burst supplies the existing 650 ms trailing guard. Native input closure and output submission remain in advance_native.
    fn outbox_tick(&mut self, capture_ready: bool) -> Result<()> {
        if self.phase != Phase::Listening || !capture_ready
            || self.receive_busy || self.recovery.is_some()
            || Instant::now() < self.next_send_at
        {
            return Ok(());
        }
        let available_slot = self.send_checkpoints.len() < terminal::checkpoint::MAX_SEND
            || self.outbox.first_local().is_some_and(|local| {
                self.send_checkpoints.contains_key(&local)
            });
        if available_slot {
            if let Some(entry) = self.outbox.take_ready(self.identity.id) {
                self.start_message(entry.message, entry.wire)?;
            }
        }
        Ok(())
    }

    fn outbox_controls(&mut self, frame: &mut Frame<'_>, unavailable: bool) {
        if self.outbox.is_empty() {
            return;
        }
        frame.readout(
            "gui.s.chat_queue",
            &format!("{} / {}", self.outbox.len(), OUTBOX_LIMIT),
        );
        if self.phase == Phase::Idle {
            frame.label_dim("gui.s.chat_queue_restore");
        }
        if self.send_checkpoints.len() >= terminal::checkpoint::MAX_SEND {
            frame.label_dim("gui.s.chat_checkpoint_limit");
        }

        let selected = self.selected_message().map(|message| message.local);
        let queued = selected.filter(|local| self.outbox.contains(*local));
        if let Some(local) = queued {
            if self.outbox.storage_failed(local) {
                frame.label_dim("gui.s.chat_queue_storage_failed");
                frame.begin_disabled(unavailable);
                if frame.button("gui.s.chat_retry_queue_save") {
                    self.outbox.retry_storage(local);
                    self.save(local);
                }
                frame.end_disabled();
            }

            frame.begin_disabled(unavailable);
            if frame.button("gui.s.chat_remove_queued") {
                self.outbox.remove(local);
                self.delivery(local, Delivery::Interrupted);
            }
            frame.end_disabled();
        }
    }

    /// Returns history indices in chronological order for the selected channel.
    /// Broadcast records form their own channel. Direct records are grouped by the remote terminal ID, independently of friendly callsign spelling.
    fn visible_indices(&self) -> Vec<usize> {
        self.history.iter().enumerate().filter_map(|(index, record)| {
            belongs_to_channel(&record.message, self.identity.id, self.channel)
                .then_some(index)
        }).collect()
    }

    /// Builds complete entries within a bounded chronological transcript.
    /// Newest complete entries receive priority. Capacity trimming removes an entire older entry. The selected-message document retains its full text independently of whether that entry fits the current transcript.
    fn rebuild(&mut self) -> Result<()> {
        let visible = self.visible_indices();
        let mut entries: Vec<(String, Vec<TextStyle>)> = Vec::new();
        let mut retained = 0usize;
        let muted = Some(Color::hex(0xA0A0A8));

        for &index in visible.iter().rev() {
            let record = &self.history[index];
            let message = &record.message;
            let mut entry = String::new();
            let mut styles = Vec::new();

            if self.display.timestamps {
                let stamp = format!("[{}]", transcript_time(record.at));
                transcript_piece(
                    &mut entry, &mut styles, &stamp,
                    muted, self.display.timestamp_italic,
                );
                entry.push(if self.display.timestamp_above { '\n' } else { ' ' });
            }

            let nick = format!(
                "<{}>", nickname(message.source, &message.source_call),
            );
            transcript_piece(
                &mut entry, &mut styles, &nick,
                self.display.colors.then(|| sender_color(message.source)),
                false,
            );

            if self.display.identifiers {
                transcript_piece(
                    &mut entry, &mut styles,
                    &format!(" {:08X}/{:08X}", message.source, message.id),
                    muted, false,
                );
            }

            if self.display.delivery && message.delivery != Delivery::Received {
                let color = if matches!(
                    message.delivery, Delivery::Interrupted | Delivery::Failed,
                ) {
                    Some(Color::hex(0xE5A078))
                } else {
                    muted
                };
                transcript_piece(
                    &mut entry, &mut styles,
                    &format!(" [{}]", crate::i18n::tr(message.delivery.key())),
                    color, false,
                );
            }

            if self.display.progress {
                if let Some((received, total, _)) = record.receive_progress {
                    let total = total.map_or_else(
                        || "?".to_string(), |value| value.to_string(),
                    );
                    transcript_piece(
                        &mut entry, &mut styles,
                        &format!(" [{}/{} B]", received, total),
                        muted, false,
                    );
                }
            }

            if self.display.replies && message.reply != 0 {
                let reference = self.history.iter().find(|record| {
                    record.message.source == message.destination
                        && record.message.id == message.reply
                });
                let value = if let Some(reference) = reference {
                    crate::i18n::format("gui.f.dialog_reply_short", &[
                        nickname(
                            reference.message.source,
                            &reference.message.source_call,
                        ),
                    ])
                } else {
                    crate::i18n::tr("gui.s.dialog_reply_marker").to_string()
                };
                entry.push(' ');
                transcript_piece(
                    &mut entry, &mut styles, &value, muted, false,
                );
            }

            entry.push(' ');
            let body = if message.kind == Kind::Text {
                let text = std::str::from_utf8(&message.payload)
                    .map_err(|_| Error::data("retained chat text is invalid UTF-8"))?;
                if text.is_empty() && record.receive_progress.is_some() {
                    crate::i18n::tr("gui.s.chat_waiting_content").to_string()
                } else {
                    // Removing CR preserves one LF separator for CRLF payloads. Continuation lines retain their complete text and byte count.
                    text.replace('\r', "")
                }
            } else {
                crate::i18n::format("gui.f.dialog_image_bytes", &[
                    message.payload.len().to_string(),
                ])
            };
            self.transcript_mentions(&mut entry, &mut styles, &body);

            if !transcript_fits(retained, entry.len(), !entries.is_empty()) {
                break;
            }
            retained += entry.len() + usize::from(!entries.is_empty());
            entries.push((entry, styles));
        }

        let mut document = String::with_capacity(retained);
        let mut styles = Vec::new();
        for (entry, mut entry_styles) in entries.into_iter().rev() {
            if !document.is_empty() {
                document.push('\n');
            }
            let base = document.len();
            document.push_str(&entry);
            for style in &mut entry_styles {
                style.start += base;
                style.end += base;
            }
            styles.extend(entry_styles);
        }

        self.document.set_follow_tail(self.follow_tail);
        self.document.publish_text(&document)?;
        self.document.set_styles(styles)?;
        self.refresh_selected()
    }

    fn refresh_selected(&mut self) -> Result<()> {
        let text = if let Some(message) = self.selected_message().filter(|message| {
            belongs_to_channel(message, self.identity.id, self.channel)
        }) {
            if message.kind == Kind::Text {
                std::str::from_utf8(&message.payload)
                    .map_err(|_| Error::data("selected message is invalid UTF-8"))?
                    .replace('\r', "")
            } else {
                crate::i18n::format("gui.f.dialog_image_bytes", &[
                    message.payload.len().to_string(),
                ])
            }
        } else {
            String::new()
        };

        if self.selected_document.text() != text {
            self.selected_document.publish_text(&text)?;
        }
        let styles = self.mention_styles(&text);
        self.selected_document.set_styles(styles)?;
        Ok(())
    }

    fn change_channel(&mut self, channel: u32, settings: &mut TerminalSettings) {
        if self.channel != channel {
            self.history_ticket = self.history_ticket.wrapping_add(1).max(1);
            self.history_pending = None;
            self.history_more = true;
            self.switch_draft(channel);
            self.reply_to = 0;
            self.reply_sender = 0;
            let visible = self.visible_indices();
            if let Some(&index) = visible.last() {
                self.selected = index;
            }
            if let Err(error) = self.rebuild() {
                self.notice = Some(error.to_string());
            }
        }

        settings.peer = channel;
        self.peer_text = format!("{:08X}", channel);
        settings.peer_callsign = self.history.iter().rev().find_map(|record| {
            let message = &record.message;
            if message.source == channel && !message.source_call.is_empty() {
                Some(message.source_call.clone())
            } else if message.destination == channel
                && !message.destination_call.is_empty()
            {
                Some(message.destination_call.clone())
            } else {
                None
            }
        }).unwrap_or_else(|| {
            self.contacts.get(&channel)
                .map_or_else(String::new, |contact| contact.call.clone())
        });
    }

    pub fn relocalize(&mut self) -> Result<()> {
        self.rebuild()
    }

    /// Applies persisted transcript and selected-document presentation. Audio policy and terminal identity retain their activity snapshots.
    pub fn set_chat(&mut self, settings: crate::config::file::ChatSettings) -> Result<()> {
        if self.display != settings {
            self.display = settings;
            self.rebuild()?;
        }
        Ok(())
    }

    fn display_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut crate::config::file::ChatSettings,
    ) {
        let open = frame.begin_group_titled(
            "gui.s.chat_display", Style::column(), false,
        );
        if open {
            let mut changed = frame.checkbox("gui.s.chat_colors", &mut settings.colors);
            changed |= frame.checkbox("gui.s.chat_delivery", &mut settings.delivery);
            changed |= frame.checkbox("gui.s.chat_progress", &mut settings.progress);
            changed |= frame.checkbox("gui.s.chat_identifiers", &mut settings.identifiers);
            changed |= frame.checkbox("gui.s.chat_replies", &mut settings.replies);
            changed |= frame.checkbox(
                "gui.s.chat_selected_message", &mut settings.selected_message,
            );
            changed |= frame.checkbox(
                "gui.s.chat_online_only", &mut settings.online_only,
            );
            changed |= frame.slider_u32(
                "gui.s.chat_online_seconds", &mut settings.online_seconds,
                30, 3600, "s",
            );
            frame.hint("gui.s.chat_online_hint");
            changed |= frame.checkbox("gui.s.chat_timestamps", &mut settings.timestamps);
            frame.begin_disabled(!settings.timestamps);
            changed |= frame.checkbox(
                "gui.s.chat_timestamp_above", &mut settings.timestamp_above,
            );
            changed |= frame.checkbox(
                "gui.s.chat_timestamp_italic", &mut settings.timestamp_italic,
            );
            frame.end_disabled();
            frame.hint("gui.s.chat_timestamp_hint");
            if changed {
                if let Err(error) = self.set_chat(*settings) {
                    self.notice = Some(error.to_string());
                }
            }
        }
        frame.end_group();
    }

    fn build_window(&mut self, delay_ms: u32) -> Result<()> {
        let outbound = self.outbound.as_ref()
            .ok_or_else(|| Error::data("outgoing terminal message is missing"))?;
        let mask = outbound.header.mask() & !outbound.acknowledged;
        self.worker.submit(Work::BuildData {
            generation: self.generation,
            header: outbound.header,
            wire: outbound.wire.clone(),
            mask,
            profile: self.profile,
        })?;
        self.replying_ack = false;
        self.repairing = false;
        self.pcm = None;
        self.deadline = None;
        self.due = Instant::now() + Duration::from_millis(delay_ms as u64);
        self.phase = Phase::Building;
        Ok(())
    }

    fn start_message(
        &mut self,
        message: Message,
        wire: Arc<[u8]>,
    ) -> Result<()> {
        let local = self.admit(message.clone())?;
        let header = Header::for_message(&message, &wire, 0)?;
        self.outbound = Some(Outbound {
            local, wire, header, acknowledged: 0, attempts: 0, confirmed: 0,
        });
        self.delivery(local, Delivery::Preparing);
        self.exchange_changed();
        self.build_window(0)
    }

    fn advance_message(&mut self) -> Result<()> {
        let outbound = self.outbound.as_mut().unwrap();
        let next = outbound.header.base as usize + outbound.header.span as usize;
        let chunks = outbound.wire.len().div_ceil(DATA_BYTES);
        if next == chunks {
            let local = outbound.local;
            let delivery = if outbound.header.destination == 0 {
                Delivery::Broadcast
            } else {
                Delivery::Confirmed
            };
            self.delivery(local, delivery);
            self.send_checkpoints.remove(&local);
            self.outbound = None;
            self.exchange_changed();
            self.pcm = None;
            self.replying_ack = false;
            self.deadline = None;
            self.phase = Phase::OpeningInput;
            return Ok(());
        }

        let message = self.history.iter()
            .find(|record| record.message.local == outbound.local)
            .ok_or_else(|| Error::data("outgoing message history entry is missing"))?;
        outbound.header = Header::for_message(&message.message, &outbound.wire, next)?;
        outbound.acknowledged = 0;
        outbound.attempts = 0;
        self.build_window(self.policy.next_burst_ms.max(TAIL_MS))
    }

    /// Keeps the exact outgoing window and cumulative ACK bits for manual retry.
    /// Capture remains owned by the terminal and stays open. Interrupted describes an unfinished transmission.
    fn pause_message(&mut self) {
        if let Some(outbound) = &self.outbound {
            let local = outbound.local;
            self.delivery(local, Delivery::Interrupted);
        }
        self.pcm = None;
        self.deadline = None;
        self.phase = Phase::Paused;
        self.notice = Some(
            crate::i18n::tr("gui.s.dialog_progress_paused").to_string(),
        );
    }

    /// Clears only the current no-progress count and retransmits its missing bits.
    fn retry_window(&mut self) -> Result<()> {
        if !matches!(self.phase, Phase::WaitingAck | Phase::Paused) {
            return Err(Error::data("outgoing window is not available for retry"));
        }
        let outbound = self.outbound.as_mut()
            .ok_or_else(|| Error::data("outgoing window is missing"))?;
        outbound.attempts = 0;
        self.build_window(self.policy.turnaround_ms.max(TAIL_MS))
    }

    fn restore(&mut self) {
        self.exchange_changed();
        self.recovery = None;
        for record in &mut self.history {
            if record.message.delivery == Delivery::Receiving {
                record.message.delivery = Delivery::Interrupted;
            }
        }
        if let Err(error) = self.rebuild() {
            self.notice = Some(error.to_string());
        }
        self.repairing = false;
        self.worker.activate(0);
        self.generation = 0;
        self.deadline = None;
        self.pcm = None;
        self.phase = Phase::Restoring;
    }

    fn fail(&mut self, error: Error) {
        crate::log_error!("dialog", "controller failure: {}", error);
        self.notice = Some(error.to_string());
        if let Some(outbound) = &self.outbound {
            let local = outbound.local;
            self.delivery(local, Delivery::Failed);
        }
        self.restore();
    }

    /// Updates one live history entry in memory.
    /// Local identity is assigned on the first acquired header. Sparse wire counters and contiguous text are refreshed as accepted records arrive.
    fn update_preview(&mut self, preview: terminal::Preview) -> Result<()> {
        let mut message = preview.message;
        let progress = (
            preview.received, preview.total, message.payload.len(),
        );

        if let Some(index) = self.history.iter().position(|record| {
            record.message.source == message.source && record.message.id == message.id
        }) {
            if !matches!(
                self.history[index].message.delivery,
                Delivery::Receiving | Delivery::Interrupted,
            ) || self.history[index].receive_progress.is_none() {
                return Ok(());
            }
            message.local = self.history[index].message.local;
            let changed = self.history[index].receive_progress != Some(progress)
                || self.history[index].message.payload != message.payload
                || self.history[index].message.source_call != message.source_call;
            self.history[index].message = message;
            self.history[index].receive_progress = Some(progress);
            if changed {
                self.rebuild()?;
            }
            return Ok(());
        }

        message.local = self.local_id();
        self.make_history_room();
        let visible = belongs_to_channel(
            &message, self.identity.id, self.channel,
        );
        self.history.push(Retained {
            message,
            at: observed_milliseconds(),
            window: None,
            receive_progress: Some(progress),
        });
        if visible {
            self.selected = self.history.len() - 1;
        } else {
            self.selected = self.selected.min(self.history.len() - 1);
        }
        self.rebuild()
    }

    /// Refuses a window and keeps its previously admitted draft.
    /// A later matching repair can still complete that local history entry. The caller publishes the actual error separately from message payload.
    fn reject_preview(&mut self, header: Header) {
        crate::log_warn!(
            "dialog",
            "window refused source={:08X} message={:08X} base={} span={}; \
             admitted assembly retained",
            header.source, header.message, header.base, header.span,
        );
    }

    fn update_window(
        &mut self,
        header: Header,
        admitted: u8,
        rejected: usize,
        closed: bool,
    ) -> Result<()> {
        if let Some(record) = self.history.iter_mut().find(|record| {
            record.message.source == header.source
                && record.message.id == header.message
        }) {
            record.window = Some(WindowEvidence {
                base: header.base,
                span: header.span,
                admitted: admitted & header.mask(),
                rejected,
                closed,
            });
        }
        self.rebuild()
    }

    /// Returns selected sparse receive state only within active listening.
    /// Missing wire bytes are located through the corresponding assembly of this receiver activation.
    fn selected_missing_window(&self) -> Option<(Header, u8)> {
        if self.phase != Phase::Listening {
            return None;
        }
        let message = self.selected_message()?;
        if message.source == self.identity.id
            || !matches!(message.delivery, Delivery::Receiving | Delivery::Interrupted)
        {
            return None;
        }
        self.assemblies.iter().find(|assembly| {
            assembly.header.source == message.source
                && assembly.header.message == message.id
        })?.missing_window()
    }

    /// Starts or resumes recovery of the selected complete message identity.
    /// One operator admission covers every missing window. Broadcast recovery remains explicit to avoid unsolicited replies from multiple listeners. Subsequent requests reuse the original identity and admitted sparse data.
    fn request_missing(&mut self) -> Result<()> {
        let (header, _) = self.selected_missing_window()
            .ok_or_else(|| Error::data("selected message has no recoverable missing records"))?;
        let received = self.assemblies.iter().find(|assembly| {
            assembly.header.source == header.source
                && assembly.header.message == header.message
        }).unwrap().preview(header)?.received;

        self.recovery = Some(Recovery {
            source: header.source,
            message: header.message,
            received,
            attempts: 0,
            deadline: None,
            paused: false,
        });
        self.send_recovery_window()
    }

    /// Schedules only the first currently incomplete logical window.
    /// The requester controls the reply profile through its protected request waveform. A successful repair preserves the original envelope and route. Output admission retains the existing trailing-waveform turnaround guard.
    fn send_recovery_window(&mut self) -> Result<()> {
        let recovery = self.recovery.as_ref()
            .ok_or_else(|| Error::data("message recovery is missing"))?;
        let assembly = self.assemblies.iter().find(|assembly| {
            assembly.header.source == recovery.source
                && assembly.header.message == recovery.message
        }).ok_or_else(|| Error::data("message recovery assembly is unavailable"))?;
        let Some((header, missing)) = assembly.missing_window() else {
            self.recovery = None;
            return Ok(());
        };

        if recovery.attempts >= self.policy.max_attempts {
            self.recovery.as_mut().unwrap().paused = true;
            self.recovery.as_mut().unwrap().deadline = None;
            self.notice = Some(crate::i18n::tr("gui.s.chat_recovery_paused").to_string());
            return Ok(());
        }

        self.worker.submit(Work::BuildRequest {
            generation: self.generation,
            request: RepeatRequest::for_header(header, self.identity.id, missing),
            profile: self.profile,
        })?;
        let recovery = self.recovery.as_mut().unwrap();
        recovery.attempts = recovery.attempts.saturating_add(1);
        recovery.deadline = None;

        self.replying_ack = true;
        self.repairing = false;
        self.pcm = None;
        self.deadline = None;
        self.due = Instant::now() + Duration::from_millis(
            self.policy.turnaround_ms.max(TAIL_MS) as u64,
        );
        self.phase = Phase::Building;
        Ok(())
    }

    /// Refreshes recovery progress from committed assembly bytes.
    /// Newly admitted wire bytes reset the no-progress count. Another request is scheduled at physical burst completion, after the sender's waveform has ended.
    fn observe_recovery(&mut self, header: Header, closed: bool) -> Result<()> {
        let Some(recovery) = self.recovery.as_ref() else {
            return Ok(());
        };
        if recovery.source != header.source || recovery.message != header.message {
            return Ok(());
        }

        let assembly = self.assemblies.iter().find(|assembly| {
            assembly.header.source == header.source
                && assembly.header.message == header.message
        }).ok_or_else(|| Error::data("active recovery assembly is unavailable"))?;
        let received = assembly.preview(header)?.received;
        if assembly.missing_window().is_none() {
            self.recovery = None;
            return Ok(());
        }

        let recovery = self.recovery.as_mut().unwrap();
        if received > recovery.received {
            recovery.received = received;
            recovery.attempts = 0;
            if closed {
                recovery.deadline = Some(Instant::now() + Duration::from_millis(
                    self.policy.turnaround_ms.max(TAIL_MS) as u64,
                ));
            }
        }
        Ok(())
    }

    /// Arms a finite repair-response wait only after native capture is ready.
    /// The bound includes a complete maximum-size Radio window at the requested profile, the configured turnaround, and ten seconds for the remote endpoint's maximum optional tone-plus-comb lead-in. The ACK policy may increase the bound. Native output events govern completion.
    fn recovery_tick(&mut self, capture_ready: bool) -> Result<()> {
        if self.phase != Phase::Listening || !capture_ready {
            return Ok(());
        }
        let Some(recovery) = self.recovery.as_mut() else {
            return Ok(());
        };
        if recovery.paused {
            return Ok(());
        }
        if recovery.deadline.is_none() {
            let symbols = (9 * crate::chord::RS_BLOCK_BYTES * 2).div_ceil(3) + 6;
            let samples = symbols * self.profile.frame_samples()
                + self.profile.fade_samples() + 32768 + 5760;
            let response_ms = samples as u64 * 1000 / SAMPLE_RATE as u64
                + self.policy.turnaround_ms as u64 + 10000;
            recovery.deadline = Some(Instant::now() + Duration::from_millis(
                response_ms.max(self.policy.ack_timeout_ms as u64),
            ));
            return Ok(());
        }
        if recovery.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.send_recovery_window()?;
        }
        Ok(())
    }

    fn recovery_controls(&mut self, frame: &mut Frame<'_>, unavailable: bool) {
        if let Some(recovery) = &self.recovery {
            frame.label_dim(if recovery.paused {
                "gui.s.chat_recovery_paused"
            } else {
                "gui.s.chat_recovery_active"
            });
            frame.begin_disabled(unavailable);
            if frame.button("gui.s.chat_cancel_recovery") {
                // An already admitted native control finishes normally. Cancellation stops subsequent automatic window requests.
                self.recovery = None;
            }
            frame.end_disabled();
        }

        frame.begin_disabled(
            unavailable || self.phase != Phase::Listening
                || self.selected_missing_window().is_none()
                || self.recovery.as_ref().is_some_and(|recovery| !recovery.paused),
        );
        if frame.button("gui.s.dialog_request_missing") {
            if let Err(error) = self.request_missing() {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();
    }

    /// Authorizes a one-window repair against a retained original message.
    /// Direct messages accept requests only from their original destination. Broadcast originals can be requested by another nonzero terminal. Exact span and bitmap bounds come from re-encoding retained content.
    fn receive_request(
        &mut self,
        request: RepeatRequest,
        profile: ChordProfile,
    ) -> Result<()> {
        let requested = request.window;
        if self.phase != Phase::Listening
            || requested.destination != self.identity.id
            || requested.source == self.identity.id
        {
            return Ok(());
        }

        let Some(message) = self.history.iter().find_map(|record| {
            let message = &record.message;
            (message.source == self.identity.id
                && message.id == requested.message
                && (message.destination == 0
                    || message.destination == requested.source))
                .then(|| message.clone())
        }) else {
            return Ok(());
        };

        let wire = terminal::encode(&message)?;
        let header = Header::for_message(
            &message, &wire, requested.base as usize,
        )?;
        if requested.span != header.span || requested.mask == 0
            || requested.mask & !header.mask() != 0
        {
            return Err(Error::data("missing-window request geometry differs from retained message"));
        }

        self.worker.submit(Work::BuildData {
            generation: self.generation,
            header,
            wire,
            mask: requested.mask,
            profile,
        })?;
        self.replying_ack = false;
        self.repairing = true;
        self.pcm = None;
        self.deadline = None;
        self.due = Instant::now() + Duration::from_millis(
            self.policy.turnaround_ms.max(TAIL_MS) as u64,
        );
        self.phase = Phase::Building;
        crate::log_info!(
            "dialog",
            "repair admitted requester={:08X} message={:08X} base={} span={} mask={:08b}",
            requested.source, requested.message,
            requested.base, requested.span, requested.mask,
        );
        Ok(())
    }

    fn retry_control(&mut self, frame: &mut Frame<'_>, unavailable: bool) {
        if self.phase != Phase::Paused || self.outbound.is_none() {
            return;
        }
        frame.begin_disabled(unavailable);
        if frame.button("gui.s.dialog_retry_window") {
            if let Err(error) = self.retry_window() {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();
    }

    pub fn set_word_wrap(&mut self, enabled: bool) {
        self.word_wrap = enabled;
        self.text.set_word_wrap(enabled);
        self.document.set_word_wrap(enabled);
        self.selected_document.set_word_wrap(enabled);
        self.help_document.set_word_wrap(enabled);
    }

    fn encoder_stage(&self) -> &'static str {
        if self.replying_ack && matches!(
            self.phase,
            Phase::Building | Phase::ClosingInput | Phase::Guard
                | Phase::Starting | Phase::Playing,
        ) {
            "gui.s.dialog_encoder_ack"
        } else if self.repairing {
            "gui.s.dialog_encoder_repair"
        } else if self.outbound.is_some() {
            self.phase.key()
        } else {
            "gui.s.session_idle"
        }
    }

    fn decoder_stage(&self) -> &'static str {
        if matches!(self.phase, Phase::Listening | Phase::WaitingAck | Phase::Paused) {
            self.decoder_report.as_ref()
                .map_or("gui.s.dialog_decoder_search", |report| report.stage)
        } else {
            "gui.s.dialog_decoder_paused"
        }
    }

    fn receive(&mut self, burst: Burst) -> Result<()> {
        let observed = if let Some(header) = burst.header {
            (header.destination == 0 || header.destination == self.identity.id)
                .then_some(header.source)
        } else if let Some(ack) = burst.ack {
            (ack.destination == self.identity.id).then_some(ack.source)
        } else if let Some(request) = burst.request {
            (request.window.destination == self.identity.id)
                .then_some(request.window.source)
        } else {
            None
        };
        if let Some(source) = observed {
            self.observe_peer(source);
        }

        if burst.complete {
            self.receive_busy = false;
            self.next_send_at = Instant::now()
                + Duration::from_millis(TAIL_MS as u64);
        }
        if let Some(request) = burst.request {
            return self.receive_request(request, burst.profile);
        }
        if let Some(ack) = burst.ack {
            if matches!(self.phase, Phase::WaitingAck | Phase::Paused) {
                if let Some(outbound) = &mut self.outbound {
                    if ack.matches(outbound.header) {
                        let newly = ack.mask & !outbound.acknowledged;
                        for offset in 0..ack.span as usize {
                            if newly & (1 << offset) != 0 {
                                let first = (ack.base as usize + offset) * DATA_BYTES;
                                outbound.confirmed +=
                                    (outbound.wire.len() - first).min(DATA_BYTES);
                            }
                        }
                        outbound.acknowledged |= ack.mask;
                        if newly != 0 {
                            outbound.attempts = 0;
                        }
                        crate::log_info!(
                            "dialog",
                            "ACK accepted source={:08X} destination={:08X} \
                             message={:08X} base={} span={} mask={:08b}",
                            ack.source, ack.destination, ack.message,
                            ack.base, ack.span, ack.mask,
                        );

                        if outbound.acknowledged == outbound.header.mask() {
                            self.advance_message()?;
                        } else if outbound.attempts >= self.policy.max_attempts {
                            self.pause_message();
                        } else if newly != 0 || self.phase == Phase::WaitingAck {
                            self.build_window(self.policy.turnaround_ms.max(TAIL_MS))?;
                        }
                        self.exchange_changed();
                    } else {
                        crate::log_info!(
                            "dialog",
                            "foreign ACK source={:08X} destination={:08X} message={:08X}",
                            ack.source, ack.destination, ack.message,
                        );
                    }
                }
            }
            return Ok(());
        }

        let Some(header) = burst.header else {
            if burst.rejected != 0 {
                crate::log_warn!("dialog", "unidentified Radio burst rejected={}", burst.rejected);
            }
            return Ok(());
        };
        if self.phase != Phase::Listening {
            return Ok(());
        }
        if header.destination != 0 && header.destination != self.identity.id {
            crate::log_info!(
                "dialog",
                "foreign destination ignored source={:08X} destination={:08X} message={:08X}",
                header.source, header.destination, header.message,
            );
            return Ok(());
        }
        if header.source == self.identity.id {
            return Ok(());
        }

        let index = if let Some(index) = self.assemblies.iter().position(|assembly| {
            assembly.header.source == header.source
                && assembly.header.message == header.message
        }) {
            index
        } else {
            if self.assemblies.len() == ASSEMBLIES {
                self.assemblies.pop_front();
            }
            self.assemblies.push_back(Assembly::new(header));
            self.assemblies.len() - 1
        };

        let (mask, message) = self.assemblies[index].merge(header, &burst.chunks)?;
        if let Some(message) = message {
            self.admit(message)?;
        } else {
            let preview = self.assemblies[index].preview(header)?;
            self.update_preview(preview)?;
        }
        self.update_window(header, mask, burst.rejected, burst.complete)?;
        self.exchange_changed();
        self.observe_recovery(header, burst.complete)?;

        if !burst.complete {
            return Ok(());
        }

        crate::log_info!(
            "dialog",
            "window received source={:08X} destination={:08X} message={:08X} \
             reply={:08X} base={} span={} mask={:08b} rejected={}",
            header.source, header.destination, header.message,
            header.reply, header.base, header.span, mask, burst.rejected,
        );

        if header.destination == self.identity.id {
            self.worker.submit(Work::BuildAck {
                generation: self.generation,
                ack: Ack::for_header(header, mask),
                profile: burst.profile,
            })?;
            self.replying_ack = true;
            self.repairing = false;
            self.pcm = None;
            self.due = Instant::now() + Duration::from_millis(
                self.policy.turnaround_ms.max(TAIL_MS) as u64,
            );
            self.phase = Phase::Building;
        }
        Ok(())
    }

    pub fn feed(&mut self, chunk: &Chunk) -> Result<()> {
        if matches!(self.phase, Phase::Listening | Phase::WaitingAck | Phase::Paused) {
            if !self.worker.feed(Work::Receive {
                generation: self.generation,
                session: chunk.session,
                sequence: chunk.sequence,
                samples: chunk.samples.to_vec(),
            })? {
                self.queue_drops = self.queue_drops.saturating_add(1);
            }
        }
        Ok(())
    }

    pub fn tick(
        &mut self,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
    ) -> Result<()> {
        while let Some(reply) = self.worker.poll()? {
            match reply {
                Reply::Decoder { generation, report } => {
                    if generation == self.generation && generation != 0
                        && report.session == monitor.session_state().marker
                        && matches!(
                            self.phase,
                            Phase::Listening | Phase::WaitingAck | Phase::Paused,
                        )
                    {
                        self.receive_busy = report.busy;
                        self.decoder_report = Some(report);
                    }
                }
                Reply::Loaded(result) => {
                    self.loading = false;
                    match result {
                        Ok(loaded) => {
                            self.last_local = loaded.last_local;
                            let timestamps = loaded.timestamps;
                            self.history = loaded.messages.into_iter()
                                .map(|message| {
                                    let at = timestamps.iter().find(|entry| {
                                        entry.0 == message.local
                                    }).map_or(0, |entry| entry.1);
                                    Retained {
                                        message, at, window: None,
                                        receive_progress: None,
                                    }
                                }).collect();
                            self.drafts = loaded.drafts.into_iter().collect();
                            let draft = self.drafts.get(&self.channel)
                                .cloned().unwrap_or_default();
                            self.text.set_text(&draft)?;
                            if let Err(error) = self.restore_exchanges(loaded.exchanges) {
                                self.notice = Some(error.to_string());
                            }

                            for record in &self.history {
                                if record.message.delivery == Delivery::Queued
                                    && record.message.source == self.identity.id
                                {
                                    match terminal::encode(&record.message).and_then(|wire| {
                                        self.outbox.insert(
                                            record.message.clone(), wire, true,
                                        )
                                    }) {
                                        Ok(()) => {}
                                        Err(error) => self.notice = Some(error.to_string()),
                                    }
                                }
                            }

                            self.selected = self.history.len().saturating_sub(1);
                            self.rebuild()?;
                            crate::log_info!(
                                "dialog", "history loaded records={} rejected={} last_local={:016X}",
                                self.history.len(), loaded.failures, self.last_local,
                            );
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
                Reply::Saved { local, result } => {
                    self.outbox.saved(local, result.is_ok());
                    if let Err(error) = result {
                        self.notice = Some(error.to_string());
                        crate::log_error!("dialog", "message save local={:016X}: {}", local, error);
                    }
                }
                Reply::DraftsSaved { revision, result } => {
                    if self.draft_pending == Some(revision) {
                        self.draft_pending = None;
                        match result {
                            Ok(()) => self.draft_saved = revision,
                            Err(error) => {
                                self.draft_due = Instant::now() + Duration::from_secs(2);
                                self.notice = Some(error.to_string());
                            }
                        }
                    }
                }
                Reply::ExchangeSaved { revision, result } => {
                    if self.exchange_pending == Some(revision) {
                        self.exchange_pending = None;
                        match result {
                            Ok(()) => self.exchange_saved = revision,
                            Err(error) => {
                                self.exchange_due = Instant::now() + Duration::from_secs(2);
                                self.notice = Some(error.to_string());
                            }
                        }
                    }
                }
                Reply::Pcm { generation, result } => {
                    if generation != self.generation || self.phase != Phase::Building {
                        continue;
                    }
                    match result {
                        Ok(pcm) => {
                            self.pcm = Some(pcm);
                            self.phase = Phase::ClosingInput;
                        }
                        Err(error) => self.fail(error),
                    }
                }
                Reply::Burst { generation, burst } => {
                    if generation == self.generation && generation != 0 {
                        let header = burst.header;
                        let receiving_message = self.phase == Phase::Listening;
                        if let Err(error) = self.receive(burst) {
                            if receiving_message {
                                if let Some(header) = header {
                                    self.reject_preview(header);
                                }
                                crate::log_warn!("dialog", "incoming record refused: {}", error);
                                self.notice = Some(error.to_string());
                            } else {
                                self.fail(error);
                            }
                        }
                    }
                }
                Reply::Gap { generation } => {
                    if generation == self.generation {
                        self.gaps = self.gaps.saturating_add(1);
                    }
                }
            }
        }

        if self.managed() {
            while let Some(signal) = monitor.take_signal() {
                match signal {
                    Signal::InputStarted => {
                        self.receive_busy = false;
                        self.decoder_report = None;
                    }
                    Signal::OutputStarted if self.phase == Phase::Starting => {
                        self.phase = Phase::Playing;
                    }
                    Signal::OutputStopped { completed }
                        if matches!(self.phase, Phase::Starting | Phase::Playing) =>
                    {
                        if !completed {
                            if let Some(outbound) = &self.outbound {
                                let local = outbound.local;
                                self.delivery(local, Delivery::Interrupted);
                            }
                            self.restore();
                        } else if self.replying_ack || self.repairing {
                            self.pcm = None;
                            self.replying_ack = false;
                            self.repairing = false;
                            self.receive_busy = false;
                            self.next_send_at = Instant::now()
                                + Duration::from_millis(TAIL_MS as u64);
                            self.phase = Phase::Listening;
                        } else if self.outbound.as_ref().unwrap().header.destination == 0 {
                            if let Err(error) = self.advance_message() {
                                self.fail(error);
                            }
                        } else {
                            self.deadline = None;
                            self.phase = Phase::OpeningInput;
                        }
                    }
                    Signal::InputStopped
                        if matches!(self.phase, Phase::Listening | Phase::WaitingAck | Phase::Paused) =>
                    {
                        self.fail(Error::platform("addressed receive input closed"));
                    }
                    Signal::Failed { operation, message }
                        if !matches!(operation, crate::audio::Operation::Devices) =>
                    {
                        if self.phase == Phase::Restoring {
                            self.restore_input = false;
                            self.restore_receiver = None;
                            self.notice = Some(message);
                        } else {
                            self.fail(Error::platform(message));
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Err(error) = self.advance_native(monitor, receiver, audio) {
            self.fail(error);
        }
        if let Err(error) = self.recovery_tick(monitor.input_ready()) {
            self.recovery = None;
            self.notice = Some(error.to_string());
        }
        if let Err(error) = self.outbox_tick(monitor.input_ready()) {
            self.fail(error);
        }
        self.draft_tick();
        self.exchange_tick();
        self.library_poll()?;
        self.contacts_tick();
        Ok(())
    }

    fn advance_native(
        &mut self,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
    ) -> Result<()> {
        match self.phase {
            Phase::Listening | Phase::Paused => {
                if !monitor.input_ready() && !monitor.input_pending() {
                    monitor.ensure_input(&self.native, audio)?;
                }
            }
            Phase::ClosingInput => {
                if monitor.close_input(audio)? {
                    self.due = self.due.max(Instant::now());
                    self.phase = Phase::Guard;
                }
            }
            Phase::Guard if Instant::now() >= self.due => {
                monitor.play_managed(
                    &self.native,
                    self.pcm.as_ref()
                        .ok_or_else(|| Error::data("addressed waveform is missing"))?.clone(),
                    audio,
                    crate::config::PhysicalMode::Radio,
                    if self.replying_ack {
                        crate::audio::vox::Purpose::Reply
                    } else {
                        crate::audio::vox::Purpose::Data
                    },
                )?;
                if let Some(outbound) = &mut self.outbound {
                    outbound.attempts = outbound.attempts.saturating_add(1);
                    let local = outbound.local;
                    self.delivery(local, Delivery::Sending);
                }
                self.phase = Phase::Starting;
            }
            Phase::OpeningInput => {
                if monitor.input_pending() {
                    return Ok(());
                }
                if !monitor.input_ready() {
                    monitor.ensure_input(&self.native, audio)?;
                } else if self.outbound.is_some() {
                    self.deadline = Some(Instant::now() + Duration::from_millis(
                        self.policy.ack_timeout_ms as u64,
                    ));
                    self.phase = Phase::WaitingAck;
                } else {
                    self.deadline = None;
                    self.phase = Phase::Listening;
                }
            }
            Phase::WaitingAck => {
                if self.deadline.map_or(false, |deadline| Instant::now() >= deadline) {
                    let attempts = self.outbound.as_ref().unwrap().attempts;
                    if attempts >= self.policy.max_attempts {
                        self.pause_message();
                    } else {
                        self.build_window(self.policy.turnaround_ms.max(TAIL_MS))?;
                    }
                }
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
                self.outbound = None;
                self.phase = Phase::Idle;
            }
            _ => {}
        }
        Ok(())
    }

    /// Admission appends to the bounded outbox during terminal-owned turns. Idle admission acquires terminal ownership; restoration holds admission.
    fn can_send(&self, monitor: &AudioView) -> bool {
        !self.loading && self.outbox.len() < OUTBOX_LIMIT
            && self.phase != Phase::Restoring
            && (self.managed() || monitor.exchange_ready())
    }

    pub fn take_received(&mut self) -> Option<Message> {
        self.latest_received.take()
    }

    /// Declares the same persisted identity fields in each sending workspace.
    /// Source fields stay frozen throughout terminal ownership. Destination fields remain editable while listening and are captured by message creation. Hexadecimal text buffers retain partially typed operator input.
    pub fn identity_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut TerminalSettings,
        unavailable: bool,
        show_option: bool,
    ) {
        let open = frame.begin_group_titled(
            "gui.s.dialog_identity", Style::column(), false,
        );
        if open {
            if show_option {
                frame.begin_disabled(
                    unavailable || self.managed() || !self.outbox.is_empty(),
                );
                frame.checkbox(
                    "gui.s.dialog_use_identity", &mut settings.enabled,
                );
                frame.end_disabled();
            }

            let fields_enabled = !show_option || settings.enabled;
            frame.begin_disabled(
                unavailable || !fields_enabled || self.managed()
                    || !self.outbox.is_empty(),
            );
            if frame.text_submit("gui.s.dialog_own_id", &mut self.own_text) {
                match u32::from_str_radix(self.own_text.trim(), 16) {
                    Ok(id) if id != 0 => {
                        settings.id = id;
                        self.own_text = format!("{:08X}", id);
                    }
                    _ => {
                        self.notice = Some(
                            crate::i18n::tr("gui.s.dialog_invalid_id").to_string(),
                        );
                    }
                }
            }
            frame.text_edit("gui.s.dialog_own_call", &mut settings.callsign);
            frame.end_disabled();

            frame.begin_disabled(
                unavailable || !fields_enabled || self.phase == Phase::Restoring,
            );
            if frame.text_submit("gui.s.dialog_peer_id", &mut self.peer_text) {
                match u32::from_str_radix(self.peer_text.trim(), 16) {
                    Ok(id) => {
                        settings.peer = id;
                        self.peer_text = format!("{:08X}", id);
                        self.reply_to = 0;
                        self.reply_sender = 0;
                    }
                    _ => {
                        self.notice = Some(
                            crate::i18n::tr("gui.s.dialog_invalid_id").to_string(),
                        );
                    }
                }
            }
            frame.text_edit(
                "gui.s.dialog_peer_call", &mut settings.peer_callsign,
            );
            frame.end_disabled();
        }
        frame.end_group();
    }

    fn select_reply(&mut self, settings: &mut TerminalSettings) {
        if let Some(message) = self.selected_message().cloned() {
            if message.source != settings.id {
                settings.peer = message.source;
                settings.peer_callsign = message.source_call;
                self.peer_text = format!("{:08X}", settings.peer);
                self.reply_to = message.id;
                self.reply_sender = message.source;
                if self.channel != message.source {
                    self.switch_draft(message.source);
                    if let Err(error) = self.rebuild() {
                        self.notice = Some(error.to_string());
                    }
                }
            }
        }
    }

    /// Captures ordinary channel sending with its retained composer reply field.
    fn send_payload(
        &mut self,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        kind: Kind,
        payload: &[u8],
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        let reply = if self.reply_sender == settings.peer {
            self.reply_to
        } else {
            0
        };
        self.send_payload_ref(
            settings, native, policy, profile,
            kind, payload, reply, monitor, receiver,
        )
    }

    /// Queues a complete message with an explicitly captured route and reference.
    /// One-shot commands supply a temporary terminal-settings value containing their target. Current channel selection, ordinary drafts and composer reply state remain retained by the conversation owner.
    fn send_payload_ref(
        &mut self,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        kind: Kind,
        payload: &[u8],
        reply: u32,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        if !self.can_send(monitor) {
            return Err(Error::data(
                crate::i18n::tr("gui.s.chat_queue_unavailable"),
            ));
        }
        if self.managed() && (
            settings.id != self.identity.id
                || settings.callsign.to_ascii_uppercase()
                    != self.identity.callsign.to_ascii_uppercase()
        ) {
            return Err(Error::data("active terminal source identity differs"));
        }

        let message = Message {
            local: 0,
            source: settings.id,
            destination: settings.peer,
            id: terminal::new_id(),
            reply,
            source_call: settings.callsign.to_ascii_uppercase(),
            destination_call: settings.peer_callsign.to_ascii_uppercase(),
            kind,
            payload: terminal::store::payload(payload),
            delivery: Delivery::Queued,
        };
        let wire = terminal::encode(&message)?;

        if !self.managed() {
            self.claim(settings, native, policy, profile, monitor, receiver)?;
            self.phase = Phase::Listening;
        }
        self.enqueue_message(message, wire)
    }

    fn stop_activity(&mut self) {
        if let Some(outbound) = &self.outbound {
            let local = outbound.local;
            self.delivery(local, Delivery::Interrupted);
        }
        self.restore();
    }

    /// Receiver controls shared by Dialogue and the ordinary receive panel.
    /// The composer and destination controls remain available during listening. Completing an outgoing message reopens this same addressed receiver.
    pub fn receiver_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        unavailable: bool,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) {
        frame.readout(
            "gui.s.session_stage", crate::i18n::tr(self.phase.key()),
        );
        frame.readout("gui.s.signal_input", &monitor.input_summary());

        if let Some(message) = self.history.iter().rev()
            .find(|record| record.message.delivery == Delivery::Received)
            .map(|record| &record.message)
        {
            frame.readout(
                "gui.s.dialog_last_sender",
                &crate::i18n::format("gui.f.dialog_sender", &[
                    message.source_call.clone(),
                    format!("{:08X}", message.source),
                    format!("{:08X}", message.id),
                ]),
            );
        }

        frame.begin_disabled(
            unavailable || self.managed() || self.loading
                || !monitor.exchange_ready(),
        );
        if frame.button("gui.s.dialog_receive") {
            match self.claim(settings, native, policy, profile, monitor, receiver) {
                Ok(()) => self.phase = Phase::Listening,
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();

        self.retry_control(frame, unavailable);
        frame.begin_disabled(!self.managed() || self.phase == Phase::Restoring);
        if frame.button("gui.s.dialog_stop") {
            self.stop_activity();
        }
        frame.end_disabled();
    }

    /// Ordinary text sending controls for optional addressed mode.
    /// The workspace editor supplies payload bytes. ACK matching, local storage and continuing reception use the same Dialogue owner.
    pub fn workspace_controls(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        kind: Kind,
        payload: &[u8],
        unavailable: bool,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) {
        frame.readout(
            "gui.s.session_stage", crate::i18n::tr(self.phase.key()),
        );
        if let Some(outbound) = &self.outbound {
            frame.readout(
                "gui.s.dialog_wire_progress",
                &format!("{} / {}", outbound.confirmed, outbound.wire.len()),
            );
            frame.readout("gui.s.dialog_attempts", &outbound.attempts.to_string());
        }

        frame.begin_disabled(
            unavailable || payload.is_empty() || !self.can_send(monitor),
        );
        if frame.button("gui.s.dialog_send_current") {
            if let Err(error) = self.send_payload(
                settings, native, policy, profile, kind, payload,
                monitor, receiver,
            ) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();

        let has_reply = self.selected_message().map_or(false, |message| {
            message.source != settings.id
        });
        frame.begin_disabled(
            unavailable || !has_reply
                || (self.managed() && self.phase != Phase::Listening),
        );
        if frame.button("gui.s.dialog_reply") {
            self.select_reply(settings);
        }
        frame.end_disabled();

        if self.reply_to != 0 {
            frame.readout(
                "gui.s.dialog_reply_to",
                &format!("{:08X} / {:08X}", self.reply_sender, self.reply_to),
            );
        }

        frame.begin_disabled(!self.managed() || self.phase == Phase::Restoring);
        if frame.button("gui.s.dialog_stop") {
            self.stop_activity();
        }
        frame.end_disabled();
        self.retry_control(frame, unavailable);
        frame.hint("gui.s.dialog_workspace_hint");
    }

    /// Collects known numeric identities using the latest retained callsigns.
    /// History and recent control senders supply remote entries. The current local identity supplies its own mention caption. Completion filtering applies after collection and preserves the complete known identity map for historical mention colors and tooltips.
    fn command_peers(&self, settings: &TerminalSettings) -> Vec<(u32, String)> {
        let mut peers = vec![(settings.id, settings.callsign.clone())];
        if settings.peer != 0 && settings.peer != settings.id {
            peers.push((settings.peer, settings.peer_callsign.clone()));
        }

        for record in self.history.iter().rev() {
            for (id, call) in [
                (record.message.source, &record.message.source_call),
                (record.message.destination, &record.message.destination_call),
            ] {
                if id == 0 {
                    continue;
                }
                if let Some(peer) = peers.iter_mut().find(|peer| peer.0 == id) {
                    if peer.1.is_empty() && !call.is_empty() {
                        peer.1 = call.clone();
                    }
                } else {
                    peers.push((id, call.clone()));
                }
            }
        }
        for contact in self.contacts.values() {
            if contact.id == settings.id {
                continue;
            }
            if let Some(peer) = peers.iter_mut().find(|peer| peer.0 == contact.id) {
                if peer.1.is_empty() {
                    peer.1 = contact.call.clone();
                }
            } else {
                peers.push((contact.id, contact.call.clone()));
            }
        }

        for &id in self.presence.keys() {
            if !peers.iter().any(|peer| peer.0 == id) {
                peers.push((id, String::new()));
            }
        }
        peers
    }

    fn contact_label(&self, id: u32) -> &str {
        self.contacts.get(&id).map_or("", |contact| contact.label.as_str())
    }

    fn contact_caption(&self, id: u32, call: &str) -> String {
        let label = self.contact_label(id);
        if label.is_empty() {
            nickname(id, call)
        } else if call.is_empty() {
            label.to_string()
        } else {
            format!("{} ({})", label, call)
        }
    }

    /// Resolves a numeric ID, unique callsign or unique saved contact label.
    /// Friendly labels are local navigation names. Captured outgoing callsigns come from the known terminal record associated with the selected ID.
    fn resolve_command_peer(
        &self,
        value: &str,
        settings: &TerminalSettings,
    ) -> Result<u32> {
        let mut peers = self.command_peers(settings);
        for contact in self.contacts.values() {
            if !contact.label.is_empty()
                && !peers.iter().any(|peer| {
                    peer.0 == contact.id
                        && peer.1.eq_ignore_ascii_case(&contact.label)
                })
            {
                peers.push((contact.id, contact.label.clone()));
            }
        }
        commands::peer(value, &peers)
    }

    fn contacts_changed(&mut self) {
        self.contacts_revision = self.contacts_revision.wrapping_add(1).max(1);
        self.contacts_due = Instant::now() + Duration::from_millis(300);
    }

    fn contacts_tick(&mut self) {
        if self.contacts_loading || self.contacts_pending.is_some()
            || self.contacts_revision == self.contacts_saved
            || Instant::now() < self.contacts_due
        {
            return;
        }
        let revision = self.contacts_revision;
        let entries = self.contacts.values().cloned().collect();
        match self.library.save_contacts(revision, entries) {
            Ok(()) => self.contacts_pending = Some(revision),
            Err(error) => {
                self.contacts_due = Instant::now() + Duration::from_secs(1);
                self.notice = Some(error.to_string());
            }
        }
    }

    fn fill_contact_editor(&mut self, id: u32, settings: &TerminalSettings) {
        self.contact_id_text = format!("{:08X}", id);
        if let Some(contact) = self.contacts.get(&id) {
            self.contact_call = contact.call.clone();
            self.contact_label = contact.label.clone();
        } else {
            let peers = self.command_peers(settings);
            self.contact_call = peers.iter().find(|peer| peer.0 == id)
                .map_or_else(String::new, |peer| peer.1.clone());
            self.contact_label.clear();
        }
    }

    fn save_contact(&mut self, own: u32) -> Result<()> {
        let id = u32::from_str_radix(self.contact_id_text.trim(), 16)
            .map_err(|_| Error::data(crate::i18n::tr("gui.s.chat_contact_invalid")))?;
        if id == own {
            return Err(Error::data(crate::i18n::tr("gui.s.cmd_own_peer")));
        }
        let contact = terminal::contacts::Contact {
            id,
            call: self.contact_call.trim().to_ascii_uppercase(),
            label: self.contact_label.trim().to_string(),
        };
        contact.validate()?;
        if !self.contacts.contains_key(&id)
            && self.contacts.len() >= terminal::contacts::LIMIT
        {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_contact_limit")));
        }

        self.contact_id_text = format!("{:08X}", id);
        self.contact_call = contact.call.clone();
        self.contact_label = contact.label.clone();
        self.contacts.insert(id, contact);
        self.contacts_changed();
        Ok(())
    }

    /// Declares one persistent contact editor above conversation selection.
    /// Save retains contact identity, callsign and local label. Opening a contact switches the next composer destination. Queued messages keep captured routes. Deletion removes only the selected address-book record.
    fn contact_controls(&mut self, frame: &mut Frame<'_>, settings: &mut TerminalSettings) {
        if self.contact_channel != self.channel {
            self.contact_channel = self.channel;
            self.fill_contact_editor(self.channel, settings);
        }

        let open = frame.begin_group_titled(
            "gui.s.chat_contacts", Style::column(), false,
        );
        if open {
            frame.begin_disabled(self.contacts_loading);
            let entries: Vec<_> = self.contacts.values().map(|contact| {
                (
                    contact.id,
                    format!(
                        "{} / {:08X}",
                        self.contact_caption(contact.id, &contact.call),
                        contact.id,
                    ),
                )
            }).collect();

            if !entries.is_empty() {
                let current = u32::from_str_radix(self.contact_id_text.trim(), 16).ok();
                let mut index = entries.iter().position(|entry| {
                    current == Some(entry.0)
                }).unwrap_or(0);
                let labels: Vec<_> = entries.iter().map(|entry| entry.1.as_str()).collect();
                if frame.combo("gui.s.chat_contact_selected", &mut index, &labels) {
                    self.fill_contact_editor(entries[index].0, settings);
                }
            }

            frame.text_edit("gui.s.chat_contact_id", &mut self.contact_id_text);
            frame.text_edit("gui.s.chat_contact_call", &mut self.contact_call);
            frame.text_edit("gui.s.chat_contact_label", &mut self.contact_label);
            if frame.button("gui.s.chat_contact_save") {
                match self.save_contact(settings.id) {
                    Ok(()) => {
                        self.notice = Some(
                            crate::i18n::tr("gui.s.chat_contact_saved").to_string(),
                        );
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }

            let selected = u32::from_str_radix(self.contact_id_text.trim(), 16).ok()
                .filter(|id| *id != 0 && *id != settings.id);
            frame.begin_disabled(
                selected.is_none() || self.phase == Phase::Restoring,
            );
            if frame.button("gui.s.chat_contact_open") {
                if let Some(id) = selected {
                    self.change_channel(id, settings);
                }
            }
            frame.end_disabled();

            let stored = selected.filter(|id| self.contacts.contains_key(id));
            frame.begin_disabled(stored.is_none());
            if frame.button("gui.s.chat_contact_remove") {
                if let Some(id) = stored {
                    self.contacts.remove(&id);
                    self.contact_label.clear();
                    self.contacts_changed();
                }
            }
            frame.end_disabled();
            frame.end_disabled();
            frame.hint("gui.s.chat_contact_hint");
        }
        frame.end_group();
    }

    fn history_request(&mut self, recent: bool) -> Result<()> {
        if self.loading || self.history_pending.is_some() {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_library_busy")));
        }
        let before = if recent {
            None
        } else {
            self.visible_indices().iter()
                .map(|&index| self.history[index].message.local).min()
        };
        let ticket = self.history_ticket.wrapping_add(1).max(1);
        self.library.page(ticket, self.identity.id, self.channel, before)?;
        self.history_ticket = ticket;
        self.history_pending = Some(ticket);
        Ok(())
    }

    fn search_history(&mut self, query: &str) -> Result<()> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::data(crate::i18n::tr("gui.s.cmd_find_required")));
        }
        let after = self.selected_message().filter(|message| {
            belongs_to_channel(message, self.identity.id, self.channel)
        }).map_or(0, |message| message.local);
        let ticket = self.history_ticket.wrapping_add(1).max(1);
        self.library.find(
            ticket, self.identity.id, self.channel, after, query.to_string(),
        )?;
        self.history_ticket = ticket;
        self.history_pending = Some(ticket);
        Ok(())
    }

    fn history_protected(&self, record: &Retained) -> bool {
        record.receive_progress.is_some()
            || self.outbox.contains(record.message.local)
            || self.send_checkpoints.contains_key(&record.message.local)
            || self.outbound.as_ref().is_some_and(|outbound| {
                outbound.local == record.message.local
            })
    }

    /// Integrates an archive page while retaining active and pending messages.
    /// Existing local identities keep their current controller state. Older-page admission reclaims newest unprotected entries when capacity reaches 128. Recent-page admission replaces completed working-set history and keeps pending entries. The selected page or search result remains readable.
    fn integrate_history(
        &mut self,
        entries: Vec<terminal::store::history::Entry>,
        recent: bool,
        selected: Option<u64>,
    ) -> Result<()> {
        if recent {
            let retained = std::mem::take(&mut self.history);
            self.history = retained.into_iter().filter(|record| {
                self.history_protected(record)
            }).collect();
        }

        for entry in entries {
            if self.history.iter().any(|record| {
                record.message.local == entry.message.local
                    || (record.message.source == entry.message.source
                        && record.message.id == entry.message.id)
            }) {
                continue;
            }
            self.last_local = self.last_local.max(entry.message.local);
            self.history.push(Retained {
                message: entry.message,
                at: entry.at,
                window: None,
                receive_progress: None,
            });
        }

        self.history.sort_unstable_by_key(|record| record.message.local);
        while self.history.len() > HISTORY {
            let removable = if recent {
                self.history.iter().position(|record| {
                    Some(record.message.local) != selected
                        && !self.history_protected(record)
                })
            } else {
                self.history.iter().rposition(|record| {
                    Some(record.message.local) != selected
                        && !self.history_protected(record)
                })
            }.ok_or_else(|| Error::data("archive working set has no reclaimable entry"))?;
            self.history.remove(removable);
        }

        if let Some(local) = selected {
            if let Some(index) = self.history.iter().position(|record| {
                record.message.local == local
            }) {
                self.selected = index;
            }
        } else {
            self.selected = self.selected.min(self.history.len().saturating_sub(1));
        }

        self.follow_tail = recent;
        self.rebuild()
    }

    fn library_poll(&mut self) -> Result<()> {
        use super::conversation_library::Reply;

        while let Some(reply) = self.library.poll()? {
            match reply {
                Reply::Contacts(result) => {
                    self.contacts_loading = false;
                    match result {
                        Ok(contacts) => {
                            self.contacts = contacts.into_iter()
                                .map(|contact| (contact.id, contact)).collect();
                            let id = u32::from_str_radix(
                                self.contact_id_text.trim(), 16,
                            ).unwrap_or(self.channel);
                            let settings = self.identity.clone();
                            self.fill_contact_editor(id, &settings);
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
                Reply::ContactsSaved { revision, result } => {
                    if self.contacts_pending == Some(revision) {
                        self.contacts_pending = None;
                        match result {
                            Ok(()) => self.contacts_saved = revision,
                            Err(error) => {
                                self.contacts_due = Instant::now() + Duration::from_secs(2);
                                self.notice = Some(error.to_string());
                            }
                        }
                    }
                }
                Reply::Page { ticket, own, channel, before, result } => {
                    if ticket != self.history_ticket
                        || own != self.identity.id || channel != self.channel
                    {
                        continue;
                    }
                    self.history_pending = None;
                    match result {
                        Ok(page) => {
                            self.history_more = page.more;
                            let selected = if before.is_some() {
                                page.entries.first()
                            } else {
                                page.entries.last()
                            }.map(|entry| entry.message.local);
                            let count = page.entries.len();
                            let rejected = page.rejected;
                            self.integrate_history(
                                page.entries, before.is_none(), selected,
                            )?;
                            self.notice = Some(crate::i18n::format(
                                "gui.f.chat_history_loaded",
                                &[count.to_string(), rejected.to_string()],
                            ));
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
                Reply::Found { ticket, own, channel, result } => {
                    if ticket != self.history_ticket
                        || own != self.identity.id || channel != self.channel
                    {
                        continue;
                    }
                    self.history_pending = None;
                    match result {
                        Ok(found) => {
                            if let Some(entry) = found.entry {
                                let local = entry.message.local;
                                self.integrate_history(vec![entry], false, Some(local))?;
                                self.display.selected_message = true;
                                self.notice = Some(crate::i18n::format(
                                    "gui.f.chat_history_found",
                                    &[local.to_string(), found.rejected.to_string()],
                                ));
                            } else {
                                self.notice = Some(
                                    crate::i18n::tr("gui.s.cmd_find_empty").to_string(),
                                );
                            }
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
            }
        }
        Ok(())
    }

    fn history_controls(&mut self, frame: &mut Frame<'_>) {
        frame.begin(Style::row().gap(frame.ui.m(4.0)));
        frame.begin_disabled(
            self.loading || self.history_pending.is_some() || !self.history_more,
        );
        if frame.button("gui.s.chat_history_older") {
            if let Err(error) = self.history_request(false) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();

        frame.begin_disabled(self.loading || self.history_pending.is_some());
        if frame.button("gui.s.chat_history_recent") {
            if let Err(error) = self.history_request(true) {
                self.notice = Some(error.to_string());
            }
        }
        frame.end_disabled();
        if self.history_pending.is_some() {
            frame.label_dim("gui.s.chat_history_working");
        }
        frame.end();
    }

    fn observe_peer(&mut self, source: u32) {
        if source == 0 || source == self.identity.id {
            return;
        }
        if !self.presence.contains_key(&source) && self.presence.len() >= HISTORY {
            if let Some(oldest) = self.presence.iter()
                .min_by_key(|entry| *entry.1).map(|entry| *entry.0)
            {
                self.presence.remove(&oldest);
            }
        }
        self.presence.insert(source, Instant::now());
    }

    fn peer_online(&self, id: u32) -> bool {
        if id == self.identity.id {
            return self.managed();
        }
        self.presence.get(&id).is_some_and(|last| {
            last.elapsed() < Duration::from_secs(self.display.online_seconds as u64)
        })
    }

    fn peer_details(&self, id: u32, call: &str) -> String {
        let status = crate::i18n::tr(if self.peer_online(id) {
            "gui.s.chat_peer_online"
        } else {
            "gui.s.chat_peer_offline"
        });
        let activity = if id == self.identity.id {
            crate::i18n::tr("gui.s.chat_peer_local").to_string()
        } else if let Some(last) = self.presence.get(&id) {
            crate::i18n::format("gui.f.chat_peer_seen", &[
                last.elapsed().as_secs().to_string(),
                self.display.online_seconds.to_string(),
            ])
        } else {
            crate::i18n::tr("gui.s.chat_peer_unseen").to_string()
        };

        crate::i18n::format("gui.f.chat_peer_tooltip", &[
            self.contact_caption(id, call),
            format!("{:08X}", id),
            status.to_string(),
            activity,
        ])
    }

    /// Colors only uniquely resolved known mention ranges.
    /// Each published style is nonoverlapping and aligned to complete ASCII tokens in the UTF-8 payload. Historical colors remain stable through presence expiry and completion-filter changes.
    fn mention_styles(&self, text: &str) -> Vec<TextStyle> {
        if !self.display.colors {
            return Vec::new();
        }
        let peers = self.command_peers(&self.identity);
        tags::ranges(text).into_iter().filter_map(|range| {
            tags::resolve(&text[range.clone()], &peers).map(|id| TextStyle {
                start: range.start,
                end: range.end,
                color: Some(sender_color(id)),
                italic: false,
            })
        }).collect()
    }

    fn transcript_mentions(
        &self,
        text: &mut String,
        styles: &mut Vec<TextStyle>,
        body: &str,
    ) {
        let mut position = 0usize;
        for style in self.mention_styles(body) {
            if style.start > position {
                transcript_piece(
                    text, styles, &body[position..style.start], None, false,
                );
            }
            transcript_piece(
                text, styles, &body[style.start..style.end],
                style.color, false,
            );
            position = style.end;
        }
        if position < body.len() {
            transcript_piece(text, styles, &body[position..], None, false);
        }
    }

    fn reply_command_target(&self, arguments: &str) -> Result<usize> {
        let visible = self.visible_indices();
        if arguments.is_empty() {
            return visible.into_iter().rev().find(|&index| {
                commands::reply_available(
                    &self.history[index].message, self.identity.id,
                )
            }).ok_or_else(|| Error::data(
                crate::i18n::tr("gui.s.cmd_reply_unavailable"),
            ));
        }

        let local = commands::reply_id(arguments)?;
        visible.into_iter().find(|&index| {
            let message = &self.history[index].message;
            message.local == local
                && commands::reply_available(message, self.identity.id)
        }).ok_or_else(|| Error::data(
            crate::i18n::tr("gui.s.cmd_reply_unavailable"),
        ))
    }

    fn selected_cancellable(&self) -> bool {
        let Some(message) = self.selected_message() else {
            return false;
        };
        self.outbox.contains(message.local)
            || self.outbound.as_ref().is_some_and(|outbound| {
                outbound.local == message.local
            })
            || self.recovery.as_ref().is_some_and(|recovery| {
                recovery.source == message.source && recovery.message == message.id
            })
    }

    /// Supplies current action availability to the completion tooltip.
    /// Target and payload validation occurs during execution. Presence filtering affects suggested targets; explicitly typed known IDs remain executable.
    fn command_reason(&self, command: Command) -> Option<&'static str> {
        if command == Command::Help {
            return None;
        }
        if self.loading {
            return Some("gui.s.cmd_history_loading");
        }

        match command {
            Command::To => {
                if self.phase == Phase::Restoring {
                    Some("gui.s.cmd_restoring")
                } else if self.outbox.len() >= OUTBOX_LIMIT {
                    Some("gui.s.chat_queue_full")
                } else {
                    None
                }
            }
            Command::Chat | Command::All => {
                (self.phase == Phase::Restoring).then_some("gui.s.cmd_restoring")
            }
            Command::Reply => {
                if self.phase == Phase::Restoring {
                    Some("gui.s.cmd_restoring")
                } else if self.outbox.len() >= OUTBOX_LIMIT {
                    Some("gui.s.chat_queue_full")
                } else if self.reply_command_target("").is_err() {
                    Some("gui.s.cmd_reply_unavailable")
                } else {
                    None
                }
            }
            Command::Retry => {
                let selected = self.selected_message().map(|message| message.local);
                let storage = selected.is_some_and(|local| {
                    self.outbox.storage_failed(local)
                });
                let outgoing = self.phase == Phase::Paused
                    && self.outbound.as_ref().is_some_and(|outbound| {
                        selected == Some(outbound.local)
                    });
                let restored = self.selected_checkpoint().is_some()
                    && matches!(self.phase, Phase::Idle | Phase::Listening)
                    && self.recovery.is_none();
                (!storage && !outgoing && !restored)
                    .then_some("gui.s.cmd_retry_unavailable")
            }
            Command::Recover => {
                if self.selected_missing_window().is_none() {
                    Some("gui.s.cmd_recover_unavailable")
                } else if self.recovery.as_ref().is_some_and(|recovery| !recovery.paused) {
                    Some("gui.s.chat_recovery_active")
                } else {
                    None
                }
            }
            Command::Cancel => {
                (!self.selected_cancellable()).then_some("gui.s.cmd_cancel_unavailable")
            }
            Command::Find => None,
            Command::Help => None,
        }
    }

    fn command_tip(&self, command: Command, extra: &str) -> String {
        let definition = command.definition();
        let mut text = format!(
            "{}\n{}",
            definition.syntax, crate::i18n::tr(definition.description),
        );
        if !extra.is_empty() {
            text.push('\n');
            text.push_str(extra);
        }
        if let Some(reason) = self.command_reason(command) {
            text.push('\n');
            text.push_str(crate::i18n::tr(reason));
        }
        text
    }

    /// Builds caret-addressed command and mention completion.
    /// Replacement ranges retain all surrounding payload bytes. Online-only filtering applies to terminal and mention choices. Reply choices retain complete received history entries independently of presence expiry.
    fn update_command_menu(&mut self, settings: &TerminalSettings) {
        let input = self.text.text().to_string();
        let caret = self.text.input_caret();
        let signature = format!("{}:{}", caret, input);

        if self.command_query != signature {
            self.command_query = signature.clone();
            self.command_selected = 0;
            self.command_dismissed = None;
        }
        self.command_rows.clear();
        self.command_choices.clear();

        if self.command_dismissed.as_deref() == Some(signature.as_str()) {
            return;
        }
        let Some(query) = commands::completion(&input, caret) else {
            return;
        };

        let peers = self.command_peers(settings);
        let mut suggestions = Vec::new();

        if query.mention {
            for (id, call) in &peers {
                if self.display.online_only && !self.peer_online(*id) {
                    continue;
                }
                let token = tags::spelling(*id, call, &peers);
                suggestions.push(commands::Suggestion {
                    replacement: token.clone(),
                    search: format!("{} {} {:08X}", token, self.contact_label(*id), id),
                    row: crate::gui::command_menu::Row {
                        caption: format!(
                            "{}  {}",
                            token,
                            crate::i18n::tr(if self.peer_online(*id) {
                                "gui.s.chat_peer_online"
                            } else {
                                "gui.s.chat_peer_offline"
                            }),
                        ),
                        detail: self.peer_details(*id, call),
                        enabled: true,
                    },
                });
            }
        } else {
            match query.command {
                None => {
                    for definition in &commands::DEFINITIONS {
                        suggestions.push(commands::Suggestion {
                            replacement: format!("/{}", definition.name),
                            search: definition.name.to_string(),
                            row: crate::gui::command_menu::Row {
                                caption: format!("/{}", definition.name),
                                detail: self.command_tip(definition.command, ""),
                                enabled: self.command_reason(definition.command).is_none(),
                            },
                        });
                    }
                }
                Some(command @ (Command::To | Command::Chat)) => {
                    for (id, call) in &peers {
                        if *id == settings.id
                            || (self.display.online_only && !self.peer_online(*id))
                        {
                            continue;
                        }
                        let caption = format!(
                            "{}  {:08X}  {}",
                            self.contact_caption(*id, call), id,
                            crate::i18n::tr(if self.peer_online(*id) {
                                "gui.s.chat_peer_online"
                            } else {
                                "gui.s.chat_peer_offline"
                            }),
                        );
                        let replacement = commands::target_replacement(
                            &format!("{:08X}", id), &input, query.range.end,
                            command == Command::To,
                        );
                        suggestions.push(commands::Suggestion {
                            replacement,
                            search: format!(
                                "{} {} {:08X}", call, self.contact_label(*id), id,
                            ),
                            row: crate::gui::command_menu::Row {
                                caption,
                                detail: self.command_tip(
                                    command, &self.peer_details(*id, call),
                                ),
                                enabled: self.command_reason(command).is_none(),
                            },
                        });
                    }
                }
                Some(Command::Reply) => {
                    for index in self.visible_indices().into_iter().rev() {
                        let record = &self.history[index];
                        let message = &record.message;
                        if !commands::reply_available(message, settings.id) {
                            continue;
                        }
                        let preview = if message.kind == Kind::Text {
                            String::from_utf8_lossy(&message.payload).chars()
                                .map(|ch| if ch.is_control() { ' ' } else { ch })
                                .take(40).collect::<String>()
                        } else {
                            crate::i18n::tr("gui.s.dialog_image_short").to_string()
                        };
                        let caption = format!(
                            "#{}  {}: {}",
                            message.local,
                            nickname(message.source, &message.source_call),
                            preview,
                        );
                        suggestions.push(commands::Suggestion {
                            replacement: commands::target_replacement(
                                &format!("#{}", message.local),
                                &input, query.range.end, true,
                            ),
                            search: caption.clone(),
                            row: crate::gui::command_menu::Row {
                                caption,
                                detail: self.command_tip(
                                    Command::Reply, &transcript_time(record.at),
                                ),
                                enabled: self.command_reason(Command::Reply).is_none(),
                            },
                        });
                    }
                }
                Some(Command::Help) => {
                    for definition in &commands::DEFINITIONS {
                        suggestions.push(commands::Suggestion {
                            replacement: definition.name.to_string(),
                            search: definition.name.to_string(),
                            row: crate::gui::command_menu::Row {
                                caption: definition.syntax.to_string(),
                                detail: self.command_tip(definition.command, ""),
                                enabled: true,
                            },
                        });
                    }
                }
                _ => {}
            }
        }

        let filter = query.query.strip_prefix('@').unwrap_or(query.query);
        for suggestion in commands::ranked(filter, suggestions) {
            self.command_choices.push((query.range.clone(), suggestion.replacement));
            self.command_rows.push(suggestion.row);
        }
        self.command_selected = self.command_selected
            .min(self.command_rows.len().saturating_sub(1));
    }

    fn complete_command(&mut self, action: crate::gui::command_menu::Action) -> Result<()> {
        match action {
            crate::gui::command_menu::Action::Accept(index) => {
                let (range, value) = self.command_choices.get(index)
                    .ok_or_else(|| Error::data("command completion index is invalid"))?
                    .clone();
                self.text.complete_range(range, &value)?;
            }
            crate::gui::command_menu::Action::Dismiss => {}
        }

        let signature = format!(
            "{}:{}", self.text.input_caret(), self.text.text(),
        );
        self.command_query = signature.clone();
        self.command_dismissed = Some(signature);
        self.command_rows.clear();
        self.command_choices.clear();
        Ok(())
    }

    /// Executes exact local commands against current queue and history state.
    /// To and Reply capture one outgoing message with their explicit target. Chat and All change the selected channel. Successful commands restore that channel's ordinary saved composer when command input remains visible. Errors retain complete command text for correction.
    fn execute_command(
        &mut self,
        command: Command,
        arguments: &str,
        settings: &mut TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        if let Some(reason) = self.command_reason(command) {
            return Err(Error::data(crate::i18n::tr(reason)));
        }
        if matches!(
            command,
            Command::All | Command::Retry | Command::Recover | Command::Cancel,
        ) && !arguments.trim().is_empty() {
            return Err(Error::data(crate::i18n::format(
                "gui.f.cmd_syntax",
                &[command.definition().syntax.to_string()],
            )));
        }

        match command {
            Command::To => {
                let (target, body) = commands::target_body(arguments)?;
                let peers = self.command_peers(settings);
                let peer = self.resolve_command_peer(target, settings)?;
                if peer == settings.id {
                    return Err(Error::data(crate::i18n::tr("gui.s.cmd_own_peer")));
                }

                let mut destination = settings.clone();
                destination.peer = peer;
                destination.peer_callsign = peers.iter()
                    .find(|entry| entry.0 == peer)
                    .map_or_else(String::new, |entry| entry.1.clone());
                self.send_payload_ref(
                    &destination, native, policy, profile,
                    Kind::Text, body.as_bytes(), 0, monitor, receiver,
                )?;
            }
            Command::Chat => {
                let peer = self.resolve_command_peer(arguments.trim(), settings)?;
                if peer == settings.id {
                    return Err(Error::data(crate::i18n::tr("gui.s.cmd_own_peer")));
                }
                self.change_channel(peer, settings);
            }
            Command::All => self.change_channel(0, settings),
            Command::Reply => {
                let (target, body) = commands::reply_body(arguments)?;
                let index = self.reply_command_target(target)?;
                let message = self.history[index].message.clone();
                let mut destination = settings.clone();
                destination.peer = message.source;
                destination.peer_callsign = message.source_call;

                self.send_payload_ref(
                    &destination, native, policy, profile,
                    Kind::Text, body.as_bytes(), message.id, monitor, receiver,
                )?;
            }
            Command::Retry => {
                let local = self.selected_message().unwrap().local;
                if self.outbox.storage_failed(local) {
                    self.outbox.retry_storage(local);
                    self.save(local);
                } else if self.selected_checkpoint().is_some() {
                    self.resume_checkpoint(
                        settings, native, policy, profile, monitor, receiver,
                    )?;
                } else {
                    self.retry_window()?;
                }
            }
            Command::Recover => self.request_missing()?,
            Command::Cancel => {
                let message = self.selected_message().unwrap().clone();
                if self.outbox.remove(message.local).is_some() {
                    self.delivery(message.local, Delivery::Interrupted);
                } else if self.outbound.as_ref().is_some_and(|outbound| {
                    outbound.local == message.local
                }) {
                    self.stop_activity();
                } else {
                    self.recovery = None;
                }
            }
            Command::Find => {
                self.search_history(arguments)?;
                settings.chat.selected_message = true;
                self.display = settings.chat;
            }
            Command::Help => {
                let arguments = arguments.trim();
                self.help_target = if arguments.is_empty() {
                    None
                } else {
                    Some(commands::name(arguments).ok_or_else(|| {
                        Error::data(crate::i18n::format(
                            "gui.f.cmd_unknown", &[arguments.to_string()],
                        ))
                    })?)
                };
                self.help_open = true;
            }
        }

        if commands::is_command(self.text.text()) {
            let draft = self.drafts.get(&self.channel).cloned().unwrap_or_default();
            self.text.set_input(&draft)?;
        }
        self.command_rows.clear();
        self.command_choices.clear();
        self.command_query.clear();
        self.command_dismissed = None;
        self.notice = Some(crate::i18n::format(
            "gui.f.cmd_completed",
            &[format!("/{}", command.definition().name)],
        ));
        Ok(())
    }

    fn selected_message(&self) -> Option<&Message> {
        self.history.get(self.selected).map(|record| &record.message)
    }

    /// Declares conversation navigation, transcript and a retained composer.
    /// Source identity stays fixed throughout active terminal ownership. Conversation selection changes the next destination while listening. Message transport fields are displayed in the selected-record details.
    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut TerminalSettings,
        native: &AudioSettings,
        policy: LinkSettings,
        profile: ChordProfile,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        file_busy: bool,
        owner: *mut c_void,
    ) {
        if !self.managed() {
            self.identity = settings.clone();
        }

        let gap = frame.ui.m(8.0);
        let can_select = !self.loading && self.phase != Phase::Restoring;
        let can_send = !file_busy && self.can_send(monitor);
        let gap_small = frame.ui.m(4.0);

        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.dialog_conversations",
            Style::column().width_px(frame.ui.m(285.0)).shrink(0.0),
        );
        frame.begin_scroll(
            "dialog.channels",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(285.0);

        frame.readout(
            "gui.s.dialog_own_call",
            &nickname(settings.id, &settings.callsign),
        );

        let previous_peer = settings.peer;
        self.identity_controls(frame, settings, self.loading, false);
        if can_select && settings.peer != previous_peer {
            self.change_channel(settings.peer, settings);
        }

        self.contact_controls(frame, settings);

        let mut peers = vec![(0u32, crate::i18n::tr("gui.s.dialog_channel_all").to_string())];
        if settings.peer != 0 {
            peers.push((
                settings.peer,
                nickname(settings.peer, &settings.peer_callsign),
            ));
        }
        if self.channel != 0 && !peers.iter().any(|peer| peer.0 == self.channel) {
            peers.push((self.channel, format!("{:08X}", self.channel)));
        }
        for record in &self.history {
            let message = &record.message;
            let peer = if message.destination == 0 && message.source != self.identity.id {
                message.source
            } else {
                remote_terminal(message, self.identity.id)
            };
            if peer == 0 || peers.iter().any(|entry| entry.0 == peer) {
                continue;
            }
            let call = if message.source == peer {
                &message.source_call
            } else {
                &message.destination_call
            };
            peers.push((peer, nickname(peer, call)));
        }

        for contact in self.contacts.values() {
            if contact.id != self.identity.id
                && !peers.iter().any(|peer| peer.0 == contact.id)
            {
                peers.push((
                    contact.id,
                    self.contact_caption(contact.id, &contact.call),
                ));
            }
        }
        for peer in &mut peers {
            if let Some(contact) = self.contacts.get(&peer.0) {
                if !contact.label.is_empty() {
                    peer.1 = self.contact_caption(contact.id, &contact.call);
                }
            }
        }

        let mut channel_index = peers.iter()
            .position(|peer| peer.0 == self.channel).unwrap_or(0);
        let labels: Vec<&str> = peers.iter().map(|peer| peer.1.as_str()).collect();
        frame.begin_disabled(!can_select || self.loading);
        if frame.combo(
            "gui.s.dialog_channel", &mut channel_index, &labels,
        ) {
            self.change_channel(peers[channel_index].0, settings);
        }
        frame.end_disabled();

        frame.readout(
            "gui.s.dialog_encoder",
            crate::i18n::tr(self.encoder_stage()),
        );
        frame.readout(
            "gui.s.dialog_decoder",
            crate::i18n::tr(self.decoder_stage()),
        );
        if let Some(report) = &self.decoder_report {
            frame.readout(
                "gui.s.dialog_decoder_accepted",
                &report.accepted.to_string(),
            );
            frame.readout(
                "gui.s.dialog_decoder_rejected_count",
                &report.rejected.to_string(),
            );
            frame.readout(
                "gui.s.dialog_decoder_work",
                &format!("{:.2}", report.work_ms),
            );
            if let (Some(confidence), Some(progress)) =
                (report.confidence, report.progress)
            {
                frame.readout(
                    "gui.s.dialog_decoder_lock",
                    &crate::i18n::format("gui.f.dialog_decoder_lock", &[
                        format!("{:.0}", confidence * 100.0),
                        format!("{:.0}", progress * 100.0),
                    ]),
                );
            }
        }

        frame.begin_disabled(
            self.managed() || self.loading || file_busy || !monitor.exchange_ready(),
        );
        if frame.button("gui.s.dialog_receive") {
            match self.claim(settings, native, policy, profile, monitor, receiver) {
                Ok(()) => self.phase = Phase::Listening,
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();

        frame.begin_disabled(!self.managed() || self.phase == Phase::Restoring);
        if frame.button("gui.s.dialog_stop") {
            self.stop_activity();
        }
        frame.end_disabled();

        self.retry_control(frame, file_busy);
        if let Some(outbound) = &self.outbound {
            frame.readout(
                "gui.s.dialog_wire_progress",
                &format!("{} / {}", outbound.confirmed, outbound.wire.len()),
            );
            frame.readout("gui.s.dialog_attempts", &outbound.attempts.to_string());
        }
        if let Some(deadline) = self.deadline {
            frame.readout(
                "gui.s.session_remaining",
                &crate::i18n::format("gui.f.session_seconds", &[
                    format!(
                        "{:.1}",
                        deadline.saturating_duration_since(Instant::now()).as_secs_f64(),
                    ),
                ]),
            );
        }

        frame.separator();
        let visible = self.visible_indices();
        if !visible.is_empty() {
            let mut selected_index = visible.iter()
                .position(|index| *index == self.selected)
                .unwrap_or(visible.len() - 1);
            self.selected = visible[selected_index];

            let previews: Vec<String> = visible.iter().map(|&index| {
                let message = &self.history[index].message;
                let preview = if message.kind == Kind::Text {
                    String::from_utf8_lossy(&message.payload).chars()
                        .map(|ch| if ch.is_control() { ' ' } else { ch })
                        .take(32).collect::<String>()
                } else {
                    crate::i18n::tr("gui.s.dialog_image_short").to_string()
                };
                format!(
                    "{}: {}", nickname(message.source, &message.source_call), preview,
                )
            }).collect();
            let labels: Vec<&str> = previews.iter().map(String::as_str).collect();

            if frame.combo(
                "gui.s.dialog_selected", &mut selected_index, &labels,
            ) {
                self.selected = visible[selected_index];
                if let Err(error) = self.refresh_selected() {
                    self.notice = Some(error.to_string());
                }
            }

            let selected = self.selected_message().cloned();
            frame.begin_disabled(!can_select);
            // This row has only two short actions. Recovery occupies its own row because wrapped rows have no intrinsic height.
            frame.begin(Style::row().gap(gap_small));

            let reply_available = selected.as_ref().map_or(false, |message| {
                message.source != settings.id
            });
            frame.begin_disabled(!reply_available);
            if frame.button("gui.s.dialog_reply") {
                self.select_reply(settings);
            }
            frame.end_disabled();

            let repeated = selected.as_ref().filter(|message| {
                message.source == settings.id
            }).cloned();
            frame.begin_disabled(
                repeated.is_none() || !can_send
                    || !matches!(self.phase, Phase::Idle | Phase::Listening),
            );
            if frame.button("gui.s.dialog_repeat") {
                if let Some(message) = repeated {
                    match terminal::encode(&message) {
                        Ok(wire) => {
                            match self.claim(settings, native, policy, profile, monitor, receiver) {
                                Ok(()) => {
                                    self.phase = Phase::Listening;
                                    if let Err(error) = self.enqueue_message(message, wire) {
                                        self.notice = Some(error.to_string());
                                    }
                                }
                                Err(error) => self.notice = Some(error.to_string()),
                            }
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    }
                }
            }
            frame.end_disabled();
            frame.end();
            frame.end_disabled();

            // Recovery and display preferences are independent column children. Details occupy their own rectangles.
            self.recovery_controls(frame, file_busy);
            self.checkpoint_controls(
                frame, settings, native, policy, profile,
                monitor, receiver, file_busy,
            );
            self.outbox_controls(frame, file_busy);

            if let Some(message) = selected.as_ref().filter(|message| {
                message.source != settings.id
            }) {
                let source = message.source;
                frame.begin_disabled(!can_select);
                if frame.button("gui.s.chat_open_direct") {
                    self.change_channel(source, settings);
                    self.reply_to = 0;
                    self.reply_sender = 0;
                }
                frame.end_disabled();
            }

            self.display_controls(frame, &mut settings.chat);

            let details = frame.begin_group_titled(
                "gui.s.dialog_details", Style::column(), false,
            );
            if details {
                if let Some(message) = selected {
                    for (key, value) in [
                        ("gui.s.dialog_local_id", format!("{:016X}", message.local)),
                        ("gui.s.dialog_own_id", format!("{:08X}", message.source)),
                        ("gui.s.dialog_peer_id", format!("{:08X}", message.destination)),
                        ("gui.s.dialog_message_id", format!("{:08X}", message.id)),
                        ("gui.s.dialog_delivery", crate::i18n::tr(message.delivery.key()).to_string()),
                    ] {
                        frame.readout(key, &value);
                    }
                    if let Some((received, total, payload)) =
                        self.history[self.selected].receive_progress
                    {
                        frame.readout(
                            "gui.s.dialog_received_data",
                            &crate::i18n::format("gui.f.dialog_live_progress", &[
                                received.to_string(),
                                total.map_or_else(|| "?".to_string(), |total| total.to_string()),
                                payload.to_string(),
                            ]),
                        );
                    }
                    if let Some(window) = self.history[self.selected].window {
                        frame.label("gui.s.dialog_window_blocks");
                        // Hint layout declares every resulting text row. The complete evidence remains visible in a narrow panel.
                        frame.hint(&window.description());
                    }
                    if message.reply != 0 {
                        frame.readout(
                            "gui.s.dialog_reply_to", &format!("{:08X}", message.reply),
                        );
                    }
                }
                frame.readout("gui.s.dialog_profile", crate::i18n::tr(match profile {
                    ChordProfile::Robust => "enum.robust",
                    ChordProfile::Normal => "enum.normal",
                    ChordProfile::Fast => "enum.fast",
                }));
                frame.readout(
                    "gui.s.signal_drops",
                    &crate::i18n::format("gui.f.session_audio_counters", &[
                        self.gaps.to_string(), self.queue_drops.to_string(),
                    ]),
                );
            }
            frame.end_group();
        } else {
            frame.label_dim("gui.s.dialog_empty_channel");
            self.outbox_controls(frame, file_busy);
            self.display_controls(frame, &mut settings.chat);
        }

        frame.end_scroll();
        frame.end_panel();

        frame.begin(Style::column().grow(1.0).shrink(1.0).gap(gap));
        frame.begin_panel(
            "gui.s.dialog_history",
            Style::column().grow(1.0).shrink(1.0).min_h(frame.ui.m(120.0)),
        );
        // Hints wrap against the field width. This column spans the window minus the 285-unit navigation panel, the outer padding and one gap, in logical units.
        frame.ui.set_panel_width(
            (frame.ui.viewport().w / frame.ui.scale() - 285.0 - 24.0).max(120.0),
        );
        // Inner padding comes from this container.
        frame.begin(Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap));
        frame.begin(Style::row().gap(gap));
        let channel_name = if self.channel == 0 {
            crate::i18n::tr("gui.s.dialog_channel_all").to_string()
        } else {
            peers.iter().find(|peer| peer.0 == self.channel)
                .map(|peer| peer.1.clone())
                .unwrap_or_else(|| format!("{:08X}", self.channel))
        };
        frame.label(&channel_name);
        frame.spacer(1.0);
        if frame.checkbox(
            "gui.s.chat_selected_message", &mut settings.chat.selected_message,
        ) {
            self.display = settings.chat;
        }
        if frame.checkbox("gui.s.dialog_follow", &mut self.follow_tail) {
            self.document.set_follow_tail(self.follow_tail);
        }
        frame.end();
        if self.channel == 0 {
            frame.hint("gui.s.chat_broadcast_hint");
        }

        self.history_controls(frame);
        self.document.set_follow_tail(self.follow_tail);
        self.document_widget = frame.text_area(
            "dialog.history", &mut self.document,
            Style::column().grow(1.0).shrink(1.0), owner,
        );
        frame.end();
        frame.end_panel();

        self.help_widget = 0;
        if self.help_open {
            let text = commands::help(self.help_target);
            if self.help_document.text() != text {
                if let Err(error) = self.help_document.publish_text(&text) {
                    self.notice = Some(error.to_string());
                }
            }

            frame.begin_panel(
                "gui.s.cmd_help_panel",
                Style::column().height_px(frame.ui.m(160.0)).shrink(1.0),
            );
            frame.begin(Style::row().gap(gap_small));
            frame.label_dim("gui.s.cmd_completion_hint");
            frame.spacer(1.0);
            if frame.button_flat("gui.s.cmd_close_help") {
                self.help_open = false;
            }
            frame.end();
            self.help_widget = frame.text_area(
                "dialog.command.help", &mut self.help_document,
                Style::column().grow(1.0).shrink(1.0), owner,
            );
            frame.end_panel();
        }

        self.selected_widget = 0;
        if self.display.selected_message
            && self.selected_message().is_some_and(|message| {
                belongs_to_channel(message, self.identity.id, self.channel)
                    && message.kind == Kind::Text
            })
        {
            frame.begin_panel(
                "gui.s.chat_complete_selected",
                Style::column().height_px(frame.ui.m(190.0)).shrink(1.0),
            );
            self.selected_widget = frame.text_area(
                "dialog.selected.complete", &mut self.selected_document,
                Style::column().grow(1.0).shrink(1.0), owner,
            );
            frame.end_panel();
        }

        frame.begin_panel(
            "gui.s.dialog_message",
            Style::column().height_px(frame.ui.m(155.0)).shrink(0.0),
        );
        if self.reply_to != 0 {
            frame.begin(Style::row().gap(gap_small));
            let reply_nick = self.history.iter().find(|record| {
                record.message.source == self.reply_sender
                    && record.message.id == self.reply_to
            }).map(|record| nickname(
                record.message.source, &record.message.source_call,
            )).unwrap_or_else(|| format!("{:08X}", self.reply_sender));
            frame.label_dim(&crate::i18n::format(
                "gui.f.dialog_reply_short", &[reply_nick],
            ));
            if frame.button_flat("gui.s.dialog_clear_reply") {
                self.reply_to = 0;
                self.reply_sender = 0;
            }
            frame.end();
        }

        frame.begin_disabled(self.loading || file_busy);
        self.update_command_menu(settings);
        if let Some(action) = frame.command_menu_input(
            self.text_widget, &self.command_rows, &mut self.command_selected,
        ) {
            if let Err(error) = self.complete_command(action) {
                self.notice = Some(error.to_string());
            }
        }

        self.text_widget = frame.text_area(
            "dialog.message", &mut self.text,
            Style::column().grow(1.0).shrink(1.0), owner,
        );
        let enter = self.text.take_submit();
        self.update_command_menu(settings);
        let styles = self.mention_styles(self.text.text());
        if let Err(error) = self.text.set_styles(styles) {
            self.notice = Some(error.to_string());
        }
        let command_mode = commands::is_command(self.text.text());

        frame.begin(Style::row().gap(gap_small).wrap());
        frame.begin_disabled(
            self.text.text().is_empty() || (!command_mode && !can_send),
        );
        let send_text = frame.button(if command_mode {
            "gui.s.cmd_run"
        } else if settings.peer == 0 {
            "gui.s.chat_queue_broadcast"
        } else {
            "gui.s.chat_queue_direct"
        });
        frame.end_disabled();

        frame.spacer(1.0);
        if !self.outbox.is_empty() {
            frame.label_dim(&crate::i18n::format("gui.f.chat_queue_count", &[
                self.outbox.len().to_string(),
            ]));
        }
        frame.label_dim("gui.s.dialog_enter_hint");
        frame.end();
        frame.end_disabled();
        frame.end_panel();
        frame.end();
        frame.end();

        if send_text || (enter && !self.text.text().is_empty()) {
            let input = self.text.text().to_string();

                match commands::parse(&input) {
                    Ok(commands::Parsed::Command { command, arguments }) => {
                        self.command_dismissed = Some(input.clone());
                        if let Err(error) = self.execute_command(
                            command, arguments, settings,
                            native, policy, profile, monitor, receiver,
                        ) {
                            self.notice = Some(error.to_string());
                        }
                    }
                    Ok(commands::Parsed::Text(text)) => {
                        if !self.can_send(monitor) || file_busy {
                            self.notice = Some(
                                crate::i18n::tr("gui.s.dialog_wait_turn").to_string(),
                            );
                        } else {
                            match self.send_payload(
                                settings, native, policy, profile,
                                Kind::Text, text.as_bytes(), monitor, receiver,
                            ) {
                                Ok(()) => {
                                    self.text.set_input("")
                                        .expect("empty composer input fits its byte limit");
                                }
                                Err(error) => self.notice = Some(error.to_string()),
                            }
                        }
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
        }

        if let Some(error) = self.text.take_error() {
            self.notice = Some(error);
        }
    }

    pub fn draw_commands(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        if !self.command_rows.is_empty() && ui.widget_focused(self.text_widget) {
            crate::gui::command_menu::draw(
                ui, fonts, list, self.text_widget,
                &self.command_rows, self.command_selected,
            );
            return;
        }

        for (editor, widget) in [
            (&self.text, self.text_widget),
            (&self.document, self.document_widget),
            (&self.selected_document, self.selected_widget),
        ] {
            let Some(offset) = editor.hovered_byte(ui, fonts, widget) else {
                continue;
            };
            let Some(range) = tags::at(editor.text(), offset) else {
                continue;
            };
            let peers = self.command_peers(&self.identity);
            let Some(id) = tags::resolve(&editor.text()[range], &peers) else {
                continue;
            };
            let call = peers.iter().find(|entry| entry.0 == id)
                .map_or("", |entry| entry.1.as_str());
            crate::gui::command_menu::draw_known_tooltip(
                ui, fonts, list, widget, &self.peer_details(id, call),
            );
            return;
        }
    }

    pub fn draw(&self, ui: &Ui, fonts: &mut FontSystem, list: &mut DrawList) {
        for (editor, widget) in [
            (&self.document, self.document_widget),
            (&self.selected_document, self.selected_widget),
            (&self.help_document, self.help_widget),
            (&self.text, self.text_widget),
        ] {
            editor.draw(
                ui, fonts, list,
                ui.widget_rect(widget), ui.widget_focused(widget),
                ui.text_px(), ui.frame_time(),
            );
        }
    }
}