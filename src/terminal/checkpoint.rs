//! Checked profile-local exchange snapshots.
//! exchanges.bwx retains up to eight receive assemblies and sixteen outgoing checkpoints. The conversation worker reads and replaces this file. The window thread supplies owned snapshots of already admitted state.
//! BWX1 starts with a four-byte signature, little-endian body length and CRC-32 of the body. The body starts with receive and send counts as u16 values. Each receive entry contains local ID and observation time as u64 values, a canonical 24-byte routing header, completion byte, total-parts value, minimum-parts value, slot count and admitted-record count. Those four counts use u16. Total-parts zero selects unknown length. Each admitted record stores sequence as u16, length as u8 and its complete payload bytes.
//! Each send entry contains local ID, a canonical routing header, wire CRC-32 and the current cumulative acknowledgment mask. The corresponding complete message file supplies immutable outgoing content. Resume checks local ID, routing identity, window geometry and encoded content before returning state.
//! Receive validation checks geometry, record lengths, contiguous envelope metadata and completed-envelope CRC. Parsing validates the complete file before publishing any restored state. The file allocation is bounded to 256 KiB. Sparse records use at most MAX_WIRE payload bytes per assembly.
//! Save constructs a complete byte image before protected sibling replacement. State snapshots retain local observation times and original wire identities. Attempt counters restart when the operator resumes a retained outgoing window.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use crate::core::{Error, Result};

use super::{
    crc32, decode, Assembly, Header, Message, DATA_BYTES, MAX_WIRE,
};

pub const MAX_RECEIVE: usize = 8;
pub const MAX_SEND: usize = 16;
const MAX_PARTS: usize = MAX_WIRE.div_ceil(DATA_BYTES);
const MAX_FILE: usize = 256 * 1024;
const NAME: &str = "exchanges.bwx";

#[derive(Clone)]
pub struct ReceiveProgress {
    pub local: u64,
    pub at: u64,
    pub assembly: Assembly,
}

impl ReceiveProgress {
    pub fn completed(&self) -> bool {
        self.assembly.completed
    }

    pub fn mask(&self) -> u8 {
        let header = self.assembly.header;
        let mut mask = 0u8;
        for offset in 0..header.span as usize {
            let sequence = header.base as usize + offset;
            if self.assembly.parts.get(sequence)
                .and_then(Option::as_ref).is_some()
            {
                mask |= 1 << offset;
            }
        }
        mask
    }
}

#[derive(Clone, Copy)]
pub struct SendProgress {
    pub local: u64,
    pub header: Header,
    pub wire_checksum: u32,
    pub acknowledged: u8,
}

impl SendProgress {
    pub fn capture(
        local: u64,
        header: Header,
        wire: &[u8],
        acknowledged: u8,
    ) -> Self {
        Self {
            local,
            header,
            wire_checksum: crc32(wire),
            acknowledged: acknowledged & header.mask(),
        }
    }

    /// Reconstructs acknowledged byte progress from an immutable message.
    /// All windows preceding base were fully acknowledged. Current mask bits contribute their actual wire-byte lengths, including the final record. Returned geometry is the exact current message window.
    pub fn resume(
        self,
        message: &Message,
        wire: &[u8],
    ) -> Result<(Header, u8, usize)> {
        validate_send(&self)?;
        let header = Header::for_message(
            message, wire, self.header.base as usize,
        )?;
        if message.local != self.local
            || header != self.header
            || crc32(wire) != self.wire_checksum
        {
            return Err(Error::data("outgoing checkpoint differs from retained message"));
        }

        let mut confirmed = (header.base as usize * DATA_BYTES).min(wire.len());
        for offset in 0..header.span as usize {
            if self.acknowledged & (1 << offset) != 0 {
                let first = (header.base as usize + offset) * DATA_BYTES;
                confirmed += wire.len().saturating_sub(first).min(DATA_BYTES);
            }
        }
        Ok((header, self.acknowledged, confirmed))
    }
}

#[derive(Clone, Default)]
pub struct State {
    pub received: Vec<ReceiveProgress>,
    pub outgoing: Vec<SendProgress>,
}

fn validate_send(progress: &SendProgress) -> Result<()> {
    if progress.local == 0 || !progress.header.valid_geometry()
        || progress.acknowledged & !progress.header.mask() != 0
    {
        return Err(Error::data("outgoing checkpoint geometry is invalid"));
    }
    Ok(())
}

