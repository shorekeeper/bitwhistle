//! Addressed Radio records, message identity and compressed message envelopes.
//! Each Radio burst contains one protected routing header followed by up to eight protected data records. All records occupy the existing twenty-four RS data bytes and retain CRC-16 over their first twenty-two bytes. The physical first-record following-count convention remains unchanged.
//! Header layout: byte 0 is 0xB7, byte 1 is following record count, 2..6 source, 6..10 destination, 10..14 message, 14..18 reply message, 18..20 base sequence, byte 20 span, and byte 21 kind with the final-window flag in bit 7. Integers are little-endian. Destination zero selects broadcast delivery.
//! Data layout: byte 0 is 0xB9, byte 1 is zero, 2..6 source, 6..10 message, 10..12 sequence, byte 12 length and 13..22 up to nine payload bytes. Every accepted data record is checked against its acquired routing header.
//! ACK layout: byte 0 is 0xBA, byte 1 is zero, 2..6 source, 6..10 destination, 10..14 message, 14..16 base, byte 16 span, byte 17 bitmap and byte 18 version. Bytes 19..22 are zero. The receiving sender checks source, destination, message, base and span before applying the bitmap.
//! An explicit missing-window request uses tag 0xBB and the ACK field layout. Its source is the requesting terminal, destination is the original sender, and bitmap bits identify missing records rather than admitted records. Requests require nonzero addresses and a nonempty valid bitmap. They are operator actions. A retained original message supplies the complete routing header for a one-window repair. Requests carry routing identity only.
//! Callsigns contain at most sixteen ASCII letters, digits, slash or hyphen. Message envelopes bind routing identity, callsigns, kind and payload through a whole-message CRC-32. The compressed body uses a bounded LZ token stream; raw storage is selected when compression would increase its size.
//! Message IDs identify a sender's message. Replies retain the referenced sender message ID while their destination identifies that sender. Local storage IDs belong to the application's profile-specific history. Broadcast receivers retain messages while addressed receivers also ACK admitted windows. Foreign addressed headers leave receiver assembly untouched.
//! Correction remains the existing Radio physical decoder's RS implementation. Envelope validation precedes history publication and image decoding.

pub(crate) mod store;
pub(crate) mod checkpoint;
pub(crate) mod contacts;

#[cfg(test)]
mod recovery_tests;

use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::{Error, Result};

pub const DATA_BYTES: usize = 9;
pub const WINDOW: usize = 8;
pub const MAX_WIRE: usize = 16384;
pub const MAX_PAYLOAD: usize = 16000;
pub const MAX_CALL: usize = 16;

const HEADER_TAG: u8 = 0xB7;
const DATA_TAG: u8 = 0xB9;
const ACK_TAG: u8 = 0xBA;
const REQUEST_TAG: u8 = 0xBB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
}

impl Kind {
    fn code(self) -> u8 {
        match self {
            Self::Text => 1,
        }
    }

    fn read(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Text),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Queued,
    Receiving,
    Received,
    Preparing,
    Sending,
    Confirmed,
    Broadcast,
    Interrupted,
    Failed,
}

impl Delivery {
    pub fn key(self) -> &'static str {
        match self {
            Self::Queued => "gui.s.chat_queued",
            Self::Receiving => "gui.s.dialog_receiving",
            Self::Received => "gui.s.dialog_received",
            Self::Preparing => "gui.s.dialog_preparing",
            Self::Sending => "gui.s.dialog_sending",
            Self::Confirmed => "gui.s.dialog_confirmed",
            Self::Broadcast => "gui.s.dialog_broadcast_sent",
            Self::Interrupted => "gui.s.dialog_interrupted",
            Self::Failed => "gui.s.dialog_failed",
        }
    }

    pub(super) fn code(self) -> u8 {
        match self {
            Self::Queued => 8,
            Self::Receiving => 7,
            Self::Received => 0,
            Self::Preparing => 1,
            Self::Sending => 2,
            Self::Confirmed => 3,
            Self::Broadcast => 4,
            Self::Interrupted => 5,
            Self::Failed => 6,
        }
    }

    pub(super) fn read(value: u8) -> Option<Self> {
        match value {
            8 => Some(Self::Queued),
            0 => Some(Self::Received),
            1 => Some(Self::Preparing),
            2 => Some(Self::Sending),
            3 => Some(Self::Confirmed),
            4 => Some(Self::Broadcast),
            5 => Some(Self::Interrupted),
            6 => Some(Self::Failed),
            7 => Some(Self::Receiving),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct Message {
    pub local: u64,
    pub source: u32,
    pub destination: u32,
    pub id: u32,
    pub reply: u32,
    pub source_call: String,
    pub destination_call: String,
    pub kind: Kind,
    pub payload: Arc<[u8]>,
    pub delivery: Delivery,
}

pub fn valid_call(value: &str) -> bool {
    value.len() <= MAX_CALL && value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-')
    })
}

