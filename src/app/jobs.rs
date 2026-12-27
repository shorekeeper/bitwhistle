//! Owned CPU jobs for signal generation and local buffer inspection.
//! The worker owns CPU data only. Requests contain immutable codec choices and owned text or shared PCM storage. A bounded request channel prevents unbounded work accumulation.
//! Packet generation accepts the protocol payload limit. Selective generation produces one complete window and rejects payloads beyond that window.
//! Inspection is a local codec check on the generated buffer. Packet decoding verifies the recovered payload against its source. The code-block path verifies each recovered block and CRC against the generated window. Its output is a comparison result.

use std::fmt;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use crate::chord::{self, ChordProfile, CodeBlockEvent, CodeBlockStatus};
use crate::config::{MessageKind, PhysicalMode, TransportMode};
use crate::core::{Error, Result};
use crate::{protocol, radio, stream, transport};

#[derive(Debug, Clone, Copy)]
pub struct CodecChoice {
    pub physical: PhysicalMode,
    pub transport: TransportMode,
    pub profile: ChordProfile,
    pub kind: MessageKind,
}

/// PCM and its source metadata share ownership without copying the sample array.
#[derive(Clone)]
pub struct Prepared {
    pub samples: Arc<[i16]>,
    pub envelope: Arc<[[f32; 2]]>,
    pub payload: Arc<str>,
    pub choice: CodecChoice,
    /// RS data records before parity generation, in physical transmission order.
    pub blocks: Option<Arc<[[u8; chord::RS_DATA_BYTES]]>>,
}

impl Prepared {
    pub fn duration_s(&self) -> f64 {
        self.samples.len() as f64 / chord::SAMPLE_RATE as f64
    }

    pub fn mode_name(&self) -> &'static str {
        match self.choice.physical {
            PhysicalMode::Acoustic => chord::MODE_NAME,
            PhysicalMode::Radio => radio::MODE_NAME,
        }
    }
}

pub struct Inspection {
    pub text: String,
    pub corrected_bytes: usize,
    pub blocks: usize,
}

enum Request {
    Generate { choice: CodecChoice, text: String },
    Inspect(Prepared),
    LoadText(PathBuf),
    SaveText { path: PathBuf, text: String },
    SaveWave { path: PathBuf, samples: Arc<[i16]> },
}

pub enum Reply {
    Generated(Result<Prepared>),
    Inspected(Result<Inspection>),
    LoadedText(Result<String>),
    Saved(Result<PathBuf>),
}

/// One CPU thread and a non-blocking interface-facing channel pair.
/// Dropping the sender disconnects the request stream. Destruction joins the worker after its current finite job ends, so no codec thread survives the application owner.
pub struct Worker {
    sender: Option<mpsc::SyncSender<Request>>,
    receiver: mpsc::Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn new() -> Result<Self> {
        let (sender, requests) = mpsc::sync_channel(1);
        let (completed, receiver) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("bitwhistle-codec".to_string())
            .spawn(move || {
                while let Ok(request) = requests.recv() {
                    let reply = match request {
                        Request::Generate { choice, text } => {
                            Reply::Generated(generate(choice, text))
                        }
                        Request::Inspect(prepared) => {
                            Reply::Inspected(inspect(&prepared))
                        }
                        Request::LoadText(path) => Reply::LoadedText(load_text(&path)),
                        Request::SaveText { path, text } => {
                            Reply::Saved(save_text(path, &text))
                        }
                        Request::SaveWave { path, samples } => {
                            Reply::Saved(save_wave(path, &samples))
                        }
                    };
                    if completed.send(reply).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| Error::platform({
                let __i18n_argument_0 = &(error);
                crate::i18n::format("gui.f.8707dbe0b3e7dedc74e1", &[
                    format!("{}", __i18n_argument_0 ),
                ])
            }))?;

        Ok(Self { sender: Some(sender), receiver, thread: Some(thread) })
    }

    pub fn generate(&self, choice: CodecChoice, text: String) -> Result<()> {
        self.submit(Request::Generate { choice, text })
    }

    pub fn inspect(&self, prepared: Prepared) -> Result<()> {
        self.submit(Request::Inspect(prepared))
    }

    pub fn load_text(&self, path: PathBuf) -> Result<()> {
        self.submit(Request::LoadText(path))
    }

    pub fn save_text(&self, path: PathBuf, text: String) -> Result<()> {
        self.submit(Request::SaveText { path, text })
    }

    pub fn save_wave(&self, path: PathBuf, prepared: Prepared) -> Result<()> {
        self.save_pcm(path, prepared.samples)
    }

    /// Exports an immutable mono PCM allocation at the modem sample rate. The file worker owns an Arc until encoding and writing finish.
    pub fn save_pcm(&self, path: PathBuf, samples: Arc<[i16]>) -> Result<()> {
        self.submit(Request::SaveWave { path, samples })
    }

    fn submit(&self, request: Request) -> Result<()> {
        let sender = self.sender.as_ref()
            .ok_or_else(|| Error::platform(crate::i18n::tr("gui.s.d82e24b9eea95b708a5c")))?;
        sender.try_send(request).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => Error::data(crate::i18n::tr("gui.s.686b3f7b9da6f1836dd7")),
            mpsc::TrySendError::Disconnected(_) => {
                Error::platform(crate::i18n::tr("gui.s.8b1635f764bcb8356ffe"))
            }
        })
    }

