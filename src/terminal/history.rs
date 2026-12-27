//! Bounded archive pages and complete-directory text search.
//! Each request streams profile-local .bwm paths and uses the complete message reader for header, envelope and payload validation. Directory iteration keeps one path at a time. Page selection retains at most 33 decoded entries and publishes the newest 32 before an optional exclusive local-ID boundary.
//! Direct channels group both directions by the remote terminal ID. Broadcast destination zero forms a separate channel. own and channel are captured by the requester and returned with worker completion.
//! Search applies Unicode lowercase matching to complete text payloads. The selected result is the first matching local ID greater than the supplied position, wrapping to the oldest match when that interval is empty. Two candidate messages bound search retention independently of file count.
//! Individual invalid message files increment a rejected count. Directory I/O failures return an error. The library worker owns archive queries and publishes owned results; message files remain available throughout browsing.

use std::path::Path;

use crate::core::{Error, Result};
use crate::terminal::{Kind, Message};

pub const PAGE_SIZE: usize = 32;

pub struct Entry {
    pub message: Message,
    pub at: u64,
}

pub struct Page {
    pub entries: Vec<Entry>,
    pub more: bool,
    pub rejected: usize,
}

pub struct Search {
    pub entry: Option<Entry>,
    pub rejected: usize,
}

fn belongs(message: &Message, own: u32, channel: u32) -> bool {
    if message.destination == 0 {
        return channel == 0;
    }
    let remote = if message.source == own {
        message.destination
    } else {
        message.source
    };
    remote == channel
}

fn visit(
    directory: &Path,
    before: Option<u64>,
    mut admit: impl FnMut(Message, u64),
) -> Result<usize> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(0);
        }
        Err(error) => return Err(Error::data(format!("history directory: {}", error))),
    };
    let mut rejected = 0usize;

    for entry in entries {
        let entry = entry.map_err(|error| Error::data(error.to_string()))?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("bwm") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if stem.len() != 16 {
            continue;
        }
        let Ok(local) = u64::from_str_radix(stem, 16) else {
            continue;
        };
        if before.is_some_and(|before| local >= before) {
            continue;
        }

        match super::read(&path, local) {
            Ok((message, at)) => admit(message, at),
            Err(_) => rejected += 1,
        }
    }
    Ok(rejected)
}

fn retain_page(entries: &mut Vec<Entry>, entry: Entry) {
    entries.push(entry);
    entries.sort_unstable_by_key(|entry| entry.message.local);
    if entries.len() > PAGE_SIZE + 1 {
        entries.remove(0);
    }
}

pub fn page(
    directory: &Path,
    own: u32,
    channel: u32,
    before: Option<u64>,
) -> Result<Page> {
    let mut entries = Vec::new();
    let rejected = visit(directory, before, |message, at| {
        if belongs(&message, own, channel) {
            retain_page(&mut entries, Entry { message, at });
        }
    })?;
    let more = entries.len() > PAGE_SIZE;
    if more {
        entries.remove(0);
    }
    Ok(Page { entries, more, rejected })
}

pub fn find(
    directory: &Path,
    own: u32,
    channel: u32,
    after: u64,
    query: &str,
) -> Result<Search> {
    if query.is_empty() {
        return Err(Error::data(crate::i18n::tr("gui.s.cmd_find_required")));
    }
    let query = query.to_lowercase();
    let mut next: Option<Entry> = None;
    let mut first: Option<Entry> = None;

    let rejected = visit(directory, None, |message, at| {
        if !belongs(&message, own, channel) || message.kind != Kind::Text {
            return;
        }
        let Ok(text) = std::str::from_utf8(&message.payload) else {
            return;
        };
        if !text.to_lowercase().contains(&query) {
            return;
        }

        let local = message.local;
        if local > after {
            if next.as_ref().map_or(true, |entry| local < entry.message.local) {
                next = Some(Entry { message, at });
            }
        } else if first.as_ref().map_or(true, |entry| local < entry.message.local) {
            first = Some(Entry { message, at });
        }
    })?;

    Ok(Search { entry: next.or(first), rejected })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::*;
    use crate::terminal::Delivery;

    fn entry(local: u64, source: u32, destination: u32) -> Entry {
        Entry {
            message: Message {
                local, source, destination, id: local as u32 + 100,
                reply: 0, source_call: "ONE".to_string(),
                destination_call: "TWO".to_string(),
                kind: Kind::Text,
                payload: Arc::from(&b"archive text"[..]),
                delivery: Delivery::Received,
            },
            at: 1000,
        }
    }

    #[test]
    fn page_retains_only_the_newest_bounded_candidates() {
        let mut entries = Vec::new();
        for local in (1..=100u64).rev() {
            retain_page(&mut entries, entry(local, 11, 22));
            assert!(entries.len() <= PAGE_SIZE + 1);
        }
        assert_eq!(entries.first().unwrap().message.local, 68);
        assert_eq!(entries.last().unwrap().message.local, 100);
    }

    #[test]
    fn channel_matching_preserves_both_direct_directions_and_broadcast() {
        assert!(belongs(&entry(1, 11, 22).message, 11, 22));
        assert!(belongs(&entry(2, 22, 11).message, 11, 22));
        assert!(!belongs(&entry(3, 33, 11).message, 11, 22));
        assert!(belongs(&entry(4, 22, 0).message, 11, 0));
        assert!(!belongs(&entry(4, 22, 0).message, 11, 22));
    }

    #[test]
    fn directory_search_advances_wraps_and_checks_complete_message_files() {
        let directory = std::env::temp_dir().join(format!(
            "bitwhistle-archive-{}-{}",
            std::process::id(), crate::terminal::new_id(),
        ));
        for local in 1..=4 {
            let mut entry = entry(local, 22, 11);
            entry.message.payload = Arc::from(
                if local % 2 == 0 { &b"CQ archive"[..] } else { &b"other text"[..] },
            );
            super::super::save_at(&directory, &entry.message, entry.at).unwrap();
        }

        let first = find(&directory, 11, 22, 0, "cq").unwrap();
        assert_eq!(first.entry.unwrap().message.local, 2);
        let next = find(&directory, 11, 22, 2, "CQ").unwrap();
        assert_eq!(next.entry.unwrap().message.local, 4);
        let wrapped = find(&directory, 11, 22, 4, "cq").unwrap();
        assert_eq!(wrapped.entry.unwrap().message.local, 2);

        let page = page(&directory, 11, 22, Some(3)).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries.last().unwrap().message.local, 2);
        assert!(!page.more);
        assert_eq!(page.rejected, 0);
        std::fs::remove_dir_all(directory).unwrap();
    }
}