/// Generates a nonzero process-local routing identity candidate.
/// Configuration retains the terminal ID across application restarts. Message callers generate another value for each independently created item.
pub fn new_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let time = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut value = time ^ ((std::process::id() as u64) << 32)
        ^ (count as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 30;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^= value >> 27;
    ((value ^ (value >> 32)) as u32).max(1)
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// LZ groups contain a flag byte followed by up to eight tokens.
/// A zero flag bit selects one literal byte. A one bit selects a two-byte back-reference: twelve distance-minus-one bits and four length-minus-three bits. Distances are 1..4096 and lengths 3..18. Decoder copies permit overlap. Hash chains inspect at most sixty-four candidates per token.
pub(super) fn compress(input: &[u8]) -> Vec<u8> {
    let mut heads = [usize::MAX; 4096];
    let mut previous = vec![usize::MAX; input.len()];
    let mut output = Vec::with_capacity(input.len());
    let mut position = 0usize;

    let hash = |position: usize| {
        (
            input[position] as usize * 251
                ^ input[position + 1] as usize * 31
                ^ input[position + 2] as usize
        ) & 4095
    };

    while position < input.len() {
        let flags_at = output.len();
        output.push(0);
        let mut flags = 0u8;

        for bit in 0..8 {
            if position >= input.len() {
                break;
            }

            let mut length = 0usize;
            let mut distance = 0usize;
            if position + 2 < input.len() {
                let mut candidate = heads[hash(position)];
                let mut checked = 0usize;
                while candidate != usize::MAX && candidate < position
                    && position - candidate <= 4096 && checked < 64
                {
                    let maximum = 18.min(input.len() - position);
                    let mut matched = 0usize;
                    while matched < maximum
                        && input[candidate + matched] == input[position + matched]
                    {
                        matched += 1;
                    }
                    if matched >= 3 && matched > length {
                        length = matched;
                        distance = position - candidate;
                    }
                    candidate = previous[candidate];
                    checked += 1;
                }
            }

            let consumed = if length >= 3 {
                flags |= 1 << bit;
                let token = (((length - 3) as u16) << 12)
                    | (distance - 1) as u16;
                output.extend_from_slice(&token.to_le_bytes());
                length
            } else {
                output.push(input[position]);
                1
            };

            for inserted in position..position + consumed {
                if inserted + 2 < input.len() {
                    let key = hash(inserted);
                    previous[inserted] = heads[key];
                    heads[key] = inserted;
                }
            }
            position += consumed;
        }
        output[flags_at] = flags;
    }
    output
}

pub(super) fn decompress(input: &[u8], expected: usize) -> Result<Vec<u8>> {
    if expected > MAX_WIRE {
        return Err(Error::data("message expansion exceeds its byte limit"));
    }
    let mut output = Vec::with_capacity(expected);
    let mut position = 0usize;

    while output.len() < expected {
        let flags = *input.get(position)
            .ok_or_else(|| Error::data("compressed message ended before its flags"))?;
        position += 1;

        for bit in 0..8 {
            if output.len() == expected {
                break;
            }
            if flags & (1 << bit) == 0 {
                let byte = *input.get(position)
                    .ok_or_else(|| Error::data("compressed message literal ended early"))?;
                position += 1;
                output.push(byte);
            } else {
                let bytes = input.get(position..position + 2)
                    .ok_or_else(|| Error::data("compressed message reference ended early"))?;
                position += 2;
                let token = u16::from_le_bytes([bytes[0], bytes[1]]);
                let distance = (token as usize & 4095) + 1;
                let length = (token as usize >> 12) + 3;
                if distance > output.len() || output.len() + length > expected {
                    return Err(Error::data("compressed message reference is outside its bounds"));
                }
                for _ in 0..length {
                    let byte = output[output.len() - distance];
                    output.push(byte);
                }
            }
        }
    }

    if position != input.len() {
        return Err(Error::data("compressed message has trailing tokens"));
    }
    Ok(output)
}

fn seal(mut data: [u8; 24]) -> [u8; 24] {
    let crc = crate::protocol::crc16(&data[..22]);
    data[22..].copy_from_slice(&crc.to_le_bytes());
    data
}

fn valid_record(data: &[u8; 24]) -> bool {
    crate::protocol::crc16(&data[..22])
        == u16::from_le_bytes([data[22], data[23]])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub source: u32,
    pub destination: u32,
    pub message: u32,
    pub reply: u32,
    pub base: u16,
    pub span: u8,
    pub kind: Kind,
    pub final_window: bool,
}

impl Header {
    /// Checks geometry shared by parsed headers and receiver assembly admission.
    /// Windows begin at multiples of WINDOW. Nonfinal windows contain exactly WINDOW logical records, even when a retry transmits a smaller subset. The final window may contain one through WINDOW records. Logical span is independent of the physical following-record count.
    fn valid_geometry(self) -> bool {
        self.source != 0 && self.message != 0
            && (1..=WINDOW as u8).contains(&self.span)
            && self.base as usize % WINDOW == 0
            && (self.final_window || self.span as usize == WINDOW)
            && self.base as usize + self.span as usize
                <= MAX_WIRE.div_ceil(DATA_BYTES)
    }

    pub fn for_message(message: &Message, wire: &[u8], base: usize) -> Result<Self> {
        let chunks = wire.len().div_ceil(DATA_BYTES);
        if wire.is_empty() || wire.len() > MAX_WIRE || base >= chunks
            || base % WINDOW != 0 || message.source == 0 || message.id == 0
        {
            return Err(Error::data("addressed message window is outside its wire image"));
        }
        let span = (chunks - base).min(WINDOW);
        Ok(Self {
            source: message.source,
            destination: message.destination,
            message: message.id,
            reply: message.reply,
            base: base as u16,
            span: span as u8,
            kind: message.kind,
            final_window: base + span == chunks,
        })
    }

    pub fn mask(self) -> u8 {
        ((1u16 << self.span) - 1) as u8
    }

    pub fn encode(self, mask: u8) -> [u8; 24] {
        let mut data = [0u8; 24];
        data[0] = HEADER_TAG;
        data[1] = (mask & self.mask()).count_ones() as u8;
        data[2..6].copy_from_slice(&self.source.to_le_bytes());
        data[6..10].copy_from_slice(&self.destination.to_le_bytes());
        data[10..14].copy_from_slice(&self.message.to_le_bytes());
        data[14..18].copy_from_slice(&self.reply.to_le_bytes());
        data[18..20].copy_from_slice(&self.base.to_le_bytes());
        data[20] = self.span;
        data[21] = self.kind.code() | (u8::from(self.final_window) << 7);
        seal(data)
    }

    pub fn read(data: &[u8; 24]) -> Option<Self> {
        if !valid_record(data) || data[0] != HEADER_TAG
            || data[21] & 0x7C != 0
        {
            return None;
        }
        let header = Self {
            source: u32::from_le_bytes(data[2..6].try_into().ok()?),
            destination: u32::from_le_bytes(data[6..10].try_into().ok()?),
            message: u32::from_le_bytes(data[10..14].try_into().ok()?),
            reply: u32::from_le_bytes(data[14..18].try_into().ok()?),
            base: u16::from_le_bytes([data[18], data[19]]),
            span: data[20],
            kind: Kind::read(data[21] & 3)?,
            final_window: data[21] & 128 != 0,
        };
        if !header.valid_geometry()
            || data[1] == 0 || data[1] > header.span
        {
            return None;
        }
        Some(header)
    }
}

#[derive(Clone)]
pub struct Data {
    pub sequence: usize,
    pub bytes: Vec<u8>,
}

pub fn data_record(header: Header, sequence: usize, bytes: &[u8]) -> [u8; 24] {
    assert!(!bytes.is_empty() && bytes.len() <= DATA_BYTES);
    let mut data = [0u8; 24];
    data[0] = DATA_TAG;
    data[2..6].copy_from_slice(&header.source.to_le_bytes());
    data[6..10].copy_from_slice(&header.message.to_le_bytes());
    data[10..12].copy_from_slice(&(sequence as u16).to_le_bytes());
    data[12] = bytes.len() as u8;
    data[13..13 + bytes.len()].copy_from_slice(bytes);
    seal(data)
}

pub fn read_data(data: &[u8; 24], header: Header) -> Option<Data> {
    let sequence = u16::from_le_bytes([data[10], data[11]]) as usize;
    let length = data[12] as usize;
    if !valid_record(data) || data[0] != DATA_TAG || data[1] != 0
        || u32::from_le_bytes(data[2..6].try_into().ok()?) != header.source
        || u32::from_le_bytes(data[6..10].try_into().ok()?) != header.message
        || sequence < header.base as usize
        || sequence >= header.base as usize + header.span as usize
        || !(1..=DATA_BYTES).contains(&length)
        || data[13 + length..22].iter().any(|byte| *byte != 0)
    {
        return None;
    }
    Some(Data { sequence, bytes: data[13..13 + length].to_vec() })
}

#[derive(Debug, Clone, Copy)]
pub struct Ack {
    pub source: u32,
    pub destination: u32,
    pub message: u32,
    pub base: u16,
    pub span: u8,
    pub mask: u8,
}

impl Ack {
    pub fn for_header(header: Header, mask: u8) -> Self {
        Self {
            source: header.destination,
            destination: header.source,
            message: header.message,
            base: header.base,
            span: header.span,
            mask: mask & header.mask(),
        }
    }

    pub fn encode(self) -> [u8; 24] {
        let mut data = [0u8; 24];
        data[0] = ACK_TAG;
        data[2..6].copy_from_slice(&self.source.to_le_bytes());
        data[6..10].copy_from_slice(&self.destination.to_le_bytes());
        data[10..14].copy_from_slice(&self.message.to_le_bytes());
        data[14..16].copy_from_slice(&self.base.to_le_bytes());
        data[16] = self.span;
        data[17] = self.mask;
        data[18] = 1;
        seal(data)
    }

    pub fn read(data: &[u8; 24]) -> Option<Self> {
        if !valid_record(data) || data[0] != ACK_TAG || data[1] != 0
            || data[18] != 1 || data[19..22].iter().any(|byte| *byte != 0)
            || !(1..=8).contains(&data[16])
        {
            return None;
        }
        let ack = Self {
            source: u32::from_le_bytes(data[2..6].try_into().ok()?),
            destination: u32::from_le_bytes(data[6..10].try_into().ok()?),
            message: u32::from_le_bytes(data[10..14].try_into().ok()?),
            base: u16::from_le_bytes([data[14], data[15]]),
            span: data[16],
            mask: data[17],
        };
        if ack.source == 0 || ack.destination == 0 || ack.message == 0
            || ack.mask & !((1u16 << ack.span) - 1) as u8 != 0
        {
            return None;
        }
        Some(ack)
    }

    pub fn matches(self, header: Header) -> bool {
        header.destination != 0
            && self.source == header.destination
            && self.destination == header.source
            && self.message == header.message
            && self.base == header.base && self.span == header.span
    }
}

/// Explicit receiver request for one retained message window.
/// The ACK-compatible fields retain their byte positions and version. mask names absent logical records. Native scheduling and authorization against retained history belong to the conversation owner. Construction and parsing are pure.
#[derive(Debug, Clone, Copy)]
pub struct RepeatRequest {
    pub window: Ack,
}

impl RepeatRequest {
    /// Reverses the original route using the requesting terminal's actual ID.
    /// Broadcast headers have destination zero, so their destination cannot be reused as the request source. missing must describe the selected window.
    pub fn for_header(header: Header, requester: u32, missing: u8) -> Self {
        Self {
            window: Ack {
                source: requester,
                destination: header.source,
                message: header.message,
                base: header.base,
                span: header.span,
                mask: missing & header.mask(),
            },
        }
    }

    pub fn encode(self) -> [u8; 24] {
        let mut data = self.window.encode();
        data[0] = REQUEST_TAG;
        seal(data)
    }

    /// Checks the original request CRC before interpreting its shared fields.
    /// ACK parsing is reused only on a locally resealed copy. A request with an invalid received checksum is rejected above.
    pub fn read(data: &[u8; 24]) -> Option<Self> {
        if !valid_record(data) || data[0] != REQUEST_TAG {
            return None;
        }
        let mut canonical = *data;
        canonical[0] = ACK_TAG;
        let window = Ack::read(&seal(canonical))?;
        if window.mask == 0
            || window.base as usize % WINDOW != 0
            || window.base as usize + window.span as usize
                > MAX_WIRE.div_ceil(DATA_BYTES)
        {
            return None;
        }
        Some(Self { window })
    }
}

/// Complete wire image, including routing identity and callsign metadata.
/// Envelope header is ANI1, total wire length, compression flag, reserved byte, expanded length and CRC-32 of expanded bytes. Expanded bytes contain source, destination, message, reply, kind, two callsign lengths, reserved byte, payload length, callsigns and payload.
pub fn encode(message: &Message) -> Result<Arc<[u8]>> {
    if message.source == 0 || message.id == 0
        || !valid_call(&message.source_call) || !valid_call(&message.destination_call)
        || message.payload.len() > MAX_PAYLOAD
        || (message.kind == Kind::Text && (
            std::str::from_utf8(&message.payload).is_err()
                || message.payload.contains(&0)
        ))
    {
        return Err(Error::data("terminal identity, callsign or message payload is invalid"));
    }

    let mut raw = Vec::with_capacity(message.payload.len() + 64);
    raw.extend_from_slice(&message.source.to_le_bytes());
    raw.extend_from_slice(&message.destination.to_le_bytes());
    raw.extend_from_slice(&message.id.to_le_bytes());
    raw.extend_from_slice(&message.reply.to_le_bytes());
    raw.push(message.kind.code());
    raw.push(message.source_call.len() as u8);
    raw.push(message.destination_call.len() as u8);
    raw.push(0);
    raw.extend_from_slice(&(message.payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(message.source_call.as_bytes());
    raw.extend_from_slice(message.destination_call.as_bytes());
    raw.extend_from_slice(&message.payload);

    let compressed = compress(&raw);
    let packed = compressed.len() < raw.len();
    let body = if packed { compressed.as_slice() } else { raw.as_slice() };
    let total = 16 + body.len();
    if total > MAX_WIRE {
        return Err(Error::data("addressed message exceeds 16384 wire bytes"));
    }

    let mut wire = Vec::with_capacity(total);
    wire.extend_from_slice(b"ANI1");
    wire.extend_from_slice(&(total as u16).to_le_bytes());
    wire.push(u8::from(packed));
    wire.push(0);
    wire.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    wire.extend_from_slice(&crc32(&raw).to_le_bytes());
    wire.extend_from_slice(body);
    Ok(Arc::from(wire))
}

/// Incremental receive evidence associated with one acquired routing identity.
/// received counts all admitted wire bytes, including chunks beyond a hole. total comes from the contiguous envelope prefix when available. message.payload contains the expanded contiguous payload prefix. Whole-envelope CRC validation determines final publication through decode.
pub struct Preview {
    pub message: Message,
    pub received: usize,
    pub total: Option<usize>,
}

/// Expands complete LZ tokens from an incomplete compressed byte prefix.
/// An unfinished flag group, literal or reference stops at the last complete token. Back-reference distance and expansion limits are checked before copying. Overlapping references use the same byte-wise reconstruction as full-message decoding.
fn expand_prefix(input: &[u8], expected: usize) -> Result<Vec<u8>> {
    if expected > MAX_WIRE {
        return Err(Error::data("message prefix expansion exceeds its byte limit"));
    }
    let mut output = Vec::with_capacity(expected);
    let mut position = 0usize;

    while output.len() < expected {
        let Some(&flags) = input.get(position) else {
            break;
        };
        position += 1;

        for bit in 0..8 {
            if output.len() == expected {
                return Ok(output);
            }
            if flags & (1 << bit) == 0 {
                let Some(&byte) = input.get(position) else {
                    return Ok(output);
                };
                position += 1;
                output.push(byte);
            } else {
                let Some(bytes) = input.get(position..position + 2) else {
                    return Ok(output);
                };
                position += 2;
                let token = u16::from_le_bytes([bytes[0], bytes[1]]);
                let distance = (token as usize & 4095) + 1;
                let length = (token as usize >> 12) + 3;

                if distance > output.len() || output.len() + length > expected {
                    return Err(Error::data("message prefix reference is outside its bounds"));
                }
                for _ in 0..length {
                    let byte = output[output.len() - distance];
                    output.push(byte);
                }
            }
        }
    }
    Ok(output)
}

/// Parses available envelope metadata before exposing its contiguous payload.
/// Routing fields are compared with the protected acquired header. Callsigns become visible after both complete callsign ranges arrive. UTF-8 text ends at its last complete valid scalar when the final scalar is still arriving.
fn preview_message(wire: &[u8], header: Header) -> Result<(Message, Option<usize>)> {
    let mut message = Message {
        local: 0,
        source: header.source,
        destination: header.destination,
        id: header.message,
        reply: header.reply,
        source_call: String::new(),
        destination_call: String::new(),
        kind: header.kind,
        payload: Arc::from(&[][..]),
        delivery: Delivery::Receiving,
    };

    if wire.len() < 16 {
        return Ok((message, None));
    }
    let total = u16::from_le_bytes([wire[4], wire[5]]) as usize;
    let expanded = u32::from_le_bytes(wire[8..12].try_into().unwrap()) as usize;
    if &wire[..4] != b"ANI1"
        || !(16..=MAX_WIRE).contains(&total)
        || wire.len() > total
        || wire[6] > 1 || wire[7] != 0
        || !(24..=MAX_WIRE).contains(&expanded)
    {
        return Err(Error::data("incremental message envelope is invalid"));
    }

    let raw = if wire[6] == 1 {
        expand_prefix(&wire[16..], expanded)?
    } else {
        if expanded != total - 16 || wire.len() - 16 > expanded {
            return Err(Error::data("incremental raw envelope size differs"));
        }
        wire[16..].to_vec()
    };

    if raw.len() < 24 {
        return Ok((message, Some(total)));
    }
    let source = u32::from_le_bytes(raw[..4].try_into().unwrap());
    let destination = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let id = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    let reply = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    let kind = Kind::read(raw[16])
        .ok_or_else(|| Error::data("incremental message kind is invalid"))?;
    let source_len = raw[17] as usize;
    let destination_len = raw[18] as usize;
    let payload_len = u32::from_le_bytes(raw[20..24].try_into().unwrap()) as usize;
    let payload_start = 24 + source_len + destination_len;

    if source != header.source || destination != header.destination
        || id != header.message || reply != header.reply || kind != header.kind
        || source_len > MAX_CALL || destination_len > MAX_CALL
        || raw[19] != 0 || payload_len > MAX_PAYLOAD
        || payload_start + payload_len != expanded
    {
        return Err(Error::data("incremental message metadata conflicts with routing"));
    }
    if raw.len() < payload_start {
        return Ok((message, Some(total)));
    }

    message.source_call = String::from_utf8(raw[24..24 + source_len].to_vec())
        .map_err(|_| Error::data("incremental sender callsign is invalid"))?;
    message.destination_call = String::from_utf8(
        raw[24 + source_len..payload_start].to_vec(),
    ).map_err(|_| Error::data("incremental destination callsign is invalid"))?;
    if !valid_call(&message.source_call) || !valid_call(&message.destination_call) {
        return Err(Error::data("incremental callsign contains unsupported characters"));
    }

    let payload = &raw[payload_start..];
    let visible = if kind == Kind::Text {
        if payload.contains(&0) {
            return Err(Error::data("incremental message text contains NUL"));
        }
        match std::str::from_utf8(payload) {
            Ok(_) => payload,
            Err(error) if error.error_len().is_none() => &payload[..error.valid_up_to()],
            Err(_) => return Err(Error::data("incremental message text is invalid UTF-8")),
        }
    } else {
        payload
    };
    message.payload = Arc::from(visible);
    Ok((message, Some(total)))
}

pub fn decode(wire: &[u8], header: Header) -> Result<Message> {
    if wire.len() < 16 || wire.len() > MAX_WIRE || &wire[..4] != b"ANI1"
        || u16::from_le_bytes([wire[4], wire[5]]) as usize != wire.len()
        || wire[6] > 1 || wire[7] != 0
    {
        return Err(Error::data("terminal message envelope is invalid"));
    }
    let expanded = u32::from_le_bytes(wire[8..12].try_into().unwrap()) as usize;
    let raw = if wire[6] == 1 {
        decompress(&wire[16..], expanded)?
    } else {
        if expanded != wire.len() - 16 || expanded > MAX_WIRE {
            return Err(Error::data("terminal raw envelope length is invalid"));
        }
        wire[16..].to_vec()
    };
    if raw.len() < 24
        || crc32(&raw) != u32::from_le_bytes(wire[12..16].try_into().unwrap())
    {
        return Err(Error::data("terminal message checksum failed"));
    }

    let source = u32::from_le_bytes(raw[..4].try_into().unwrap());
    let destination = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let id = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    let reply = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    let kind = Kind::read(raw[16])
        .ok_or_else(|| Error::data("terminal message kind is invalid"))?;
    let source_len = raw[17] as usize;
    let destination_len = raw[18] as usize;
    let payload_len = u32::from_le_bytes(raw[20..24].try_into().unwrap()) as usize;
    let payload_start = 24 + source_len + destination_len;

    if source != header.source || destination != header.destination
        || id != header.message || reply != header.reply || kind != header.kind
        || source_len > MAX_CALL || destination_len > MAX_CALL
        || raw[19] != 0 || payload_len > MAX_PAYLOAD
        || payload_start + payload_len != raw.len()
    {
        return Err(Error::data("terminal envelope differs from its routing header"));
    }

    let source_call = String::from_utf8(raw[24..24 + source_len].to_vec())
        .map_err(|_| Error::data("sender callsign encoding is invalid"))?;
    let destination_call = String::from_utf8(
        raw[24 + source_len..payload_start].to_vec(),
    ).map_err(|_| Error::data("destination callsign encoding is invalid"))?;
    if !valid_call(&source_call) || !valid_call(&destination_call)
        || (kind == Kind::Text && (
            std::str::from_utf8(&raw[payload_start..]).is_err()
                || raw[payload_start..].contains(&0)
        ))
    {
        return Err(Error::data("terminal callsign or text encoding is invalid"));
    }

    Ok(Message {
        local: 0, source, destination, id, reply,
        source_call, destination_call, kind,
        payload: Arc::from(&raw[payload_start..]),
        delivery: Delivery::Received,
    })
}

/// Receiver storage keyed by source and message, outside physical decoder state.
/// Routing identity remains fixed. header retains the latest admitted window geometry. minimum_parts preserves the lower bound established by every admitted nonfinal window, including when an earlier window is retransmitted. A contiguous envelope header can establish exact total_parts before the final window arrives. Completion still requires all bytes and envelope CRC.
#[derive(Clone)]
pub struct Assembly {
    pub header: Header,
    parts: Vec<Option<Vec<u8>>>,
    total_parts: Option<usize>,
    minimum_parts: usize,
    completed: bool,
}

impl Assembly {
    pub fn new(header: Header) -> Self {
        assert!(header.valid_geometry(), "invalid addressed assembly geometry");
        let end = header.base as usize + header.span as usize;
        Self {
            header,
            parts: Vec::new(),
            total_parts: header.final_window.then_some(end),
            minimum_parts: end + usize::from(!header.final_window),
            completed: false,
        }
    }

    /// Returns the first incomplete logical window and its absent-record mask.
    /// Known envelope length covers windows whose physical headers were lost. Before that length is available, only already observed geometry is used. Accepted records are excluded, including records beyond a prefix hole. A complete assembly has no repair request.
    pub fn missing_window(&self) -> Option<(Header, u8)> {
        if self.completed {
            return None;
        }
        let count = self.total_parts.unwrap_or(self.parts.len());
        let first = (0..count).find(|sequence| {
            self.parts.get(*sequence).and_then(Option::as_ref).is_none()
        })?;
        let base = first / WINDOW * WINDOW;
        let span = (count - base).min(WINDOW);
        let header = Header {
            base: base as u16,
            span: span as u8,
            final_window: base + span == count,
            ..self.header
        };
        let mut missing = 0u8;
        for offset in 0..span {
            if self.parts.get(base + offset).and_then(Option::as_ref).is_none() {
                missing |= 1 << offset;
            }
        }
        Some((header, missing))
    }

    /// Reconstructs available contiguous envelope bytes for live display.
    /// Sparse admitted chunks contribute to the received-byte counter. The payload preview stops at the first missing sequence. Final message validation remains in merge.
    pub fn preview(&self, header: Header) -> Result<Preview> {
        let received = self.parts.iter()
            .filter_map(Option::as_ref).map(Vec::len).sum();
        let mut prefix = Vec::new();
        for part in &self.parts {
            let Some(part) = part else {
                break;
            };
            prefix.extend_from_slice(part);
        }

        let (message, total) = preview_message(&prefix, header)?;
        Ok(Preview { message, received, total })
    }

    /// Validates a prospective window before changing admitted receiver bytes.
    /// The temporary candidate owns at most MAX_WIRE bytes of record payload. Duplicate checks, exact record lengths, envelope metadata and final CRC all precede commit. A rejected candidate leaves prior parts, completion state and repair masks unchanged. Returned ACK bits therefore refer to committed records.
    pub fn merge(
        &mut self,
        header: Header,
        chunks: &[Data],
    ) -> Result<(u8, Option<Message>)> {
        if !header.valid_geometry()
            || self.header.source != header.source
            || self.header.destination != header.destination
            || self.header.message != header.message
            || self.header.reply != header.reply
            || self.header.kind != header.kind
        {
            return Err(Error::data("addressed window conflicts with its assembly"));
        }

        let end = header.base as usize + header.span as usize;
        let minimum = self.minimum_parts.max(
            end + usize::from(!header.final_window),
        );
        let mut total_parts = self.total_parts;
        if let Some(total) = total_parts {
            if end > total
                || (header.final_window && end != total)
                || (!header.final_window && end >= total)
            {
                return Err(Error::data("addressed final-window geometry conflicts"));
            }
        }
        if header.final_window {
            if end < self.minimum_parts || self.parts.len() > end {
                return Err(Error::data("addressed final window truncates admitted geometry"));
            }
            total_parts = Some(end);
        }

        let mut parts = self.parts.clone();
        parts.resize_with(parts.len().max(end), || None);

        for chunk in chunks {
            if chunk.sequence < header.base as usize || chunk.sequence >= end
                || chunk.bytes.is_empty() || chunk.bytes.len() > DATA_BYTES
                || (chunk.bytes.len() != DATA_BYTES
                    && !(header.final_window && chunk.sequence + 1 == end))
            {
                return Err(Error::data("addressed chunk is outside its window or is short"));
            }
            match &parts[chunk.sequence] {
                Some(bytes) if bytes != &chunk.bytes => {
                    return Err(Error::data("addressed duplicate chunk differs"));
                }
                Some(_) => {}
                None => parts[chunk.sequence] = Some(chunk.bytes.clone()),
            }
        }

        let mut prefix = Vec::new();
        for part in &parts {
            let Some(part) = part else {
                break;
            };
            prefix.extend_from_slice(part);
        }
        let (_, wire_bytes) = preview_message(&prefix, header)?;

        if let Some(wire_bytes) = wire_bytes {
            let declared_parts = wire_bytes.div_ceil(DATA_BYTES);
            if declared_parts < minimum
                || parts.len() > declared_parts
                || total_parts.is_some_and(|total| total != declared_parts)
                || header.final_window != (end == declared_parts)
            {
                return Err(Error::data("addressed window differs from envelope length"));
            }

            for (sequence, part) in parts.iter().enumerate() {
                if let Some(part) = part {
                    let expected = wire_bytes.saturating_sub(sequence * DATA_BYTES)
                        .min(DATA_BYTES);
                    if part.len() != expected {
                        return Err(Error::data("addressed record length differs from envelope"));
                    }
                }
            }
            total_parts = Some(declared_parts);
        }

        let mut mask = 0u8;
        for offset in 0..header.span as usize {
            if parts[header.base as usize + offset].is_some() {
                mask |= 1 << offset;
            }
        }

        let message = if !self.completed && total_parts.is_some_and(|total| {
            total <= parts.len() && parts[..total].iter().all(Option::is_some)
        }) {
            let total = total_parts.unwrap();
            let mut wire = Vec::new();
            for (sequence, part) in parts[..total].iter().enumerate() {
                let part = part.as_ref().unwrap();
                if sequence + 1 != total && part.len() != DATA_BYTES {
                    return Err(Error::data("nonfinal addressed chunk is short"));
                }
                wire.extend_from_slice(part);
            }
            Some(decode(&wire, header)?)
        } else {
            None
        };

        self.header = header;
        self.parts = parts;
        self.total_parts = total_parts;
        self.minimum_parts = minimum;
        self.completed |= message.is_some();
        Ok((mask, message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Message {
        Message {
            local: 1, source: 0x1234, destination: 0x5678,
            id: 71, reply: 19,
            source_call: "RX/ONE".to_string(),
            destination_call: "RX/TWO".to_string(),
            kind: Kind::Text,
            payload: Arc::from("CQ CQ CQ addressed message".as_bytes()),
            delivery: Delivery::Preparing,
        }
    }

    #[test]
    fn compressed_envelope_preserves_identity_callsigns_and_reply() {
        let original = message();
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();
        let restored = decode(&wire, header).unwrap();

        assert_eq!(restored.source, original.source);
        assert_eq!(restored.destination, original.destination);
        assert_eq!(restored.reply, 19);
        assert_eq!(restored.source_call, "RX/ONE");
        assert_eq!(restored.destination_call, "RX/TWO");
        assert_eq!(restored.payload, original.payload);
    }

    #[test]
    fn ACK_requires_reverse_terminal_addresses_and_matching_window() {
        let original = message();
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();
        let ack = Ack::for_header(header, header.mask());

        assert!(Ack::read(&ack.encode()).unwrap().matches(header));
        assert!(!Ack { source: 99, ..ack }.matches(header));
        assert!(!Ack { destination: 99, ..ack }.matches(header));
        assert!(!Ack { message: 99, ..ack }.matches(header));
        assert!(!Ack { base: 1, ..ack }.matches(header));
        assert!(!ack.matches(Header { destination: 0, ..header }));
    }

    #[test]
    fn LZ_round_trips_overlap_and_incompressible_data() {
        for input in [
            vec![7; 16000],
            (0..16000).map(|index| (index * 31) as u8).collect(),
            b"short text".to_vec(),
            Vec::new(),
        ] {
            let compressed = compress(&input);
            assert_eq!(decompress(&compressed, input.len()).unwrap(), input);
        }
        assert!(decompress(&[1, 0, 0], 3).is_err());
    }

    #[test]
    fn compressed_text_appears_before_complete_message_validation() {
        let mut original = message();
        original.payload = Arc::from("CQ TEST ".repeat(400).into_bytes());
        let wire = encode(&original).unwrap();
        assert_eq!(wire[6], 1);
        let header = Header::for_message(&original, &wire, 0).unwrap();

        let mut appeared = false;
        let mut previous = Vec::new();
        for end in 16..wire.len() {
            let (preview, total) = preview_message(&wire[..end], header).unwrap();
            assert_eq!(total, Some(wire.len()));
            assert!(original.payload.starts_with(&preview.payload));
            assert!(preview.payload.starts_with(&previous));
            previous = preview.payload.to_vec();
            appeared |= !preview.payload.is_empty();
        }
        assert!(appeared);
        assert_eq!(
            preview_message(&wire, header).unwrap().0.payload,
            original.payload,
        );
    }

    #[test]
    fn incomplete_LZ_reference_preserves_the_last_complete_token() {
        let source = b"AAAAAA".to_vec();
        let compressed = compress(&source);
        for end in 0..compressed.len() {
            let preview = expand_prefix(&compressed[..end], source.len()).unwrap();
            assert!(source.starts_with(&preview));
        }
        assert_eq!(expand_prefix(&compressed, source.len()).unwrap(), source);
    }

    #[test]
    fn sparse_chunks_increase_byte_count_without_skipping_payload_holes() {
        let original = message();
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();
        let mut assembly = Assembly::new(header);
        let second = Data {
            sequence: 1,
            bytes: wire[DATA_BYTES..DATA_BYTES * 2].to_vec(),
        };
        assembly.merge(header, &[second]).unwrap();

        let preview = assembly.preview(header).unwrap();
        assert_eq!(preview.received, DATA_BYTES);
        assert_eq!(preview.total, None);
        assert!(preview.message.payload.is_empty());
    }

    #[test]
    fn incomplete_UTF8_scalar_is_revealed_only_after_its_last_byte() {
        let mut original = message();
        original.payload = Arc::from("Я".as_bytes());
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();

        let raw = if wire[6] == 1 {
            decompress(
                &wire[16..],
                u32::from_le_bytes(wire[8..12].try_into().unwrap()) as usize,
            ).unwrap()
        } else {
            wire[16..].to_vec()
        };
        let mut partial = Vec::new();
        partial.extend_from_slice(b"ANI1");
        partial.extend_from_slice(&((16 + raw.len()) as u16).to_le_bytes());
        partial.extend_from_slice(&[0, 0]);
        partial.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        partial.extend_from_slice(&crc32(&raw).to_le_bytes());
        partial.extend_from_slice(&raw[..raw.len() - 1]);

        assert!(preview_message(&partial, header).unwrap().0.payload.is_empty());
        partial.push(*raw.last().unwrap());
        assert_eq!(preview_message(&partial, header).unwrap().0.payload, original.payload);
    }

    #[test]
    fn chunk_identity_is_checked_before_assembly() {
        let original = message();
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();
        let data = data_record(header, 0, &wire[..DATA_BYTES]);

        assert!(read_data(&data, header).is_some());
        assert!(read_data(&data, Header { source: 99, ..header }).is_none());
        assert!(read_data(&data, Header { message: 99, ..header }).is_none());
    }

    #[test]
    fn whole_message_checksum_binds_route_as_well_as_payload() {
        let original = message();
        let wire = encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();

        assert!(decode(&wire, Header { destination: 99, ..header }).is_err());
        assert!(decode(&wire, Header { reply: 99, ..header }).is_err());

        let mut damaged = wire.to_vec();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(decode(&damaged, header).is_err());
    }
}