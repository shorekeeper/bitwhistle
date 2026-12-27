use crate::{
    chord::{
        self, ChordProfile, CodeBlockDecoder, CodeBlockEvent,
        CodeBlockStatus, RS_DATA_BYTES,
    },
    protocol::{self, FrameKind},
    radio,
};
use std::{
    collections::HashMap,
    fmt, str,
    sync::{
        atomic::{AtomicU16, AtomicU32, Ordering},
        Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};

pub const WINDOW_BLOCKS: usize = 8;
pub const DATA_BYTES: usize = 15;
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

const HEADER_BLOCK: u8 = 0xd0;
const DATA_BLOCK: u8 = 0xd1;
const ACK_BLOCK: u8 = 0xa0;
const REPEAT_BLOCK: u8 = 0xa1;
const BLOCK_BODY_BYTES: usize = RS_DATA_BYTES - 2;
const SESSION_TTL: Duration = Duration::from_secs(300);
const MAX_RECEIVERS: usize = 8;
const MAX_OUTBOUND: usize = 8;
const MAX_INBOUND: usize = 16;

static NEXT_SESSION: AtomicU16 = AtomicU16::new(1);
static NEXT_MESSAGE: AtomicU32 = AtomicU32::new(1);
static NEXT_RECEIVER: AtomicU32 = AtomicU32::new(1);
static OUTBOUND: OnceLock<Mutex<OutboundHub>> = OnceLock::new();
static INBOUND: OnceLock<Mutex<InboundHub>> = OnceLock::new();
static RECEIVERS: OnceLock<Mutex<ReceiverHub>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BurstKind {
    Data,
    Ack,
    Repeat,
    Unknown,
}

impl BurstKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Ack => "ack",
            Self::Repeat => "repeat",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Burst {
    pub kind: BurstKind,
    pub profile: ChordProfile,
    pub session_id: u16,
    pub base: u16,
    pub span: u8,
    pub mask: u8,
    pub blocks: Vec<[u8; RS_DATA_BYTES]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AckInfo {
    pub session_id: u16,
    pub base: u16,
    pub span: u8,
    pub mask: u8,
    pub complete: bool,
}

#[derive(Debug)]
pub enum SendStep {
    Burst(Burst),
    Complete,
    Ignored,
}

#[derive(Debug)]
pub enum ReceiveState {
    Listening {
        buffered_ms: u64,
    },
    Synchronized {
        profile: ChordProfile,
        confidence: f32,
        progress: f32,
    },
    Update(ReceiveReport),
}

#[derive(Debug)]
pub struct ReceiveReport {
    pub kind: BurstKind,
    pub profile: ChordProfile,
    pub session_id: u16,
    pub base: u16,
    pub span: u8,
    pub mask: u8,
    pub message_complete: bool,
    pub burst_complete: bool,
    pub accepted_blocks: usize,
    pub rejected_blocks: usize,
    pub visible_text: String,
    /// Snapshot after physical decoding and before receiver-session removal. Empty for a physical decoder without additional live diagnostics.
    pub physical_detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    following: u8,
    session_id: u16,
    base: u16,
    span: u8,
    sent_mask: u8,
    total_blocks: u16,
    total_len: u32,
    message_id: u32,
    kind: FrameKind,
    profile: ChordProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Data {
    session_id: u16,
    sequence: u16,
    payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedBlock {
    Header(Header),
    Data,
    Ack(AckInfo),
    Repeat,
}

#[derive(Debug)]
pub enum StreamError {
    PayloadTooLarge { length: usize, maximum: usize },
    InvalidText,
    InvalidBlock,
    InvalidWindow,
    UnsupportedKind,
    UnknownSession,
    SessionLimit,
    AckMismatch,
    ReceiverNotFound,
    ReceiverChunk,
    Chord(chord::ChordError),
}

impl fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { length, maximum } => {
                write!(formatter, "message length {length} exceeds {maximum}")
            }
            Self::InvalidText => write!(formatter, "message is not valid UTF-8"),
            Self::InvalidBlock => write!(formatter, "invalid stream code block"),
            Self::InvalidWindow => write!(formatter, "invalid stream window"),
            Self::UnsupportedKind => write!(formatter, "unsupported stream kind"),
            Self::UnknownSession => write!(formatter, "stream session was not found"),
            Self::SessionLimit => write!(formatter, "stream session limit reached"),
            Self::AckMismatch => write!(formatter, "ACK does not match the active window"),
            Self::ReceiverNotFound => write!(formatter, "stream receiver was not found"),
            Self::ReceiverChunk => write!(formatter, "invalid stream PCM chunk"),
            Self::Chord(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for StreamError {}

impl From<chord::ChordError> for StreamError {
    fn from(error: chord::ChordError) -> Self {
        Self::Chord(error)
    }
}

struct OutboundSession {
    profile: ChordProfile,
    kind: FrameKind,
    message_id: u32,
    total_len: usize,
    parts: Vec<Vec<u8>>,
    acknowledged: Vec<bool>,
    base: usize,
    touched: Instant,
}

#[derive(Default)]
struct OutboundHub {
    sessions: HashMap<u16, OutboundSession>,
    completed: HashMap<u16, Instant>,
}

struct Assembly {
    kind: FrameKind,
    message_id: u32,
    total_len: usize,
    parts: Vec<Option<Vec<u8>>>,
    touched: Instant,
}

#[derive(Default)]
struct InboundHub {
    assemblies: HashMap<u16, Assembly>,
}

enum PhysicalDecoder {
    Acoustic(CodeBlockDecoder),
    Radio(radio::CodeBlockDecoder),
}

struct ReceiverSession {
    decoder: PhysicalDecoder,
    header: Option<Header>,
    ack: Option<AckInfo>,
    repeat_requested: bool,
    touched: Instant,
}

#[derive(Default)]
struct ReceiverHub {
    sessions: HashMap<u32, ReceiverSession>,
}

pub fn start_send(
    kind: FrameKind,
    payload: &[u8],
    profile: ChordProfile,
) -> Result<Burst, StreamError> {
    if !matches!(kind, FrameKind::Text | FrameKind::Command) {
        return Err(StreamError::UnsupportedKind);
    }
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(StreamError::PayloadTooLarge {
            length: payload.len(),
            maximum: MAX_MESSAGE_BYTES,
        });
    }
    if str::from_utf8(payload).is_err() {
        return Err(StreamError::InvalidText);
    }

    let mut parts: Vec<Vec<u8>> =
        payload.chunks(DATA_BYTES).map(<[u8]>::to_vec).collect();

    if parts.is_empty() {
        parts.push(Vec::new());
    }
    if parts.len() > u16::MAX as usize {
        return Err(StreamError::PayloadTooLarge {
            length: payload.len(),
            maximum: MAX_MESSAGE_BYTES,
        });
    }

    let session_id = next_session_id();
    let message_id = next_message_id();
    let mut hub = outbound_hub();
    remove_outbound_expired(&mut hub);

    if hub.sessions.len() >= MAX_OUTBOUND {
        return Err(StreamError::SessionLimit);
    }

    hub.sessions.insert(session_id, OutboundSession {
        profile,
        kind,
        message_id,
        total_len: payload.len(),
        acknowledged: vec![false; parts.len()],
        parts,
        base: 0,
        touched: Instant::now(),
    });

    build_current_burst(session_id, hub.sessions
        .get(&session_id)
        .expect("inserted session"))
}

pub fn apply_ack(ack: AckInfo) -> Result<SendStep, StreamError> {
    let mut hub = outbound_hub();
    remove_outbound_expired(&mut hub);

    if !hub.sessions.contains_key(&ack.session_id) {
        return if hub.completed.contains_key(&ack.session_id) {
            Ok(SendStep::Complete)
        } else {
            Err(StreamError::UnknownSession)
        };
    }

    let session = hub.sessions
        .get_mut(&ack.session_id)
        .expect("checked session");

    let span = session.parts.len()
        .saturating_sub(session.base)
        .min(WINDOW_BLOCKS);

    if (ack.base as usize) < session.base {
        return Ok(SendStep::Ignored);
    }

    if ack.base as usize != session.base
        || ack.span as usize != span
    {
        return Err(StreamError::AckMismatch);
    }

    let valid_mask = window_mask(span);

    for offset in 0..span {
        if ack.mask & (1 << offset) != 0 {
            session.acknowledged[session.base + offset] = true;
        }
    }

    while session.base < session.parts.len() {
        let next_span = session.parts.len()
            .saturating_sub(session.base)
            .min(WINDOW_BLOCKS);
        let complete = (0..next_span)
            .all(|offset| session.acknowledged[session.base + offset]);

        if !complete {
            break;
        }
        session.base += next_span;
    }

    if session.base >= session.parts.len() {
        hub.sessions.remove(&ack.session_id);
        hub.completed.insert(ack.session_id, Instant::now());
        return Ok(SendStep::Complete);
    }

    session.touched = Instant::now();
    let burst = build_current_burst(ack.session_id, session)?;

    if burst.mask & valid_mask == 0 {
        return Err(StreamError::InvalidWindow);
    }

    Ok(SendStep::Burst(burst))
}

pub fn repeat_send(session_id: u16) -> Result<Burst, StreamError> {
    let mut hub = outbound_hub();
    remove_outbound_expired(&mut hub);

    let session = hub.sessions.get_mut(&session_id)
        .ok_or(StreamError::UnknownSession)?;
    session.touched = Instant::now();
    build_current_burst(session_id, session)
}

pub fn close_send(session_id: u16) -> bool {
    let mut hub = outbound_hub();
    let active = hub.sessions.remove(&session_id).is_some();
    let completed = hub.completed.remove(&session_id).is_some();
    active || completed
}

pub fn make_ack_burst(
    ack: AckInfo,
    profile: ChordProfile,
) -> Result<Burst, StreamError> {
    let block = make_ack_block(ack);

    Ok(Burst {
        kind: BurstKind::Ack,
        profile,
        session_id: ack.session_id,
        base: ack.base,
        span: ack.span,
        mask: ack.mask,
        blocks: vec![block],
    })
}

pub fn make_repeat_burst(
    profile: ChordProfile,
) -> Result<Burst, StreamError> {
    Ok(Burst {
        kind: BurstKind::Repeat,
        profile,
        session_id: 0,
        base: 0,
        span: 0,
        mask: 0,
        blocks: vec![make_repeat_block()],
    })
}

pub fn receiver_start(sample_rate: u32) -> Result<u32, StreamError> {
    let decoder = CodeBlockDecoder::new(sample_rate)?;
    insert_receiver(
        sample_rate,
        PhysicalDecoder::Acoustic(decoder),
    )
}

pub fn receiver_start_radio(
    sample_rate: u32,
) -> Result<u32, StreamError> {
    let decoder = radio::CodeBlockDecoder::new(sample_rate)?;
    insert_receiver(
        sample_rate,
        PhysicalDecoder::Radio(decoder),
    )
}

fn insert_receiver(
    _sample_rate: u32,
    decoder: PhysicalDecoder,
) -> Result<u32, StreamError> {
    let mut hub = receiver_hub();
    remove_receiver_expired(&mut hub);

    if hub.sessions.len() >= MAX_RECEIVERS {
        return Err(StreamError::SessionLimit);
    }

    let id = next_receiver_id();
    hub.sessions.insert(id, ReceiverSession {
        decoder,
        header: None,
        ack: None,
        repeat_requested: false,
        touched: Instant::now(),
    });
    Ok(id)
}

pub fn receiver_push(
    id: u32,
    samples: &[i16],
) -> Result<ReceiveState, StreamError> {
    if samples.is_empty() {
        return Err(StreamError::ReceiverChunk);
    }

    let mut receivers = receiver_hub();
    remove_receiver_expired(&mut receivers);

    let (state, remove) = {
        let session = receivers.sessions.get_mut(&id)
            .ok_or(StreamError::ReceiverNotFound)?;
        session.touched = Instant::now();

        let decoder_state = match &mut session.decoder {
            PhysicalDecoder::Acoustic(decoder) => {
                decoder.push(samples)?
            }
            PhysicalDecoder::Radio(decoder) => {
                decoder.push(samples)?
            }
        };

        match decoder_state {
            CodeBlockStatus::Listening { buffered_ms } => (
                ReceiveState::Listening { buffered_ms },
                false,
            ),
            CodeBlockStatus::Synchronized {
                profile,
                confidence,
                progress,
            } => (
                ReceiveState::Synchronized {
                    profile,
                    confidence,
                    progress,
                },
                false,
            ),
            CodeBlockStatus::Events {
                profile,
                events,
                burst_complete,
            } => {
                let physical_detail = match &session.decoder {
                    PhysicalDecoder::Radio(decoder) => decoder.search_summary(),
                    PhysicalDecoder::Acoustic(_) => String::new(),
                };
                let mut accepted = 0;
                let mut rejected = 0;

                for event in events {
                    match event {
                        CodeBlockEvent::Accepted { data, .. } => {
                            match parse_block(&data) {
                                Ok(ParsedBlock::Header(header)) => {
                                    if ensure_assembly(header).is_ok() {
                                        session.header = Some(header);
                                        accepted += 1;
                                    } else {
                                        rejected += 1;
                                    }
                                }
                                Ok(ParsedBlock::Data) => {
                                    let parsed = parse_data_block(&data);

                                    match (session.header, parsed) {
                                        (Some(header), Ok(block))
                                            if header.session_id
                                                == block.session_id =>
                                        {
                                            if insert_data(header, block)
                                                .is_ok()
                                            {
                                                accepted += 1;
                                            } else {
                                                rejected += 1;
                                            }
                                        }
                                        _ => rejected += 1,
                                    }
                                }
                                Ok(ParsedBlock::Ack(ack)) => {
                                    session.ack = Some(ack);
                                    accepted += 1;
                                }
                                Ok(ParsedBlock::Repeat) => {
                                    session.repeat_requested = true;
                                    accepted += 1;
                                }
                                Err(_) => rejected += 1,
                            }
                        }
                        CodeBlockEvent::Rejected { .. } => {
                            rejected += 1;
                        }
                    }
                }

                let report = if let Some(ack) = session.ack {
                    ReceiveReport {
                        kind: BurstKind::Ack,
                        profile,
                        session_id: ack.session_id,
                        base: ack.base,
                        span: ack.span,
                        mask: ack.mask,
                        message_complete: ack.complete,
                        burst_complete,
                        accepted_blocks: accepted,
                        rejected_blocks: rejected,
                        visible_text: String::new(),
                        physical_detail: physical_detail.clone(),
                    }
                } else if session.repeat_requested {
                    ReceiveReport {
                        kind: BurstKind::Repeat,
                        profile,
                        session_id: 0,
                        base: 0,
                        span: 0,
                        mask: 0,
                        message_complete: false,
                        burst_complete,
                        accepted_blocks: accepted,
                        rejected_blocks: rejected,
                        visible_text: String::new(),
                        physical_detail: physical_detail.clone(),
                    }
                } else if let Some(header) = session.header {
                    let view = assembly_view(header)?;
                    ReceiveReport {
                        kind: BurstKind::Data,
                        profile,
                        session_id: header.session_id,
                        base: header.base,
                        span: header.span,
                        mask: view.mask,
                        message_complete: view.complete,
                        burst_complete,
                        accepted_blocks: accepted,
                        rejected_blocks: rejected,
                        visible_text: view.visible_text,
                        physical_detail: physical_detail.clone(),
                    }
                } else {
                    ReceiveReport {
                        kind: BurstKind::Unknown,
                        profile,
                        session_id: 0,
                        base: 0,
                        span: 0,
                        mask: 0,
                        message_complete: false,
                        burst_complete,
                        accepted_blocks: accepted,
                        rejected_blocks: rejected,
                        visible_text: String::new(),
                        physical_detail: physical_detail.clone(),
                    }
                };

                (ReceiveState::Update(report), burst_complete)
            }
        }
    };

    if remove {
        receivers.sessions.remove(&id);
    }

    Ok(state)
}

/// Borrows a live receiver's search observations after receiver_push returns.
/// The registry lock is held only while obtaining the short description. Completed receivers have already been removed and return None.
pub fn receiver_diagnostics(id: u32) -> Option<String> {
    let receivers = receiver_hub();
    let session = receivers.sessions.get(&id)?;
    match &session.decoder {
        PhysicalDecoder::Radio(decoder) => Some(decoder.search_summary()),
        PhysicalDecoder::Acoustic(_) => None,
    }
}

pub fn receiver_stop(id: u32) -> bool {
    receiver_hub().sessions.remove(&id).is_some()
}

fn build_current_burst(
    session_id: u16,
    session: &OutboundSession,
) -> Result<Burst, StreamError> {
    let span = session.parts.len()
        .saturating_sub(session.base)
        .min(WINDOW_BLOCKS);
    let mut sent_mask = 0_u8;

    for offset in 0..span {
        if !session.acknowledged[session.base + offset] {
            sent_mask |= 1 << offset;
        }
    }

    if sent_mask == 0 {
        return Err(StreamError::InvalidWindow);
    }

    let following = sent_mask.count_ones() as u8;
    let base = session.base as u16;
    let mut blocks = Vec::with_capacity(1 + following as usize);
    blocks.push(make_header_block(
        following,
        session_id,
        base,
        span as u8,
        sent_mask,
        session.parts.len() as u16,
        session.total_len as u32,
        session.message_id,
        session.kind,
        session.profile,
    ));

    for offset in 0..span {
        if sent_mask & (1 << offset) == 0 {
            continue;
        }

        let sequence = session.base + offset;
        blocks.push(make_data_block(
            session_id,
            sequence as u16,
            &session.parts[sequence],
        ));
    }

    Ok(Burst {
        kind: BurstKind::Data,
        profile: session.profile,
        session_id,
        base,
        span: span as u8,
        mask: sent_mask,
        blocks,
    })
}

fn make_header_block(
    following: u8,
    session_id: u16,
    base: u16,
    span: u8,
    sent_mask: u8,
    total_blocks: u16,
    total_len: u32,
    message_id: u32,
    kind: FrameKind,
    profile: ChordProfile,
) -> [u8; RS_DATA_BYTES] {
    let mut block = [0_u8; RS_DATA_BYTES];
    block[0] = HEADER_BLOCK;
    block[1] = following;
    block[2..4].copy_from_slice(&session_id.to_le_bytes());
    block[4..6].copy_from_slice(&base.to_le_bytes());
    block[6] = span;
    block[7] = sent_mask;
    block[8..10].copy_from_slice(&total_blocks.to_le_bytes());
    block[10..14].copy_from_slice(&total_len.to_le_bytes());
    block[14..18].copy_from_slice(&message_id.to_le_bytes());
    block[18] = kind.as_byte();
    block[19] = profile.code();
    seal_block(block)
}

fn make_data_block(
    session_id: u16,
    sequence: u16,
    payload: &[u8],
) -> [u8; RS_DATA_BYTES] {
    let mut block = [0_u8; RS_DATA_BYTES];
    block[0] = DATA_BLOCK;
    block[1] = 0;
    block[2..4].copy_from_slice(&session_id.to_le_bytes());
    block[4..6].copy_from_slice(&sequence.to_le_bytes());
    block[6] = payload.len() as u8;
    block[7..7 + payload.len()].copy_from_slice(payload);
    seal_block(block)
}

fn make_ack_block(ack: AckInfo) -> [u8; RS_DATA_BYTES] {
    let mut block = [0_u8; RS_DATA_BYTES];
    block[0] = ACK_BLOCK;
    block[1] = 0;
    block[2..4].copy_from_slice(&ack.session_id.to_le_bytes());
    block[4..6].copy_from_slice(&ack.base.to_le_bytes());
    block[6] = ack.span;
    block[7] = ack.mask;
    block[8] = u8::from(ack.complete);
    seal_block(block)
}

fn make_repeat_block() -> [u8; RS_DATA_BYTES] {
    let mut block = [0_u8; RS_DATA_BYTES];
    block[0] = REPEAT_BLOCK;
    seal_block(block)
}

fn seal_block(
    mut block: [u8; RS_DATA_BYTES],
) -> [u8; RS_DATA_BYTES] {
    let crc = protocol::crc16(&block[..BLOCK_BODY_BYTES]);
    block[BLOCK_BODY_BYTES..]
        .copy_from_slice(&crc.to_le_bytes());
    block
}

pub fn code_block_valid(block: &[u8; RS_DATA_BYTES]) -> bool {
    parse_block(block).is_ok()
}

fn parse_block(
    block: &[u8; RS_DATA_BYTES],
) -> Result<ParsedBlock, StreamError> {
    validate_crc(block)?;

    match block[0] {
        HEADER_BLOCK => Ok(ParsedBlock::Header(parse_header(block)?)),
        DATA_BLOCK => {
            parse_data_block(block)?;
            Ok(ParsedBlock::Data)
        }
        ACK_BLOCK => Ok(ParsedBlock::Ack(parse_ack_block(block)?)),
        REPEAT_BLOCK => {
            parse_repeat_block(block)?;
            Ok(ParsedBlock::Repeat)
        }
        _ => Err(StreamError::InvalidBlock),
    }
}

fn validate_crc(
    block: &[u8; RS_DATA_BYTES],
) -> Result<(), StreamError> {
    let transmitted = u16::from_le_bytes([
        block[BLOCK_BODY_BYTES],
        block[BLOCK_BODY_BYTES + 1],
    ]);
    let calculated = protocol::crc16(&block[..BLOCK_BODY_BYTES]);

    if transmitted == calculated {
        Ok(())
    } else {
        Err(StreamError::InvalidBlock)
    }
}

fn parse_header(
    block: &[u8; RS_DATA_BYTES],
) -> Result<Header, StreamError> {
    let following = block[1];
    let session_id = u16::from_le_bytes([block[2], block[3]]);
    let base = u16::from_le_bytes([block[4], block[5]]);
    let span = block[6];
    let sent_mask = block[7];
    let total_blocks = u16::from_le_bytes([block[8], block[9]]);
    let total_len =
        u32::from_le_bytes(block[10..14].try_into().expect("four bytes"));
    let message_id =
        u32::from_le_bytes(block[14..18].try_into().expect("four bytes"));
    let kind = FrameKind::from_byte(block[18])
        .map_err(|_| StreamError::InvalidBlock)?;
    let profile = ChordProfile::from_code(block[19])
        .ok_or(StreamError::InvalidBlock)?;

    if session_id == 0
        || message_id == 0
        || total_blocks == 0
        || span == 0
        || span as usize > WINDOW_BLOCKS
        || base as usize + span as usize > total_blocks as usize
        || sent_mask & !window_mask(span as usize) != 0
        || sent_mask.count_ones() as u8 != following
        || following == 0
        || following as usize > WINDOW_BLOCKS
        || total_len as usize > MAX_MESSAGE_BYTES
        || !matches!(kind, FrameKind::Text | FrameKind::Command)
    {
        return Err(StreamError::InvalidBlock);
    }

    Ok(Header {
        following,
        session_id,
        base,
        span,
        sent_mask,
        total_blocks,
        total_len,
        message_id,
        kind,
        profile,
    })
}

fn parse_data_block(
    block: &[u8; RS_DATA_BYTES],
) -> Result<Data, StreamError> {
    validate_crc(block)?;

    if block[0] != DATA_BLOCK {
        return Err(StreamError::InvalidBlock);
    }

    let session_id = u16::from_le_bytes([block[2], block[3]]);
    let sequence = u16::from_le_bytes([block[4], block[5]]);
    let length = block[6] as usize;

    if session_id == 0 || length > DATA_BYTES {
        return Err(StreamError::InvalidBlock);
    }

    Ok(Data {
        session_id,
        sequence,
        payload: block[7..7 + length].to_vec(),
    })
}

fn parse_ack_block(
    block: &[u8; RS_DATA_BYTES],
) -> Result<AckInfo, StreamError> {
    let session_id = u16::from_le_bytes([block[2], block[3]]);
    let base = u16::from_le_bytes([block[4], block[5]]);
    let span = block[6];
    let mask = block[7];

    if session_id == 0
        || span == 0
        || span as usize > WINDOW_BLOCKS
        || mask & !window_mask(span as usize) != 0
    {
        return Err(StreamError::InvalidBlock);
    }

    Ok(AckInfo {
        session_id,
        base,
        span,
        mask,
        complete: block[8] != 0,
    })
}

fn parse_repeat_block(
    block: &[u8; RS_DATA_BYTES],
) -> Result<(), StreamError> {
    if block[0] != REPEAT_BLOCK
        || block[1..BLOCK_BODY_BYTES]
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err(StreamError::InvalidBlock);
    }

    Ok(())
}

fn ensure_assembly(header: Header) -> Result<(), StreamError> {
    let mut hub = inbound_hub();
    remove_inbound_expired(&mut hub);

    if let Some(existing) = hub.assemblies.get_mut(&header.session_id) {
        if existing.kind != header.kind
            || existing.message_id != header.message_id
            || existing.total_len != header.total_len as usize
            || existing.parts.len() != header.total_blocks as usize
        {
            return Err(StreamError::InvalidBlock);
        }

        existing.touched = Instant::now();
        return Ok(());
    }

    // Completed assemblies remain available for duplicate final windows. Under capacity pressure, the oldest complete message may be reclaimed; incomplete messages keep their slots.
    if hub.assemblies.len() >= MAX_INBOUND {
        let completed = hub.assemblies.iter()
            .filter(|(_, assembly)| assembly.parts.iter().all(Option::is_some))
            .min_by_key(|(_, assembly)| assembly.touched)
            .map(|(&session, _)| session);
        if let Some(session) = completed {
            hub.assemblies.remove(&session);
        } else {
            return Err(StreamError::SessionLimit);
        }
    }

    hub.assemblies.insert(header.session_id, Assembly {
        kind: header.kind,
        message_id: header.message_id,
        total_len: header.total_len as usize,
        parts: vec![None; header.total_blocks as usize],
        touched: Instant::now(),
    });
    Ok(())
}

fn insert_data(header: Header, data: Data) -> Result<(), StreamError> {
    let mut hub = inbound_hub();
    let assembly = hub.assemblies.get_mut(&header.session_id)
        .ok_or(StreamError::UnknownSession)?;
    let sequence = data.sequence as usize;

    if sequence >= assembly.parts.len() {
        return Err(StreamError::InvalidBlock);
    }

    let offset = sequence.saturating_mul(DATA_BYTES);
    let expected = assembly.total_len
        .saturating_sub(offset)
        .min(DATA_BYTES);

    if data.payload.len() != expected {
        return Err(StreamError::InvalidBlock);
    }

    match &assembly.parts[sequence] {
        Some(existing) if existing != &data.payload => {
            return Err(StreamError::InvalidBlock);
        }
        Some(_) => {}
        None => assembly.parts[sequence] = Some(data.payload),
    }

    assembly.touched = Instant::now();
    Ok(())
}

struct AssemblyView {
    mask: u8,
    complete: bool,
    visible_text: String,
}

fn assembly_view(header: Header) -> Result<AssemblyView, StreamError> {
    let mut hub = inbound_hub();
    let assembly = hub.assemblies.get_mut(&header.session_id)
        .ok_or(StreamError::UnknownSession)?;
    assembly.touched = Instant::now();

    let mut mask = 0_u8;

    for offset in 0..header.span as usize {
        let sequence = header.base as usize + offset;

        if assembly.parts[sequence].is_some() {
            mask |= 1 << offset;
        }
    }

    let complete = assembly.parts.iter().all(Option::is_some);
    let mut prefix = Vec::new();

    for part in &assembly.parts {
        let Some(part) = part else {
            break;
        };
        prefix.extend_from_slice(part);
    }

    prefix.truncate(assembly.total_len);

    // Display is separate from command dispatch. A command prefix is safe to show; this selective assembly path only displays it. Holes still stop the prefix, and incomplete UTF-8 tails remain hidden.
    let visible_text = valid_utf8_prefix(&prefix);

    Ok(AssemblyView { mask, complete, visible_text })
}

fn valid_utf8_prefix(bytes: &[u8]) -> String {
    match str::from_utf8(bytes) {
        Ok(value) => value.to_owned(),
        Err(error) => {
            let end = error.valid_up_to();
            str::from_utf8(&bytes[..end])
                .unwrap_or("")
                .to_owned()
        }
    }
}

fn window_mask(span: usize) -> u8 {
    if span >= 8 {
        u8::MAX
    } else {
        ((1_u16 << span) - 1) as u8
    }
}

fn next_session_id() -> u16 {
    loop {
        let value = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);

        if value != 0 {
            return value;
        }
    }
}

fn next_message_id() -> u32 {
    loop {
        let value = NEXT_MESSAGE.fetch_add(1, Ordering::Relaxed);

        if value != 0 {
            return value;
        }
    }
}

fn next_receiver_id() -> u32 {
    loop {
        let value = NEXT_RECEIVER.fetch_add(1, Ordering::Relaxed);

        if value != 0 {
            return value;
        }
    }
}

fn remove_outbound_expired(hub: &mut OutboundHub) {
    let now = Instant::now();

    hub.sessions.retain(|_, session| {
        now.duration_since(session.touched) <= SESSION_TTL
    });
    hub.completed.retain(|_, completed| {
        now.duration_since(*completed) <= SESSION_TTL
    });
}

fn remove_inbound_expired(hub: &mut InboundHub) {
    let now = Instant::now();
    hub.assemblies.retain(|_, assembly| {
        now.duration_since(assembly.touched) <= SESSION_TTL
    });
}

fn remove_receiver_expired(hub: &mut ReceiverHub) {
    let now = Instant::now();
    hub.sessions.retain(|_, session| {
        now.duration_since(session.touched) <= SESSION_TTL
    });
}

fn outbound_hub() -> MutexGuard<'static, OutboundHub> {
    OUTBOUND.get_or_init(|| Mutex::new(OutboundHub::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn inbound_hub() -> MutexGuard<'static, InboundHub> {
    INBOUND.get_or_init(|| Mutex::new(InboundHub::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn receiver_hub() -> MutexGuard<'static, ReceiverHub> {
    RECEIVERS.get_or_init(|| Mutex::new(ReceiverHub::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_block_round_trips() {
        let block = make_data_block(7, 11, b"block data");
        let decoded = parse_data_block(&block).expect("data block");

        assert_eq!(decoded.session_id, 7);
        assert_eq!(decoded.sequence, 11);
        assert_eq!(decoded.payload, b"block data");
    }

    #[test]
    fn command_prefix_is_visible_before_complete_assembly() {
        let burst = start_send(
            FrameKind::Command, &[b'x'; 30], ChordProfile::Fast,
        ).unwrap();
        let header = parse_header(&burst.blocks[0]).unwrap();
        ensure_assembly(header).unwrap();
        insert_data(
            header, parse_data_block(&burst.blocks[1]).unwrap(),
        ).unwrap();

        let view = assembly_view(header).unwrap();
        assert!(!view.complete);
        assert_eq!(view.visible_text, "x".repeat(15));

        close_send(burst.session_id);
        inbound_hub().assemblies.remove(&burst.session_id);
    }

    #[test]
    fn repeat_control_round_trips() {
        let burst = make_repeat_burst(ChordProfile::Robust)
            .expect("repeat burst");

        assert_eq!(burst.kind, BurstKind::Repeat);
        assert_eq!(burst.blocks.len(), 1);
        assert!(matches!(
            parse_block(&burst.blocks[0]),
            Ok(ParsedBlock::Repeat),
        ));
    }

    #[test]
    fn selective_ack_resends_only_missing_blocks() {
        let first = start_send(
            FrameKind::Text,
            &[b'x'; DATA_BYTES * WINDOW_BLOCKS],
            ChordProfile::Fast,
        )
        .expect("outbound stream");

        assert_eq!(first.blocks.len(), WINDOW_BLOCKS + 1);

        let next = apply_ack(AckInfo {
            session_id: first.session_id,
            base: 0,
            span: WINDOW_BLOCKS as u8,
            mask: 0b1111_0011,
            complete: false,
        })
        .expect("selective ACK");

        let SendStep::Burst(retry) = next else {
            panic!("retry burst");
        };

        assert_eq!(retry.mask, 0b0000_1100);
        assert_eq!(retry.blocks.len(), 3);
    }

    #[test]
    fn ignores_stale_acknowledgment_window() {
        let first = start_send(
            FrameKind::Text,
            &[b'x'; DATA_BYTES * (WINDOW_BLOCKS + 1)],
            ChordProfile::Fast,
        )
        .expect("outbound stream");
        let acknowledged = AckInfo {
            session_id: first.session_id,
            base: 0,
            span: WINDOW_BLOCKS as u8,
            mask: u8::MAX,
            complete: false,
        };

        assert!(matches!(
            apply_ack(acknowledged),
            Ok(SendStep::Burst(_)),
        ));
        assert!(matches!(
            apply_ack(acknowledged),
            Ok(SendStep::Ignored),
        ));

        close_send(first.session_id);
    }

    #[test]
    fn accepts_duplicate_final_acknowledgment() {
        let first = start_send(
            FrameKind::Text,
            b"done",
            ChordProfile::Normal,
        )
        .expect("outbound stream");
        let acknowledged = AckInfo {
            session_id: first.session_id,
            base: 0,
            span: 1,
            mask: 1,
            complete: true,
        };

        assert!(matches!(
            apply_ack(acknowledged),
            Ok(SendStep::Complete),
        ));
        assert!(matches!(
            apply_ack(acknowledged),
            Ok(SendStep::Complete),
        ));
    }

    #[test]
    fn code_blocks_decode_before_full_burst_end() {
        let header = make_header_block(
            1,
            81,
            0,
            1,
            1,
            1,
            4,
            91,
            FrameKind::Text,
            ChordProfile::Fast,
        );
        let data = make_data_block(81, 0, b"test");
        let samples = chord::modulate_code_blocks(
            &[header, data],
            ChordProfile::Fast,
        )
        .expect("stream audio");
        let mut decoder =
            CodeBlockDecoder::new(chord::SAMPLE_RATE)
                .expect("stream decoder");
        let mut accepted = 0;

        for chunk in samples.chunks(4096) {
            if let CodeBlockStatus::Events { events, .. } =
                decoder.push(chunk).expect("decode update")
            {
                accepted += events.into_iter()
                    .filter(|event| {
                        matches!(event, CodeBlockEvent::Accepted { .. })
                    })
                    .count();
            }

            if accepted == 2 {
                break;
            }
        }

        assert_eq!(accepted, 2);
    }
}