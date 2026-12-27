use crate::{
    chord,
    protocol::{Frame, FrameKind, ACK_REQUESTED},
    transport::{self, TransportError},
};
use std::{
    collections::VecDeque,
    fmt, str,
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

pub const ACK_DELAY_MS: u64 = 300;
pub const ACK_TIMEOUT_MS: u64 = 10_000;
pub const MAX_ATTEMPTS: u8 = 3;

const RECORD_CACHE_SIZE: usize = 256;
const ASSEMBLY_LIMIT: usize = 16;
const CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_COMMAND_REPLY_BYTES: usize = 96;

static HUB: OnceLock<Mutex<LinkHub>> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub kind: FrameKind,
    pub message_id: Option<u32>,
    pub fragment_count: u16,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub duplicate: bool,
    pub ack_requested: bool,
    pub message_id: Option<u32>,
    pub fragment_index: Option<u16>,
    pub fragment_count: Option<u16>,
    pub delivery: Option<Delivery>,
}

#[derive(Clone)]
struct Record {
    sequence: u16,
    kind: FrameKind,
    payload: Vec<u8>,
    ack_payload: Vec<u8>,
    message_id: Option<u32>,
    fragment_index: Option<u16>,
    fragment_count: Option<u16>,
    touched: Instant,
}

struct Assembly {
    message_id: u32,
    kind: FrameKind,
    fragment_count: u16,
    parts: Vec<Option<Vec<u8>>>,
    touched: Instant,
}

#[derive(Default)]
struct LinkHub {
    records: VecDeque<Record>,
    assemblies: Vec<Assembly>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    UnknownSequence(u16),
    InvalidText,
    FragmentConflict,
    AssemblyLimit,
    Transport(TransportError),
}

