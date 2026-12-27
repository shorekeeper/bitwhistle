//! Independent conversation archive and contact-file worker.
//! Directory scans and contact writes run on this thread. Request and reply channels each retain four items. The window thread submits owned identities, queries and contact snapshots and polls completions without waiting.
//! Archive completions retain request ticket, source identity and channel. The conversation owner rejects obsolete tickets after channel changes. Contact saves retain a revision so subsequent edits remain pending.
//! Finish places one final contact snapshot after admitted work. The owner drains reply pressure while admitting that terminal job. The worker writes it and exits. Destruction disconnects channels and joins the current finite operation.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::core::{Error, Result};
use crate::terminal::{contacts, store::history};

enum Work {
    Contacts,
    SaveContacts { revision: u64, entries: Vec<contacts::Contact> },
    Page { ticket: u64, own: u32, channel: u32, before: Option<u64> },
    Find { ticket: u64, own: u32, channel: u32, after: u64, query: String },
    Finish(Vec<contacts::Contact>),
}

pub(super) enum Reply {
    Contacts(Result<Vec<contacts::Contact>>),
    ContactsSaved { revision: u64, result: Result<()> },
    Page {
        ticket: u64,
        own: u32,
        channel: u32,
        before: Option<u64>,
        result: Result<history::Page>,
    },
    Found {
        ticket: u64,
        own: u32,
        channel: u32,
        result: Result<history::Search>,
    },
}

pub(super) struct Worker {
    sender: Option<mpsc::SyncSender<Work>>,
    replies: Option<mpsc::Receiver<Reply>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn new(directory: PathBuf) -> Result<Self> {
        let (sender, jobs) = mpsc::sync_channel::<Work>(4);
        let (completed, replies) = mpsc::sync_channel::<Reply>(4);
        let thread = thread::Builder::new()
            .name("bitwhistle-library".to_string())
            .spawn(move || {
                while let Ok(work) = jobs.recv() {
                    let reply = match work {
                        Work::Contacts => Reply::Contacts(contacts::load(&directory)),
                        Work::SaveContacts { revision, entries } => Reply::ContactsSaved {
                            revision,
                            result: contacts::save(&directory, &entries),
                        },
                        Work::Page { ticket, own, channel, before } => Reply::Page {
                            ticket, own, channel, before,
                            result: history::page(&directory, own, channel, before),
                        },
                        Work::Find { ticket, own, channel, after, query } => Reply::Found {
                            ticket, own, channel,
                            result: history::find(&directory, own, channel, after, &query),
                        },
                        Work::Finish(entries) => {
                            if let Err(error) = contacts::save(&directory, &entries) {
                                crate::log_error!("dialog", "final contact save: {}", error);
                            }
                            break;
                        }
                    };
                    if completed.send(reply).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| Error::platform(format!("conversation library: {}", error)))?;

        let worker = Self {
            sender: Some(sender), replies: Some(replies), thread: Some(thread),
        };
        worker.submit(Work::Contacts)?;
        Ok(worker)
    }

    fn submit(&self, work: Work) -> Result<()> {
        self.sender.as_ref().unwrap().try_send(work).map_err(|error| {
            match error {
                mpsc::TrySendError::Full(_) =>
                    Error::data(crate::i18n::tr("gui.s.chat_library_busy")),
                mpsc::TrySendError::Disconnected(_) =>
                    Error::platform("conversation library disconnected"),
            }
        })
    }

    pub fn page(
        &self,
        ticket: u64,
        own: u32,
        channel: u32,
        before: Option<u64>,
    ) -> Result<()> {
        self.submit(Work::Page { ticket, own, channel, before })
    }

    pub fn find(
        &self,
        ticket: u64,
        own: u32,
        channel: u32,
        after: u64,
        query: String,
    ) -> Result<()> {
        self.submit(Work::Find { ticket, own, channel, after, query })
    }

    pub fn save_contacts(
        &self,
        revision: u64,
        entries: Vec<contacts::Contact>,
    ) -> Result<()> {
        self.submit(Work::SaveContacts { revision, entries })
    }

    pub fn poll(&self) -> Result<Option<Reply>> {
        match self.replies.as_ref().unwrap().try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) =>
                Err(Error::platform("conversation library terminated")),
        }
    }

    pub fn finish(&self, entries: Vec<contacts::Contact>) -> Result<()> {
        let mut work = Work::Finish(entries);
        loop {
            match self.sender.as_ref().unwrap().try_send(work) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) =>
                    return Err(Error::platform("conversation library disconnected during flush")),
                Err(mpsc::TrySendError::Full(returned)) => work = returned,
            }
            while self.replies.as_ref().unwrap().try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        self.replies.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}