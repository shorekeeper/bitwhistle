use crate::{
    chord::ChordProfile,
    protocol::{Frame, FrameKind, ACK_REQUESTED},
};
use std::{
    fmt, str,
    sync::{
        atomic::{AtomicU16, Ordering},
        Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};

pub const FRAGMENT_HEADER_LEN: usize = 12;
pub const FRAGMENT_DATA_BYTES: usize = 192;
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
pub const MAX_FRAGMENTS: usize =
    (MAX_MESSAGE_BYTES + FRAGMENT_DATA_BYTES - 1) / FRAGMENT_DATA_BYTES;

const MAGIC: [u8; 4] = [0x89, b'B', b'W', 1];
const MAX_OUTBOUND_SESSIONS: usize = 8;
const SESSION_TTL: Duration = Duration::from_secs(300);

static NEXT_SEQUENCE: AtomicU16 = AtomicU16::new(1);
static HUB: OnceLock<Mutex<OutboundHub>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fragment<'a> {
    pub message_id: u32,
    pub index: u16,
    pub count: u16,
    pub data: &'a [u8],
}

#[derive(Clone, Debug)]
pub struct OutboundItem {
    pub transfer_id: u32,
    pub message_id: u32,
    pub fragment_index: u16,
    pub fragment_count: u16,
    pub profile: ChordProfile,
    pub frame: Frame,
}

struct OutboundSession {
    message_id: u32,
    profile: ChordProfile,
    frames: Vec<Frame>,
    index: usize,
    touched: Instant,
}

#[derive(Default)]
struct OutboundHub {
    next_transfer_id: u32,
    next_message_id: u32,
    sessions: Vec<(u32, OutboundSession)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    PayloadTooLarge { length: usize, maximum: usize },
    InvalidText,
    InvalidEnvelope,
    InvalidFragmentIndex,
    InvalidFragmentCount,
    FragmentTooLarge,
    UnsupportedKind,
    SessionLimit,
    UnknownTransfer,
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { length, maximum } => {
                write!(formatter, "message length {length} exceeds {maximum}")
            }
            Self::InvalidText => write!(formatter, "message is not valid UTF-8"),
            Self::InvalidEnvelope => write!(formatter, "invalid fragment envelope"),
            Self::InvalidFragmentIndex => write!(formatter, "invalid fragment index"),
            Self::InvalidFragmentCount => write!(formatter, "invalid fragment count"),
            Self::FragmentTooLarge => write!(formatter, "fragment data is too large"),
            Self::UnsupportedKind => write!(formatter, "unsupported message kind"),
            Self::SessionLimit => write!(formatter, "outbound session limit reached"),
            Self::UnknownTransfer => write!(formatter, "outbound transfer was not found"),
        }
    }
}

impl std::error::Error for TransportError {}

pub fn next_sequence() -> u16 {
    loop {
        let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        if sequence != 0 {
            return sequence;
        }
    }
}

pub fn start(
    kind: FrameKind,
    payload: &[u8],
    profile: ChordProfile,
) -> Result<OutboundItem, TransportError> {
    if !matches!(kind, FrameKind::Text | FrameKind::Command) {
        return Err(TransportError::UnsupportedKind);
    }
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(TransportError::PayloadTooLarge {
            length: payload.len(),
            maximum: MAX_MESSAGE_BYTES,
        });
    }
    if str::from_utf8(payload).is_err() {
        return Err(TransportError::InvalidText);
    }

    let mut hub = lock_hub();
    remove_expired(&mut hub);

    if hub.sessions.len() >= MAX_OUTBOUND_SESSIONS {
        return Err(TransportError::SessionLimit);
    }

    let occupied_ids: Vec<u32> = hub.sessions
        .iter()
        .map(|(id, _)| *id)
        .collect();
    let transfer_id = next_nonzero_id(
        &mut hub.next_transfer_id,
        |candidate| occupied_ids.contains(&candidate),
    );
    let message_id = next_nonzero_id(
        &mut hub.next_message_id,
        |_| false,
    );
    let count = fragment_count(payload.len());
    let mut frames = Vec::with_capacity(count);

    for index in 0..count {
        let start = index * FRAGMENT_DATA_BYTES;
        let end = (start + FRAGMENT_DATA_BYTES).min(payload.len());
        let data = if start < payload.len() {
            &payload[start..end]
        } else {
            &[]
        };
        let envelope = encode_fragment(
            message_id,
            index as u16,
            count as u16,
            data,
        )?;
        let frame = Frame::new(
            kind,
            ACK_REQUESTED,
            next_sequence(),
            envelope,
        )
        .map_err(|_| TransportError::InvalidEnvelope)?;
        frames.push(frame);
    }

    let session = OutboundSession {
        message_id,
        profile,
        frames,
        index: 0,
        touched: Instant::now(),
    };
    let item = session_item(transfer_id, &session);
    hub.sessions.push((transfer_id, session));
    Ok(item)
}

pub fn advance(
    transfer_id: u32,
) -> Result<Option<OutboundItem>, TransportError> {
    let mut hub = lock_hub();
    remove_expired(&mut hub);

    let Some(position) = hub.sessions.iter()
        .position(|(id, _)| *id == transfer_id)
    else {
        return Err(TransportError::UnknownTransfer);
    };

    let complete = {
        let session = &mut hub.sessions[position].1;
        session.touched = Instant::now();

        if session.index + 1 >= session.frames.len() {
            true
        } else {
            session.index += 1;
            false
        }
    };

    if complete {
        hub.sessions.remove(position);
        return Ok(None);
    }

    Ok(Some(session_item(
        transfer_id,
        &hub.sessions[position].1,
    )))
}

