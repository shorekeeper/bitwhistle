use std::{fmt, str};

pub const VERSION: u8 = 1;
pub const PREAMBLE_LEN: usize = 16;
pub const PREAMBLE: [u8; PREAMBLE_LEN] = [0x55; PREAMBLE_LEN];
pub const SYNC: [u8; 4] = [0x1a, 0xcf, 0xfc, 0x1d];
pub const PREFIX_LEN: usize = PREAMBLE_LEN + SYNC.len();
pub const HEADER_LEN: usize = 8;
pub const CRC_LEN: usize = 2;
pub const MIN_PACKET_LEN: usize = PREFIX_LEN + HEADER_LEN + CRC_LEN;
pub const MAX_PAYLOAD_LEN: usize = 1024;
pub const MAX_PACKET_LEN: usize = PREFIX_LEN + HEADER_LEN + MAX_PAYLOAD_LEN + CRC_LEN;
pub const LEAD_IN_SYMBOLS: usize = 16;
pub const TAIL_SYMBOLS: usize = 8;
pub const ACK_REQUESTED: u8 = 0x01;
pub const KNOWN_FLAGS: u8 = ACK_REQUESTED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Text = 1,
    Command = 2,
    Ack = 3,
    Repeat = 4,
}

impl FrameKind {
    pub fn from_byte(value: u8) -> Result<Self, CodecError> {
        match value {
            1 => Ok(Self::Text),
            2 => Ok(Self::Command),
            3 => Ok(Self::Ack),
            4 => Ok(Self::Repeat),
            _ => Err(CodecError::UnknownKind(value)),
        }
    }

    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Command => "command",
            Self::Ack => "ack",
            Self::Repeat => "repeat",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub flags: u8,
    pub sequence: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(
        kind: FrameKind,
        flags: u8,
        sequence: u16,
        payload: Vec<u8>,
    ) -> Result<Self, CodecError> {
        let frame = Self { kind, flags, sequence, payload };
        frame.validate()?;
        Ok(frame)
    }

    fn validate(&self) -> Result<(), CodecError> {
        if self.payload.len() > MAX_PAYLOAD_LEN {
            return Err(CodecError::PayloadTooLarge {
                length: self.payload.len(),
                maximum: MAX_PAYLOAD_LEN,
            });
        }

        if self.flags & !KNOWN_FLAGS != 0 {
            return Err(CodecError::InvalidFlags(self.flags));
        }

        if self.kind == FrameKind::Ack
            && str::from_utf8(&self.payload).is_err()
        {
            return Err(CodecError::InvalidText);
        }

        if matches!(self.kind, FrameKind::Ack | FrameKind::Repeat)
            && self.flags != 0
        {
            return Err(CodecError::InvalidFlags(self.flags));
        }

        if self.kind == FrameKind::Repeat
            && (self.sequence != 0 || !self.payload.is_empty())
        {
            return Err(CodecError::InvalidControlFrame);
        }

        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    PayloadTooLarge { length: usize, maximum: usize },
    UnknownVersion(u8),
    UnknownKind(u8),
    InvalidFlags(u8),
    UnsupportedHeaderLength(u8),
    InvalidText,
    InvalidControlFrame,
    BadPreamble,
    BadSync,
    Truncated { needed: usize, actual: usize },
    LengthMismatch { expected: usize, actual: usize },
    CrcMismatch { transmitted: u16, calculated: u16 },
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { length, maximum } => {
                write!(formatter, "payload length {length} exceeds {maximum}")
            }
            Self::UnknownVersion(version) => write!(formatter, "unknown frame version {version}"),
            Self::UnknownKind(kind) => write!(formatter, "unknown frame kind {kind}"),
            Self::InvalidFlags(flags) => write!(formatter, "invalid frame flags 0x{flags:02x}"),
            Self::UnsupportedHeaderLength(length) => {
                write!(formatter, "unsupported header length {length}")
            }
            Self::InvalidText => write!(formatter, "text payload is not valid UTF-8"),
            Self::InvalidControlFrame => write!(formatter, "invalid control frame"),
            Self::BadPreamble => write!(formatter, "invalid preamble"),
            Self::BadSync => write!(formatter, "invalid sync word"),
            Self::Truncated { needed, actual } => {
                write!(formatter, "frame needs {needed} bytes, received {actual}")
            }
            Self::LengthMismatch { expected, actual } => {
                write!(formatter, "frame length is {actual}, expected {expected}")
            }
            Self::CrcMismatch { transmitted, calculated } => write!(
                formatter,
                "CRC mismatch: received 0x{transmitted:04x}, calculated 0x{calculated:04x}"
            ),
        }
    }
}

