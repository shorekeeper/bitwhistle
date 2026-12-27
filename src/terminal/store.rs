//! Profile-local compressed message files addressed by local storage ID.
//! Each file is named as sixteen hexadecimal ID digits followed by .bwm. The directory derives from the selected configuration path using the .messages extension. Directory creation, file reads and protected replacement run on the terminal worker.
//! BWM2 contains local ID, delivery state, three reserved bytes, envelope length, and CRC-32 of the following timestamp plus compressed ANI1 envelope. An eight-byte Unix-millisecond first-observation timestamp precedes ANI1. It is local history metadata. State rewrites preserve that timestamp. ANI1 and radio records are unchanged.
//! BWM1 remains readable and supplies timestamp zero, meaning unknown. Its CRC covers only ANI1. Whole-envelope validation is performed again when loading.
//! Loading selects recent complete history plus queued and checkpoint-linked outgoing files. Each message file is bounded to twenty KiB. The published working set retains 128 records, prioritizing pending outgoing identities. Checked exchange and channel-draft files are loaded with that working set. Invalid files are reported individually while other records remain available. Earlier complete message files remain in the profile directory.
//! State transitions rewrite the same local ID through core::file::write_replace. Interrupted sending states are presented as Interrupted after restart. An received message's identity remains the originating terminal's ID pair.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::core::{Error, Result};

use super::{crc32, decode, encode, Delivery, Header, Kind, Message, MAX_WIRE};

#[path = "drafts.rs"]
mod drafts;

#[path = "history.rs"]
pub mod history;

pub use drafts::{save as save_drafts, LIMIT as DRAFT_LIMIT};

pub struct Loaded {
    pub messages: Vec<Message>,
    pub timestamps: Vec<(u64, u64)>,
    pub drafts: Vec<(u32, String)>,
    pub exchanges: super::checkpoint::State,
    pub failures: usize,
    pub last_local: u64,
}

pub fn directory(configuration: &Path) -> PathBuf {
    configuration.with_extension("messages")
}

/// Test entry using unknown observation time. Application saves supply their retained first-observation value explicitly through save_at.
#[cfg(test)]
pub fn save(directory: &Path, message: &Message) -> Result<()> {
    save_at(directory, message, 0)
}

/// Writes complete validated content with its retained local observation time.
/// at is Unix milliseconds, or zero when unknown. It stays in the local file header. Partial receive drafts are excluded by the application owner and Receiving is refused here. Replacement preserves the local storage ID.
pub fn save_at(directory: &Path, message: &Message, at: u64) -> Result<()> {
    if message.delivery == Delivery::Receiving {
        return Err(Error::data("message is still receiving"));
    }
    std::fs::create_dir_all(directory)
        .map_err(|error| Error::data(format!("message directory: {}", error)))?;
    let wire = encode(message)?;
    let mut body = Vec::with_capacity(8 + wire.len());
    body.extend_from_slice(&at.to_le_bytes());
    body.extend_from_slice(&wire);

    let mut bytes = Vec::with_capacity(24 + body.len());
    bytes.extend_from_slice(b"BWM2");
    bytes.extend_from_slice(&message.local.to_le_bytes());
    bytes.push(message.delivery.code());
    bytes.extend_from_slice(&[0; 3]);
    bytes.extend_from_slice(&(wire.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32(&body).to_le_bytes());
    bytes.extend_from_slice(&body);

    let path = directory.join(format!("{:016X}.bwm", message.local));
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))
}