    pub fn poll(&self) -> Result<Option<Reply>> {
        match self.receiver.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::platform(crate::i18n::tr("gui.s.778f31a252b01215a7c8")))
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn data_error(error: impl fmt::Display) -> Error {
    Error::data(error.to_string())
}

/// Reads a bounded UTF-8 document, optionally stripping one leading UTF-8 BOM.
/// Four extra bytes allow the BOM and one overflow byte to be observed directly from the stream. The editor performs line-ending normalization and NUL rejection before replacing its document.
fn load_text(path: &std::path::Path) -> Result<String> {
    let file = std::fs::File::open(path)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    let limit = stream::MAX_MESSAGE_BYTES;
    let mut bytes = Vec::with_capacity(limit.min(4096));
    file.take((limit + 4) as u64).read_to_end(&mut bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;

    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    if bytes.len() > limit {
        return Err(Error::data({
            let __i18n_argument_0 = &(limit);
            crate::i18n::format("gui.f.d0363c4dfbbb0b8fd701", &[
                format!("{}", __i18n_argument_0 ),
            ])
        }));
    }
    String::from_utf8(bytes.to_vec()).map_err(data_error)
}

/// Writes UTF-8 without a BOM. Internal LF separators are retained. The complete byte image replaces the destination through a sibling file.
fn save_text(path: PathBuf, text: &str) -> Result<PathBuf> {
    crate::core::file::write_replace(&path, text.as_bytes())
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    Ok(path)
}

/// Exports exactly the generated mono PCM buffer at its modulation sample rate.
/// WAV layout is produced by the existing modem encoder. The supplied PCM is written sample for sample. The complete WAV replaces its destination only after the sibling file is written and closed.
fn save_wave(path: PathBuf, samples: &[i16]) -> Result<PathBuf> {
    let bytes = crate::modem::encode_wav(samples, chord::SAMPLE_RATE)
        .map_err(data_error)?;
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    Ok(path)
}

fn generate(choice: CodecChoice, text: String) -> Result<Prepared> {
    let (samples, blocks) = match choice.transport {
        TransportMode::Packet => {
            if choice.physical != PhysicalMode::Acoustic {
                return Err(Error::data(crate::i18n::tr("gui.s.5701645392f2e535f1ac")));
            }
            let frame = protocol::Frame::new(
                choice.kind.frame_kind(),
                protocol::ACK_REQUESTED,
                transport::next_sequence(),
                text.as_bytes().to_vec(),
            ).map_err(data_error)?;
            let packet = protocol::encode(&frame).map_err(data_error)?;
            let samples = chord::modulate(&packet, choice.profile).map_err(data_error)?;
            (samples, None)
        }
        TransportMode::Selective => {
            let maximum = stream::DATA_BYTES * stream::WINDOW_BLOCKS;
            if text.len() > maximum {
                return Err(Error::data({
                    let __i18n_argument_0 = &(maximum);
                    crate::i18n::format("gui.f.e6ba559b0ba02c959066", &[
                        format!("{}", __i18n_argument_0 ),
                    ])
                }));
            }

            let burst = stream::start_send(
                choice.kind.frame_kind(), text.as_bytes(), choice.profile,
            ).map_err(data_error)?;
            stream::close_send(burst.session_id);

            let samples = match choice.physical {
                PhysicalMode::Acoustic => {
                    chord::modulate_code_blocks(&burst.blocks, choice.profile)
                }
                PhysicalMode::Radio => {
                    radio::modulate_code_blocks(&burst.blocks, choice.profile)
                }
            }.map_err(data_error)?;
            (samples, Some(Arc::from(burst.blocks)))
        }
    };

    let envelope = envelope(&samples, 640);
    Ok(Prepared {
        samples: Arc::from(samples),
        envelope: Arc::from(envelope),
        payload: Arc::from(text),
        choice,
        blocks,
    })
}

/// Min/max buckets retain short peaks at a fixed vertex count. Values are normalized PCM amplitudes; bucket count is independent of zoom.
fn envelope(samples: &[i16], buckets: usize) -> Vec<[f32; 2]> {
    if samples.is_empty() || buckets == 0 {
        return Vec::new();
    }
    let width = samples.len() / buckets + usize::from(samples.len() % buckets != 0);
    samples.chunks(width).map(|chunk| {
        let mut low = 1.0f32;
        let mut high = -1.0f32;
        for &sample in chunk {
            let value = sample as f32 / 32768.0;
            low = low.min(value);
            high = high.max(value);
        }
        [low, high]
    }).collect()
}

enum BlockDecoder {
    Acoustic(chord::CodeBlockDecoder),
    Radio(radio::CodeBlockDecoder),
}

impl BlockDecoder {
    fn new(physical: PhysicalMode) -> Result<Self> {
        match physical {
            PhysicalMode::Acoustic => {
                chord::CodeBlockDecoder::new(chord::SAMPLE_RATE)
                    .map(Self::Acoustic).map_err(data_error)
            }
            PhysicalMode::Radio => {
                radio::CodeBlockDecoder::new(radio::SAMPLE_RATE)
                    .map(Self::Radio).map_err(data_error)
            }
        }
    }

    fn push(&mut self, samples: &[i16]) -> Result<CodeBlockStatus> {
        match self {
            Self::Acoustic(decoder) => decoder.push(samples),
            Self::Radio(decoder) => decoder.push(samples),
        }.map_err(data_error)
    }
}

fn inspect(prepared: &Prepared) -> Result<Inspection> {
    if let Some(expected) = &prepared.blocks {
        let mut decoder = BlockDecoder::new(prepared.choice.physical)?;
        let mut seen = vec![false; expected.len()];
        let mut corrected_bytes = 0usize;

        for chunk in prepared.samples.chunks(2048) {
            if let CodeBlockStatus::Events { events, burst_complete, .. } =
                decoder.push(chunk)?
            {
                for event in events {
                    match event {
                        CodeBlockEvent::Accepted {
                            index, data, corrected_bytes: corrected, ..
                        } => {
                            if expected.get(index) != Some(&data)
                                || !stream::code_block_valid(&data)
                            {
                                return Err(Error::data(
                                    crate::i18n::tr("gui.s.b84f099db3589de44fef"),
                                ));
                            }
                            if !seen[index] {
                                seen[index] = true;
                                corrected_bytes += corrected;
                            }
                        }
                        CodeBlockEvent::Rejected { index } => {
                            return Err(Error::data({
                                let __i18n_argument_0 = &(index);
                                crate::i18n::format("gui.f.5a43810d294e91b61226", &[
                                    format!("{}", __i18n_argument_0 ),
                                ])
                            }));
                        }
                    }
                }
                if burst_complete {
                    break;
                }
            }
        }

        if !seen.iter().all(|seen| *seen) {
            return Err(Error::data(crate::i18n::tr("gui.s.27a13fb1d93a0ec3e4ec")));
        }
        return Ok(Inspection {
            text: prepared.payload.to_string(),
            corrected_bytes,
            blocks: expected.len(),
        });
    }

    let decoded = chord::demodulate(&prepared.samples).map_err(data_error)?;
    if decoded.frame.payload.as_slice() != prepared.payload.as_bytes() {
        return Err(Error::data(crate::i18n::tr("gui.s.8ee9bce229225181ed56")));
    }
    Ok(Inspection {
        text: String::from_utf8(decoded.frame.payload).map_err(data_error)?,
        corrected_bytes: decoded.corrected_codewords,
        blocks: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_buffer_decodes_without_application_command_execution() {
        let choice = CodecChoice {
            physical: PhysicalMode::Acoustic,
            transport: TransportMode::Packet,
            profile: ChordProfile::Fast,
            kind: MessageKind::Command,
        };
        let prepared = generate(choice, "echo local".to_string()).expect("generated");
        let result = inspect(&prepared).expect("decoded");
        assert_eq!(result.text, "echo local");
    }

    #[test]
    fn selective_generation_refuses_a_second_window() {
        let choice = CodecChoice {
            physical: PhysicalMode::Radio,
            transport: TransportMode::Selective,
            profile: ChordProfile::Normal,
            kind: MessageKind::Text,
        };
        assert!(generate(choice, "x".repeat(121)).is_err());
    }

    #[test]
    fn envelope_preserves_signed_peaks() {
        assert_eq!(
            envelope(&[i16::MIN, 0, i16::MAX], 1),
            vec![[-1.0, i16::MAX as f32 / 32768.0]],
        );
    }
}