fn validate_receive(progress: &ReceiveProgress) -> Result<()> {
    let assembly = &progress.assembly;
    let header = assembly.header;
    let end = header.base as usize + header.span as usize;
    if progress.local == 0 || !header.valid_geometry()
        || assembly.parts.len() < end || assembly.parts.len() > MAX_PARTS
        || assembly.minimum_parts < end + usize::from(!header.final_window)
        || assembly.minimum_parts > MAX_PARTS
    {
        return Err(Error::data("receive checkpoint geometry is invalid"));
    }

    if let Some(total) = assembly.total_parts {
        if total == 0 || total > MAX_PARTS
            || total < assembly.minimum_parts
            || assembly.parts.len() > total
            || header.final_window != (end == total)
        {
            return Err(Error::data("receive checkpoint total geometry is invalid"));
        }
    } else if header.final_window || assembly.completed {
        return Err(Error::data("receive checkpoint requires a declared final length"));
    }

    let mut received = 0usize;
    for (sequence, part) in assembly.parts.iter().enumerate() {
        if let Some(part) = part {
            if part.is_empty() || part.len() > DATA_BYTES {
                return Err(Error::data("receive checkpoint record length is invalid"));
            }
            if part.len() != DATA_BYTES
                && assembly.total_parts != Some(sequence + 1)
            {
                return Err(Error::data("receive checkpoint nonfinal record is short"));
            }
            received += part.len();
        }
    }
    if received > MAX_WIRE {
        return Err(Error::data("receive checkpoint payload exceeds its bound"));
    }

    let preview = assembly.preview(header)?;
    if let Some(bytes) = preview.total {
        let total = bytes.div_ceil(DATA_BYTES);
        if assembly.total_parts != Some(total) {
            return Err(Error::data("receive checkpoint envelope length differs"));
        }

        for (sequence, part) in assembly.parts.iter().enumerate() {
            if let Some(part) = part {
                let expected = bytes.saturating_sub(sequence * DATA_BYTES)
                    .min(DATA_BYTES);
                if part.len() != expected {
                    return Err(Error::data("receive checkpoint record differs from envelope"));
                }
            }
        }
    }

    let complete_parts = assembly.total_parts.is_some_and(|total| {
        total <= assembly.parts.len()
            && assembly.parts[..total].iter().all(Option::is_some)
    });
    if complete_parts != assembly.completed {
        return Err(Error::data("receive checkpoint completion state differs"));
    }
    if assembly.completed {
        let mut wire = Vec::new();
        for part in &assembly.parts {
            wire.extend_from_slice(part.as_ref().unwrap());
        }
        decode(&wire, header)?;
    }
    Ok(())
}

fn encode(state: &State) -> Result<Vec<u8>> {
    if state.received.len() > MAX_RECEIVE || state.outgoing.len() > MAX_SEND {
        return Err(Error::data("exchange checkpoint count exceeds its bound"));
    }

    let mut locals = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut body = Vec::new();
    body.extend_from_slice(&(state.received.len() as u16).to_le_bytes());
    body.extend_from_slice(&(state.outgoing.len() as u16).to_le_bytes());

    for progress in &state.received {
        validate_receive(progress)?;
        let assembly = &progress.assembly;
        if !locals.insert(progress.local)
            || !identities.insert((assembly.header.source, assembly.header.message))
        {
            return Err(Error::data("receive checkpoint identity is duplicated"));
        }

        body.extend_from_slice(&progress.local.to_le_bytes());
        body.extend_from_slice(&progress.at.to_le_bytes());
        body.extend_from_slice(&assembly.header.encode(assembly.header.mask()));
        body.push(u8::from(assembly.completed));
        body.extend_from_slice(&(assembly.total_parts.unwrap_or(0) as u16).to_le_bytes());
        body.extend_from_slice(&(assembly.minimum_parts as u16).to_le_bytes());
        body.extend_from_slice(&(assembly.parts.len() as u16).to_le_bytes());
        let admitted = assembly.parts.iter().filter(|part| part.is_some()).count();
        body.extend_from_slice(&(admitted as u16).to_le_bytes());

        for (sequence, part) in assembly.parts.iter().enumerate() {
            if let Some(part) = part {
                body.extend_from_slice(&(sequence as u16).to_le_bytes());
                body.push(part.len() as u8);
                body.extend_from_slice(part);
            }
        }
    }

    for progress in &state.outgoing {
        validate_send(progress)?;
        if !locals.insert(progress.local) {
            return Err(Error::data("outgoing checkpoint local identity is duplicated"));
        }
        body.extend_from_slice(&progress.local.to_le_bytes());
        body.extend_from_slice(&progress.header.encode(progress.header.mask()));
        body.extend_from_slice(&progress.wire_checksum.to_le_bytes());
        body.push(progress.acknowledged);
    }

    if body.len() + 12 > MAX_FILE {
        return Err(Error::data("exchange checkpoint file exceeds 256 KiB"));
    }
    let mut bytes = Vec::with_capacity(body.len() + 12);
    bytes.extend_from_slice(b"BWX1");
    bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(count)
            .ok_or_else(|| Error::data("exchange checkpoint offset overflow"))?;
        let bytes = self.bytes.get(self.at..end)
            .ok_or_else(|| Error::data("exchange checkpoint ended early"))?;
        self.at = end;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<usize> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()) as usize)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn header(&mut self) -> Result<Header> {
        let bytes: &[u8; 24] = self.take(24)?.try_into().unwrap();
        Header::read(bytes)
            .ok_or_else(|| Error::data("exchange checkpoint routing header is invalid"))
    }
}