impl std::error::Error for CodecError {}

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xffff_u16;

    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }

    crc
}

pub fn encode(frame: &Frame) -> Result<Vec<u8>, CodecError> {
    frame.validate()?;

    let mut packet = Vec::with_capacity(PREFIX_LEN + HEADER_LEN + frame.payload.len() + CRC_LEN);
    packet.extend_from_slice(&PREAMBLE);
    packet.extend_from_slice(&SYNC);

    let header_start = packet.len();
    packet.extend_from_slice(&[
        VERSION,
        frame.kind.as_byte(),
        frame.flags,
        HEADER_LEN as u8,
    ]);
    packet.extend_from_slice(&frame.sequence.to_be_bytes());
    packet.extend_from_slice(&(frame.payload.len() as u16).to_be_bytes());
    packet.extend_from_slice(&frame.payload);

    let crc = crc16(&packet[header_start..]);
    packet.extend_from_slice(&crc.to_be_bytes());
    Ok(packet)
}

pub fn decode(packet: &[u8]) -> Result<Frame, CodecError> {
    if packet.len() < MIN_PACKET_LEN {
        return Err(CodecError::Truncated {
            needed: MIN_PACKET_LEN,
            actual: packet.len(),
        });
    }

    if &packet[..PREAMBLE_LEN] != PREAMBLE.as_slice() {
        return Err(CodecError::BadPreamble);
    }

    if &packet[PREAMBLE_LEN..PREFIX_LEN] != SYNC.as_slice() {
        return Err(CodecError::BadSync);
    }

    let header = &packet[PREFIX_LEN..PREFIX_LEN + HEADER_LEN];
    if header[0] != VERSION {
        return Err(CodecError::UnknownVersion(header[0]));
    }

    let kind = FrameKind::from_byte(header[1])?;
    if header[2] & !KNOWN_FLAGS != 0 {
        return Err(CodecError::InvalidFlags(header[2]));
    }

    if header[3] as usize != HEADER_LEN {
        return Err(CodecError::UnsupportedHeaderLength(header[3]));
    }

    let sequence = u16::from_be_bytes([header[4], header[5]]);
    let payload_len = u16::from_be_bytes([header[6], header[7]]) as usize;
    if payload_len > MAX_PAYLOAD_LEN {
        return Err(CodecError::PayloadTooLarge {
            length: payload_len,
            maximum: MAX_PAYLOAD_LEN,
        });
    }

    let expected_len = PREFIX_LEN + HEADER_LEN + payload_len + CRC_LEN;
    if packet.len() < expected_len {
        return Err(CodecError::Truncated {
            needed: expected_len,
            actual: packet.len(),
        });
    }

    if packet.len() != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            actual: packet.len(),
        });
    }

    let payload_start = PREFIX_LEN + HEADER_LEN;
    let payload_end = payload_start + payload_len;
    let transmitted = u16::from_be_bytes([packet[payload_end], packet[payload_end + 1]]);
    let calculated = crc16(&packet[PREFIX_LEN..payload_end]);

    if transmitted != calculated {
        return Err(CodecError::CrcMismatch { transmitted, calculated });
    }

    Frame::new(kind, header[2], sequence, packet[payload_start..payload_end].to_vec())
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    pub fn next_frame(&mut self) -> Option<Result<Frame, CodecError>> {
        let Some(start) = find_prefix(&self.buffer) else {
            self.retain_prefix_tail();
            return None;
        };

        if start != 0 {
            self.buffer.drain(..start);
        }

        if self.buffer.len() < MIN_PACKET_LEN {
            return None;
        }

        let packet_len = match packet_len_from_header(&self.buffer) {
            Ok(length) => length,
            Err(error) => {
                self.buffer.drain(..1);
                return Some(Err(error));
            }
        };

        if self.buffer.len() < packet_len {
            return None;
        }

        let result = decode(&self.buffer[..packet_len]);
        self.buffer.drain(..packet_len);
        Some(result)
    }

    fn retain_prefix_tail(&mut self) {
        let keep = self.buffer.len().min(PREFIX_LEN.saturating_sub(1));
        let discard = self.buffer.len() - keep;
        self.buffer.drain(..discard);
    }
}

fn find_prefix(data: &[u8]) -> Option<usize> {
    data.windows(PREFIX_LEN).position(is_prefix)
}

fn is_prefix(data: &[u8]) -> bool {
    data.len() >= PREFIX_LEN
        && data[..PREAMBLE_LEN].iter().all(|&byte| byte == 0x55)
        && data[PREAMBLE_LEN..PREFIX_LEN] == SYNC
}