pub fn close(transfer_id: u32) -> bool {
    let mut hub = lock_hub();

    if let Some(position) = hub.sessions.iter()
        .position(|(id, _)| *id == transfer_id)
    {
        hub.sessions.remove(position);
        true
    } else {
        false
    }
}

pub fn encode_fragment(
    message_id: u32,
    index: u16,
    count: u16,
    data: &[u8],
) -> Result<Vec<u8>, TransportError> {
    if message_id == 0 {
        return Err(TransportError::InvalidEnvelope);
    }
    if count == 0 || count as usize > MAX_FRAGMENTS {
        return Err(TransportError::InvalidFragmentCount);
    }
    if index >= count {
        return Err(TransportError::InvalidFragmentIndex);
    }
    if data.len() > FRAGMENT_DATA_BYTES {
        return Err(TransportError::FragmentTooLarge);
    }

    let mut payload = Vec::with_capacity(FRAGMENT_HEADER_LEN + data.len());
    payload.extend_from_slice(&MAGIC);
    payload.extend_from_slice(&message_id.to_le_bytes());
    payload.extend_from_slice(&index.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    payload.extend_from_slice(data);
    Ok(payload)
}

pub fn decode_fragment(
    payload: &[u8],
) -> Result<Option<Fragment<'_>>, TransportError> {
    if payload.len() < MAGIC.len() || payload[..MAGIC.len()] != MAGIC {
        return Ok(None);
    }
    if payload.len() < FRAGMENT_HEADER_LEN {
        return Err(TransportError::InvalidEnvelope);
    }

    let message_id = u32::from_le_bytes(
        payload[4..8].try_into().expect("four bytes"),
    );
    let index = u16::from_le_bytes(
        payload[8..10].try_into().expect("two bytes"),
    );
    let count = u16::from_le_bytes(
        payload[10..12].try_into().expect("two bytes"),
    );
    let data = &payload[FRAGMENT_HEADER_LEN..];

    if message_id == 0 {
        return Err(TransportError::InvalidEnvelope);
    }
    if count == 0 || count as usize > MAX_FRAGMENTS {
        return Err(TransportError::InvalidFragmentCount);
    }
    if index >= count {
        return Err(TransportError::InvalidFragmentIndex);
    }
    if data.len() > FRAGMENT_DATA_BYTES {
        return Err(TransportError::FragmentTooLarge);
    }

    Ok(Some(Fragment {
        message_id,
        index,
        count,
        data,
    }))
}

fn fragment_count(length: usize) -> usize {
    if length == 0 {
        1
    } else {
        length / FRAGMENT_DATA_BYTES
            + usize::from(length % FRAGMENT_DATA_BYTES != 0)
    }
}

fn session_item(
    transfer_id: u32,
    session: &OutboundSession,
) -> OutboundItem {
    OutboundItem {
        transfer_id,
        message_id: session.message_id,
        fragment_index: session.index as u16,
        fragment_count: session.frames.len() as u16,
        profile: session.profile,
        frame: session.frames[session.index].clone(),
    }
}

fn next_nonzero_id(
    value: &mut u32,
    occupied: impl Fn(u32) -> bool,
) -> u32 {
    loop {
        *value = value.wrapping_add(1);
        if *value != 0 && !occupied(*value) {
            return *value;
        }
    }
}

fn remove_expired(hub: &mut OutboundHub) {
    let now = Instant::now();
    hub.sessions.retain(|(_, session)| {
        now.duration_since(session.touched) <= SESSION_TTL
    });
}

fn lock_hub() -> MutexGuard<'static, OutboundHub> {
    HUB.get_or_init(|| Mutex::new(OutboundHub::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_envelope_round_trips() {
        let encoded = encode_fragment(17, 2, 4, b"payload")
            .expect("fragment");
        let decoded = decode_fragment(&encoded)
            .expect("valid envelope")
            .expect("fragment envelope");

        assert_eq!(decoded.message_id, 17);
        assert_eq!(decoded.index, 2);
        assert_eq!(decoded.count, 4);
        assert_eq!(decoded.data, b"payload");
    }

    #[test]
    fn outbound_session_advances_fragments() {
        let payload = vec![b'x'; FRAGMENT_DATA_BYTES * 2 + 3];
        let first = start(
            FrameKind::Text,
            &payload,
            ChordProfile::Fast,
        )
        .expect("outbound transfer");

        assert_eq!(first.fragment_index, 0);
        assert_eq!(first.fragment_count, 3);

        let second = advance(first.transfer_id)
            .expect("advance")
            .expect("second fragment");
        let third = advance(first.transfer_id)
            .expect("advance")
            .expect("third fragment");

        assert_eq!(second.fragment_index, 1);
        assert_eq!(third.fragment_index, 2);
        assert!(advance(first.transfer_id)
            .expect("complete transfer")
            .is_none());
    }

    #[test]
    fn rejects_oversized_message() {
        assert!(matches!(
            start(
                FrameKind::Text,
                &vec![0; MAX_MESSAGE_BYTES + 1],
                ChordProfile::Normal,
            ),
            Err(TransportError::PayloadTooLarge { .. }),
        ));
    }
}