fn decode_state(bytes: &[u8]) -> Result<State> {
    if bytes.len() < 16 || bytes.len() > MAX_FILE || &bytes[..4] != b"BWX1"
        || u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize
            != bytes.len() - 12
        || crc32(&bytes[12..])
            != u32::from_le_bytes(bytes[8..12].try_into().unwrap())
    {
        return Err(Error::data("exchange checkpoint header or checksum is invalid"));
    }

    let mut reader = Reader { bytes: &bytes[12..], at: 0 };
    let received = reader.u16()?;
    let outgoing = reader.u16()?;
    if received > MAX_RECEIVE || outgoing > MAX_SEND {
        return Err(Error::data("exchange checkpoint count exceeds its bound"));
    }

    let mut state = State::default();
    let mut locals = BTreeSet::new();
    let mut identities = BTreeSet::new();

    for _ in 0..received {
        let local = reader.u64()?;
        let at = reader.u64()?;
        let header = reader.header()?;
        let completed = reader.byte()?;
        let total = reader.u16()?;
        let minimum_parts = reader.u16()?;
        let slots = reader.u16()?;
        let admitted = reader.u16()?;
        if local == 0 || completed > 1
            || slots > MAX_PARTS || admitted > slots
            || total > MAX_PARTS || minimum_parts > MAX_PARTS
            || !locals.insert(local)
            || !identities.insert((header.source, header.message))
        {
            return Err(Error::data("receive checkpoint fields are invalid"));
        }

        let mut parts = vec![None; slots];
        for _ in 0..admitted {
            let sequence = reader.u16()?;
            let length = reader.byte()? as usize;
            if sequence >= slots || !(1..=DATA_BYTES).contains(&length)
                || parts[sequence].is_some()
            {
                return Err(Error::data("receive checkpoint sparse record is invalid"));
            }
            parts[sequence] = Some(reader.take(length)?.to_vec());
        }

        let progress = ReceiveProgress {
            local,
            at,
            assembly: Assembly {
                header,
                parts,
                total_parts: (total != 0).then_some(total),
                minimum_parts,
                completed: completed != 0,
            },
        };
        validate_receive(&progress)?;
        state.received.push(progress);
    }

    for _ in 0..outgoing {
        let progress = SendProgress {
            local: reader.u64()?,
            header: reader.header()?,
            wire_checksum: reader.u32()?,
            acknowledged: reader.byte()?,
        };
        validate_send(&progress)?;
        if !locals.insert(progress.local) {
            return Err(Error::data("outgoing checkpoint local identity is duplicated"));
        }
        state.outgoing.push(progress);
    }

    if reader.at != reader.bytes.len() {
        return Err(Error::data("exchange checkpoint contains trailing records"));
    }
    Ok(state)
}

pub fn load(directory: &Path) -> Result<State> {
    let path = directory.join(NAME);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(State::default());
        }
        Err(error) => return Err(Error::data(format!("{}: {}", path.display(), error))),
    };
    let mut bytes = Vec::new();
    file.take((MAX_FILE + 1) as u64).read_to_end(&mut bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    decode_state(&bytes)
}