impl fmt::Display for LinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSequence(sequence) => {
                write!(formatter, "no received frame matches sequence {sequence}")
            }
            Self::InvalidText => write!(formatter, "reassembled message is not valid UTF-8"),
            Self::FragmentConflict => write!(formatter, "fragment conflicts with message state"),
            Self::AssemblyLimit => write!(formatter, "message assembly limit reached"),
            Self::Transport(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<TransportError> for LinkError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

pub fn observe(frame: &Frame) -> Result<Receipt, LinkError> {
    if matches!(frame.kind, FrameKind::Ack | FrameKind::Repeat) {
        return Ok(Receipt {
            duplicate: false,
            ack_requested: false,
            message_id: None,
            fragment_index: None,
            fragment_count: None,
            delivery: None,
        });
    }

    let ack_requested = frame.flags & ACK_REQUESTED != 0;
    let mut hub = lock_hub();
    remove_expired(&mut hub);

    if let Some(record) = hub.records.iter_mut().rev().find(|record| {
        record.sequence == frame.sequence
            && record.kind == frame.kind
            && record.payload == frame.payload
    }) {
        record.touched = Instant::now();

        return Ok(Receipt {
            duplicate: true,
            ack_requested,
            message_id: record.message_id,
            fragment_index: record.fragment_index,
            fragment_count: record.fragment_count,
            delivery: None,
        });
    }

    let fragment = transport::decode_fragment(&frame.payload)?;
    let mut duplicate = false;
    let mut ack_payload = Vec::new();
    let mut delivery = None;
    let mut message_id = None;
    let mut fragment_index = None;
    let mut fragment_count = None;

    if let Some(fragment) = fragment {
        message_id = Some(fragment.message_id);
        fragment_index = Some(fragment.index);
        fragment_count = Some(fragment.count);

        let position = if let Some(position) = hub.assemblies.iter()
            .position(|assembly| {
                assembly.message_id == fragment.message_id
                    && assembly.kind == frame.kind
            })
        {
            position
        } else {
            if hub.assemblies.len() >= ASSEMBLY_LIMIT {
                return Err(LinkError::AssemblyLimit);
            }

            hub.assemblies.push(Assembly {
                message_id: fragment.message_id,
                kind: frame.kind,
                fragment_count: fragment.count,
                parts: vec![None; fragment.count as usize],
                touched: Instant::now(),
            });
            hub.assemblies.len() - 1
        };

        let mut completed = None;

        {
            let assembly = &mut hub.assemblies[position];
            if assembly.fragment_count != fragment.count {
                return Err(LinkError::FragmentConflict);
            }

            let slot = &mut assembly.parts[fragment.index as usize];
            if let Some(existing) = slot {
                if existing != fragment.data {
                    return Err(LinkError::FragmentConflict);
                }
                duplicate = true;
            } else {
                *slot = Some(fragment.data.to_vec());
            }

            assembly.touched = Instant::now();

            if assembly.parts.iter().all(Option::is_some) {
                let length: usize = assembly.parts.iter()
                    .map(|part| part.as_ref().map_or(0, Vec::len))
                    .sum();

                if length > transport::MAX_MESSAGE_BYTES {
                    return Err(LinkError::Transport(
                        TransportError::PayloadTooLarge {
                            length,
                            maximum: transport::MAX_MESSAGE_BYTES,
                        },
                    ));
                }

                let mut payload = Vec::with_capacity(length);
                for part in &assembly.parts {
                    payload.extend_from_slice(
                        part.as_ref().expect("complete assembly"),
                    );
                }
                completed = Some(payload);
            }
        }

        if let Some(payload) = completed {
            hub.assemblies.remove(position);
            validate_message(frame.kind, &payload)?;

            if frame.kind == FrameKind::Command {
                ack_payload = execute_command(&payload);
            }

            delivery = Some(Delivery {
                kind: frame.kind,
                message_id: Some(fragment.message_id),
                fragment_count: fragment.count,
                payload,
            });
        }
    } else {
        validate_message(frame.kind, &frame.payload)?;

        if frame.kind == FrameKind::Command {
            ack_payload = execute_command(&frame.payload);
        }

        delivery = Some(Delivery {
            kind: frame.kind,
            message_id: None,
            fragment_count: 1,
            payload: frame.payload.clone(),
        });
    }

    if hub.records.len() >= RECORD_CACHE_SIZE {
        hub.records.pop_front();
    }

    hub.records.push_back(Record {
        sequence: frame.sequence,
        kind: frame.kind,
        payload: frame.payload.clone(),
        ack_payload,
        message_id,
        fragment_index,
        fragment_count,
        touched: Instant::now(),
    });

    Ok(Receipt {
        duplicate,
        ack_requested,
        message_id,
        fragment_index,
        fragment_count,
        delivery,
    })
}

pub fn acknowledgment(sequence: u16) -> Result<Frame, LinkError> {
    let mut hub = lock_hub();
    remove_expired(&mut hub);

    let record = hub.records.iter_mut().rev()
        .find(|record| record.sequence == sequence)
        .ok_or(LinkError::UnknownSequence(sequence))?;
    record.touched = Instant::now();

    Frame::new(
        FrameKind::Ack,
        0,
        sequence,
        record.ack_payload.clone(),
    )
    .map_err(|_| LinkError::UnknownSequence(sequence))
}

fn validate_message(kind: FrameKind, payload: &[u8]) -> Result<(), LinkError> {
    if matches!(kind, FrameKind::Text | FrameKind::Command)
        && str::from_utf8(payload).is_err()
    {
        return Err(LinkError::InvalidText);
    }

    Ok(())
}

fn execute_command(payload: &[u8]) -> Vec<u8> {
    let Ok(text) = str::from_utf8(payload) else {
        return b"error: command is not UTF-8".to_vec();
    };
    let command = text.trim();

    if command.is_empty() {
        return b"error: empty command".to_vec();
    }

    let name_end = command.find(char::is_whitespace)
        .unwrap_or(command.len());
    let name = &command[..name_end];
    let argument = command[name_end..].trim_start();

    let result = match name {
        "ping" if argument.is_empty() => "pong".to_owned(),
        "status" if argument.is_empty() => format!(
            "ready mode={} profiles=robust,normal,fast fec={}",
            chord::MODE_NAME,
            chord::FEC_NAME,
        ),
        "help" if argument.is_empty() => {
            "ping | status | help | echo TEXT".to_owned()
        }
        "echo" if !argument.is_empty() => argument.to_owned(),
        "echo" => "error: echo requires text".to_owned(),
        _ => format!("error: unknown command {name}"),
    };

    limited_utf8(&result)
}

fn limited_utf8(value: &str) -> Vec<u8> {
    let mut end = value.len().min(MAX_COMMAND_REPLY_BYTES);

    while !value.is_char_boundary(end) {
        end -= 1;
    }

    value.as_bytes()[..end].to_vec()
}

fn remove_expired(hub: &mut LinkHub) {
    let now = Instant::now();

    hub.records.retain(|record| {
        now.duration_since(record.touched) <= CACHE_TTL
    });
    hub.assemblies.retain(|assembly| {
        now.duration_since(assembly.touched) <= CACHE_TTL
    });
}

fn lock_hub() -> MutexGuard<'static, LinkHub> {
    HUB.get_or_init(|| Mutex::new(LinkHub::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_fragmented_text() {
        let message = vec![b'a'; transport::FRAGMENT_DATA_BYTES + 7];
        let message_id = 71_001;
        let first_payload = transport::encode_fragment(
            message_id,
            0,
            2,
            &message[..transport::FRAGMENT_DATA_BYTES],
        )
        .expect("first fragment");
        let second_payload = transport::encode_fragment(
            message_id,
            1,
            2,
            &message[transport::FRAGMENT_DATA_BYTES..],
        )
        .expect("second fragment");

        let first = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            51_001,
            first_payload,
        )
        .expect("first frame");
        let second = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            51_002,
            second_payload,
        )
        .expect("second frame");

        let first_receipt = observe(&first).expect("first receipt");
        let second_receipt = observe(&second).expect("second receipt");

        assert!(first_receipt.delivery.is_none());
        assert_eq!(
            second_receipt.delivery.expect("message").payload,
            message,
        );
    }

    #[test]
    fn duplicate_fragment_is_not_delivered_twice() {
        let payload = transport::encode_fragment(
            71_002,
            0,
            1,
            b"once",
        )
        .expect("fragment");
        let frame = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            51_003,
            payload,
        )
        .expect("frame");

        let first = observe(&frame).expect("first receipt");
        let second = observe(&frame).expect("second receipt");

        assert!(first.delivery.is_some());
        assert!(second.duplicate);
        assert!(second.delivery.is_none());
    }

    #[test]
    fn returns_command_result_on_final_fragment() {
        let payload = transport::encode_fragment(
            71_003,
            0,
            1,
            b"ping",
        )
        .expect("fragment");
        let frame = Frame::new(
            FrameKind::Command,
            ACK_REQUESTED,
            51_004,
            payload,
        )
        .expect("frame");

        observe(&frame).expect("receipt");
        let ack = acknowledgment(frame.sequence).expect("acknowledgment");

        assert_eq!(ack.payload, b"pong");
    }
}