fn read(path: &Path, local: u64) -> Result<(Message, u64)> {
    let file = std::fs::File::open(path)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    let mut bytes = Vec::new();
    file.take(20481).read_to_end(&mut bytes)
        .map_err(|error| Error::data(format!("message read: {}", error)))?;

    if bytes.len() < 40 || bytes.len() > 20480
        || !matches!(&bytes[..4], b"BWM1" | b"BWM2")
        || u64::from_le_bytes(bytes[4..12].try_into().unwrap()) != local
        || bytes[13..16].iter().any(|byte| *byte != 0)
    {
        return Err(Error::data("stored message header is invalid"));
    }
    let state = Delivery::read(bytes[12])
        .ok_or_else(|| Error::data("stored message state is invalid"))?;
    let length = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
    let modern = &bytes[..4] == b"BWM2";
    let offset = if modern { 32 } else { 24 };
    let at = if modern {
        u64::from_le_bytes(bytes[24..32].try_into().unwrap())
    } else {
        0
    };
    let wire = &bytes[offset..];
    if wire.len() < 16 || length != wire.len() || length > MAX_WIRE
        || crc32(&bytes[24..])
            != u32::from_le_bytes(bytes[20..24].try_into().unwrap())
    {
        return Err(Error::data("stored message envelope checksum failed"));
    }

    // Envelope decoding binds these fields against the compressed logical body. Loading obtains the routing fields after bounded decompression.
    let expanded = u32::from_le_bytes(wire[8..12].try_into().unwrap()) as usize;
    let raw = if wire[6] == 1 {
        super::decompress(&wire[16..], expanded)?
    } else {
        if expanded != wire.len() - 16 {
            return Err(Error::data("stored raw message size differs"));
        }
        wire[16..].to_vec()
    };
    if raw.len() < 24 {
        return Err(Error::data("stored routing metadata ended early"));
    }
    let header = Header {
        source: u32::from_le_bytes(raw[..4].try_into().unwrap()),
        destination: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
        message: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
        reply: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
        base: 0,
        span: 1,
        kind: match raw[16] {
            1 => Kind::Text,
            _ => return Err(Error::data("stored message kind is invalid")),
        },
        final_window: true,
    };
    let mut message = decode(wire, header)?;
    message.local = local;
    message.delivery = match state {
        Delivery::Preparing | Delivery::Sending => Delivery::Interrupted,
        state => state,
    };
    Ok((message, at))
}

pub fn load(directory: &Path) -> Result<Loaded> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Loaded {
                messages: Vec::new(), timestamps: Vec::new(), drafts: Vec::new(),
                exchanges: super::checkpoint::State::default(),
                failures: 0, last_local: 0,
            });
        }
        Err(error) => return Err(Error::data(format!("message directory: {}", error))),
    };

    let (exchanges, checkpoint_failures) = match super::checkpoint::load(directory) {
        Ok(state) => (state, 0usize),
        Err(error) => {
            crate::log_warn!("dialog", "exchange checkpoint rejected: {}", error);
            (super::checkpoint::State::default(), 1usize)
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| Error::data(error.to_string()))?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("bwm") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if stem.len() == 16 {
            if let Ok(local) = u64::from_str_radix(stem, 16) {
                files.push((local, path));
            }
        }
    }
    files.sort_unstable_by_key(|entry| entry.0);
    let last_local = files.last().map_or(0, |entry| entry.0);
    let first = files.len().saturating_sub(128);
    let mut messages = Vec::new();
    let mut timestamps = Vec::new();
    let mut failures = checkpoint_failures;

    for (index, (local, path)) in files.into_iter().enumerate() {
        if index < first {
            // Older completed history stays on disk. A queued record remains eligible regardless of how many later incoming files were saved. The short probe selects candidates; full read validates admission.
            let queued = (|| -> std::io::Result<bool> {
                let mut file = std::fs::File::open(&path)?;
                let mut header = [0u8; 13];
                file.read_exact(&mut header)?;
                Ok(matches!(&header[..4], b"BWM1" | b"BWM2")
                    && header[12] == Delivery::Queued.code())
            })().unwrap_or(false);
            if !queued && !exchanges.outgoing.iter().any(|progress| {
                progress.local == local
            }) {
                continue;
            }
        }
        match read(&path, local) {
            Ok((message, at)) => {
                timestamps.push((local, at));
                messages.push(message);
            }
            Err(error) => {
                failures += 1;
                crate::log_warn!("dialog", "stored message rejected: {}: {}", path.display(), error);
            }
        }
    }
    while messages.len() > 128 {
        let index = messages.iter().position(|message| {
            message.delivery != Delivery::Queued
                && !exchanges.outgoing.iter().any(|progress| {
                    progress.local == message.local
                })
        }).unwrap_or(0);
        let removed = messages.remove(index).local;
        timestamps.retain(|entry| entry.0 != removed);
    }

    let drafts = match drafts::load(directory) {
        Ok(drafts) => drafts,
        Err(error) => {
            failures += 1;
            crate::log_warn!("dialog", "channel drafts rejected: {}", error);
            Vec::new()
        }
    };
    Ok(Loaded {
        messages, timestamps, drafts, exchanges, failures, last_local,
    })
}