pub fn save(directory: &Path, state: &State) -> Result<()> {
    let bytes = encode(state)?;
    std::fs::create_dir_all(directory)
        .map_err(|error| Error::data(format!("exchange directory: {}", error)))?;
    let path = directory.join(NAME);
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::*;
    use crate::terminal::{self, Data, Delivery, Kind, WINDOW};

    fn message(local: u64) -> Message {
        let payload: Vec<u8> = (0..400usize).map(|index| {
            32 + ((index * 37 + index * index * 11 + index / 7) % 95) as u8
        }).collect();
        Message {
            local, source: 11, destination: 22,
            id: local as u32 + 100, reply: 17,
            source_call: "ONE".into(),
            destination_call: "TWO".into(),
            kind: Kind::Text,
            payload: Arc::from(payload),
            delivery: Delivery::Interrupted,
        }
    }

    fn window(message: &Message, wire: &[u8], base: usize) -> (Header, Vec<Data>) {
        let header = Header::for_message(message, wire, base).unwrap();
        let records = (base..base + header.span as usize).map(|sequence| {
            let first = sequence * DATA_BYTES;
            let last = (first + DATA_BYTES).min(wire.len());
            Data { sequence, bytes: wire[first..last].to_vec() }
        }).collect();
        (header, records)
    }

    #[test]
    fn sparse_receive_records_resume_with_the_original_missing_mask() {
        let original = message(7);
        let wire = terminal::encode(&original).unwrap();
        let (header, records) = window(&original, &wire, 0);
        let kept: Vec<_> = records.into_iter()
            .filter(|record| record.sequence != 3).collect();
        let mut assembly = Assembly::new(header);
        assembly.merge(header, &kept).unwrap();

        let state = State {
            received: vec![ReceiveProgress { local: 7, at: 3723000, assembly }],
            outgoing: Vec::new(),
        };
        let restored = decode_state(&encode(&state).unwrap()).unwrap();
        assert_eq!(restored.received[0].local, 7);
        assert_eq!(restored.received[0].at, 3723000);
        let (missing, mask) = restored.received[0].assembly.missing_window().unwrap();
        assert_eq!(missing.base, 0);
        assert_eq!(mask, 1 << 3);
        assert_eq!(
            restored.received[0].assembly.preview(header).unwrap().received,
            kept.iter().map(|record| record.bytes.len()).sum::<usize>(),
        );
    }

    #[test]
    fn receive_completion_survives_storage_and_duplicate_window_admission() {
        let original = message(7);
        let wire = terminal::encode(&original).unwrap();
        let (first, _) = window(&original, &wire, 0);
        let mut assembly = Assembly::new(first);
        let count = wire.len().div_ceil(DATA_BYTES);

        for base in (0..count).step_by(WINDOW) {
            let (header, records) = window(&original, &wire, base);
            assembly.merge(header, &records).unwrap();
        }
        let state = State {
            received: vec![ReceiveProgress { local: 7, at: 1, assembly }],
            outgoing: Vec::new(),
        };
        let mut restored = decode_state(&encode(&state).unwrap()).unwrap();
        assert!(restored.received[0].completed());
        assert!(restored.received[0].assembly.missing_window().is_none());

        let (header, records) = window(&original, &wire, 0);
        let (mask, message) = restored.received[0].assembly.merge(header, &records).unwrap();
        assert_eq!(mask, header.mask());
        assert!(message.is_none());
    }

    #[test]
    fn outgoing_checkpoint_counts_previous_windows_and_current_mask() {
        let original = message(17);
        let wire = terminal::encode(&original).unwrap();
        assert!(wire.len() > DATA_BYTES * WINDOW * 2);
        let header = Header::for_message(&original, &wire, WINDOW).unwrap();
        let progress = SendProgress::capture(17, header, &wire, 0b00000101);
        let state = State {
            received: Vec::new(),
            outgoing: vec![progress],
        };

        let restored = decode_state(&encode(&state).unwrap()).unwrap();
        let (restored_header, mask, confirmed) =
            restored.outgoing[0].resume(&original, &wire).unwrap();
        assert_eq!(restored_header, header);
        assert_eq!(mask, 0b00000101);
        assert_eq!(confirmed, WINDOW * DATA_BYTES + 2 * DATA_BYTES);

        let mut changed = wire.to_vec();
        *changed.last_mut().unwrap() ^= 1;
        assert!(restored.outgoing[0].resume(&original, &changed).is_err());
    }

    #[test]
    fn corrupt_file_and_invalid_sparse_geometry_are_refused() {
        let original = message(7);
        let wire = terminal::encode(&original).unwrap();
        let (header, records) = window(&original, &wire, 0);
        let mut assembly = Assembly::new(header);
        assembly.merge(header, &records[..2]).unwrap();
        let mut state = State {
            received: vec![ReceiveProgress { local: 7, at: 1, assembly }],
            outgoing: Vec::new(),
        };

        let mut bytes = encode(&state).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(decode_state(&bytes).is_err());

        state.received[0].assembly.parts[0] = Some(vec![1]);
        assert!(encode(&state).is_err());
    }

    #[test]
    fn duplicate_local_identity_is_refused_before_publication() {
        let original = message(7);
        let wire = terminal::encode(&original).unwrap();
        let header = Header::for_message(&original, &wire, 0).unwrap();
        let progress = SendProgress::capture(7, header, &wire, 1);
        let state = State {
            received: Vec::new(),
            outgoing: vec![progress, progress],
        };
        assert!(encode(&state).is_err());
    }

    #[test]
    fn empty_snapshot_has_a_complete_checked_file_image() {
        let bytes = encode(&State::default()).unwrap();
        assert_eq!(bytes.len(), 16);
        let restored = decode_state(&bytes).unwrap();
        assert!(restored.received.is_empty());
        assert!(restored.outgoing.is_empty());
    }
}