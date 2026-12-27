//! Native scan controller and persistent luma/colour assemblies.
//! The scan worker owns source decoding, waveform preparation and component decoding. Audio remains on its native owner thread and textures remain on the renderer thread. Opened sources retain RGB pixels up to 256 per side.
//! Scan operation temporarily owns AudioView's managed flag and suspends the ordinary decoder. Stop restores its previous input and decoder state. MP reception emits no output. P2P reception acknowledges supported parameter Offers on its private Radio control path. Pixel repeat and delivery acknowledgment are operator decisions.
//! Source mode, size, pixel time and grouping are captured during preparation. A transmission route contains prepared group indices. Ordinary transmission visits all groups; manual repeat visits the selected inclusive range once. Continue resumes the retained route at its interrupted group.
//! Native output completion advances that route and starts the configured inter-group silence. Repeats reuse identical prepared PCM and content identity. Output and repeats are scheduled by operator actions and native completions.
//! Receiver pictures belong to this view, outside decoder generations. Luma, Cb and Cr validity survive stop/start, discontinuities and input reopening. Matching repeats supplement missing samples or replace strictly weaker observations independently in Y, Cb and Cr. Published plane samples survive loss of physical synchronization.
//! Four pictures are retained; admitting a fifth removes the oldest. A partial colour image shows grayscale wherever luma arrived before both chroma values. Explicit partial BMP export records that visible state, including checker pixels where luma remains missing.
//! Two fixed 256-square textures are reused for previews. Uploads occur only when source, received pixels or operator picture selection changes. Generic playback retains the scan's own wake signal without ordinary VOX prefix insertion. An external PTT stays keyed through audio silence.
//! The source editor keeps the immutable opened raster and a bounded recipe history. Compositions render on this worker and publish by revision. Only a completed current composition can become a waveform source. Publishing another source invalidates prepared groups and their route; editing and export are CPU and file operations.
//! Opened sources and current completed edits are admitted to a session-local immutable raster collection before source publication. Capacity pressure rejects admission and keeps earlier images. Only current render completions enter the collection.
//! Sequence passes extend the group-index route without duplicating prepared PCM. Manual selected-group repeats still visit the selected range once. P2P acknowledges the captured waveform description before that route begins.
//! Received previews can show missing-plane and signal-quality maps without changing retained observations. BMP export always uses ordinary reconstructed picture pixels. Row selections intersect actual prepared groups. Receive-side repeat requires matching local sampled-image identity and an explicit operator action. Repeat requests originate from that action alone.

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{Audio, Chunk};
use crate::config::{
    AudioSettings, ReceiverSettings, ScanSettings, ScanMode, ScanLinkMode,
    LinkSettings,
};
use crate::chord::{ChordProfile, CodeBlockEvent, CodeBlockStatus};
use crate::scan::control::{Record, Received as ControlReceived};
use crate::core::{Error, Result};
use crate::gui::layout::Style;
use crate::gui::{Frame, Ui};
use crate::image::bmp::Bitmap;
use crate::render::{Color, DrawList, Mode, Rect, Renderer, TextureId};
use crate::scan::{phy, Picture, MAX_SIDE};

use super::audio_view::{AudioView, Signal};
use super::live::LiveReceiver;
use super::view::{FileAction, WindowActions};

const TRANSMIT_PREVIEW: u32 = 3101;
const RECEIVE_PREVIEW: u32 = 3102;
const RETAINED_PICTURES: usize = 4;

enum Job {
    Load(PathBuf),
    Edit {
        revision: u64,
        source: Arc<Bitmap>,
        recipe: crate::image::edit::Recipe,
        font_path: String,
    },
    Prepare {
        generation: u64,
        source: Arc<Bitmap>,
        settings: ScanSettings,
    },
    Control {
        generation: u64,
        record: Record,
        profile: ChordProfile,
    },
    Receive {
        generation: u64,
        session: u64,
        sequence: u64,
        samples: Vec<i16>,
        pixels: bool,
        controls: bool,
    },
    Save {
        path: PathBuf,
        bitmap: Bitmap,
    },
}

enum Reply {
    Loaded(Result<Arc<Bitmap>>),
    Edited {
        revision: u64,
        result: Result<Arc<Bitmap>>,
    },
    Prepared {
        generation: u64,
        result: Result<Arc<phy::Plan>>,
    },
    ControlPrepared {
        generation: u64,
        result: Result<Arc<[i16]>>,
    },
    Received {
        generation: u64,
        events: Vec<phy::Decoded>,
        controls: Vec<ControlReceived>,
        capture: (u64, u64),
    },
    Gap {
        generation: u64,
        blocks: u64,
    },
    Saved(Result<PathBuf>),
}

/// Bounded scan jobs and results. PCM is copied only while scan RX is active.
/// This additional application copy happens on the window thread. The sixteen-block queue bounds its backlog. A rejected block is counted and the next accepted sequence discontinuity resets only physical decoding.
struct Worker {
    sender: Option<mpsc::SyncSender<Job>>,
    replies: Option<mpsc::Receiver<Reply>>,
    generation: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new() -> Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let active = generation.clone();
        let (sender, jobs) = mpsc::sync_channel::<Job>(16);
        let (completed, replies) = mpsc::sync_channel::<Reply>(16);

        let thread = thread::Builder::new()
            .name("bitwhistle-scan".to_string())
            .spawn(move || {
                let mut compositor = crate::image::edit::Composer::default();
                let mut decoder = phy::Decoder::default();
                let mut radio_decoder: Option<crate::radio::CodeBlockDecoder> = None;
                let mut identity = None;
                let mut sequence = 0u64;

                loop {
                    let job = match jobs.recv_timeout(Duration::from_millis(50)) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if active.load(Ordering::Acquire) == 0 {
                                decoder = phy::Decoder::default();
                                radio_decoder.take();
                                identity = None;
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    let reply = match job {
                        Job::Load(path) => Reply::Loaded(load_source(&path)),
                        Job::Edit { revision, source, recipe, font_path } => {
                            Reply::Edited {
                                revision,
                                result: compositor.render(&source, &recipe, &font_path)
                                    .map(Arc::new),
                            }
                        }
                        Job::Save { path, bitmap } => Reply::Saved(save_picture(path, bitmap)),
                        Job::Prepare { generation, source, settings } => {
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            let result = phy::prepare_source(source, settings);
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            Reply::Prepared { generation, result }
                        }
                        Job::Control { generation, record, profile } => {
                            if generation == 0 || active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            let result = crate::radio::modulate_code_blocks(
                                &[record.data()], profile,
                            ).map(Arc::<[i16]>::from)
                                .map_err(|error| Error::data(error.to_string()));
                            if active.load(Ordering::Acquire) != generation {
                                continue;
                            }
                            Reply::ControlPrepared { generation, result }
                        }
                        Job::Receive {
                            generation, session, sequence: received_sequence, samples,
                            pixels, controls: receive_controls,
                        } => {
                            if generation == 0 || active.load(Ordering::Acquire) != generation {
                                continue;
                            }

                            if identity != Some((generation, session)) {
                                decoder = phy::Decoder::default();
                                radio_decoder.take();
                                identity = Some((generation, session));
                            } else if sequence != received_sequence {
                                decoder = phy::Decoder::default();
                                radio_decoder.take();
                                if completed.send(Reply::Gap {
                                    generation,
                                    blocks: received_sequence.saturating_sub(sequence),
                                }).is_err() {
                                    break;
                                }
                            }
                            sequence = received_sequence.saturating_add(1);
                            let events = if pixels {
                                decoder.push(&samples)
                            } else {
                                Vec::new()
                            };
                            let mut controls = Vec::new();

                            if receive_controls {
                                if radio_decoder.is_none() {
                                    radio_decoder = Some(
                                        crate::radio::CodeBlockDecoder::new(
                                            crate::radio::SAMPLE_RATE,
                                        ).expect(crate::i18n::tr("gui.s.e587710e84c2740fe229")),
                                    );
                                }

                                match radio_decoder.as_mut().unwrap().push(&samples) {
                                    Ok(CodeBlockStatus::Events {
                                        profile, events, burst_complete,
                                    }) => {
                                        for event in events {
                                            if let CodeBlockEvent::Accepted { data, .. } = event {
                                                if let Some(record) = Record::parse(&data) {
                                                    controls.push(ControlReceived { record, profile });
                                                }
                                            }
                                        }
                                        if burst_complete {
                                            radio_decoder.take();
                                        }
                                    }
                                    Err(_) => {
                                        // A failed Radio lock concerns the control path only. Retained pictures stay as they are.
                                        radio_decoder.take();
                                    }
                                    _ => {}
                                }
                            }

                            if (events.is_empty() && controls.is_empty())
                                || active.load(Ordering::Acquire) != generation
                            {
                                continue;
                            }
                            Reply::Received {
                                generation, events, controls,
                                capture: (
                                    session,
                                    received_sequence.saturating_mul(
                                        crate::audio::BLOCK_SAMPLES as u64,
                                    ).saturating_add(samples.len() as u64),
                                ),
                            }
                        }
                    };

                    if completed.send(reply).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| Error::platform({
                let __i18n_argument_0 = &(error);
                crate::i18n::format("gui.f.95961b73fc91e6e3cd57", &[
                    format!("{}", __i18n_argument_0 ),
                ])
            }))?;

        Ok(Self {
            sender: Some(sender),
            replies: Some(replies),
            generation,
            thread: Some(thread),
        })
    }

    fn activate(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
    }

    fn submit(&self, job: Job) -> Result<()> {
        self.sender.as_ref().ok_or_else(|| Error::platform(crate::i18n::tr("gui.s.046bdb492bb979a2e791")))?
            .try_send(job).map_err(|error| match error {
                mpsc::TrySendError::Full(_) => Error::data(crate::i18n::tr("gui.s.7042dbee93fb674bcd86")),
                mpsc::TrySendError::Disconnected(_) => {
                    Error::platform(crate::i18n::tr("gui.s.ab95bea9390ca16652f1"))
                }
            })
    }

    fn receive(&self, job: Job) -> Result<bool> {
        match self.sender.as_ref().unwrap().try_send(job) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(Error::platform(crate::i18n::tr("gui.s.ab95bea9390ca16652f1")))
            }
        }
    }