pub(crate) fn packet_len_from_header(packet: &[u8]) -> Result<usize, CodecError> {
    let needed = PREFIX_LEN + HEADER_LEN;
    if packet.len() < needed {
        return Err(CodecError::Truncated {
            needed,
            actual: packet.len(),
        });
    }
    if packet[..PREAMBLE_LEN] != PREAMBLE {
        return Err(CodecError::BadPreamble);
    }
    if packet[PREAMBLE_LEN..PREFIX_LEN] != SYNC {
        return Err(CodecError::BadSync);
    }

    let header = &packet[PREFIX_LEN..needed];
    if header[0] != VERSION {
        return Err(CodecError::UnknownVersion(header[0]));
    }
    FrameKind::from_byte(header[1])?;
    if header[2] & !KNOWN_FLAGS != 0 {
        return Err(CodecError::InvalidFlags(header[2]));
    }
    if header[3] as usize != HEADER_LEN {
        return Err(CodecError::UnsupportedHeaderLength(header[3]));
    }

    let payload_len = u16::from_be_bytes([header[6], header[7]]) as usize;
    if payload_len > MAX_PAYLOAD_LEN {
        return Err(CodecError::PayloadTooLarge {
            length: payload_len,
            maximum: MAX_PAYLOAD_LEN,
        });
    }

    Ok(PREFIX_LEN + HEADER_LEN + payload_len + CRC_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ccitt_false_check_value() {
        assert_eq!(crc16(b"123456789"), 0x29b1);
    }

    #[test]
    fn encodes_header_and_round_trips_text() {
        let frame = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            0x1234,
            b"ok".to_vec(),
        )
        .expect("valid frame");
        let packet = encode(&frame).expect("encoded frame");

        assert_eq!(&packet[..PREAMBLE_LEN], PREAMBLE.as_slice());
        assert_eq!(&packet[PREAMBLE_LEN..PREFIX_LEN], SYNC.as_slice());
        assert_eq!(
            &packet[PREFIX_LEN..PREFIX_LEN + HEADER_LEN],
            &[VERSION, 1, ACK_REQUESTED, 8, 0x12, 0x34, 0, 2]
        );
        assert_eq!(decode(&packet), Ok(frame));
    }

    #[test]
    fn rejects_corrupted_payload() {
        let frame = Frame::new(FrameKind::Command, 0, 7, b"ping".to_vec())
            .expect("valid frame");
        let mut packet = encode(&frame).expect("encoded frame");
        packet[PREFIX_LEN + HEADER_LEN] ^= 0x20;

        assert!(matches!(
            decode(&packet),
            Err(CodecError::CrcMismatch { .. })
        ));
    }

    #[test]
    fn finds_fragmented_frames_after_noise() {
        let first = encode(
            &Frame::new(FrameKind::Text, 0, 10, b"first".to_vec())
                .expect("valid frame"),
        )
        .expect("encoded frame");
        let second = encode(
            &Frame::new(FrameKind::Command, 0, 11, b"second".to_vec())
                .expect("valid frame"),
        )
        .expect("encoded frame");

        let mut decoder = FrameDecoder::new();
        decoder.push(&[0x00, 0xff, 0x55]);
        decoder.push(&first[..9]);
        assert!(decoder.next_frame().is_none());

        decoder.push(&first[9..]);
        decoder.push(&second);

        let first_frame = decoder.next_frame()
            .expect("first result")
            .expect("first frame");
        let second_frame = decoder.next_frame()
            .expect("second result")
            .expect("second frame");

        assert_eq!(first_frame.sequence, 10);
        assert_eq!(second_frame.sequence, 11);
        assert_eq!(decoder.buffered_len(), 0);
        decoder.clear();
    }

    #[test]
    fn round_trips_repeat_control_frame() {
        let frame = Frame::new(
            FrameKind::Repeat,
            0,
            0,
            Vec::new(),
        )
        .expect("repeat frame");
        let packet = encode(&frame).expect("encoded repeat frame");

        assert_eq!(decode(&packet), Ok(frame));
        assert!(matches!(
            Frame::new(FrameKind::Repeat, 0, 1, Vec::new()),
            Err(CodecError::InvalidControlFrame),
        ));
    }

    #[test]
    fn rejects_invalid_ack_text_and_large_payloads() {
        assert!(matches!(
            Frame::new(FrameKind::Ack, 0, 1, vec![0xff]),
            Err(CodecError::InvalidText)
        ));
        assert!(matches!(
            Frame::new(
                FrameKind::Command,
                0,
                1,
                vec![0; MAX_PAYLOAD_LEN + 1],
            ),
            Err(CodecError::PayloadTooLarge { .. })
        ));
    }
}