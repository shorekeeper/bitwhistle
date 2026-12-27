//! Profile-local UTF-8 channel drafts with complete-file validation.
//! drafts.bwd lives beside message files in the profile's messages directory. BWD1 contains a four-byte signature, a little-endian entry count and CRC-32 of its body. Each body entry contains channel ID, UTF-8 byte length and text. Channel zero identifies the broadcast composer.
//! At most sixty-four distinct channel drafts are stored. Each contains at most MAX_PAYLOAD bytes with LF line endings. Empty drafts are omitted. The total file image is bounded to one MiB before parsing or writing.
//! Parsing validates the entire image before returning entries. Save constructs and validates a complete byte image before protected sibling replacement. Filesystem work belongs to the conversation worker.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use crate::core::{Error, Result};
use crate::terminal::{crc32, MAX_PAYLOAD};

pub const LIMIT: usize = 64;
const MAX_FILE: usize = 1024 * 1024;
const NAME: &str = "drafts.bwd";

fn encode(entries: &[(u32, String)]) -> Result<Vec<u8>> {
    if entries.len() > LIMIT {
        return Err(Error::data("channel draft count exceeds its limit"));
    }

    let mut seen = BTreeSet::new();
    let mut body = Vec::new();
    for (channel, text) in entries {
        if !seen.insert(*channel) || text.is_empty()
            || text.len() > MAX_PAYLOAD
            || text.contains('\0') || text.contains('\r')
        {
            return Err(Error::data("channel draft record is invalid"));
        }
        body.extend_from_slice(&channel.to_le_bytes());
        body.extend_from_slice(&(text.len() as u32).to_le_bytes());
        body.extend_from_slice(text.as_bytes());
    }

    if body.len() + 12 > MAX_FILE {
        return Err(Error::data("channel draft file exceeds one MiB"));
    }

    let mut bytes = Vec::with_capacity(12 + body.len());
    bytes.extend_from_slice(b"BWD1");
    bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Vec<(u32, String)>> {
    if bytes.len() < 12 || bytes.len() > MAX_FILE || &bytes[..4] != b"BWD1" {
        return Err(Error::data("channel draft header is invalid"));
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if count > LIMIT
        || crc32(&bytes[12..])
            != u32::from_le_bytes(bytes[8..12].try_into().unwrap())
    {
        return Err(Error::data("channel draft count or checksum is invalid"));
    }

    let mut entries = Vec::with_capacity(count);
    let mut seen = BTreeSet::new();
    let mut at = 12usize;

    for _ in 0..count {
        let header = bytes.get(at..at + 8)
            .ok_or_else(|| Error::data("channel draft record ended early"))?;
        let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
        let length = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        at += 8;

        if length == 0 || length > MAX_PAYLOAD || !seen.insert(channel) {
            return Err(Error::data("channel draft identity or length is invalid"));
        }
        let text = bytes.get(at..at + length)
            .ok_or_else(|| Error::data("channel draft text ended early"))?;
        let text = std::str::from_utf8(text)
            .map_err(|_| Error::data("channel draft is invalid UTF-8"))?;
        if text.contains('\0') || text.contains('\r') {
            return Err(Error::data("channel draft text contains invalid separators"));
        }
        entries.push((channel, text.to_string()));
        at += length;
    }

    if at != bytes.len() {
        return Err(Error::data("channel draft file has trailing data"));
    }
    Ok(entries)
}

pub fn load(directory: &Path) -> Result<Vec<(u32, String)>> {
    let path = directory.join(NAME);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(Error::data(format!("{}: {}", path.display(), error))),
    };

    let mut bytes = Vec::new();
    file.take((MAX_FILE + 1) as u64).read_to_end(&mut bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    decode(&bytes)
}

pub fn save(directory: &Path, entries: &[(u32, String)]) -> Result<()> {
    let bytes = encode(entries)?;
    std::fs::create_dir_all(directory)
        .map_err(|error| Error::data(format!("draft directory: {}", error)))?;
    let path = directory.join(NAME);
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_and_direct_drafts_round_trip_independently() {
        let entries = vec![
            (0, "broadcast\nsecond line".to_string()),
            (17, "direct draft".to_string()),
        ];
        assert_eq!(decode(&encode(&entries).unwrap()).unwrap(), entries);
    }

    #[test]
    fn corrupted_or_duplicate_drafts_are_refused() {
        let entries = vec![(17, "draft".to_string())];
        let mut bytes = encode(&entries).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(decode(&bytes).is_err());

        assert!(encode(&[
            (17, "first".to_string()),
            (17, "second".to_string()),
        ]).is_err());
    }

    #[test]
    fn draft_bounds_and_line_endings_are_checked_before_encoding() {
        assert!(encode(&[(0, "x".repeat(MAX_PAYLOAD + 1))]).is_err());
        assert!(encode(&[(0, "one\0two".to_string())]).is_err());
        assert!(encode(&[(0, "one\rtwo".to_string())]).is_err());

        let entries: Vec<_> = (0..=LIMIT as u32)
            .map(|channel| (channel, "draft".to_string())).collect();
        assert!(encode(&entries).is_err());
    }

    #[test]
    fn empty_draft_collection_has_a_complete_checked_header() {
        let bytes = encode(&[]).unwrap();
        assert_eq!(bytes.len(), 12);
        assert!(decode(&bytes).unwrap().is_empty());
    }
}