    fn poll(&self) -> Result<Option<Reply>> {
        match self.replies.as_ref().unwrap().try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::platform(crate::i18n::tr("gui.s.787e1b5719516991d34e")))
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.activate(0);
        self.sender.take();
        self.replies.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn load_source(path: &std::path::Path) -> Result<Arc<Bitmap>> {
    const LIMIT: usize = 64 * 1024 * 1024;

    let file = std::fs::File::open(path)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    if bytes.len() > LIMIT {
        return Err(Error::data(crate::i18n::tr("gui.s.88f06f576625aa115e96")));
    }

    let bitmap = crate::image::wic::Codec::new()?.decode(
        &bytes, 4096, 4 * 1024 * 1024,
    )?;
    Ok(Arc::new(bitmap.thumbnail(MAX_SIDE)))
}

fn save_picture(path: PathBuf, bitmap: Bitmap) -> Result<PathBuf> {
    let bytes = bitmap.encode()?;
    crate::core::file::write_replace(&path, &bytes)
        .map_err(|error| Error::data(format!("{}: {}", path.display(), error)))?;
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Building,
    ClosingInput,
    Gap,
    StartingOutput,
    Playing,
    Receiving,
    PreparingControl,
    ClosingControlInput,
    ControlGuard,
    StartingControlOutput,
    PlayingControl,
    WaitingParameters,
    Restoring,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlPurpose {
    Offer,
    Acknowledgment,
}

/// Window-thread Scan owner with mutually exclusive native audio commands.
/// P2P Offers and ACKs use the ordinary Radio waveform and VOX preparation. A receiver activation retains one accepted picture description. Matching retries are acknowledged again; another picture requires a new RX activation.
/// MP stays silent on the control path and accepts independently described Scan groups without Radio acquisition. P2P requires a matching parameter ACK before pixels are submitted. That ACK confirms parameters only.
pub struct Scan {
    worker: Worker,
    source: Option<Arc<Bitmap>>,
    editor: super::scan_edit::Editor,
    collection: super::scan_gallery::Collection,
    preset_family: usize,
    preset_index: usize,
    plan: Option<Arc<phy::Plan>>,
    group: usize,
    /// Prepared group indices and current position in the retained TX route.
    route: Vec<usize>,
    route_at: usize,
    repeat_first: u32,
    repeat_last: u32,
    phase: Phase,
    generation: u64,
    next_generation: u64,
    native: AudioSettings,
    link_mode: ScanLinkMode,
    codec_profile: ChordProfile,
    link_policy: LinkSettings,
    control_profile: ChordProfile,
    control_purpose: Option<ControlPurpose>,
    control_record: Option<Record>,
    control_samples: Option<Arc<[i16]>>,
    peer_offer: Option<Record>,
    offer_attempts: u32,
    ack_deadline: Option<Instant>,
    restore_input: bool,
    restore_receiver: Option<ReceiverSettings>,
    due: Instant,
    busy: bool,
    status: String,
    pictures: VecDeque<Picture>,
    selected: usize,
    map_mode: super::scan_map::Mode,
    show_groups: bool,
    transmit_selection: super::scan_map::Rows,
    receive_selection: super::scan_map::Rows,
    receive_summary: Option<super::scan_map::RegionSummary>,
    gaps: u64,
    queue_drops: u64,
    sync_losses: u64,
    transmit_texture: Option<TextureId>,
    receive_texture: Option<TextureId>,
    transmit_dirty: bool,
    receive_dirty: bool,
    pub notice: Option<String>,
}

impl Scan {
    pub fn new() -> Result<Self> {
        Ok(Self {
            worker: Worker::new()?,
            source: None,
            editor: super::scan_edit::Editor::new(),
            collection: super::scan_gallery::Collection::new(),
            preset_family: 0,
            preset_index: 0,
            plan: None,
            group: 0,
            route: Vec::new(),
            route_at: 0,
            repeat_first: 1,
            repeat_last: 1,
            phase: Phase::Idle,
            generation: 0,
            next_generation: 0,
            native: AudioSettings::default(),
            link_mode: ScanLinkMode::Multipoint,
            codec_profile: ChordProfile::Normal,
            link_policy: LinkSettings::default(),
            control_profile: ChordProfile::Normal,
            control_purpose: None,
            control_record: None,
            control_samples: None,
            peer_offer: None,
            offer_attempts: 0,
            ack_deadline: None,
            restore_input: false,
            restore_receiver: None,
            due: Instant::now(),
            busy: false,
            status: crate::i18n::tr("gui.s.91281462668071a31d9a").to_string(),
            pictures: VecDeque::with_capacity(RETAINED_PICTURES),
            selected: 0,
            map_mode: super::scan_map::Mode::Image,
            show_groups: true,
            transmit_selection: super::scan_map::Rows::default(),
            receive_selection: super::scan_map::Rows::default(),
            receive_summary: None,
            gaps: 0,
            queue_drops: 0,
            sync_losses: 0,
            transmit_texture: None,
            receive_texture: None,
            transmit_dirty: false,
            receive_dirty: false,
            notice: None,
        })
    }

    pub fn managed(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// Offers the same restoration request outside the Scan workspace. The established tick owner issues the native commands.
    pub fn diagnostic_stop_control(&mut self, frame: &mut Frame<'_>) {
        if self.managed() {
            frame.begin_disabled(self.phase == Phase::Restoring);
            if frame.button("gui.s.signal_stop_scan") {
                self.finish();
            }
            frame.end_disabled();
        }
    }

    /// Reports route completion or retained luma progress as local counters.
    pub(super) fn session_state(&self) -> super::session_view::State {
        let stage = match self.phase {
            Phase::Idle => "gui.s.session_idle",
            Phase::Building => "gui.s.session_preparing",
            Phase::ClosingInput | Phase::ClosingControlInput =>
                "gui.s.session_closing_input",
            Phase::Gap | Phase::ControlGuard => "gui.s.session_turnaround",
            Phase::StartingOutput | Phase::StartingControlOutput =>
                "gui.s.session_audio_output_pending",
            Phase::Playing | Phase::PlayingControl => "gui.s.session_transmitting",
            Phase::Receiving => "gui.s.session_receiving",
            Phase::PreparingControl => "gui.s.session_parameters",
            Phase::WaitingParameters => "gui.s.session_wait_parameters",
            Phase::Restoring => "gui.s.session_restoring",
        };

        let receiving = self.phase == Phase::Receiving;
        let progress = if receiving {
            self.pictures.get(self.selected).map(|picture| (
                picture.pixels() as u64,
                (picture.width * picture.height) as u64,
            ))
        } else if !self.route.is_empty() {
            Some((
                self.route_at.min(self.route.len()) as u64,
                self.route.len() as u64,
            ))
        } else {
            None
        };

        super::session_view::State {
            stage,
            marker: if receiving { self.generation } else { self.route_at as u64 },
            active: self.managed(),
            detail: self.status.clone(),
            counters: crate::i18n::format("gui.f.session_scan_counters", &[
                self.offer_attempts.to_string(),
                self.gaps.to_string(),
                self.queue_drops.to_string(),
                self.sync_losses.to_string(),
            ]),
            progress,
            progress_label: if receiving {
                "gui.s.session_luma_pixels"
            } else {
                "gui.s.session_completed_groups"
            },
            deadline: match self.phase {
                Phase::WaitingParameters => self.ack_deadline,
                Phase::Gap | Phase::ControlGuard => Some(self.due),
                _ => None,
            },
        }
    }

    pub fn open_file(&mut self, path: PathBuf) -> Result<()> {
        if self.managed() || self.busy {
            return Err(Error::data(crate::i18n::tr("gui.s.27039a1e9f6f1f4301af")));
        }
        self.worker.submit(Job::Load(path))?;
        self.busy = true;
        self.status = crate::i18n::tr("gui.s.b85ff2f2679a841587ee").to_string();
        Ok(())
    }

    pub fn save_file(&mut self, path: PathBuf) -> Result<()> {
        if self.managed() || self.busy {
            return Err(Error::data(crate::i18n::tr("gui.s.29bc5c5e59b24c26fc7c")));
        }
        let picture = self.pictures.get(self.selected)
            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.dc635641a4be649ef485")))?;
        self.worker.submit(Job::Save { path, bitmap: picture.bitmap() })?;
        self.busy = true;
        Ok(())
    }

    /// Exports the completed editor canvas at its pixel size.
    /// A pending or failed current composition cannot be exported under the current recipe's name. The worker owns its copied bitmap until protected file replacement has completed. The opened source file stays untouched.
    pub fn save_source(&mut self, path: PathBuf) -> Result<()> {
        if self.managed() || self.busy || !self.editor.ready() {
            return Err(Error::data(crate::i18n::tr("gui.s.17e8e76e39ec734d37ff")));
        }
        let source = self.source.as_ref()
            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.c971fac41b91681a48ae")))?;
        let bitmap = Bitmap {
            width: source.width,
            height: source.height,
            rgba: source.rgba.clone(),
        };
        self.worker.submit(Job::Save { path, bitmap })?;
        self.busy = true;
        Ok(())
    }

    /// Exports the selected immutable collection raster and leaves source selection and the editor recipe as they are.
    pub fn save_collection(&mut self, path: PathBuf) -> Result<()> {
        if self.managed() || self.busy {
            return Err(Error::data(crate::i18n::tr("gui.s.252cc142de9b66920962")));
        }
        let source = self.collection.source()
            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.6470529fc6e9680dbcb4")))?;
        self.worker.submit(Job::Save {
            path,
            bitmap: Bitmap {
                width: source.width,
                height: source.height,
                rgba: source.rgba.clone(),
            },
        })?;
        self.busy = true;
        Ok(())
    }

    /// Replaces the waveform source only with a completed image.
    /// Prepared groups and their route refer to sampled pixels from a specific source. Discarding them here prevents Continue or Repeat from transmitting an image different from the editor's completed canvas.
    fn set_source(&mut self, source: Arc<Bitmap>) {
        self.source = Some(source);
        self.transmit_selection.clear();
        self.plan = None;
        self.group = 0;
        self.route.clear();
        self.route_at = 0;
        self.repeat_first = 1;
        self.repeat_last = 1;
        self.transmit_dirty = true;
    }

    fn claim(
        &mut self,
        native: &AudioSettings,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        if self.managed() || self.busy || !self.editor.ready()
            || !monitor.exchange_ready()
        {
            return Err(Error::data(crate::i18n::tr("gui.s.5f5ef14b0dac8b230500")));
        }
        self.native = native.clone();
        self.peer_offer = None;
        self.control_purpose = None;
        self.control_record = None;
        self.control_samples = None;
        self.offer_attempts = 0;
        self.ack_deadline = None;
        self.restore_input = monitor.input_ready();
        self.restore_receiver = receiver.active_settings();
        receiver.suspend(crate::i18n::tr("gui.s.ba9b13b76d5dc53f4d30"));
        monitor.set_managed(true);

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.generation = self.next_generation;
        self.worker.activate(self.generation);
        Ok(())
    }

    fn finish(&mut self) {
        crate::log_info!(
            "scan",
            "finish generation={} phase={:?} route_at={} route_entries={} \
             pictures={} pcm_gaps={} queue_drops={} placement_losses={}",
            self.generation, self.phase, self.route_at, self.route.len(),
            self.pictures.len(), self.gaps, self.queue_drops, self.sync_losses,
        );
        self.worker.activate(0);
        self.generation = 0;
        self.control_purpose = None;
        self.control_record = None;
        self.control_samples = None;
        self.ack_deadline = None;
        self.phase = Phase::Restoring;
    }

    /// Begins a retained route under its frozen transmission policy.
    /// Multipoint submits pixels directly. P2P creates a new token and keeps the same Offer for its bounded retries. Waveform parameters stay fixed across retries.
    fn begin_route(&mut self) -> Result<()> {
        self.due = Instant::now();
        if self.link_mode == ScanLinkMode::Multipoint {
            self.phase = Phase::ClosingInput;
            return Ok(());
        }

        let plan = self.plan.as_ref()
            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.4e9048d0b240253ca8d1")))?;
        let record = Record::offer(plan, crate::scan::control::token())?;
        self.offer_attempts = 0;
        self.prepare_control(record, self.codec_profile, ControlPurpose::Offer, 0)
    }

    fn prepare_control(
        &mut self,
        record: Record,
        profile: ChordProfile,
        purpose: ControlPurpose,
        delay_ms: u32,
    ) -> Result<()> {
        self.worker.submit(Job::Control {
            generation: self.generation, record, profile,
        })?;
        let data = record.data();
        crate::log_info!(
            "scan",
            "control prepare generation={} kind={:02X} token={} picture={:016X} \
             profile={} delay_ms={} width={} height={} pixel_code={} coding={:02X}",
            self.generation, data[0],
            u32::from_le_bytes(data[2..6].try_into().unwrap()),
            u64::from_le_bytes(data[6..14].try_into().unwrap()),
            profile.code(), delay_ms,
            data[14] as usize + 1, data[15] as usize + 1, data[17], data[18],
        );
        self.control_record = Some(record);
        self.control_profile = profile;
        self.control_purpose = Some(purpose);
        self.control_samples = None;
        self.ack_deadline = None;
        self.due = Instant::now() + Duration::from_millis(delay_ms as u64);
        self.phase = Phase::PreparingControl;
        self.status = match purpose {
            ControlPurpose::Offer => crate::i18n::tr("gui.s.c557b06edd37578e8cc8"),
            ControlPurpose::Acknowledgment => crate::i18n::tr("gui.s.eb4d4347839814870148"),
        }.to_string();
        Ok(())
    }

    /// Handles only controls belonging to the current explicit Scan activity.
    /// A P2P sender accepts an ACK only while waiting for its retained Offer. A P2P receiver responds only while Receiving and only for its admitted picture description. MP returns before either response path.
    /// The guard covers the Radio tail following physical block publication. It also lets the ACK sender finish output and reopen input before the image sender submits its first group.
    fn receive_control(&mut self, received: ControlReceived) -> Result<()> {
        let data = received.record.data();
        crate::log_info!(
            "scan", "control received generation={} phase={:?} topology={:?} \
             kind={:02X} token={} picture={:016X} profile={}",
            self.generation, self.phase, self.link_mode, data[0],
            u32::from_le_bytes(data[2..6].try_into().unwrap()),
            u64::from_le_bytes(data[6..14].try_into().unwrap()),
            received.profile.code(),
        );
        if self.link_mode == ScanLinkMode::Multipoint {
            return Ok(());
        }

        if self.phase == Phase::WaitingParameters {
            if self.control_record.map_or(false, |offer| {
                received.record.confirms(offer)
            }) {
                crate::log_info!(
                    "scan", "parameter ACK accepted generation={} attempts={}",
                    self.generation, self.offer_attempts,
                );
                self.ack_deadline = None;
                self.control_purpose = None;
                self.control_record = None;
                self.control_samples = None;
                self.due = Instant::now() + Duration::from_millis(
                    self.link_policy.turnaround_ms.max(650) as u64,
                );
                self.phase = Phase::ClosingInput;
                self.status = crate::i18n::tr("gui.s.2f06da577d481c2fc8c4").to_string();
            }
            return Ok(());
        }

        if self.phase != Phase::Receiving || !received.record.is_offer() {
            return Ok(());
        }
        if self.peer_offer.map_or(false, |peer| {
            !peer.same_picture(received.record)
        }) {
            return Ok(());
        }

        self.prepare_control(
            received.record.acknowledge(),
            received.profile,
            ControlPurpose::Acknowledgment,
            self.link_policy.turnaround_ms.max(650),
        )?;
        self.peer_offer = Some(received.record);
        self.status = {
            let __i18n_argument_0 = &(received.record.description());
            crate::i18n::format("gui.f.8e9bdc408d2f2cdc6a5f", &[
                format!("{}", __i18n_argument_0 ),
            ])
        };
        Ok(())
    }

    /// Captured PCM is copied only for an active scan receiver. A queue drop preserves assembled pixels and appears as a later PCM gap.
    pub fn feed(&mut self, chunk: &Chunk) -> Result<()> {
        if matches!(self.phase, Phase::Receiving | Phase::WaitingParameters) {
            let accepted = self.worker.receive(Job::Receive {
                generation: self.generation,
                session: chunk.session,
                sequence: chunk.sequence,
                samples: chunk.samples.to_vec(),
                pixels: self.phase == Phase::Receiving,
                controls: self.link_mode == ScanLinkMode::P2P,
            })?;
            if !accepted {
                self.queue_drops = self.queue_drops.saturating_add(1);
                if self.queue_drops == 1 || self.queue_drops % 32 == 0 {
                    crate::log_warn!(
                        "scan", "PCM queue full generation={} dropped_blocks={}",
                        self.generation, self.queue_drops,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn tick(
        &mut self,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
        signal: &mut super::signal_view::SignalView,
    ) -> Result<()> {
        while let Some(reply) = self.worker.poll()? {
            match reply {
                Reply::Loaded(result) => {
                    self.busy = false;
                    match result {
                        Ok(source) => {
                            match self.collection.admit(source.clone()) {
                                Ok(()) => {
                                    self.editor.load(source.clone());
                                    self.set_source(source);
                                    self.status = crate::i18n::tr("gui.s.3b62dc59af91c5b991f4").to_string();
                                }
                                Err(error) => self.status = error.to_string(),
                            }
                        }
                        Err(error) => self.status = error.to_string(),
                    }
                    self.notice = Some(self.status.clone());
                }
                Reply::Edited { revision, result } => {
                    let result = if self.editor.current_completion(revision) {
                        result.and_then(|source| {
                            self.collection.admit(source.clone())?;
                            Ok(source)
                        })
                    } else {
                        result
                    };
                    match self.editor.completed(revision, result) {
                        Ok(Some(source)) => {
                            self.set_source(source);
                            self.status = crate::i18n::tr("gui.s.60e8bdebcf499766577a").to_string();
                        }
                        Ok(None) => {}
                        Err(error) => {
                            self.notice = Some(error.to_string());
                        }
                    }
                }
                Reply::Saved(result) => {
                    self.busy = false;
                    self.notice = Some(match result {
                        Ok(path) => {
                            let __i18n_argument_0 = &(path.display());
                            crate::i18n::format("gui.f.d8ca46a8e7e5c250f522", &[
                                format!("{}", __i18n_argument_0 ),
                            ])
                        },
                        Err(error) => error.to_string(),
                    });
                }
                Reply::Prepared { generation, result } => {
                    if generation != self.generation || self.phase != Phase::Building {
                        continue;
                    }
                    match result {
                        Ok(plan) => {
                            let timing = plan.timing();
                            crate::log_info!(
                                "scan",
                                "prepared picture={:016X} width={} height={} mode={} \
                                 pixel_us={} header_ms={} address_ms={} parity={} row_address={} \
                                 groups={} passes={} burst_limit_ms={} total_s={:.3} \
                                 pixels_s={:.3} addresses_s={:.3} headers_s={:.3} pauses_s={:.3}",
                                plan.id, plan.image.width, plan.image.height,
                                plan.settings.mode.wire(), plan.settings.pixel_us,
                                plan.settings.header_ms, plan.settings.address_ms,
                                plan.settings.address_parity, plan.settings.row_address,
                                plan.bursts.len(), plan.settings.passes,
                                plan.settings.maximum_burst_ms, plan.total_seconds(),
                                phy::Timing::seconds(timing.pixels),
                                phy::Timing::seconds(timing.addresses),
                                phy::Timing::seconds(timing.headers),
                                phy::Timing::seconds(timing.pauses),
                            );
                            self.route = (0..plan.settings.passes).flat_map(|_| {
                                0..plan.bursts.len()
                            }).collect();
                            self.route_at = 0;
                            self.repeat_first = 1;
                            self.repeat_last = plan.bursts.len() as u32;
                            self.plan = Some(plan);
                            self.transmit_selection.clear();
                            self.group = 0;
                            self.transmit_dirty = true;
                            if let Err(error) = self.begin_route() {
                                self.status = error.to_string();
                                self.notice = Some(self.status.clone());
                                self.finish();
                            }
                        }
                        Err(error) => {
                            self.status = error.to_string();
                            self.notice = Some(self.status.clone());
                            self.finish();
                        }
                    }
                }
                Reply::ControlPrepared { generation, result } => {
                    if generation != self.generation
                        || self.phase != Phase::PreparingControl
                    {
                        continue;
                    }
                    match result {
                        Ok(samples) => {
                            self.control_samples = Some(samples);
                            self.phase = Phase::ClosingControlInput;
                        }
                        Err(error) => {
                            self.status = error.to_string();
                            self.notice = Some(self.status.clone());
                            self.finish();
                        }
                    }
                }
                Reply::Gap { generation, blocks } => {
                    if generation == self.generation {
                        self.gaps = self.gaps.saturating_add(blocks);
                        self.status = crate::i18n::tr("gui.s.e49c945f41e564dea42e").to_string();
                    }
                }
                Reply::Received { generation, events, controls, capture } => {
                    if generation != self.generation || generation == 0 {
                        continue;
                    }
                    for received in controls {
                        signal.mark(
                            Some(capture),
                            if received.record.is_offer() {
                                super::signal_view::MarkerKind::Header
                            } else {
                                super::signal_view::MarkerKind::Ack
                            },
                        );
                        if let Err(error) = self.receive_control(received) {
                            self.status = error.to_string();
                            self.notice = Some(self.status.clone());
                            self.finish();
                        }
                    }
                    if self.phase != Phase::Receiving {
                        continue;
                    }

                    for event in events {
                        let header = match &event {
                            phy::Decoded::Header(header) => *header,
                            phy::Decoded::Row(row) => row.header,
                            phy::Decoded::Lost { header, .. } => *header,
                        };
                        if self.link_mode == ScanLinkMode::P2P
                            && !self.peer_offer.map_or(false, |offer| offer.allows(header))
                        {
                            continue;
                        }
                        match event {
                            phy::Decoded::Header(header) => {
                                signal.mark(
                                    Some(capture), super::signal_view::MarkerKind::Header,
                                );
                                crate::log_info!(
                                    "scan",
                                    "group accepted generation={} picture={:016X} \
                                     width={} height={} first_row={} rows={} mode={} \
                                     pixel_us={} address_flags={:?}",
                                    self.generation, header.id,
                                    header.width, header.height,
                                    header.first_row, header.rows, header.mode.wire(),
                                    header.pixel_us, header.address_flags,
                                );
                                self.ensure_picture(header);
                                self.status = {
                                    let __i18n_argument_0 = &(header.id);
                                    let __i18n_argument_1 = &(header.first_row);
                                    let __i18n_argument_2 = &(header.first_row + header.rows - 1);
                                    crate::i18n::format("gui.f.5f449e52e28939c0144a", &[
                                        format!("{:016X}", __i18n_argument_0 ),
                                        format!("{}", __i18n_argument_1 ),
                                        format!("{}", __i18n_argument_2 ),
                                    ])
                                };
                            }
                            phy::Decoded::Lost { header, y, component } => {
                                signal.mark(
                                    Some(capture), super::signal_view::MarkerKind::Loss,
                                );
                                self.sync_losses = self.sync_losses.saturating_add(1);
                                crate::log_warn!(
                                    "scan",
                                    "placement lost generation={} picture={:016X} \
                                     row={} component={} losses={}",
                                    self.generation, header.id, y, component.name(),
                                    self.sync_losses,
                                );
                                self.status = {
                                    let __i18n_argument_0 = &(header.id);
                                    let __i18n_argument_1 = &(y + 1);
                                    let __i18n_argument_2 = &(component.name());
                                    crate::i18n::format("gui.f.d8d2ebefe4c2e417ffff", &[
                                        format!("{:016X}", __i18n_argument_0 ),
                                        format!("{}", __i18n_argument_1 ),
                                        format!("{}", __i18n_argument_2 ),
                                    ])
                                };
                            }
                            phy::Decoded::Row(row) => {
                                let index = self.ensure_picture(row.header);
                                self.pictures[index].merge(&row)?;
                                self.receive_dirty = true;
                                self.status = {
                                    let __i18n_argument_0 = &(row.y + 1);
                                    let __i18n_argument_1 = &(row.component.name());
                                    let __i18n_argument_2 = &(row.quality);
                                    let __i18n_argument_3 = &(self.pictures[index].pixels());
                                    let __i18n_argument_4 = &(self.pictures[index].colour_pixels());
                                    let __i18n_argument_5 = &(row.header.width * row.header.height);
                                    crate::i18n::format("gui.f.efb5ff4c26a853f02442", &[
                                        format!("{}", __i18n_argument_0 ),
                                        format!("{}", __i18n_argument_1 ),
                                        format!("{:.2}", __i18n_argument_2 ),
                                        format!("{}", __i18n_argument_3 ),
                                        format!("{}", __i18n_argument_4 ),
                                        format!("{}", __i18n_argument_5 ),
                                    ])
                                };
                            }
                        }
                    }
                }
            }
        }

        if self.managed() {
            while let Some(signal) = monitor.take_signal() {
                match signal {
                    Signal::OutputStarted if self.phase == Phase::StartingControlOutput => {
                        self.phase = Phase::PlayingControl;
                    }
                    Signal::OutputStopped { completed }
                        if matches!(
                            self.phase, Phase::StartingControlOutput | Phase::PlayingControl,
                        ) =>
                    {
                        if !completed {
                            self.status = crate::i18n::tr("gui.s.bb6c26ddb804a0f9385d").to_string();
                            self.finish();
                        } else if self.control_purpose == Some(ControlPurpose::Offer) {
                            self.phase = Phase::WaitingParameters;
                            self.ack_deadline = None;
                            self.status = crate::i18n::tr("gui.s.0060738f3ff212d4d8f0").to_string();
                        } else {
                            self.control_samples = None;
                            self.control_record = None;
                            self.control_purpose = None;
                            self.phase = Phase::Receiving;
                            self.status = crate::i18n::tr("gui.s.55f8ea0964c4a4b8c3d5").to_string();
                        }
                    }
                    Signal::InputStopped if self.phase == Phase::WaitingParameters => {
                        self.status = crate::i18n::tr("gui.s.12920b012e8826cb8f14").to_string();
                        self.finish();
                    }
                    Signal::OutputStarted if self.phase == Phase::StartingOutput => {
                        self.phase = Phase::Playing;
                    }
                    Signal::OutputStopped { completed }
                        if matches!(self.phase, Phase::StartingOutput | Phase::Playing) =>
                    {
                        if completed {
                            self.route_at += 1;
                            let plan = self.plan.as_ref().unwrap();
                            if let Some(&group) = self.route.get(self.route_at) {
                                self.group = group;
                                self.due = Instant::now()
                                    + Duration::from_millis(plan.settings.pause_ms as u64);
                                self.phase = Phase::Gap;
                                self.status = crate::i18n::tr("gui.s.3bdc031910262176e583").to_string();
                            } else {
                                self.group = plan.bursts.len();
                                self.status = crate::i18n::tr("gui.s.31c6a5cd5ae64cc434a6").to_string();
                                self.notice = Some(self.status.clone());
                                self.finish();
                            }
                        } else {
                            self.status = crate::i18n::tr("gui.s.69a30134c038680d4eba").to_string();
                            self.finish();
                        }
                    }
                    Signal::InputStopped if self.phase == Phase::Receiving => {
                        self.status = crate::i18n::tr("gui.s.839776ab1cd55ecfbbfe").to_string();
                        self.finish();
                    }
                    Signal::Failed { operation, message } => {
                        if !matches!(operation, crate::audio::Operation::Devices) {
                            self.notice = Some(message.clone());
                            self.status = message;
                            if self.phase == Phase::Restoring {
                                self.restore_input = false;
                                self.restore_receiver = None;
                            } else {
                                self.finish();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !self.managed() && !self.busy {
            if let Some(request) = self.editor.request() {
                let revision = request.revision;
                if let Err(error) = self.worker.submit(Job::Edit {
                    revision,
                    source: request.source,
                    recipe: request.recipe,
                    font_path: request.font_path,
                }) {
                    let message = error.to_string();
                    self.editor.submission_failed(revision, message.clone());
                    self.notice = Some(message);
                }
            }
        }

        let result = self.advance(monitor, receiver, audio);
        if let Err(error) = result {
            self.status = error.to_string();
            self.notice = Some(self.status.clone());
            self.finish();
        }
        Ok(())
    }

    fn advance(
        &mut self,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        audio: &Audio,
    ) -> Result<()> {
        match self.phase {
            Phase::ClosingInput => {
                if monitor.close_input(audio)? {
                    self.due = self.due.max(Instant::now());
                    self.phase = Phase::Gap;
                }
            }
            Phase::Gap if Instant::now() >= self.due => {
                let plan = self.plan.as_ref().unwrap();
                let burst = &plan.bursts[self.group];
                monitor.play_scan(&self.native, burst.samples.clone(), audio)?;
                self.phase = Phase::StartingOutput;
                self.status = {
                    let __i18n_argument_0 = &(self.route_at + 1);
                    let __i18n_argument_1 = &(self.route.len());
                    let __i18n_argument_2 = &(self.group + 1);
                    let __i18n_argument_3 = &(plan.bursts.len());
                    let __i18n_argument_4 = &(burst.first_row);
                    let __i18n_argument_5 = &(burst.first_row + burst.rows - 1);
                    let __i18n_argument_6 = &(burst.samples.len() as f64 / phy::SAMPLE_RATE as f64);
                    crate::i18n::format("gui.f.ec548d225a7445143443", &[
                        format!("{}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                        format!("{}", __i18n_argument_3 ),
                        format!("{}", __i18n_argument_4 ),
                        format!("{}", __i18n_argument_5 ),
                        format!("{:.3}", __i18n_argument_6 ),
                    ])
                };
            }
            Phase::ClosingControlInput => {
                if monitor.close_input(audio)? {
                    self.due = self.due.max(Instant::now());
                    self.phase = Phase::ControlGuard;
                }
            }
            Phase::ControlGuard if Instant::now() >= self.due => {
                let samples = self.control_samples.as_ref()
                    .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.65fb5746922c2a1864aa")))?;
                let purpose = self.control_purpose
                    .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.3b51a534d5b4b68b1a10")))?;

                monitor.play_managed(
                    &self.native,
                    samples.clone(),
                    audio,
                    crate::config::PhysicalMode::Radio,
                    if purpose == ControlPurpose::Acknowledgment {
                        crate::audio::vox::Purpose::Reply
                    } else {
                        crate::audio::vox::Purpose::Data
                    },
                )?;
                if purpose == ControlPurpose::Offer {
                    self.offer_attempts = self.offer_attempts.saturating_add(1);
                }
                self.phase = Phase::StartingControlOutput;
                self.status = if purpose == ControlPurpose::Offer {
                    {
                        let __i18n_argument_0 = &(self.offer_attempts);
                        crate::i18n::format("gui.f.752eda3cd7be5a340e0b", &[
                            format!("{}", __i18n_argument_0 ),
                        ])
                    }
                } else {
                    crate::i18n::tr("gui.s.e8ec7b63a3387064bd4a").to_string()
                };
            }
            Phase::WaitingParameters => {
                if monitor.input_pending() {
                    return Ok(());
                }
                if !monitor.input_ready() {
                    monitor.ensure_input(&self.native, audio)?;
                    return Ok(());
                }

                let deadline = match self.ack_deadline {
                    Some(deadline) => deadline,
                    None => {
                        let deadline = Instant::now() + Duration::from_millis(
                            self.link_policy.ack_timeout_ms as u64,
                        );
                        self.ack_deadline = Some(deadline);
                        self.status = crate::i18n::tr("gui.s.45b23a1efc1b85510e92").to_string();
                        deadline
                    }
                };

                if Instant::now() >= deadline {
                    crate::log_warn!(
                        "scan",
                        "parameter ACK timeout generation={} attempts={} limit={} timeout_ms={}",
                        self.generation, self.offer_attempts,
                        self.link_policy.max_attempts, self.link_policy.ack_timeout_ms,
                    );
                    if self.offer_attempts >= self.link_policy.max_attempts {
                        self.status = crate::i18n::tr("gui.s.5086c63f41284747dce0").to_string();
                        self.notice = Some(self.status.clone());
                        self.finish();
                    } else {
                        let record = self.control_record
                            .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.5e274ec5e1de9614606f")))?;
                        self.prepare_control(
                            record, self.control_profile, ControlPurpose::Offer,
                            self.link_policy.turnaround_ms.max(650),
                        )?;
                    }
                }
            }
            Phase::Receiving => {
                if !monitor.input_ready() && !monitor.input_pending() {
                    monitor.ensure_input(&self.native, audio)?;
                }
            }
            Phase::Restoring => {
                if !monitor.close_output(audio)? || monitor.input_pending() {
                    return Ok(());
                }

                if self.restore_input {
                    if !monitor.input_ready() {
                        monitor.ensure_input(&self.native, audio)?;
                        return Ok(());
                    }
                    if let Some(settings) = self.restore_receiver.take() {
                        receiver.resume(settings);
                    }
                } else if !monitor.close_input(audio)? {
                    return Ok(());
                }

                monitor.set_managed(false);
                self.phase = Phase::Idle;
            }
            _ => {}
        }
        Ok(())
    }

    fn ensure_picture(&mut self, header: phy::Header) -> usize {
        if let Some(index) = self.pictures.iter().position(|picture| {
            picture.id == header.id
                && picture.width == header.width
                && picture.height == header.height
                && picture.mode == header.mode
                && picture.pixel_us == header.pixel_us
        }) {
            return index;
        }

        if self.pictures.len() == RETAINED_PICTURES {
            self.pictures.pop_back();
        }
        self.pictures.push_front(Picture::new(header));
        self.selected = 0;
        self.receive_selection.clear();
        self.receive_summary = None;
        self.receive_dirty = true;
        0
    }

    pub fn build(
        &mut self,
        frame: &mut Frame<'_>,
        settings: &mut ScanSettings,
        native: &AudioSettings,
        codec_profile: ChordProfile,
        link_policy: LinkSettings,
        font_path: &str,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
        actions: &mut WindowActions,
        unavailable: bool,
    ) {
        if !self.managed() && !self.busy {
            self.link_mode = settings.link_mode;
            self.codec_profile = codec_profile;
            self.link_policy = link_policy;
            self.editor.set_font_path(font_path);
        }

        let tools_unavailable = self.managed() || self.busy || unavailable;
        if self.collection.open {
            let (dirty, source) = self.collection.build(
                frame, actions, tools_unavailable,
            );
            self.transmit_dirty |= dirty;
            if let Some(source) = source {
                self.editor.load(source.clone());
                self.set_source(source);
                self.status = crate::i18n::tr("gui.s.0dbfdf182c60dd265da8").to_string();
            }
            return;
        }

        if self.editor.open {
            frame.begin_disabled(tools_unavailable || self.collection.len() == 0);
            if frame.button("gui.s.055499b6ef21ce12c3d7") {
                self.editor.open = false;
                self.collection.open = true;
                self.transmit_dirty = true;
            }
            frame.end_disabled();
            self.transmit_dirty |= self.editor.build(
                frame, actions, tools_unavailable,
            );
            return;
        }

        let gap = frame.ui.m(8.0);
        frame.begin(Style::row().grow(1.0).shrink(1.0).gap(gap));

        frame.begin_panel(
            "gui.s.6ce93fd1fa3ae6f4deaa",
            Style::column().basis_percent(0.5).grow(1.0).shrink(1.0),
        );
        frame.begin_scroll(
            "scan.transmit",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );
        frame.ui.set_panel_width(frame.ui.viewport().w / frame.ui.scale() * 0.5);

        frame.begin_disabled(self.managed() || self.busy || unavailable);
        if frame.button("gui.s.5afc19236ee35ffc1d0e") {
            actions.file = Some(FileAction::OpenScanImage);
        }
        frame.begin_disabled(self.source.is_none());
        if frame.button("gui.s.9a77e9791d64ae52d21e") {
            self.editor.open = true;
            self.transmit_dirty = true;
        }
        frame.end_disabled();
        frame.begin_disabled(self.collection.len() == 0);
        if frame.button("gui.s.055499b6ef21ce12c3d7") {
            self.collection.open = true;
            self.transmit_dirty = true;
        }
        frame.end_disabled();

        if let Some(plan) = &self.plan {
            if let Some((first, last)) = self.transmit_selection.range(plan.image.height) {
                frame.readout(
                    "gui.s.scan_map_selected_rows",
                    &crate::i18n::format("gui.f.scan_map_rows", &[
                        (first + 1).to_string(), (last + 1).to_string(),
                    ]),
                );
                if frame.button("gui.s.scan_map_clear_tx") {
                    self.transmit_selection.clear();
                }
            }
        }

        let old_family = self.preset_family;
        frame.combo(
            "gui.s.3ad3a07d830b456282fe", &mut self.preset_family,
            &["gui.s.3c9c28d8917d2531a7d2", "gui.s.8bc8be724ace5b988b22"],
        );
        if old_family != self.preset_family {
            self.preset_index = 0;
        }
        let presets: &[crate::scan::presets::Preset] = if self.preset_family == 0 {
            &crate::scan::presets::STANDARD
        } else {
            &crate::scan::presets::RESILIENT
        };
        self.preset_index = self.preset_index.min(presets.len() - 1);
        let labels: Vec<&str> = presets.iter().map(|preset| preset.name).collect();
        frame.combo("gui.s.eccf8b1f28675d09feb0", &mut self.preset_index, &labels);
        if frame.button("gui.s.ddfe7e17dfbe1f1b7589") {
            presets[self.preset_index].apply(settings);
        }

        let mut mode = settings.mode.index();
        if frame.combo("gui.s.eb5ad85c7e162703ed3f", &mut mode, &ScanMode::LABELS) {
            settings.mode = ScanMode::from_index(mode);
        }
        let mut topology = settings.link_mode.index();
        if frame.combo("gui.s.06e4f09ce9f33f178d83", &mut topology, &ScanLinkMode::LABELS) {
            settings.link_mode = ScanLinkMode::from_index(topology);
        }

        let budgets = [0u32, 2, 4, 8];
        let mut parity = budgets.iter().position(|value| {
            *value == settings.address_parity
        }).unwrap_or(1);
        if frame.combo(
            "gui.s.4acafc8f75cdac2a207e", &mut parity,
            &["gui.s.2984c8b906498f811a13", "RS(6,4)", "RS(8,4)", "RS(12,4)"],
        ) {
            settings.address_parity = budgets[parity];
        }

        let mut symbol = usize::from(settings.address_ms == 8);
        if frame.combo("gui.s.828b79284899c0c1c484", &mut symbol, &["gui.s.facdb6a4af3b24299307", "gui.s.7e6b18dfe4af33faa531"]) {
            settings.address_ms = if symbol == 0 { 6 } else { 8 };
        }
        frame.checkbox("gui.s.fe7784e167950159b040", &mut settings.row_address);

        frame.slider_u32("gui.s.690380b43488b87124ce", &mut settings.maximum_side, 8, 256, "gui.s.200b64b5518d97c29a80");
        let intervals = [500u32, 750, 1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000];
        let mut interval = intervals.iter().position(|value| {
            *value == settings.pixel_us
        }).unwrap_or(3);
        if frame.combo(
            "gui.s.e50d52c2c274833c2cf5", &mut interval,
            &["gui.s.a99762187504e2dc85cd", "gui.s.6a22e201d9a4632d7dec", "gui.s.65b490f6182c4525d657", "gui.s.e66a2fa1ea3c3367e914", "gui.s.73b6616de081e71f4429",
              "gui.s.86fc96c5855afa127822", "gui.s.db6837d4e8bc1fd1d991", "gui.s.facdb6a4af3b24299307", "gui.s.a6f4ef85600b9d98fb75", "gui.s.7e6b18dfe4af33faa531"],
        ) {
            settings.pixel_us = intervals[interval];
        }

        let mut header_speed = usize::from(settings.header_ms == 6);
        if frame.combo(
            "gui.s.b21902ae2297c95a8d33", &mut header_speed,
            &["gui.s.bc72009f7fd684f694b5", "gui.s.4bd37f10fab47f81b066"],
        ) {
            settings.header_ms = if header_speed == 0 { 8 } else { 6 };
        }
        frame.slider_u32("gui.s.6114776251271117d11c", &mut settings.rows_per_burst, 1, 64, "");
        frame.slider_u32("gui.s.e93ec99e90a0ce5d903d", &mut settings.passes, 1, 4, "");
        frame.slider_u32(
            "gui.s.5a2723770d1920b6fe7a", &mut settings.maximum_burst_ms, 2000, 60000, "gui.s.f7041ef34a2f4fb989e2",
        );
        frame.slider_u32("gui.s.f1f4b995b098eeafd719", &mut settings.pause_ms, 0, 5000, "gui.s.f7041ef34a2f4fb989e2");
        frame.slider_u32("gui.s.e9e3f519acf008c91dc4", &mut settings.wake_ms, 0, 5000, "gui.s.f7041ef34a2f4fb989e2");
        frame.slider("gui.s.3d0aaf62c21efc202569", &mut settings.level_dbfs, -30.0, -3.0, 1, "gui.s.20d20e5a56ee4a9d1460");

        frame.begin_disabled(
            self.source.is_none() || !self.editor.ready() || !monitor.exchange_ready(),
        );
        if frame.button("gui.s.85ce2dd3d371665a063b") {
            if let Some(source) = self.source.clone() {
                match self.claim(native, monitor, receiver) {
                    Ok(()) => {
                        match self.worker.submit(Job::Prepare {
                            generation: self.generation,
                            source,
                            settings: *settings,
                        }) {
                            Ok(()) => {
                                self.phase = Phase::Building;
                                self.status = crate::i18n::tr("gui.s.dc8fb0b618d6d1800ee9").to_string();
                            }
                            Err(error) => {
                                self.notice = Some(error.to_string());
                                self.finish();
                            }
                        }
                    }
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
        }
        frame.end_disabled();
        frame.end_disabled();

        frame.begin_disabled(
            self.managed() || self.busy || unavailable
                || self.plan.as_ref().map_or(true, |plan| self.group >= plan.bursts.len())
                || !self.editor.ready() || !monitor.exchange_ready(),
        );
        if frame.button("gui.s.40dddc21d4fac899fcb8") {
            match self.claim(native, monitor, receiver) {
                Ok(()) => {
                    if let Err(error) = self.begin_route() {
                        self.notice = Some(error.to_string());
                        self.finish();
                    }
                }
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();

        if let Some(plan) = &self.plan {
            let count = plan.bursts.len() as u32;
            self.repeat_first = self.repeat_first.clamp(1, count);
            self.repeat_last = self.repeat_last.clamp(self.repeat_first, count);

            frame.begin_disabled(
                self.managed() || self.busy || unavailable
                    || !self.editor.ready() || !monitor.exchange_ready(),
            );
            frame.slider_u32(
                "gui.s.4de5d2d75f2fe8506ce0", &mut self.repeat_first, 1, count, "",
            );
            self.repeat_last = self.repeat_last.max(self.repeat_first);
            frame.slider_u32(
                "gui.s.f1fcd29b768b0fea0a6e", &mut self.repeat_last,
                self.repeat_first, count, "",
            );

            if frame.button("gui.s.92b7123743768042df5b") {
                let route = group_range(
                    self.repeat_first, self.repeat_last, count as usize,
                );
                match route {
                    Ok(route) => match self.claim(native, monitor, receiver) {
                        Ok(()) => {
                            self.group = route[0];
                            self.route = route;
                            self.route_at = 0;
                            if let Err(error) = self.begin_route() {
                                self.notice = Some(error.to_string());
                                self.finish();
                            }
                        }
                        Err(error) => self.notice = Some(error.to_string()),
                    },
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            frame.end_disabled();
        }

        frame.begin_disabled(
            !self.managed() || self.phase == Phase::Restoring,
        );
        if frame.button("gui.s.814e55170bede078bb92") {
            self.status = crate::i18n::tr("gui.s.985bc216b403107f4454").to_string();
            self.finish();
        }
        frame.end_disabled();

        if !self.editor.ready() {
            frame.readout("gui.s.db76b051c8c2cbacc68e", "gui.s.313d37eca05e0123e404");
        }

        if let Some(plan) = &self.plan {
            frame.readout("gui.s.42b2b0196d316c7fe1f6", &{
    let __i18n_argument_0 = &(plan.image.width);
    let __i18n_argument_1 = &(plan.image.height);
    let __i18n_argument_2 = &(plan.id);
    crate::i18n::format("gui.f.80e1e6d29e843b4e6e0f", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
        format!("{:016X}", __i18n_argument_2 ),
    ])
});
            frame.readout("gui.s.5e0c94e014d316371194", &{
    let __i18n_argument_0 = &(plan.image.width as f64 * plan.image.height as f64
                    * plan.settings.pixel_us as f64 / 1_000_000.0);
    crate::i18n::format("gui.f.46afb19d9423be75fb89", &[
        format!("{:.3}", __i18n_argument_0 ),
    ])
});
            frame.readout("gui.s.fdf79bad09adc77b346f", &{
    let __i18n_argument_0 = &(plan.total_seconds());
    let __i18n_argument_1 = &(plan.bursts.len());
    let __i18n_argument_2 = &(plan.settings.passes);
    crate::i18n::format("gui.f.c31e1e25192f6f442b8d", &[
        format!("{:.3}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
        format!("{}", __i18n_argument_2 ),
    ])
});
            let timing = plan.timing();
            for (label, samples) in [
                (crate::i18n::tr("gui.s.0ad2eeba6bf09197ec80"), timing.pixels),
                (crate::i18n::tr("gui.s.5e9bc30de36e33ed27c0"), timing.addresses),
                (crate::i18n::tr("gui.s.68a54d044dd88b69cb6a"), timing.calibration),
                (crate::i18n::tr("gui.s.9ac1dc2bd87311d1b202"), timing.headers),
                (crate::i18n::tr("gui.s.dd14700f7318007ed332"), timing.wake),
                (crate::i18n::tr("gui.s.59ae916600327da44b7d"), timing.guards),
                (crate::i18n::tr("gui.s.81b0624203d7e9c2163d"), timing.pauses),
            ] {
                frame.readout(label, &{
    let __i18n_argument_0 = &(phy::Timing::seconds(samples));
    crate::i18n::format("gui.f.f4b137cea946923c34ee", &[
        format!("{:.3}", __i18n_argument_0 ),
    ])
});
            }
            frame.readout("gui.s.6a9abe90066c5c682c81", plan.settings.mode.name());
            let addresses = if plan.settings.row_address
                || plan.settings.mode == ScanMode::Mono
            {
                1
            } else {
                3
            };
            let milliseconds = (4 + plan.settings.address_parity) * 2
                * plan.settings.address_ms * addresses;
            frame.readout("gui.s.61f1467ba09f38536c42", &{
    let __i18n_argument_0 = &(plan.settings.address_parity);
    let __i18n_argument_1 = &(plan.settings.address_ms);
    let __i18n_argument_2 = &(plan.settings.header_ms);
    let __i18n_argument_3 = &(if plan.settings.row_address { crate::i18n::tr("gui.s.48ebcf1419c5330e43a8") } else { crate::i18n::tr("gui.s.8c1cf57f26ecbd688687") });
    crate::i18n::format("gui.f.ff849623ea4acbe12441", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
        format!("{}", __i18n_argument_2 ),
        format!("{}", __i18n_argument_3 ),
    ])
});
            frame.readout("gui.s.f2338afeb667a80feafa", &{
    let __i18n_argument_0 = &(milliseconds);
    let __i18n_argument_1 = &(milliseconds as f64 * plan.image.height as f64 / 1000.0);
    crate::i18n::format("gui.f.e41d368fc74d3ee6d3fb", &[
        format!("{}", __i18n_argument_0 ),
        format!("{:.3}", __i18n_argument_1 ),
    ])
});
            frame.readout("gui.s.33cc5674ee06cdf3335d", &{
    let __i18n_argument_0 = &(plan.bursts.iter().map(|burst| {
                    burst.samples.len() as f64 / phy::SAMPLE_RATE as f64
                }).fold(0.0f64, f64::max));
    crate::i18n::format("gui.f.46afb19d9423be75fb89", &[
        format!("{:.3}", __i18n_argument_0 ),
    ])
});
        }

        frame.hint("gui.s.ade8bf988341082c7186");
        frame.hint("gui.s.ab46656b943654a12cb2");
        frame.hint("gui.s.4f8276001252e3118518");
        frame.hint("gui.s.0d8b0d3112bd5ebb6e2b");
        // The preview scrolls with the controls; drawing clips it to the visible region of this container.
        frame.custom(
            TRANSMIT_PREVIEW,
            Style::column().height_px(frame.ui.m(180.0)),
        );
        frame.end_scroll();
        frame.end_panel();

        frame.begin_panel(
            "gui.s.44595b4243dd7e5641a1",
            Style::column().basis_percent(0.5).grow(1.0).shrink(1.0),
        );
        frame.begin_scroll(
            "scan.receive",
            Style::column().grow(1.0).shrink(1.0).padding(gap).gap(gap),
        );

        frame.begin_disabled(
            self.managed() || self.busy || unavailable
                || !self.editor.ready() || !monitor.exchange_ready(),
        );
        if frame.button("gui.s.52c5c75301808bc9a179") {
            match self.claim(native, monitor, receiver) {
                Ok(()) => {
                    self.phase = Phase::Receiving;
                    self.gaps = 0;
                    self.queue_drops = 0;
                    self.sync_losses = 0;
                    self.status = if self.link_mode == ScanLinkMode::Multipoint {
                        crate::i18n::tr("gui.s.54d89da9a8c0abdae529")
                    } else {
                        crate::i18n::tr("gui.s.e171adf06151200baa54")
                    }.to_string();
                }
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        frame.end_disabled();

        frame.readout("gui.s.c99c476a40e661994eec", &self.status);
        frame.readout(
            "gui.s.c89e297809485dfa3c57",
            if self.link_mode == ScanLinkMode::Multipoint { "gui.s.42e3ce907d966dd516bd" } else { "gui.s.f62d9870dc02f12fe9eb" },
        );
        frame.readout("gui.s.501ca959b2f5bbdd2571", self.codec_profile.name());
        if let Some(offer) = self.peer_offer {
            frame.readout("gui.s.4af316778ede5b9377a0", &offer.description());
        }
        frame.readout("gui.s.3b98819a98e714d799cb", &monitor.input_summary());
        frame.readout("gui.s.7c9de53a539845cdc83c", &monitor.headroom_summary());
        frame.readout("gui.s.8427d1e0184b14624da7", &{
    let __i18n_argument_0 = &(self.gaps);
    let __i18n_argument_1 = &(self.queue_drops);
    crate::i18n::format("gui.f.214fd25099c631bdd3c3", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
        frame.readout("gui.s.5503f4db35344699186e", &self.sync_losses.to_string());

        if !self.pictures.is_empty() {
            let mut map_mode = self.map_mode.index();
            if frame.combo(
                "gui.s.scan_map_view", &mut map_mode,
                &super::scan_map::Mode::KEYS,
            ) {
                self.map_mode = super::scan_map::Mode::from_index(map_mode);
                self.receive_dirty = true;
            }
            frame.checkbox("gui.s.scan_map_groups", &mut self.show_groups);

            if self.receive_selection.range(
                self.pictures[self.selected].height,
            ).is_some() {
                if frame.button("gui.s.scan_map_clear_rx") {
                    self.receive_selection.clear();
                    self.receive_summary = None;
                    self.receive_dirty = true;
                }
            }

            if let Some(summary) = &self.receive_summary {
                frame.readout(
                    "gui.s.scan_map_region",
                    &crate::i18n::format("gui.f.scan_map_rows", &[
                        (summary.first + 1).to_string(),
                        (summary.last + 1).to_string(),
                    ]),
                );
                frame.readout(
                    "gui.s.scan_map_region_luma",
                    &format!("{} / {}", summary.luma, summary.total),
                );
                frame.readout(
                    "gui.s.scan_map_region_complete",
                    &format!("{} / {}", summary.complete, summary.total),
                );
                let quality = if let Some((mean, minimum)) = summary.quality {
                    crate::i18n::format("gui.f.scan_map_quality_summary", &[
                        format!("{:.1}", mean * 100.0),
                        format!("{:.1}", minimum * 100.0),
                    ])
                } else {
                    crate::i18n::tr("gui.s.scan_map_no_complete").to_string()
                };
                frame.readout("gui.s.scan_map_region_quality", &quality);
            }

            let repeat_range = self.receive_repeat_range();
            if let Some((first, last)) = repeat_range {
                frame.readout(
                    "gui.s.scan_map_repeat_groups",
                    &crate::i18n::format("gui.f.scan_map_group_range", &[
                        first.to_string(), last.to_string(),
                    ]),
                );
            }

            frame.begin_disabled(
                self.managed() || self.busy || unavailable
                    || !self.editor.ready() || !monitor.exchange_ready()
                    || repeat_range.is_none(),
            );
            if frame.button("gui.s.scan_map_repeat_rows") {
                if let Some(range) = repeat_range {
                    if let Err(error) = self.repeat_selected_rows(
                        range, native, monitor, receiver,
                    ) {
                        self.notice = Some(error.to_string());
                    }
                }
            }
            frame.end_disabled();

            frame.hint(self.map_mode.legend());
            frame.hint("gui.s.scan_map_repeat_hint");
            let labels: Vec<_> = self.pictures.iter().map(|picture| {
                {
                    let __i18n_argument_0 = &(picture.id);
                    let __i18n_argument_1 = &(picture.width);
                    let __i18n_argument_2 = &(picture.height);
                    let __i18n_argument_3 = &(picture.mode.name());
                    crate::i18n::format("gui.f.90b5a68c69d77116a06e", &[
                        format!("{:016X}", __i18n_argument_0 ),
                        format!("{}", __i18n_argument_1 ),
                        format!("{}", __i18n_argument_2 ),
                        format!("{}", __i18n_argument_3 ),
                    ])
                }
            }).collect();
            let labels: Vec<_> = labels.iter().map(String::as_str).collect();
            if frame.combo(
                "gui.s.scan_map_picture", &mut self.selected, &labels,
            ) {
                self.receive_selection.clear();
                self.receive_summary = None;
                self.receive_dirty = true;
            }

            let picture = &self.pictures[self.selected];
            frame.readout("gui.s.e72f86fc9dd460ea747f", &format!("{} / {}", picture.pixels(), picture.width * picture.height,));
            frame.readout("gui.s.3efd7bd8fe557fbba47a", &format!("{} / {}", picture.complete_rows(), picture.height,));
            if picture.mode == ScanMode::Colour {
                frame.readout("gui.s.ad909f61e1a2a6fb1a00", &{
    let __i18n_argument_0 = &(picture.colour_pixels());
    let __i18n_argument_1 = &(picture.width * picture.height);
    crate::i18n::format("gui.f.e0eb92918843b5b7ab5a", &[
        format!("{}", __i18n_argument_0 ),
        format!("{}", __i18n_argument_1 ),
    ])
});
            }
        }

        frame.begin_disabled(self.managed() || self.busy || unavailable || self.pictures.is_empty());
        if frame.button("gui.s.23f7b62b3d33105b420d") {
            actions.file = Some(FileAction::SaveScanImage);
        }
        if frame.button("gui.s.b0ccbf37392727471a38") {
            self.pictures.remove(self.selected);
            self.selected = self.selected.min(self.pictures.len().saturating_sub(1));
            self.receive_selection.clear();
            self.receive_summary = None;
            self.receive_dirty = true;
        }
        frame.end_disabled();

        frame.hint("gui.s.f1d291e8212c76a188cc");
        frame.hint("gui.s.7061a8de745843d28019");
        frame.end_scroll();
        // Controls and preview share the panel height equally; the preview keeps at least 80 logical units.
        frame.custom(
            RECEIVE_PREVIEW,
            Style::column().grow(1.0).shrink(1.0).min_h(frame.ui.m(80.0)),
        );
        frame.end_panel();
        frame.end();

        self.interact_previews(frame);
    }

    /// Checks sampled-image identity before receive-side selection can repeat prepared local PCM. Service-symbol timing and grouping may differ while image identity and analog pixel interval remain the same.
    fn plan_matches_picture(plan: &phy::Plan, picture: &Picture) -> bool {
        plan.id == picture.id
            && plan.image.width == picture.width
            && plan.image.height == picture.height
            && plan.settings.mode == picture.mode
            && plan.settings.pixel_us == picture.pixel_us
    }

    fn receive_repeat_range(&self) -> Option<(u32, u32)> {
        let plan = self.plan.as_ref()?;
        let picture = self.pictures.get(self.selected)?;
        if !Self::plan_matches_picture(plan, picture) {
            return None;
        }
        super::scan_map::group_range(plan, &self.receive_selection)
    }

    /// An explicit operator action creates a selected prepared-group route.
    /// This action starts from the operator's button. Native sequencing remains claim, optional P2P parameter confirmation, input closure and ordinary retained-group playback.
    fn repeat_selected_rows(
        &mut self,
        range: (u32, u32),
        native: &AudioSettings,
        monitor: &mut AudioView,
        receiver: &mut LiveReceiver,
    ) -> Result<()> {
        let count = self.plan.as_ref()
            .ok_or_else(|| Error::data("prepared Scan image is missing"))?
            .bursts.len();
        let route = group_range(range.0, range.1, count)?;

        self.claim(native, monitor, receiver)?;
        self.group = route[0];
        self.route = route;
        self.route_at = 0;
        self.repeat_first = range.0;
        self.repeat_last = range.1;
        crate::log_info!(
            "scan",
            "manual received-row repeat groups={}..{} route_entries={}",
            range.0, range.1, self.route.len(),
        );

        if let Err(error) = self.begin_route() {
            self.finish();
            return Err(error);
        }
        Ok(())
    }

    /// Canvas selection changes diagnostic state only.
    /// Transmit selection maps rows to the actual prepared burst list. Receive selection invalidates cached statistics. Selection remains available during reception; transmission requires the existing explicit idle-stream admission controls.
    fn interact_previews(&mut self, frame: &mut Frame<'_>) {
        if let Some(plan) = &self.plan {
            if self.transmit_selection.interact(
                frame.ui, TRANSMIT_PREVIEW,
                plan.image.width, plan.image.height,
            ) {
                if let Some((first, last)) = super::scan_map::group_range(
                    plan, &self.transmit_selection,
                ) {
                    self.repeat_first = first;
                    self.repeat_last = last;
                }
            }
        }

        if let Some(picture) = self.pictures.get(self.selected) {
            if self.receive_selection.interact(
                frame.ui, RECEIVE_PREVIEW, picture.width, picture.height,
            ) {
                self.receive_summary = None;
                self.receive_dirty = true;
            }
        }
    }

    pub fn upload(&mut self, renderer: &mut Renderer) -> Result<()> {
        if self.transmit_dirty {
            let bitmap = if self.collection.open {
                self.collection.preview()
            } else if self.editor.open {
                self.editor.preview()
            } else if let Some(plan) = &self.plan {
                Some(plan.preview.as_ref())
            } else {
                self.source.as_deref()
            };
            if let Some(bitmap) = bitmap {
                upload(renderer, &mut self.transmit_texture, bitmap)?;
            }
            self.transmit_dirty = false;
        }

        if self.receive_dirty {
            if let Some(picture) = self.pictures.get(self.selected) {
                let bitmap = super::scan_map::bitmap(picture, self.map_mode);
                upload(renderer, &mut self.receive_texture, &bitmap)?;
                self.receive_summary = Some(
                    super::scan_map::summarize(picture, &self.receive_selection),
                );
            } else {
                self.receive_summary = None;
            }
            self.receive_dirty = false;
        }
        Ok(())
    }

    pub fn draw(&self, ui: &Ui, list: &mut DrawList) {
        if self.collection.open {
            self.collection.draw(ui, list, self.transmit_texture);
            return;
        }
        if self.editor.open {
            self.editor.draw(ui, list, self.transmit_texture);
            return;
        }

        if let Some(rect) = ui.custom_rect(TRANSMIT_PREVIEW) {
            list.push_clip(ui.custom_clip(TRANSMIT_PREVIEW));
            let dimensions = self.plan.as_ref()
                .map(|plan| (plan.image.width, plan.image.height))
                .or_else(|| self.source.as_ref().map(|source| (source.width, source.height)));
            draw(list, rect, self.transmit_texture, dimensions);
            if let Some(plan) = &self.plan {
                if self.show_groups {
                    super::scan_map::draw_groups(
                        list, rect, plan.image.width, plan.image.height,
                        plan.bursts.iter().map(|burst| (burst.first_row, burst.rows)),
                        ui.theme.accent,
                    );
                }
                self.transmit_selection.draw(
                    list, rect, plan.image.width, plan.image.height,
                    Color::rgb(245, 210, 80),
                );
            }
            list.pop_clip();
        }

        if let Some(rect) = ui.custom_rect(RECEIVE_PREVIEW) {
            let dimensions = self.pictures.get(self.selected)
                .map(|picture| (picture.width, picture.height));
            draw(list, rect, self.receive_texture, dimensions);
            if let Some(picture) = self.pictures.get(self.selected) {
                if self.show_groups {
                    super::scan_map::draw_groups(
                        list, rect, picture.width, picture.height,
                        picture.group_ranges().iter().copied(),
                        ui.theme.accent,
                    );
                }
                self.receive_selection.draw(
                    list, rect, picture.width, picture.height,
                    Color::rgb(245, 210, 80),
                );
            }
        }
    }
}

/// Converts one-based inclusive operator bounds to prepared group indices.
/// The route contains each selected group once and preserves ascending order. Native playback owns cursor advancement.
fn group_range(first: u32, last: u32, count: usize) -> Result<Vec<usize>> {
    if first == 0 || first > last || last as usize > count {
        return Err(Error::data(crate::i18n::tr("gui.s.64d872d7ddee39d2bff9")));
    }
    Ok((first as usize - 1..last as usize).collect())
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn repeat_range_contains_only_selected_prepared_groups() {
        assert_eq!(group_range(2, 4, 8).unwrap(), vec![1, 2, 3]);
        assert_eq!(group_range(8, 8, 8).unwrap(), vec![7]);
    }

    #[test]
    fn invalid_repeat_bounds_do_not_create_a_route() {
        for (first, last) in [(0, 1), (4, 3), (1, 9)] {
            assert!(group_range(first, last, 8).is_err());
        }
        assert!(group_range(1, 1, 0).is_err());
    }
}

fn upload(
    renderer: &mut Renderer,
    texture: &mut Option<TextureId>,
    bitmap: &Bitmap,
) -> Result<()> {
    assert!(bitmap.width <= MAX_SIDE && bitmap.height <= MAX_SIDE);
    let mut canvas = vec![0u8; MAX_SIDE * MAX_SIDE * 4];
    for pixel in canvas.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[18, 18, 20, 255]);
    }
    for row in 0..bitmap.height {
        let source = row * bitmap.width * 4;
        let destination = row * MAX_SIDE * 4;
        canvas[destination..destination + bitmap.width * 4]
            .copy_from_slice(&bitmap.rgba[source..source + bitmap.width * 4]);
    }

    match texture {
        Some(texture) => renderer.queue_texture_update(
            *texture, 0, 0, MAX_SIDE as u32, MAX_SIDE as u32, &canvas,
        )?,
        None => {
            *texture = Some(renderer.create_texture_rgba8(
                MAX_SIDE as u32, MAX_SIDE as u32, &canvas, true,
            )?);
        }
    }
    Ok(())
}

fn draw(
    list: &mut DrawList,
    rect: Rect,
    texture: Option<TextureId>,
    dimensions: Option<(usize, usize)>,
) {
    list.fill_rect(rect, Color::rgb(10, 10, 12));
    let (Some(texture), Some((width, height))) = (texture, dimensions) else {
        return;
    };
    let available = rect.inset(8.0);
    if available.is_empty() {
        return;
    }

    let scale = (available.w / width as f32).min(available.h / height as f32);
    let w = width as f32 * scale;
    let h = height as f32 * scale;
    let destination = Rect::new(
        available.x + (available.w - w) * 0.5,
        available.y + (available.h - h) * 0.5,
        w,
        h,
    );
    list.push_clip(rect);
    list.image(
        destination, texture,
        [0.0, 0.0],
        [width as f32 / MAX_SIDE as f32, height as f32 / MAX_SIDE as f32],
        Color::rgb(255, 255, 255), Mode::Rgba,
    );
    list.pop_clip();
}