//! Profile-local contacts with complete-file validation.
//! contacts.bwc lives in the profile's messages directory. BWC1 contains a four-byte signature, entry count and body CRC-32 as little-endian u32 values. Each body entry contains terminal ID as u32, callsign length as u8, label length as u16, followed by callsign and label UTF-8 bytes.
//! At most 128 distinct nonzero identities are stored. Callsigns follow the terminal's sixteen-byte ASCII grammar. Labels contain at most 96 UTF-8 bytes in one line. Empty callsigns and labels use hexadecimal ID fallback captions. The complete file image is bounded to 64 KiB.
//! Loading validates all entries before publication. Save validates and encodes a complete snapshot before protected sibling replacement. The conversation library worker owns filesystem calls and transfers owned records to the UI.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use crate::core::{Error, Result};
use crate::terminal::{crc32, valid_call};

pub const LIMIT: usize = 128;
pub const MAX_LABEL: usize = 96;
const MAX_FILE: usize = 64 * 1024;
const NAME: &str = "contacts.bwc";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub id: u32,
    pub call: String,
    pub label: String,
}

impl Contact {
    pub fn validate(&self) -> Result<()> {
        if self.id == 0 || !valid_call(&self.call)
            || self.label.len() > MAX_LABEL
            || self.label.chars().any(char::is_control)
        {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_contact_invalid")));
        }
        Ok(())
    }
}

fn encode(contacts: &[Contact]) -> Result<Vec<u8>> {
    if contacts.len() > LIMIT {
        return Err(Error::data(crate::i18n::tr("gui.s.chat_contact_limit")));
    }
    let mut identities = BTreeSet::new();
    let mut body = Vec::new();

    for contact in contacts {
        contact.validate()?;
        if !identities.insert(contact.id) {
            return Err(Error::data("contact identity is duplicated"));
        }
        body.extend_from_slice(&contact.id.to_le_bytes());
        body.push(contact.call.len() as u8);
        body.extend_from_slice(&(contact.label.len() as u16).to_le_bytes());
        body.extend_from_slice(contact.call.as_bytes());
        body.extend_from_slice(contact.label.as_bytes());
    }
    if body.len() + 12 > MAX_FILE {
        return Err(Error::data("contact file exceeds 64 KiB"));
    }

    let mut bytes = Vec::with_capacity(12 + body.len());
    bytes.extend_from_slice(b"BWC1");
    bytes.extend_from_slice(&(contacts.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Vec<Contact>> {
    if bytes.len() < 12 || bytes.len() > MAX_FILE || &bytes[..4] != b"BWC1" {
        return Err(Error::data("contact file header is invalid"));
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if count > LIMIT
        || crc32(&bytes[12..])
            != u32::from_le_bytes(bytes[8..12].try_into().unwrap())
    {
        return Err(Error::data("contact file count or checksum is invalid"));
    }

    let mut at = 12usize;
    let mut identities = BTreeSet::new();
    let mut contacts = Vec::with_capacity(count);
    for _ in 0..count {
        let header = bytes.get(at..at + 7)
            .ok_or_else(|| Error::data("contact record ended early"))?;
        let id = u32::from_le_bytes(header[..4].try_into().unwrap());
        let call_len = header[4] as usize;
        let label_len = u16::from_le_bytes(header[5..7].try_into().unwrap()) as usize;
        at += 7;

        if call_len > crate::terminal::MAX_CALL || label_len > MAX_LABEL
            || !identities.insert(id)
        {
            return Err(Error::data("contact lengths or identity are invalid"));
        }
        let call = bytes.get(at..at + call_len)
            .ok_or_else(|| Error::data("contact callsign ended early"))?;
        at += call_len;
        let label = bytes.get(at..at + label_len)
            .ok_or_else(|| Error::data("contact label ended early"))?;
        at += label_len;

        let contact = Contact {
            id,
            call: std::str::from_utf8(call)
                .map_err(|_| Error::data("contact callsign is invalid UTF-8"))?
                .to_string(),
            label: std::str::from_utf8(label)
                .map_err(|_| Error::data("contact label is invalid UTF-8"))?
                .to_string(),
        };
        contact.validate()?;
        contacts.push(contact);
    }
    if at != bytes.len() {
        return Err(Error::data("contact file contains trailing bytes"));
    }
    Ok(contacts)
}

pub fn load(directory: &Path) -> Result<Vec<Contact>> {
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

pub fn save(directory: &Path, contacts: &[Contact]) -> Result<()> {
    let bytes = encode(contacts)?;
    std::fs::create_dir_all(directory)
        .map_err(|error| Error::data(format!("contact directory: {}", error)))?;
    let path = directory.join(NAME);
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: u32) -> Contact {
        Contact {
            id, call: "ONE/A".to_string(), label: "Desk one".to_string(),
        }
    }

    #[test]
    fn contact_labels_and_numeric_identities_round_trip() {
        let contacts = vec![contact(17), contact(18)];
        assert_eq!(decode(&encode(&contacts).unwrap()).unwrap(), contacts);
    }

    #[test]
    fn duplicate_identity_and_corrupted_storage_are_refused() {
        assert!(encode(&[contact(17), contact(17)]).is_err());
        let mut bytes = encode(&[contact(17)]).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn labels_require_bounded_single_line_text() {
        let mut entry = contact(17);
        entry.label = "x".repeat(MAX_LABEL + 1);
        assert!(entry.validate().is_err());
        entry.label = "one\nsecond".to_string();
        assert!(entry.validate().is_err());
        entry.label = String::new();
        entry.id = 0;
        assert!(entry.validate().is_err());
    }

    #[test]
    fn empty_contact_collection_has_complete_checked_storage() {
        let bytes = encode(&[]).unwrap();
        assert_eq!(bytes.len(), 12);
        assert!(decode(&bytes).unwrap().is_empty());
    }
}