/// Shared payload ownership supports worker saves and immutable history copies.
pub fn payload(bytes: &[u8]) -> Arc<[u8]> {
    Arc::from(bytes)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[test]
    fn observation_timestamp_survives_delivery_state_replacement() {
        let directory = std::env::temp_dir().join(format!(
            "bitwhistle-history-time-{}-{}",
            std::process::id(), super::super::new_id(),
        ));
        let mut message = Message {
            local: 17,
            source: 1, destination: 2, id: 3, reply: 0,
            source_call: "ONE".to_string(),
            destination_call: "TWO".to_string(),
            kind: Kind::Text,
            payload: payload(b"retained timestamp"),
            delivery: Delivery::Preparing,
        };

        save_at(&directory, &message, 3723000).unwrap();
        message.delivery = Delivery::Confirmed;
        save_at(&directory, &message, 3723000).unwrap();

        let loaded = load(&directory).unwrap();
        assert_eq!(loaded.timestamps, vec![(17, 3723000)]);
        assert_eq!(loaded.messages[0].delivery, Delivery::Confirmed);
        assert_eq!(loaded.messages[0].payload, message.payload);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_message_remains_eligible_after_recent_history_moves_forward() {
        let directory = std::env::temp_dir().join(format!(
            "bitwhistle-queue-history-{}-{}",
            std::process::id(), super::super::new_id(),
        ));
        std::fs::create_dir_all(&directory).unwrap();

        for local in 1..=130u64 {
            let message = Message {
                local,
                source: 11, destination: 22,
                id: local as u32 + 100, reply: 0,
                source_call: "ONE".to_string(),
                destination_call: "TWO".to_string(),
                kind: Kind::Text,
                payload: payload(b"history fixture"),
                delivery: if local == 1 {
                    Delivery::Queued
                } else {
                    Delivery::Received
                },
            };

            let wire = encode(&message).unwrap();
            let mut body = Vec::new();
            body.extend_from_slice(&1000u64.to_le_bytes());
            body.extend_from_slice(&wire);
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"BWM2");
            bytes.extend_from_slice(&local.to_le_bytes());
            bytes.push(message.delivery.code());
            bytes.extend_from_slice(&[0; 3]);
            bytes.extend_from_slice(&(wire.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&crc32(&body).to_le_bytes());
            bytes.extend_from_slice(&body);

            std::fs::write(
                directory.join(format!("{:016X}.bwm", local)), bytes,
            ).unwrap();
        }

        let loaded = load(&directory).unwrap();
        assert_eq!(loaded.messages.len(), 128);
        assert_eq!(loaded.last_local, 130);
        assert!(loaded.messages.iter().any(|message| {
            message.local == 1 && message.delivery == Delivery::Queued
        }));
        assert!(loaded.messages.iter().any(|message| message.local == 130));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn message_directory_is_profile_specific() {
        assert_eq!(
            directory(Path::new("bitwhistle-a.ini")),
            PathBuf::from("bitwhistle-a.messages"),
        );
        assert_ne!(
            directory(Path::new("bitwhistle-a.ini")),
            directory(Path::new("bitwhistle-b.ini")),
        );
    }

    #[test]
    fn saved_message_preserves_local_identity_and_compressed_payload() {
        let directory = std::env::temp_dir().join(format!(
            "bitwhistle-terminal-{}-{}", std::process::id(), super::super::new_id(),
        ));
        let message = Message {
            local: 17,
            source: 1, destination: 2, id: 3, reply: 4,
            source_call: "ONE".to_string(),
            destination_call: "TWO".to_string(),
            kind: Kind::Text,
            payload: payload(b"test test test test"),
            delivery: Delivery::Confirmed,
        };
        save(&directory, &message).unwrap();
        let loaded = load(&directory).unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].payload, message.payload);
        assert_eq!(loaded.messages[0].local, 17);
        assert_eq!(loaded.messages[0].reply, 4);
        assert_eq!(loaded.messages[0].delivery, Delivery::Confirmed);
        std::fs::remove_dir_all(directory).unwrap();
    }
}