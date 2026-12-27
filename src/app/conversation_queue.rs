//! Bounded FIFO of immutable addressed messages awaiting transmission.
//! Each entry retains the original message identity, destination, reply field, payload and encoded ANI1 allocation. Admission order establishes playback order. The controller supplies the active terminal's frozen audio policy.
//! New entries wait for successful complete-message storage before departure. Storage failure retains the entry in place for explicit retry or removal. Removing an entry preserves the order and state of every remaining entry.
//! At most sixteen waiting entries are retained. Active transmission belongs to the conversation controller and occupies a separate slot. Queued history loaded from complete message files enters with its storage gate satisfied. The controller starts restored entries after explicit terminal activation.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::core::{Error, Result};
use crate::terminal::{Delivery, Message};

pub(super) const LIMIT: usize = 16;

pub(super) struct Pending {
    pub message: Message,
    pub wire: Arc<[u8]>,
    stored: bool,
    failed: bool,
}

#[derive(Default)]
pub(super) struct Outbox {
    entries: VecDeque<Pending>,
}

impl Outbox {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn first_local(&self) -> Option<u64> {
        self.entries.front().map(|entry| entry.message.local)
    }

    pub fn contains(&self, local: u64) -> bool {
        self.entries.iter().any(|entry| entry.message.local == local)
    }

    /// Retains one complete immutable message and its encoded wire allocation.
    /// local is the profile-local history ID. Repeating admission of the same local entry is refused while it remains queued. The caller validates the envelope before admission and supplies Queued delivery state.
    pub fn insert(
        &mut self,
        message: Message,
        wire: Arc<[u8]>,
        stored: bool,
    ) -> Result<()> {
        if self.entries.len() >= LIMIT {
            return Err(Error::data(crate::i18n::tr("gui.s.chat_queue_full")));
        }
        if message.local == 0 || message.source == 0 || message.id == 0
            || message.delivery != Delivery::Queued
            || wire.is_empty()
            || self.contains(message.local)
        {
            return Err(Error::data("invalid or duplicate queued message"));
        }

        self.entries.push_back(Pending {
            message, wire, stored, failed: false,
        });
        Ok(())
    }

    /// Updates only a still-waiting entry's durable-storage gate.
    /// Completed saves for departed or removed entries leave the queue alone. A failed save retains FIFO position and requires an explicit retry.
    pub fn saved(&mut self, local: u64, success: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.message.local == local
        }) {
            entry.stored = success;
            entry.failed = !success;
        }
    }

    pub fn storage_failed(&self, local: u64) -> bool {
        self.entries.iter().find(|entry| entry.message.local == local)
            .is_some_and(|entry| entry.failed)
    }

    pub fn retry_storage(&mut self, local: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.message.local == local
        }) {
            entry.failed = false;
            entry.stored = false;
        }
    }

    /// Releases the oldest entry only after storage and source admission.
    /// An unavailable oldest entry holds later entries in place. This keeps operator order stable across storage failures and identity selection.
    pub fn take_ready(&mut self, own: u32) -> Option<Pending> {
        let ready = self.entries.front().is_some_and(|entry| {
            entry.stored && !entry.failed && entry.message.source == own
        });
        if ready {
            self.entries.pop_front()
        } else {
            None
        }
    }

    pub fn remove(&mut self, local: u64) -> Option<Pending> {
        let index = self.entries.iter().position(|entry| {
            entry.message.local == local
        })?;
        self.entries.remove(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{self, Kind};

    fn pending(local: u64, destination: u32) -> (Message, Arc<[u8]>) {
        let message = Message {
            local,
            source: 11,
            destination,
            id: local as u32 + 100,
            reply: 17,
            source_call: "ONE".to_string(),
            destination_call: "TWO".to_string(),
            kind: Kind::Text,
            payload: Arc::from(&b"retained queued content"[..]),
            delivery: Delivery::Queued,
        };
        let wire = terminal::encode(&message).unwrap();
        (message, wire)
    }

    #[test]
    fn storage_gate_preserves_fifo_order() {
        let mut queue = Outbox::default();
        let (first, wire) = pending(1, 22);
        queue.insert(first, wire, false).unwrap();
        let (second, wire) = pending(2, 33);
        queue.insert(second, wire, true).unwrap();

        assert!(queue.take_ready(11).is_none());
        queue.saved(1, false);
        assert!(queue.storage_failed(1));
        assert!(queue.take_ready(11).is_none());

        queue.retry_storage(1);
        queue.saved(1, true);
        assert_eq!(queue.take_ready(11).unwrap().message.local, 1);
        assert_eq!(queue.take_ready(11).unwrap().message.local, 2);
        assert!(queue.is_empty());
    }

    #[test]
    fn admission_retains_identity_route_and_wire_allocation() {
        let mut queue = Outbox::default();
        let (message, wire) = pending(7, 22);
        let allocation = wire.clone();
        queue.insert(message, wire, true).unwrap();

        assert!(queue.take_ready(99).is_none());
        let entry = queue.take_ready(11).unwrap();
        assert_eq!(entry.message.local, 7);
        assert_eq!(entry.message.destination, 22);
        assert_eq!(entry.message.id, 107);
        assert_eq!(entry.message.reply, 17);
        assert!(Arc::ptr_eq(&entry.wire, &allocation));
    }

    #[test]
    fn removing_one_message_preserves_remaining_order() {
        let mut queue = Outbox::default();
        for local in 1..=3 {
            let (message, wire) = pending(local, 22);
            queue.insert(message, wire, true).unwrap();
        }

        assert_eq!(queue.remove(2).unwrap().message.local, 2);
        assert_eq!(queue.take_ready(11).unwrap().message.local, 1);
        assert_eq!(queue.take_ready(11).unwrap().message.local, 3);
    }

    #[test]
    fn capacity_and_duplicate_checks_preserve_existing_entries() {
        let mut queue = Outbox::default();
        for local in 1..=LIMIT as u64 {
            let (message, wire) = pending(local, 22);
            queue.insert(message, wire, true).unwrap();
        }

        let (message, wire) = pending(100, 22);
        assert!(queue.insert(message, wire, true).is_err());
        assert_eq!(queue.len(), LIMIT);

        queue.remove(1).unwrap();
        let (message, wire) = pending(2, 22);
        assert!(queue.insert(message, wire, true).is_err());
        assert_eq!(queue.len(), LIMIT - 1);
    }
}