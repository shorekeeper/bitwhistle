use crate::{
    modem::{Demodulated, LiveStatus},
    protocol,
};
use std::{cmp::Ordering, f64::consts::PI, fmt};

pub const MODE_CODE: u8 = 4;
pub const MODE_NAME: &str = "6x16-MFSK";
pub const SAMPLE_RATE: u32 = 48_000;
pub const BASE_HZ: f64 = 1_406.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChordProfile {
    Robust = 1,
    Normal = 2,
    Fast = 3,
}

impl ChordProfile {
    pub const ALL: [Self; 3] = [Self::Robust, Self::Normal, Self::Fast];

    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Display speed names are independent of profile codes and ConfigEnum values. The Robust variant retains its wire identity and "robust" INI value.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Robust => "slow",
            Self::Normal => "normal",
            Self::Fast => "fast",
        }
    }

    pub const fn frame_samples(self) -> usize {
        match self {
            Self::Robust => 3_072,
            Self::Normal => 2_048,
            Self::Fast => 1_536,
        }
    }

    pub const fn analysis_samples(self) -> usize {
        match self {
            Self::Robust => 2_048,
            Self::Normal | Self::Fast => 1_024,
        }
    }

    pub const fn fade_samples(self) -> usize {
        match self {
            Self::Robust => 384,
            Self::Normal => 256,
            Self::Fast => 192,
        }
    }

    pub const fn from_code(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Robust),
            2 => Some(Self::Normal),
            3 => Some(Self::Fast),
            _ => None,
        }
    }

    pub const fn start_markers(
        self,
    ) -> &'static [[u8; GROUPS]; START_MARKER_CHORDS] {
        match self {
            Self::Robust => &ROBUST_START_MARKERS,
            Self::Normal => &NORMAL_START_MARKERS,
            Self::Fast => &FAST_START_MARKERS,
        }
    }
}
pub const STEP_HZ: f64 = 46.875;
pub const GROUPS: usize = 6;
pub const VALUES: usize = 16;
pub const RS_DATA_BYTES: usize = 24;
pub const RS_PARITY_BYTES: usize = 8;
pub const RS_BLOCK_BYTES: usize = RS_DATA_BYTES + RS_PARITY_BYTES;
pub const FEC_NAME: &str = "rs-32-24";

const ANALYSIS_SAMPLES: usize = 1_024;
const FADE_SAMPLES: usize = 256;
const GUARD_MS: u32 = 60;
const SEARCH_SECONDS: usize = 6;
const MAX_MARKER_ERRORS: usize = 5;
const MIN_MARKER_SCORE: f64 = 0.08;
const COMB_MARKER_FRAMES: usize = 16;
const COMB_MARKER_SAMPLES: usize =
    ANALYSIS_SAMPLES * COMB_MARKER_FRAMES;
const COMB_MARKER_FADE_SAMPLES: usize = 768;
const COMB_MARKER_TONES: usize = 16;
const COMB_PROBE_FRAMES: [usize; 5] = [2, 5, 8, 11, 14];
const COMB_REQUIRED_PROBES: usize = 4;
const COMB_MIN_QUICK_SCORE: f64 = 0.04;
const COMB_MIN_PROBE_SCORE: f64 = 0.10;
const COMB_MAX_QUICK_ERRORS: usize = 7;
const COMB_MAX_PROBE_ERRORS: usize = 5;
const END_SEARCH_MARGIN_FRAMES: usize = 8;
const MAX_TIMING_DRIFT_PPM: f64 = 20_000.0;
const TIMING_SHIFTS: [i32; 5] = [-192, -96, 0, 96, 192];
const PERSISTENT_BIN_MIN_CHORDS: usize = 7;
const PERSISTENT_BIN_PERCENT: usize = 60;
const PERSISTENT_BIN_CERTAINTY: f64 = 0.18;

const START_COMB_BINS: [usize; COMB_MARKER_TONES] = [
    0, 3, 4, 7, 8, 11, 12, 15,
    16, 19, 20, 23, 24, 27, 28, 31,
];

const END_COMB_BINS: [usize; COMB_MARKER_TONES] = [
    1, 2, 5, 6, 9, 10, 13, 14,
    17, 18, 21, 22, 25, 26, 29, 30,
];

const START_MARKER_CHORDS: usize = 4;

const ROBUST_START_MARKERS: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [0, 5, 10, 15, 4, 11],
    [15, 10, 5, 0, 11, 4],
    [2, 7, 12, 1, 6, 13],
    [13, 8, 3, 14, 9, 2],
];

const NORMAL_START_MARKERS: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [0, 15, 1, 14, 2, 13],
    [15, 0, 14, 1, 13, 2],
    [3, 12, 4, 11, 5, 10],
    [12, 3, 11, 4, 10, 5],
];

const FAST_START_MARKERS: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [1, 6, 11, 0, 5, 14],
    [14, 9, 4, 15, 10, 1],
    [3, 8, 13, 2, 7, 12],
    [12, 7, 2, 13, 8, 3],
];

const END_MARKERS: [[u8; GROUPS]; 2] = [
    [0, 15, 0, 15, 0, 15],
    [15, 0, 15, 0, 15, 0],
];

#[derive(Debug)]
pub enum ChordError {
    InvalidSampleRate,
    RecordingTooLong,
    NoFrame,
    Fec,
    OutputTooLarge,
    Frame(protocol::CodecError),
}

impl fmt::Display for ChordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => write!(formatter, "invalid chord sample rate"),
            Self::RecordingTooLong => write!(formatter, "recording exceeds the frame limit"),
            Self::NoFrame => write!(formatter, "6x16-MFSK frame was not found"),
            Self::Fec => write!(formatter, "Reed-Solomon block is not recoverable"),
            Self::OutputTooLarge => write!(formatter, "generated chord audio is too large"),
            Self::Frame(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ChordError {}

#[derive(Debug)]
pub struct LiveDecoder {
    sample_rate: u32,
    samples: Vec<i16>,
    locked: Option<(usize, f64, f64, ChordProfile)>,
    last_search_len: usize,
    search_interval: usize,
    search_limit: usize,
    recording_limit: usize,
}

impl LiveDecoder {
    pub fn new(sample_rate: u32) -> Result<Self, ChordError> {
        validate_sample_rate(sample_rate)?;

        let maximum_wire = wire_len(protocol::MAX_PACKET_LEN);
        let maximum_chords = ceil_div(maximum_wire, 3)
            .saturating_add(START_MARKER_CHORDS)
            .saturating_add(END_MARKERS.len());

        Ok(Self {
            sample_rate,
            samples: Vec::new(),
            locked: None,
            last_search_len: 0,
            search_interval: (sample_rate as usize / 2).max(1),
            search_limit: sample_rate as usize * SEARCH_SECONDS,
            recording_limit: profile_sample_offset(
                maximum_chords.saturating_add(2),
                sample_rate,
                ChordProfile::Robust,
            )
            .saturating_add(
                comb_marker_sample_count(sample_rate).saturating_mul(2),
            ),
        })
    }

    pub fn push(&mut self, chunk: &[i16]) -> Result<LiveStatus, ChordError> {
        self.samples.extend_from_slice(chunk);

        if self.locked.is_some() && self.samples.len() > self.recording_limit {
            return Err(ChordError::RecordingTooLong);
        }

        if self.locked.is_none() {
            self.trim_search_buffer();

            let minimum = comb_marker_sample_count(self.sample_rate)
                .saturating_add(profile_sample_offset(
                    START_MARKER_CHORDS,
                    self.sample_rate,
                    ChordProfile::Robust,
                ));
            let search_due = self.samples.len() >= minimum
                && (self.last_search_len == 0
                    || self.samples.len().saturating_sub(self.last_search_len)
                        >= self.search_interval);

            if search_due {
                self.last_search_len = self.samples.len();
                self.locked = find_start(&self.samples, self.sample_rate);
            }
        }

        let Some((
            start_sample,
            confidence,
            frequency_offset_hz,
            profile,
        )) = self.locked
        else {
            return Ok(LiveStatus::Listening {
                buffered_ms: self.buffered_ms(),
            });
        };

        let nominal_step = nominal_frame_step(self.sample_rate, profile);
        let data_origin = start_sample.saturating_add(
            timed_sample_offset(START_MARKER_CHORDS, nominal_step),
        );
        let header_chords = ceil_div(RS_BLOCK_BYTES, 3);
        let header_end = data_origin.saturating_add(
            timed_sample_offset(header_chords, nominal_step),
        );

        if self.samples.len() < header_end {
            return Ok(self.synchronized(
                data_origin,
                header_chords,
                confidence,
            ));
        }

        let Some((header_wire, header_confidence)) = decode_bytes(
            &self.samples,
            data_origin,
            RS_BLOCK_BYTES,
            self.sample_rate,
            frequency_offset_hz,
            nominal_step,
            profile,
        ) else {
            return Ok(self.reject_lock("chord-header"));
        };

        let (header_data, header_corrections) =
            match decode_rs_block(&header_wire, &header_confidence) {
                Ok(value) => value,
                Err(_) => return Ok(self.reject_lock("chord-header")),
            };

        let mut partial =
            Vec::with_capacity(protocol::PREFIX_LEN + protocol::HEADER_LEN);
        partial.extend_from_slice(&protocol::PREAMBLE);
        partial.extend_from_slice(&protocol::SYNC);
        partial.extend_from_slice(&header_data[..protocol::HEADER_LEN]);

        let packet_len = match protocol::packet_len_from_header(&partial) {
            Ok(length) => length,
            Err(_) => return Ok(self.reject_lock("chord-header")),
        };
        let body_len = packet_len
            .saturating_sub(protocol::PREFIX_LEN + protocol::HEADER_LEN);
        let body_blocks = ceil_div(body_len, RS_DATA_BYTES);
        let wire_bytes = RS_BLOCK_BYTES
            .saturating_add(body_blocks.saturating_mul(RS_BLOCK_BYTES));
        let chord_count = ceil_div(wire_bytes, 3);
        let fade_samples = scaled_reference_samples(
            profile.fade_samples(),
            self.sample_rate,
        );
        let span_chords = START_MARKER_CHORDS
            .saturating_add(chord_count)
            .saturating_add(END_MARKERS.len());
        let expected_end_origin = start_sample
            .saturating_add(timed_sample_offset(
                span_chords,
                nominal_step,
            ))
            .saturating_add(fade_samples);
        let search_margin = timed_sample_offset(
            END_SEARCH_MARGIN_FRAMES,
            nominal_step,
        );
        let comb_samples = comb_marker_sample_count(self.sample_rate);
        let earliest_end = expected_end_origin.saturating_sub(search_margin);
        let expected_chords = chord_count
            .saturating_add(END_MARKERS.len())
            .saturating_add(ceil_div(
                COMB_MARKER_SAMPLES,
                profile.frame_samples(),
            ));

        if self.samples.len()
            < earliest_end.saturating_add(comb_samples)
        {
            return Ok(self.synchronized(
                data_origin,
                expected_chords,
                confidence,
            ));
        }

        let end_detection = find_end_comb(
            &self.samples,
            expected_end_origin,
            search_margin,
            self.sample_rate,
            frequency_offset_hz,
        );
        let search_complete = self.samples.len()
            >= expected_end_origin
                .saturating_add(search_margin)
                .saturating_add(comb_samples);

        if end_detection.is_none() && !search_complete {
            return Ok(self.synchronized(
                data_origin,
                expected_chords,
                confidence,
            ));
        }

        let mut frame_step = nominal_step;
        let mut timing_drift_ppm = 0.0;
        let mut end_marker_verified = false;
        let mut end_confidence = None;

        if let Some((end_origin, marker_confidence)) = end_detection {
            let timed_span = end_origin
                .saturating_sub(start_sample)
                .saturating_sub(fade_samples);
            let candidate_step =
                timed_span as f64 / span_chords.max(1) as f64;
            let candidate_drift = timing_drift_ppm_for(
                candidate_step,
                self.sample_rate,
                profile,
            );

            end_marker_verified = true;
            end_confidence = Some(marker_confidence);

            if candidate_drift.abs() <= MAX_TIMING_DRIFT_PPM {
                frame_step = candidate_step;
                timing_drift_ppm = candidate_drift;
            }
        }

        let timed_data_origin = start_sample.saturating_add(
            timed_sample_offset(START_MARKER_CHORDS, frame_step),
        );
        let Some((wire, wire_confidence)) = decode_bytes(
            &self.samples,
            timed_data_origin,
            wire_bytes,
            self.sample_rate,
            frequency_offset_hz,
            frame_step,
            profile,
        ) else {
            return Ok(self.reject_lock("chord-data"));
        };

        let (decoded_header, mut corrected_bytes) =
            match decode_rs_block(
                &wire[..RS_BLOCK_BYTES],
                &wire_confidence[..RS_BLOCK_BYTES],
            ) {
                Ok(value) => value,
                Err(_) => return Ok(self.reject_lock("chord-header")),
            };
        corrected_bytes = corrected_bytes.max(header_corrections);

        let mut body = Vec::with_capacity(body_blocks * RS_DATA_BYTES);
        let mut cursor = RS_BLOCK_BYTES;

        for _ in 0..body_blocks {
            let end = cursor + RS_BLOCK_BYTES;
            let decoded = decode_rs_block(
                &wire[cursor..end],
                &wire_confidence[cursor..end],
            );
            let (block, corrections) = match decoded {
                Ok(value) => value,
                Err(_) => return Ok(self.reject_lock("chord-fec")),
            };

            corrected_bytes = corrected_bytes.saturating_add(corrections);
            body.extend_from_slice(&block);
            cursor = end;
        }

        body.truncate(body_len);

        let mut packet = Vec::with_capacity(packet_len);
        packet.extend_from_slice(&protocol::PREAMBLE);
        packet.extend_from_slice(&protocol::SYNC);
        packet.extend_from_slice(&decoded_header[..protocol::HEADER_LEN]);
        packet.extend_from_slice(&body);

        let data_confidence = if wire_confidence.is_empty() {
            confidence
        } else {
            wire_confidence.iter().sum::<f64>()
                / wire_confidence.len() as f64
        };
        let mut frame_confidence = confidence.min(data_confidence);

        if let Some(marker_confidence) = end_confidence {
            frame_confidence = frame_confidence.min(marker_confidence);
        }

        match protocol::decode(&packet) {
            Ok(frame) => Ok(LiveStatus::Frame(Demodulated {
                frame,
                start_sample,
                confidence: frame_confidence.clamp(0.0, 1.0) as f32,
                corrected_codewords: corrected_bytes,
                frequency_offset_hz: frequency_offset_hz as f32,
                timing_drift_ppm: timing_drift_ppm as f32,
                end_marker_verified,
                speed_profile: profile.code(),
            })),
            Err(_) => Ok(self.reject_lock("chord-crc")),
        }
    }

    fn synchronized(
        &self,
        data_origin: usize,
        expected_chords: usize,
        confidence: f64,
    ) -> LiveStatus {
        let received = self.samples.len().saturating_sub(data_origin);
        let profile = self.locked
            .map(|(_, _, _, profile)| profile)
            .unwrap_or(ChordProfile::Normal);
        let expected = profile_sample_offset(
            expected_chords,
            self.sample_rate,
            profile,
        );
        let progress = received as f64 / expected.max(1) as f64;

        LiveStatus::Synchronized {
            confidence: confidence as f32,
            progress: progress.clamp(0.0, 1.0) as f32,
        }
    }

    fn reject_lock(&mut self, reason: &'static str) -> LiveStatus {
        let speed_profile = self.locked
            .map(|(_, _, _, profile)| profile.code())
            .unwrap_or(0);
        let discard = self
            .locked
            .map(|(start, _, _, profile)| {
                start.saturating_add(profile_sample_offset(
                    1,
                    self.sample_rate,
                    profile,
                ))
            })
            .unwrap_or(0)
            .min(self.samples.len());

        if discard != 0 {
            self.samples.drain(..discard);
        }

        self.locked = None;
        self.last_search_len = 0;

        LiveStatus::Rejected {
            reason,
            buffered_ms: self.buffered_ms(),
            speed_profile,
        }
    }

    fn buffered_ms(&self) -> u64 {
        self.samples.len() as u64 * 1_000 / self.sample_rate as u64
    }

    fn trim_search_buffer(&mut self) {
        if self.samples.len() <= self.search_limit {
            return;
        }

        let discard = self.samples.len() - self.search_limit;
        self.samples.drain(..discard);
        self.last_search_len = self.last_search_len.saturating_sub(discard);
    }
}

pub const MAX_STREAM_CODE_BLOCKS: usize = 9;

#[derive(Debug)]
pub enum CodeBlockEvent {
    Accepted {
        index: usize,
        data: [u8; RS_DATA_BYTES],
        corrected_bytes: usize,
        confidence: f32,
    },
    Rejected {
        index: usize,
    },
}

#[derive(Debug)]
pub enum CodeBlockStatus {
    Listening {
        buffered_ms: u64,
    },
    Synchronized {
        profile: ChordProfile,
        confidence: f32,
        progress: f32,
    },
    Events {
        profile: ChordProfile,
        events: Vec<CodeBlockEvent>,
        burst_complete: bool,
    },
}

#[derive(Debug)]
pub struct CodeBlockDecoder {
    sample_rate: u32,
    samples: Vec<i16>,
    locked: Option<(usize, f64, f64, ChordProfile)>,
    next_block: usize,
    expected_blocks: Option<usize>,
    header_rejected: bool,
    last_search_len: usize,
    search_interval: usize,
    search_limit: usize,
    recording_limit: usize,
}

impl CodeBlockDecoder {
    /// True after the streaming start detector accepted a marker sequence.
    /// Header and RS block acceptance are reported separately through push. Simulation uses this distinction to separate acquisition loss from a header decoding failure after acquisition.
    pub fn has_lock(&self) -> bool {
        self.locked.is_some()
    }

    pub fn new(sample_rate: u32) -> Result<Self, ChordError> {
        validate_sample_rate(sample_rate)?;

        Ok(Self {
            sample_rate,
            samples: Vec::new(),
            locked: None,
            next_block: 0,
            expected_blocks: None,
            header_rejected: false,
            last_search_len: 0,
            search_interval: (sample_rate as usize / 4).max(1),
            search_limit: sample_rate as usize * SEARCH_SECONDS,
            recording_limit: sample_rate as usize * 30,
        })
    }

    pub fn push(
        &mut self,
        chunk: &[i16],
    ) -> Result<CodeBlockStatus, ChordError> {
        self.samples.extend_from_slice(chunk);

        if self.locked.is_some()
            && self.samples.len() > self.recording_limit
        {
            return Err(ChordError::RecordingTooLong);
        }

        if self.locked.is_none() {
            self.trim_search_buffer();

            let minimum = comb_marker_sample_count(self.sample_rate)
                .saturating_add(profile_sample_offset(
                    START_MARKER_CHORDS,
                    self.sample_rate,
                    ChordProfile::Robust,
                ));
            let search_due = self.samples.len() >= minimum
                && (self.last_search_len == 0
                    || self.samples.len()
                        .saturating_sub(self.last_search_len)
                        >= self.search_interval);

            if search_due {
                self.last_search_len = self.samples.len();
                self.locked = find_start(
                    &self.samples,
                    self.sample_rate,
                );
            }
        }

        let Some((
            start_sample,
            confidence,
            frequency_offset_hz,
            profile,
        )) = self.locked
        else {
            return Ok(CodeBlockStatus::Listening {
                buffered_ms: self.buffered_ms(),
            });
        };

        let frame_step = nominal_frame_step(self.sample_rate, profile);
        let data_origin = start_sample.saturating_add(
            timed_sample_offset(START_MARKER_CHORDS, frame_step),
        );
        let available_chords = self.samples.len()
            .saturating_sub(data_origin) as f64
            / frame_step;
        let available_chords = available_chords.floor() as usize;
        let mut available_blocks = 0;

        while available_blocks < MAX_STREAM_CODE_BLOCKS {
            let next = available_blocks + 1;
            let needed_chords = ceil_div(
                next.saturating_mul(RS_BLOCK_BYTES),
                3,
            );

            if needed_chords > available_chords {
                break;
            }
            available_blocks = next;
        }

        if let Some(expected) = self.expected_blocks {
            available_blocks = available_blocks.min(expected);
        }

        let mut events = Vec::new();

        while self.next_block < available_blocks {
            let block_index = self.next_block;
            let wire_len = (block_index + 1)
                .saturating_mul(RS_BLOCK_BYTES);
            let Some((wire, wire_confidence)) = decode_bytes(
                &self.samples,
                data_origin,
                wire_len,
                self.sample_rate,
                frequency_offset_hz,
                frame_step,
                profile,
            ) else {
                break;
            };

            let start = block_index * RS_BLOCK_BYTES;
            let end = start + RS_BLOCK_BYTES;
            // Stream records carry CRC-16 over their first twenty-two bytes. It selects among correction candidates, including erasure hypotheses that parity alone cannot reject. The packet decoder keeps decode_rs_block: its blocks have no check of their own.
            let decoded = crate::rs_fec::decode_rs_block_validated(
                &wire[start..end],
                &wire_confidence[start..end],
                &mut |data| stream_code_block_crc_valid(data)
                    && (block_index != 0 || (data[1] as usize) < MAX_STREAM_CODE_BLOCKS),
            );

            match decoded {
                Ok((data, corrected_bytes)) => {
                    let confidence = wire_confidence[start..end]
                        .iter()
                        .sum::<f64>()
                        / RS_BLOCK_BYTES as f64;

                    if block_index == 0 {
                        let following = data[1] as usize;

                        if following >= MAX_STREAM_CODE_BLOCKS
                            || !stream_code_block_crc_valid(&data)
                        {
                            self.header_rejected = true;
                            self.next_block += 1;
                            break;
                        }

                        self.expected_blocks = Some(1 + following);
                    }

                    events.push(CodeBlockEvent::Accepted {
                        index: block_index,
                        data,
                        corrected_bytes,
                        confidence: confidence as f32,
                    });
                }
                Err(_) => {
                    if block_index == 0 {
                        self.header_rejected = true;
                        self.next_block += 1;
                        break;
                    }

                    events.push(CodeBlockEvent::Rejected {
                        index: block_index,
                    });
                }
            }

            self.next_block += 1;

            if self.expected_blocks
                .is_some_and(|expected| self.next_block >= expected)
            {
                break;
            }
        }

        if self.header_rejected {
            let (burst_complete, progress) = unknown_stream_burst_state(
                &self.samples,
                start_sample,
                self.sample_rate,
                profile,
                frequency_offset_hz,
            );

            if burst_complete {
                return Ok(CodeBlockStatus::Events {
                    profile,
                    events: vec![CodeBlockEvent::Rejected { index: 0 }],
                    burst_complete: true,
                });
            }

            return Ok(CodeBlockStatus::Synchronized {
                profile,
                confidence: confidence as f32,
                progress,
            });
        }

        let burst_complete = self.expected_blocks
            .is_some_and(|expected| self.next_block >= expected);

        if !events.is_empty() {
            return Ok(CodeBlockStatus::Events {
                profile,
                events,
                burst_complete,
            });
        }

        let expected = self.expected_blocks.unwrap_or(1).max(1);
        let progress = available_blocks as f64 / expected as f64;

        Ok(CodeBlockStatus::Synchronized {
            profile,
            confidence: confidence as f32,
            progress: progress.clamp(0.0, 1.0) as f32,
        })
    }

    fn buffered_ms(&self) -> u64 {
        self.samples.len() as u64 * 1_000 / self.sample_rate as u64
    }

    fn trim_search_buffer(&mut self) {
        if self.samples.len() <= self.search_limit {
            return;
        }

        let discard = self.samples.len() - self.search_limit;
        self.samples.drain(..discard);
        self.last_search_len =
            self.last_search_len.saturating_sub(discard);
    }
}

fn stream_code_block_crc_valid(
    data: &[u8; RS_DATA_BYTES],
) -> bool {
    let body_len = RS_DATA_BYTES - 2;
    let transmitted = u16::from_le_bytes([
        data[body_len],
        data[body_len + 1],
    ]);
    protocol::crc16(&data[..body_len]) == transmitted
}

fn unknown_stream_burst_state(
    samples: &[i16],
    start_sample: usize,
    sample_rate: u32,
    profile: ChordProfile,
    frequency_offset_hz: f64,
) -> (bool, f32) {
    let frame_step = nominal_frame_step(sample_rate, profile);
    let fade_samples = scaled_reference_samples(
        profile.fade_samples(),
        sample_rate,
    );
    let minimum_data_chords = ceil_div(RS_BLOCK_BYTES, 3);
    let maximum_data_chords = ceil_div(
        MAX_STREAM_CODE_BLOCKS * RS_BLOCK_BYTES,
        3,
    );
    let minimum_end = start_sample
        .saturating_add(timed_sample_offset(
            START_MARKER_CHORDS
                + minimum_data_chords
                + END_MARKERS.len(),
            frame_step,
        ))
        .saturating_add(fade_samples);
    let maximum_end = start_sample
        .saturating_add(timed_sample_offset(
            START_MARKER_CHORDS
                + maximum_data_chords
                + END_MARKERS.len(),
            frame_step,
        ))
        .saturating_add(fade_samples);
    let comb_samples = comb_marker_sample_count(sample_rate);

    if samples.len() >= minimum_end.saturating_add(comb_samples) {
        let expected = minimum_end
            .saturating_add(maximum_end)
            / 2;
        let margin = maximum_end
            .saturating_sub(minimum_end)
            / 2
            + timed_sample_offset(2, frame_step);

        if find_end_comb(
            samples,
            expected,
            margin,
            sample_rate,
            frequency_offset_hz,
        )
        .is_some()
        {
            return (true, 1.0);
        }
    }

    let deadline = maximum_end.saturating_add(comb_samples);
    if samples.len() >= deadline {
        return (true, 1.0);
    }

    let elapsed = samples.len().saturating_sub(start_sample);
    let total = deadline.saturating_sub(start_sample).max(1);
    (false, (elapsed as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

#[derive(Clone, Debug)]
pub struct BinTelemetry {
    pub index: usize,
    pub frequency_hz: f64,
    pub expected: usize,
    pub correct: usize,
    pub false_hits: usize,
    pub mean_margin_db: f64,
    pub minimum_margin_db: f64,
    pub suppressed: bool,
}

#[derive(Clone, Debug)]
pub struct ChordTelemetry {
    pub index: usize,
    pub expected: [u8; GROUPS],
    pub selected: [u8; GROUPS],
    pub levels: [u8; GROUPS * VALUES],
}

#[derive(Clone, Debug)]
pub struct SpectrumTelemetry {
    pub synchronized: bool,
    pub frequency_offset_hz: f64,
    pub timing_drift_ppm: f64,
    pub bins: Vec<BinTelemetry>,
    pub chords: Vec<ChordTelemetry>,
}

pub fn diagnose_code_blocks(
    samples: &[i16],
    blocks: &[[u8; RS_DATA_BYTES]],
    sample_rate: u32,
    requested_profile: ChordProfile,
) -> Result<SpectrumTelemetry, ChordError> {
    validate_sample_rate(sample_rate)?;

    let mut wire = Vec::with_capacity(
        blocks.len().saturating_mul(RS_BLOCK_BYTES),
    );

    for block in blocks {
        wire.extend_from_slice(&encode_rs_block(block)?);
    }

    let expected_chords = bytes_to_chords(&wire);
    let lock = find_start(samples, sample_rate);
    let synchronized = lock.is_some();
    let fallback_start = sample_rate as usize
        * GUARD_MS as usize
        / 1_000
        + comb_marker_sample_count(sample_rate);
    let (
        start_sample,
        frequency_offset_hz,
        profile,
    ) = match lock {
        Some((start, _, offset, profile)) => {
            (start, offset, profile)
        }
        None => (fallback_start, 0.0, requested_profile),
    };

    let nominal_step = nominal_frame_step(sample_rate, profile);
    let fade_samples = scaled_reference_samples(
        profile.fade_samples(),
        sample_rate,
    );
    let span_chords = START_MARKER_CHORDS
        .saturating_add(expected_chords.len())
        .saturating_add(END_MARKERS.len());
    let expected_end = start_sample
        .saturating_add(timed_sample_offset(
            span_chords,
            nominal_step,
        ))
        .saturating_add(fade_samples);
    let search_margin = timed_sample_offset(
        END_SEARCH_MARGIN_FRAMES,
        nominal_step,
    );
    let mut frame_step = nominal_step;
    let mut timing_drift_ppm = 0.0;

    if let Some((end_origin, _)) = find_end_comb(
        samples,
        expected_end,
        search_margin,
        sample_rate,
        frequency_offset_hz,
    ) {
        let timed_span = end_origin
            .saturating_sub(start_sample)
            .saturating_sub(fade_samples);
        let candidate_step =
            timed_span as f64 / span_chords.max(1) as f64;
        let candidate_drift = timing_drift_ppm_for(
            candidate_step,
            sample_rate,
            profile,
        );

        if candidate_drift.abs() <= MAX_TIMING_DRIFT_PPM {
            frame_step = candidate_step;
            timing_drift_ppm = candidate_drift;
        }
    }

    let data_origin = start_sample.saturating_add(
        timed_sample_offset(START_MARKER_CHORDS, frame_step),
    );
    let suppressed_bins = detect_persistent_bins(
        samples,
        data_origin,
        expected_chords.len(),
        sample_rate,
        frequency_offset_hz,
        frame_step,
        profile,
    );
    let mut bins: Vec<BinTelemetry> = (0..GROUPS * VALUES)
        .map(|index| BinTelemetry {
            index,
            frequency_hz: frequency_hz(index),
            expected: 0,
            correct: 0,
            false_hits: 0,
            mean_margin_db: 0.0,
            minimum_margin_db: f64::INFINITY,
            suppressed: suppressed_bins[index / VALUES]
                == (index % VALUES) as u8,
        })
        .collect();
    let mut chords = Vec::with_capacity(expected_chords.len());

    for (chord_index, expected) in expected_chords.iter().enumerate() {
        let mut selected = [u8::MAX; GROUPS];
        let mut levels = [0_u8; GROUPS * VALUES];
        let window = timed_analysis_window(
            samples,
            data_origin,
            chord_index,
            sample_rate,
            frame_step,
            0,
            profile,
        );

        for group in 0..GROUPS {
            let expected_value = expected[group] as usize;
            let expected_bin = group * VALUES + expected_value;
            bins[expected_bin].expected += 1;

            let Some(window) = window else {
                bins[expected_bin].minimum_margin_db =
                    bins[expected_bin].minimum_margin_db.min(-60.0);
                continue;
            };

            let mut powers = [0.0_f64; VALUES];
            let mut best_value = 0;
            let mut best_power = -1.0_f64;

            for value in 0..VALUES {
                let power = frequency_power_shifted(
                    window,
                    tone_hz(group, value),
                    sample_rate,
                    frequency_offset_hz,
                );
                powers[value] = power;

                if suppressed_bins[group] as usize != value
                    && power > best_power
                {
                    best_power = power;
                    best_value = value;
                }
            }

            selected[group] = best_value as u8;
            let normalization = best_power.max(0.0) + 1.0;

            for value in 0..VALUES {
                let ratio = (powers[value] + 1.0) / normalization;
                let db = (10.0 * ratio.log10()).clamp(-42.0, 0.0);
                let level = ((db + 42.0) / 42.0 * 255.0).round();
                levels[group * VALUES + value] = level as u8;
            }

            let expected_power = powers[expected_value];
            let alternative_power = powers.iter()
                .enumerate()
                .filter(|(value, _)| *value != expected_value)
                .map(|(_, power)| *power)
                .fold(0.0_f64, f64::max);
            let margin_db = 10.0
                * ((expected_power + 1.0)
                    / (alternative_power + 1.0))
                    .log10();

            bins[expected_bin].mean_margin_db += margin_db;
            bins[expected_bin].minimum_margin_db = bins[expected_bin]
                .minimum_margin_db
                .min(margin_db);

            if best_value == expected_value {
                bins[expected_bin].correct += 1;
            } else {
                bins[group * VALUES + best_value].false_hits += 1;
            }
        }

        chords.push(ChordTelemetry {
            index: chord_index,
            expected: *expected,
            selected,
            levels,
        });
    }

    for bin in &mut bins {
        if bin.expected == 0 {
            bin.minimum_margin_db = 0.0;
        } else {
            bin.mean_margin_db /= bin.expected as f64;

            if !bin.minimum_margin_db.is_finite() {
                bin.minimum_margin_db = -60.0;
            }
        }
    }

    Ok(SpectrumTelemetry {
        synchronized,
        frequency_offset_hz,
        timing_drift_ppm,
        bins,
        chords,
    })
}

pub fn modulate_code_blocks(
    blocks: &[[u8; RS_DATA_BYTES]],
    profile: ChordProfile,
) -> Result<Vec<i16>, ChordError> {
    if blocks.is_empty() || blocks.len() > MAX_STREAM_CODE_BLOCKS {
        return Err(ChordError::OutputTooLarge);
    }

    let mut wire = Vec::with_capacity(
        blocks.len().saturating_mul(RS_BLOCK_BYTES),
    );

    for block in blocks {
        wire.extend_from_slice(&encode_rs_block(block)?);
    }

    let mut chords = Vec::with_capacity(
        START_MARKER_CHORDS
            + ceil_div(wire.len(), 3)
            + END_MARKERS.len(),
    );
    chords.extend_from_slice(profile.start_markers());
    chords.extend(bytes_to_chords(&wire));
    chords.extend_from_slice(&END_MARKERS);

    synthesize(&chords, profile)
}

pub fn modulate(
    packet: &[u8],
    profile: ChordProfile,
) -> Result<Vec<i16>, ChordError> {
    if packet.len() < protocol::MIN_PACKET_LEN {
        return Err(ChordError::Frame(protocol::CodecError::Truncated {
            needed: protocol::MIN_PACKET_LEN,
            actual: packet.len(),
        }));
    }

    let wire = encode_wire(packet)?;
    let mut chords = Vec::with_capacity(
        START_MARKER_CHORDS
            + ceil_div(wire.len(), 3)
            + END_MARKERS.len(),
    );

    chords.extend_from_slice(profile.start_markers());
    chords.extend(bytes_to_chords(&wire));
    chords.extend_from_slice(&END_MARKERS);

    synthesize(&chords, profile)
}

pub fn demodulate(samples: &[i16]) -> Result<Demodulated, ChordError> {
    let mut decoder = LiveDecoder::new(SAMPLE_RATE)?;

    match decoder.push(samples)? {
        LiveStatus::Frame(frame) => Ok(frame),
        _ => Err(ChordError::NoFrame),
    }
}

fn encode_wire(packet: &[u8]) -> Result<Vec<u8>, ChordError> {
    let header_start = protocol::PREFIX_LEN;
    let body_start = header_start + protocol::HEADER_LEN;
    if packet.len() < body_start + protocol::CRC_LEN {
        return Err(ChordError::Frame(protocol::CodecError::Truncated {
            needed: body_start + protocol::CRC_LEN,
            actual: packet.len(),
        }));
    }

    let mut header = [0_u8; RS_DATA_BYTES];
    header[..protocol::HEADER_LEN]
        .copy_from_slice(&packet[header_start..body_start]);

    let body = &packet[body_start..];
    let mut wire = Vec::with_capacity(
        RS_BLOCK_BYTES
            + ceil_div(body.len(), RS_DATA_BYTES) * RS_BLOCK_BYTES,
    );

    wire.extend_from_slice(&encode_rs_block(&header)?);

    for part in body.chunks(RS_DATA_BYTES) {
        let mut block = [0_u8; RS_DATA_BYTES];
        block[..part.len()].copy_from_slice(part);
        wire.extend_from_slice(&encode_rs_block(&block)?);
    }

    Ok(wire)
}

fn wire_len(packet_len: usize) -> usize {
    let body_len = packet_len
        .saturating_sub(protocol::PREFIX_LEN + protocol::HEADER_LEN);

    RS_BLOCK_BYTES
        .saturating_add(
            ceil_div(body_len, RS_DATA_BYTES)
                .saturating_mul(RS_BLOCK_BYTES),
        )
}

fn bytes_to_chords(bytes: &[u8]) -> Vec<[u8; GROUPS]> {
    let mut chords = Vec::with_capacity(ceil_div(bytes.len(), 3));

    for (chord_index, chunk) in bytes.chunks(3).enumerate() {
        let mut data = [0_u8; 3];

        for (index, byte) in chunk.iter().enumerate() {
            let wire_index = chord_index * 3 + index;
            data[index] = *byte ^ whitening_byte(wire_index);
        }

        chords.push([
            data[0] >> 4,
            data[0] & 0x0f,
            data[1] >> 4,
            data[1] & 0x0f,
            data[2] >> 4,
            data[2] & 0x0f,
        ]);
    }

    chords
}

fn synthesize(
    chords: &[[u8; GROUPS]],
    profile: ChordProfile,
) -> Result<Vec<i16>, ChordError> {
    let guard_samples = (SAMPLE_RATE as usize)
        .checked_mul(GUARD_MS as usize)
        .ok_or(ChordError::OutputTooLarge)?
        / 1_000;
    let chord_samples = chords
        .len()
        .checked_mul(profile.frame_samples())
        .and_then(|value| value.checked_add(profile.fade_samples()))
        .ok_or(ChordError::OutputTooLarge)?;
    let marker_samples = COMB_MARKER_SAMPLES
        .checked_mul(2)
        .ok_or(ChordError::OutputTooLarge)?;
    let active_samples = chord_samples
        .checked_add(marker_samples)
        .ok_or(ChordError::OutputTooLarge)?;
    let total_samples = active_samples
        .checked_add(guard_samples.saturating_mul(2))
        .ok_or(ChordError::OutputTooLarge)?;

    let mut output = Vec::with_capacity(total_samples);
    output.resize(guard_samples, 0);

    let mut phases = [0.0_f64; GROUPS * VALUES];
    let mut steps = [0.0_f64; GROUPS * VALUES];

    for (index, step) in steps.iter_mut().enumerate() {
        *step = 2.0 * PI * frequency_hz(index) / SAMPLE_RATE as f64;
    }

    let scale = 0.72 * i16::MAX as f64 / 6.5;
    render_comb_marker(
        &mut output,
        &START_COMB_BINS,
        &mut phases,
        &steps,
    );

    let mut previous: Option<[u8; GROUPS]> = None;

    for chord in chords {
        for sample_index in 0..profile.frame_samples() {
            let mut weights = [0.0_f64; GROUPS * VALUES];

            if sample_index < profile.fade_samples() {
                let ratio =
                    (sample_index + 1) as f64 / profile.fade_samples() as f64;
                let current_mix = 0.5 - 0.5 * (PI * ratio).cos();
                let previous_mix = 1.0 - current_mix;

                if let Some(old) = previous {
                    add_weights(&mut weights, &old, previous_mix);
                }
                add_weights(&mut weights, chord, current_mix);
            } else {
                add_weights(&mut weights, chord, 1.0);
            }

            output.push(render_sample(
                &weights,
                &mut phases,
                &steps,
                scale,
            ));
        }

        previous = Some(*chord);
    }

    if let Some(last) = previous {
        for sample_index in 0..profile.fade_samples() {
            let ratio =
                (sample_index + 1) as f64 / profile.fade_samples() as f64;
            let mix = 0.5 + 0.5 * (PI * ratio).cos();
            let mut weights = [0.0_f64; GROUPS * VALUES];
            add_weights(&mut weights, &last, mix);

            output.push(render_sample(
                &weights,
                &mut phases,
                &steps,
                scale,
            ));
        }
    }

    render_comb_marker(
        &mut output,
        &END_COMB_BINS,
        &mut phases,
        &steps,
    );

    output.resize(output.len() + guard_samples, 0);
    Ok(output)
}

fn render_comb_marker(
    output: &mut Vec<i16>,
    bins: &[usize; COMB_MARKER_TONES],
    phases: &mut [f64; GROUPS * VALUES],
    steps: &[f64; GROUPS * VALUES],
) {
    let mut weights = [0.0_f64; GROUPS * VALUES];
    for bin in bins {
        weights[*bin] = 1.0;
    }

    let fade = COMB_MARKER_FADE_SAMPLES
        .min(COMB_MARKER_SAMPLES / 2)
        .max(1);
    let scale = 0.58 * i16::MAX as f64 / 12.0;

    for sample_index in 0..COMB_MARKER_SAMPLES {
        let edge = (sample_index + 1)
            .min(COMB_MARKER_SAMPLES - sample_index);
        let envelope = if edge >= fade {
            1.0
        } else {
            let ratio = edge as f64 / fade as f64;
            0.5 - 0.5 * (PI * ratio).cos()
        };

        output.push(render_sample(
            &weights,
            phases,
            steps,
            scale * envelope,
        ));
    }
}

fn add_weights(
    weights: &mut [f64; GROUPS * VALUES],
    chord: &[u8; GROUPS],
    scale: f64,
) {
    for (group, value) in chord.iter().enumerate() {
        weights[group * VALUES + *value as usize] += scale;
    }
}

fn render_sample(
    weights: &[f64; GROUPS * VALUES],
    phases: &mut [f64; GROUPS * VALUES],
    steps: &[f64; GROUPS * VALUES],
    scale: f64,
) -> i16 {
    let mut value = 0.0;

    for index in 0..weights.len() {
        if weights[index] == 0.0 {
            continue;
        }

        value += weights[index] * phases[index].sin();
        phases[index] += steps[index];

        if phases[index] >= 2.0 * PI {
            phases[index] %= 2.0 * PI;
        }
    }

    (value * scale)
        .round()
        .clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

fn find_start(
    samples: &[i16],
    sample_rate: u32,
) -> Option<(usize, f64, f64, ChordProfile)> {
    let comb_samples = comb_marker_sample_count(sample_rate);
    let internal_samples = profile_sample_offset(
        START_MARKER_CHORDS,
        sample_rate,
        ChordProfile::Robust,
    );
    let required = comb_samples.saturating_add(internal_samples);

    if samples.len() < required {
        return None;
    }

    let analysis_samples =
        scaled_reference_samples(ANALYSIS_SAMPLES, sample_rate).max(1);
    let maximum_origin = samples.len() - required;
    let mut best: Option<(usize, f64, usize)> = None;

    for origin in (0..=maximum_origin).step_by(analysis_samples) {
        let Some((score, errors)) =
            comb_marker_score(samples, origin, sample_rate)
        else {
            continue;
        };

        let replace = best.map_or(true, |(_, old_score, old_errors)| {
            errors < old_errors || errors == old_errors && score > old_score
        });

        if replace {
            best = Some((origin, score, errors));
        }
    }

    let (comb_origin, comb_score, _) = best?;
    let frequency_offset_hz = estimate_comb_frequency_offset(
        samples,
        comb_origin,
        sample_rate,
        &START_COMB_BINS,
    )
    .unwrap_or(0.0);
    let expected_internal = comb_origin.saturating_add(comb_samples);
    let margin = analysis_samples.saturating_mul(3);
    let (internal_origin, internal_score, profile) =
        find_internal_marker(
            samples,
            expected_internal,
            margin,
            sample_rate,
            frequency_offset_hz,
        )?;

    Some((
        internal_origin,
        comb_score.min(internal_score).clamp(0.0, 1.0),
        frequency_offset_hz,
        profile,
    ))
}

fn find_internal_marker(
    samples: &[i16],
    expected: usize,
    margin: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
) -> Option<(usize, f64, ChordProfile)> {
    let mut selected: Option<(usize, f64, usize, ChordProfile)> = None;

    for profile in ChordProfile::ALL {
        let marker_samples = profile_sample_offset(
            START_MARKER_CHORDS,
            sample_rate,
            profile,
        );
        if samples.len() < marker_samples {
            continue;
        }

        let maximum_origin = samples.len() - marker_samples;
        let low = expected.saturating_sub(margin);
        let high = expected.saturating_add(margin).min(maximum_origin);
        if low > high {
            continue;
        }

        let frame = profile_sample_offset(1, sample_rate, profile);
        let coarse_step = (frame / 8).max(1);
        let mut coarse: Option<(usize, f64, usize)> = None;

        for origin in (low..=high).step_by(coarse_step) {
            let Some((score, errors)) = marker_score(
                samples,
                origin,
                sample_rate,
                profile,
                frequency_offset_hz,
            ) else {
                continue;
            };

            let replace = coarse.map_or(
                true,
                |(_, old_score, old_errors)| {
                    errors < old_errors
                        || errors == old_errors && score > old_score
                },
            );

            if replace {
                coarse = Some((origin, score, errors));
            }
        }

        let Some((coarse_origin, _, _)) = coarse else {
            continue;
        };
        let fine_low = coarse_origin.saturating_sub(coarse_step).max(low);
        let fine_high = coarse_origin
            .saturating_add(coarse_step)
            .min(high);
        let fine_step = (frame / 64).max(1);
        let mut refined: Option<(usize, f64, usize)> = None;

        for origin in (fine_low..=fine_high).step_by(fine_step) {
            let Some((score, errors)) = marker_score(
                samples,
                origin,
                sample_rate,
                profile,
                frequency_offset_hz,
            ) else {
                continue;
            };

            let replace = refined.map_or(
                true,
                |(_, old_score, old_errors)| {
                    errors < old_errors
                        || errors == old_errors && score > old_score
                },
            );

            if replace {
                refined = Some((origin, score, errors));
            }
        }

        let Some((origin, score, errors)) = refined else {
            continue;
        };
        if errors > MAX_MARKER_ERRORS || score < MIN_MARKER_SCORE {
            continue;
        }

        let replace = selected.map_or(
            true,
            |(_, old_score, old_errors, _)| {
                errors < old_errors
                    || errors == old_errors && score > old_score
            },
        );

        if replace {
            selected = Some((origin, score, errors, profile));
        }
    }

    selected.map(|(origin, score, _, profile)| {
        (origin, score, profile)
    })
}

fn comb_marker_score(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
) -> Option<(f64, usize)> {
    let analysis_samples =
        scaled_reference_samples(ANALYSIS_SAMPLES, sample_rate).max(1);
    let center_offset = scaled_reference_samples(
        COMB_PROBE_FRAMES[2] * ANALYSIS_SAMPLES,
        sample_rate,
    );
    let center_start = origin.saturating_add(center_offset);
    let center_end = center_start.saturating_add(analysis_samples);
    let center = samples.get(center_start..center_end)?;

    let (quick_score, quick_errors) =
        comb_window_score(center, sample_rate, false);
    if quick_score < COMB_MIN_QUICK_SCORE
        || quick_errors > COMB_MAX_QUICK_ERRORS
    {
        return None;
    }

    let mut score_sum = 0.0;
    let mut error_sum = 0;
    let mut accepted = 0;

    for probe in COMB_PROBE_FRAMES {
        let offset = scaled_reference_samples(
            probe * ANALYSIS_SAMPLES,
            sample_rate,
        );
        let start = origin.saturating_add(offset);
        let end = start.saturating_add(analysis_samples);
        let window = samples.get(start..end)?;
        let (score, errors) =
            comb_window_score(window, sample_rate, true);

        score_sum += score;
        error_sum += errors;

        if score >= COMB_MIN_PROBE_SCORE
            && errors <= COMB_MAX_PROBE_ERRORS
        {
            accepted += 1;
        }
    }

    if accepted < COMB_REQUIRED_PROBES {
        return None;
    }

    Some((
        score_sum / COMB_PROBE_FRAMES.len() as f64,
        error_sum,
    ))
}

fn comb_window_score(
    samples: &[i16],
    sample_rate: u32,
    tolerant: bool,
) -> (f64, usize) {
    let mut score = 0.0;
    let mut errors = 0;

    for pair in 0..COMB_MARKER_TONES {
        let low = pair * 2;
        let high = low + 1;
        let expected = if START_COMB_BINS.contains(&low) {
            low
        } else {
            high
        };
        let alternative = if expected == low { high } else { low };

        let measure = |bin| {
            let frequency = frequency_hz(bin);
            if tolerant {
                frequency_power_near(samples, frequency, sample_rate)
            } else {
                frequency_power(samples, frequency, sample_rate)
            }
        };

        let expected_power = measure(expected);
        let alternative_power = measure(alternative);
        let difference = expected_power - alternative_power;
        let certainty = difference.abs()
            / (expected_power + alternative_power + 1.0);

        if difference >= 0.0 {
            score += certainty;
        } else {
            score -= certainty;
            errors += 1;
        }
    }

    (score / COMB_MARKER_TONES as f64, errors)
}

fn estimate_comb_frequency_offset(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    bins: &[usize; COMB_MARKER_TONES],
) -> Option<f64> {
    let mut best: Option<(f64, f64, usize)> = None;

    for index in -12_i32..=12 {
        let offset = index as f64 * 3.0;
        let Some((score, errors)) = comb_pattern_score(
            samples,
            origin,
            sample_rate,
            bins,
            offset,
        ) else {
            continue;
        };

        let replace = best.map_or(true, |(_, old_score, old_errors)| {
            errors < old_errors
                || errors == old_errors && score > old_score
        });

        if replace {
            best = Some((offset, score, errors));
        }
    }

    best.map(|(offset, _, _)| offset)
}

fn find_end_comb(
    samples: &[i16],
    expected: usize,
    margin: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
) -> Option<(usize, f64)> {
    let marker_samples = comb_marker_sample_count(sample_rate);
    if samples.len() < marker_samples {
        return None;
    }

    let maximum_origin = samples.len() - marker_samples;
    let low = expected.saturating_sub(margin);
    let high = expected.saturating_add(margin).min(maximum_origin);

    if low > high {
        return None;
    }

    let analysis_samples =
        scaled_reference_samples(ANALYSIS_SAMPLES, sample_rate).max(1);
    let coarse_step = (analysis_samples / 2).max(1);
    let mut coarse: Option<(usize, f64, usize)> = None;

    for origin in (low..=high).step_by(coarse_step) {
        let Some((score, errors)) = comb_pattern_score(
            samples,
            origin,
            sample_rate,
            &END_COMB_BINS,
            frequency_offset_hz,
        ) else {
            continue;
        };

        let replace = coarse.map_or(
            true,
            |(old_origin, old_score, old_errors)| {
                errors < old_errors
                    || errors == old_errors
                        && (origin.abs_diff(expected)
                            < old_origin.abs_diff(expected)
                            || origin.abs_diff(expected)
                                == old_origin.abs_diff(expected)
                                && score > old_score)
            },
        );

        if replace {
            coarse = Some((origin, score, errors));
        }
    }

    let (coarse_origin, _, _) = coarse?;
    let fine_low = coarse_origin.saturating_sub(coarse_step).max(low);
    let fine_high = coarse_origin
        .saturating_add(coarse_step)
        .min(high);
    let fine_step = (analysis_samples / 16).max(1);
    let mut refined: Option<(usize, f64, usize)> = None;

    for origin in (fine_low..=fine_high).step_by(fine_step) {
        let Some((score, errors)) = comb_pattern_score(
            samples,
            origin,
            sample_rate,
            &END_COMB_BINS,
            frequency_offset_hz,
        ) else {
            continue;
        };

        let replace = refined.map_or(
            true,
            |(old_origin, old_score, old_errors)| {
                errors < old_errors
                    || errors == old_errors
                        && (origin.abs_diff(expected)
                            < old_origin.abs_diff(expected)
                            || origin.abs_diff(expected)
                                == old_origin.abs_diff(expected)
                                && score > old_score)
            },
        );

        if replace {
            refined = Some((origin, score, errors));
        }
    }

    refined.map(|(origin, score, _)| (origin, score))
}

fn comb_pattern_score(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    bins: &[usize; COMB_MARKER_TONES],
    frequency_offset_hz: f64,
) -> Option<(f64, usize)> {
    let analysis_samples =
        scaled_reference_samples(ANALYSIS_SAMPLES, sample_rate).max(1);
    let mut score_sum = 0.0;
    let mut error_sum = 0;
    let mut accepted = 0;

    for probe in COMB_PROBE_FRAMES {
        let offset = scaled_reference_samples(
            probe * ANALYSIS_SAMPLES,
            sample_rate,
        );
        let start = origin.saturating_add(offset);
        let end = start.saturating_add(analysis_samples);
        let window = samples.get(start..end)?;
        let (score, errors) = comb_pattern_window_score(
            window,
            sample_rate,
            bins,
            frequency_offset_hz,
        );

        score_sum += score;
        error_sum += errors;

        if score >= COMB_MIN_PROBE_SCORE
            && errors <= COMB_MAX_PROBE_ERRORS
        {
            accepted += 1;
        }
    }

    if accepted < COMB_REQUIRED_PROBES {
        return None;
    }

    Some((
        score_sum / COMB_PROBE_FRAMES.len() as f64,
        error_sum,
    ))
}

fn comb_pattern_window_score(
    samples: &[i16],
    sample_rate: u32,
    bins: &[usize; COMB_MARKER_TONES],
    frequency_offset_hz: f64,
) -> (f64, usize) {
    let mut score = 0.0;
    let mut errors = 0;

    for pair in 0..COMB_MARKER_TONES {
        let low = pair * 2;
        let high = low + 1;
        let expected = if bins.contains(&low) { low } else { high };
        let alternative = if expected == low { high } else { low };
        let expected_power = frequency_power_shifted(
            samples,
            frequency_hz(expected),
            sample_rate,
            frequency_offset_hz,
        );
        let alternative_power = frequency_power_shifted(
            samples,
            frequency_hz(alternative),
            sample_rate,
            frequency_offset_hz,
        );
        let difference = expected_power - alternative_power;
        let certainty = difference.abs()
            / (expected_power + alternative_power + 1.0);

        if difference >= 0.0 {
            score += certainty;
        } else {
            score -= certainty;
            errors += 1;
        }
    }

    (score / COMB_MARKER_TONES as f64, errors)
}

fn comb_marker_sample_count(sample_rate: u32) -> usize {
    scaled_reference_samples(COMB_MARKER_SAMPLES, sample_rate)
}

fn scaled_reference_samples(
    reference_samples: usize,
    sample_rate: u32,
) -> usize {
    let numerator = reference_samples as u64
        * sample_rate as u64
        + SAMPLE_RATE as u64 / 2;

    (numerator / SAMPLE_RATE as u64) as usize
}

fn marker_score(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    profile: ChordProfile,
    frequency_offset_hz: f64,
) -> Option<(f64, usize)> {
    let mut score = 0.0;
    let mut errors = 0;

    for (chord_index, marker) in
        profile.start_markers().iter().enumerate()
    {
        let window = analysis_window(
            samples,
            origin,
            chord_index,
            sample_rate,
            profile,
        )?;

        for (group, expected) in marker.iter().enumerate() {
            let mut expected_power = 0.0_f64;
            let mut alternative_power = 0.0_f64;

            for value in 0..VALUES {
                let power = frequency_power_shifted(
                    window,
                    tone_hz(group, value),
                    sample_rate,
                    frequency_offset_hz,
                );

                if value == *expected as usize {
                    expected_power = power;
                } else {
                    alternative_power = alternative_power.max(power);
                }
            }

            let difference = expected_power - alternative_power;
            let certainty = difference.abs()
                / (expected_power + alternative_power + 1.0);

            if difference >= 0.0 {
                score += certainty;
            } else {
                score -= certainty;
                errors += 1;
            }
        }
    }

    let count = (START_MARKER_CHORDS * GROUPS) as f64;
    Some((score / count, errors))
}

fn decode_bytes(
    samples: &[i16],
    origin: usize,
    byte_count: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
    frame_step: f64,
    profile: ChordProfile,
) -> Option<(Vec<u8>, Vec<f64>)> {
    let chord_count = ceil_div(byte_count, 3);
    let suppressed_bins = detect_persistent_bins(
        samples,
        origin,
        chord_count,
        sample_rate,
        frequency_offset_hz,
        frame_step,
        profile,
    );
    let mut bytes = Vec::with_capacity(chord_count * 3);
    let mut confidence = Vec::with_capacity(chord_count * 3);

    for chord_index in 0..chord_count {
        let (values, certainty) = decode_chord(
            samples,
            origin,
            chord_index,
            sample_rate,
            frequency_offset_hz,
            frame_step,
            profile,
            &suppressed_bins,
        )?;

        bytes.push((values[0] << 4) | values[1]);
        bytes.push((values[2] << 4) | values[3]);
        bytes.push((values[4] << 4) | values[5]);

        confidence.push(certainty[0].min(certainty[1]));
        confidence.push(certainty[2].min(certainty[3]));
        confidence.push(certainty[4].min(certainty[5]));
    }

    bytes.truncate(byte_count);
    confidence.truncate(byte_count);

    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte ^= whitening_byte(index);
    }

    Some((bytes, confidence))
}

fn detect_persistent_bins(
    samples: &[i16],
    origin: usize,
    chord_count: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
    frame_step: f64,
    profile: ChordProfile,
) -> [u8; GROUPS] {
    let mut counts = [[0_usize; VALUES]; GROUPS];
    let mut decisions = [0_usize; GROUPS];

    for chord_index in 0..chord_count {
        let Some(window) = timed_analysis_window(
            samples,
            origin,
            chord_index,
            sample_rate,
            frame_step,
            0,
            profile,
        ) else {
            break;
        };

        for group in 0..GROUPS {
            let mut best_value = 0;
            let mut best_power = -1.0_f64;
            let mut second_power = -1.0_f64;

            for value in 0..VALUES {
                let power = frequency_power_shifted(
                    window,
                    tone_hz(group, value),
                    sample_rate,
                    frequency_offset_hz,
                );

                if power > best_power {
                    second_power = best_power;
                    best_power = power;
                    best_value = value;
                } else if power > second_power {
                    second_power = power;
                }
            }

            let second = second_power.max(0.0);
            let certainty = (best_power - second)
                / (best_power + second + 1.0);

            if certainty >= PERSISTENT_BIN_CERTAINTY {
                counts[group][best_value] += 1;
                decisions[group] += 1;
            }
        }
    }

    let mut suppressed = [u8::MAX; GROUPS];

    for group in 0..GROUPS {
        if decisions[group] < PERSISTENT_BIN_MIN_CHORDS {
            continue;
        }

        let Some((value, count)) = counts[group]
            .iter()
            .copied()
            .enumerate()
            .max_by_key(|(_, count)| *count)
        else {
            continue;
        };

        if count * 100
            >= decisions[group] * PERSISTENT_BIN_PERCENT
        {
            suppressed[group] = value as u8;
        }
    }

    suppressed
}

fn decode_chord(
    samples: &[i16],
    origin: usize,
    chord_index: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
    frame_step: f64,
    profile: ChordProfile,
    suppressed_bins: &[u8; GROUPS],
) -> Option<([u8; GROUPS], [f64; GROUPS])> {
    let mut best: Option<([u8; GROUPS], [f64; GROUPS], f64)> = None;

    for shift in TIMING_SHIFTS {
        let shift = scaled_signed_reference_samples(shift, sample_rate);
        let Some(window) = timed_analysis_window(
            samples,
            origin,
            chord_index,
            sample_rate,
            frame_step,
            shift,
            profile,
        ) else {
            continue;
        };

        let mut values = [0_u8; GROUPS];
        let mut certainty = [0.0_f64; GROUPS];

        for group in 0..GROUPS {
            let mut best_value = 0;
            let mut best_power = -1.0_f64;
            let mut second_power = -1.0_f64;

            for value in 0..VALUES {
                if suppressed_bins[group] as usize == value {
                    continue;
                }

                let power = frequency_power_shifted(
                    window,
                    tone_hz(group, value),
                    sample_rate,
                    frequency_offset_hz,
                );

                if power > best_power {
                    second_power = best_power;
                    best_power = power;
                    best_value = value;
                } else if power > second_power {
                    second_power = power;
                }
            }

            values[group] = best_value as u8;
            certainty[group] = (best_power - second_power.max(0.0))
                / (best_power + second_power.max(0.0) + 1.0);
        }

        let quality = certainty.iter().sum::<f64>() / GROUPS as f64;
        if best.as_ref().map_or(true, |(_, _, old)| quality > *old) {
            best = Some((values, certainty, quality));
        }
    }

    best.map(|(values, certainty, _)| (values, certainty))
}

fn analysis_window<'a>(
    samples: &'a [i16],
    origin: usize,
    chord_index: usize,
    sample_rate: u32,
    profile: ChordProfile,
) -> Option<&'a [i16]> {
    let frame_start = origin.saturating_add(profile_sample_offset(
        chord_index,
        sample_rate,
        profile,
    ));
    let frame_end = origin.saturating_add(profile_sample_offset(
        chord_index + 1,
        sample_rate,
        profile,
    ));

    if frame_end > samples.len() || frame_end <= frame_start {
        return None;
    }

    let frame_len = frame_end - frame_start;
    let wanted = scaled_reference_samples(
        profile.analysis_samples(),
        sample_rate,
    )
    .min(frame_len);
    let start = frame_start + (frame_len - wanted) / 2;
    let end = start + wanted;

    Some(&samples[start..end])
}

fn timed_analysis_window<'a>(
    samples: &'a [i16],
    origin: usize,
    chord_index: usize,
    sample_rate: u32,
    frame_step: f64,
    shift: isize,
    profile: ChordProfile,
) -> Option<&'a [i16]> {
    let frame_start = origin.saturating_add(timed_sample_offset(
        chord_index,
        frame_step,
    ));
    let frame_end = origin.saturating_add(timed_sample_offset(
        chord_index + 1,
        frame_step,
    ));

    if frame_end > samples.len() || frame_end <= frame_start {
        return None;
    }

    let frame_len = frame_end - frame_start;
    let wanted = scaled_reference_samples(
        profile.analysis_samples(),
        sample_rate,
    )
    .min(frame_len);
    let centered = frame_start + (frame_len - wanted) / 2;
    let start = if shift < 0 {
        centered.checked_sub((-shift) as usize)?
    } else {
        centered.checked_add(shift as usize)?
    };
    let end = start.checked_add(wanted)?;

    if start < frame_start || end > frame_end {
        return None;
    }

    Some(&samples[start..end])
}

fn frequency_power_shifted(
    samples: &[i16],
    frequency: f64,
    sample_rate: u32,
    offset_hz: f64,
) -> f64 {
    let pivot = BASE_HZ + STEP_HZ * 15.5;
    let proportional = frequency * (1.0 + offset_hz / pivot);
    let centers = [frequency + offset_hz, proportional];
    let local_offsets = [-6.0_f64, 0.0, 6.0];
    let mut best = 0.0_f64;

    for center in centers {
        for local in local_offsets {
            let adjusted = center + local;

            if adjusted <= 0.0
                || adjusted * 2.0 >= sample_rate as f64
            {
                continue;
            }

            best = best.max(frequency_power(
                samples,
                adjusted,
                sample_rate,
            ));
        }
    }

    best
}

fn frequency_power_near(
    samples: &[i16],
    frequency: f64,
    sample_rate: u32,
) -> f64 {
    [-12.0_f64, 0.0, 12.0]
        .iter()
        .map(|offset| {
            frequency_power(samples, frequency + offset, sample_rate)
        })
        .fold(0.0, f64::max)
}

fn frequency_power(
    samples: &[i16],
    frequency: f64,
    sample_rate: u32,
) -> f64 {
    let coefficient =
        2.0 * (2.0 * PI * frequency / sample_rate as f64).cos();
    let mut previous = 0.0;
    let mut before_previous = 0.0;

    for sample in samples {
        let current =
            *sample as f64 + coefficient * previous - before_previous;
        before_previous = previous;
        previous = current;
    }

    previous * previous + before_previous * before_previous
        - coefficient * previous * before_previous
}

fn tone_hz(group: usize, value: usize) -> f64 {
    frequency_hz(group * VALUES + value)
}

fn frequency_hz(index: usize) -> f64 {
    BASE_HZ + STEP_HZ * index as f64
}

fn validate_sample_rate(sample_rate: u32) -> Result<(), ChordError> {
    let highest = frequency_hz(GROUPS * VALUES - 1) + 20.0;

    if !(16_000..=192_000).contains(&sample_rate)
        || sample_rate as f64 <= highest * 2.0
    {
        return Err(ChordError::InvalidSampleRate);
    }

    Ok(())
}

fn profile_sample_offset(
    chord_count: usize,
    sample_rate: u32,
    profile: ChordProfile,
) -> usize {
    let numerator = chord_count as u64
        * profile.frame_samples() as u64
        * sample_rate as u64
        + SAMPLE_RATE as u64 / 2;

    (numerator / SAMPLE_RATE as u64) as usize
}

fn nominal_frame_step(
    sample_rate: u32,
    profile: ChordProfile,
) -> f64 {
    profile.frame_samples() as f64
        * sample_rate as f64
        / SAMPLE_RATE as f64
}

fn timed_sample_offset(chord_count: usize, frame_step: f64) -> usize {
    (chord_count as f64 * frame_step)
        .round()
        .max(0.0) as usize
}

fn timing_drift_ppm_for(
    frame_step: f64,
    sample_rate: u32,
    profile: ChordProfile,
) -> f64 {
    let nominal = nominal_frame_step(sample_rate, profile);
    (frame_step / nominal - 1.0) * 1_000_000.0
}

fn scaled_signed_reference_samples(
    reference_samples: i32,
    sample_rate: u32,
) -> isize {
    (reference_samples as f64
        * sample_rate as f64
        / SAMPLE_RATE as f64)
        .round() as isize
}

fn whitening_byte(index: usize) -> u8 {
    let mut value = index as u32 ^ 0x9e37_79b9;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    value as u8
}

fn ceil_div(value: usize, divisor: usize) -> usize {
    value / divisor + usize::from(value % divisor != 0)
}

pub(crate) fn encode_rs_block(
    data: &[u8; RS_DATA_BYTES],
) -> Result<[u8; RS_BLOCK_BYTES], ChordError> {
    let mut matrix = vec![vec![0_u8; RS_PARITY_BYTES]; RS_PARITY_BYTES];
    let mut right = vec![0_u8; RS_PARITY_BYTES];

    for row in 0..RS_PARITY_BYTES {
        for (position, byte) in data.iter().enumerate() {
            right[row] ^= gf_mul(
                *byte,
                gf_pow(rs_point(position), row as u16),
            );
        }

        for column in 0..RS_PARITY_BYTES {
            matrix[row][column] = gf_pow(
                rs_point(RS_DATA_BYTES + column),
                row as u16,
            );
        }
    }

    let parity = solve_matrix(matrix, right).ok_or(ChordError::Fec)?;
    let mut encoded = [0_u8; RS_BLOCK_BYTES];
    encoded[..RS_DATA_BYTES].copy_from_slice(data);
    encoded[RS_DATA_BYTES..].copy_from_slice(&parity);
    Ok(encoded)
}

pub(crate) fn decode_rs_block(
    encoded: &[u8],
    confidence: &[f64],
) -> Result<([u8; RS_DATA_BYTES], usize), ChordError> {
    if encoded.len() != RS_BLOCK_BYTES
        || confidence.len() != RS_BLOCK_BYTES
    {
        return Err(ChordError::Fec);
    }

    let mut codeword = [0_u8; RS_BLOCK_BYTES];
    codeword.copy_from_slice(encoded);
    let syndrome = syndromes(&codeword);

    if syndrome.iter().all(|value| *value == 0) {
        let mut data = [0_u8; RS_DATA_BYTES];
        data.copy_from_slice(&codeword[..RS_DATA_BYTES]);
        return Ok((data, 0));
    }

    let mut suspects: Vec<usize> = (0..RS_BLOCK_BYTES)
        .filter(|index| confidence[*index] < 0.40)
        .collect();

    suspects.sort_by(|left, right| {
        confidence[*left]
            .partial_cmp(&confidence[*right])
            .unwrap_or(Ordering::Equal)
    });
    suspects.truncate(10);

    if let Some(result) =
        search_suspect_corrections(&codeword, &syndrome, &suspects)
    {
        return Ok(result);
    }

    for first in 0..RS_BLOCK_BYTES {
        if let Some(result) =
            try_correction(&codeword, &syndrome, &[first])
        {
            return Ok(result);
        }
    }

    for first in 0..RS_BLOCK_BYTES {
        for second in first + 1..RS_BLOCK_BYTES {
            if let Some(result) =
                try_correction(&codeword, &syndrome, &[first, second])
            {
                return Ok(result);
            }
        }
    }

    Err(ChordError::Fec)
}

fn search_suspect_corrections(
    codeword: &[u8; RS_BLOCK_BYTES],
    syndrome: &[u8; RS_PARITY_BYTES],
    suspects: &[usize],
) -> Option<([u8; RS_DATA_BYTES], usize)> {
    for &first in suspects {
        if let Some(result) =
            try_correction(codeword, syndrome, &[first])
        {
            return Some(result);
        }
    }

    for first in 0..suspects.len() {
        for second in first + 1..suspects.len() {
            if let Some(result) = try_correction(
                codeword,
                syndrome,
                &[suspects[first], suspects[second]],
            ) {
                return Some(result);
            }
        }
    }

    let limit = suspects.len().min(8);

    for first in 0..limit {
        for second in first + 1..limit {
            for third in second + 1..limit {
                if let Some(result) = try_correction(
                    codeword,
                    syndrome,
                    &[
                        suspects[first],
                        suspects[second],
                        suspects[third],
                    ],
                ) {
                    return Some(result);
                }

                for fourth in third + 1..limit {
                    if let Some(result) = try_correction(
                        codeword,
                        syndrome,
                        &[
                            suspects[first],
                            suspects[second],
                            suspects[third],
                            suspects[fourth],
                        ],
                    ) {
                        return Some(result);
                    }
                }
            }
        }
    }

    None
}

fn try_correction(
    codeword: &[u8; RS_BLOCK_BYTES],
    syndrome: &[u8; RS_PARITY_BYTES],
    positions: &[usize],
) -> Option<([u8; RS_DATA_BYTES], usize)> {
    if positions.is_empty() || positions.len() > RS_PARITY_BYTES {
        return None;
    }

    let size = positions.len();
    let mut matrix = vec![vec![0_u8; size]; size];
    let mut right = vec![0_u8; size];

    for row in 0..size {
        right[row] = syndrome[row];

        for (column, position) in positions.iter().enumerate() {
            matrix[row][column] =
                gf_pow(rs_point(*position), row as u16);
        }
    }

    let magnitudes = solve_matrix(matrix, right)?;
    let mut corrected = *codeword;
    let mut correction_count = 0;

    for (position, magnitude) in positions.iter().zip(magnitudes) {
        if magnitude != 0 {
            corrected[*position] ^= magnitude;
            correction_count += 1;
        }
    }

    if correction_count == 0
        || syndromes(&corrected).iter().any(|value| *value != 0)
    {
        return None;
    }

    let mut data = [0_u8; RS_DATA_BYTES];
    data.copy_from_slice(&corrected[..RS_DATA_BYTES]);
    Some((data, correction_count))
}

fn syndromes(
    codeword: &[u8; RS_BLOCK_BYTES],
) -> [u8; RS_PARITY_BYTES] {
    let mut result = [0_u8; RS_PARITY_BYTES];

    for row in 0..RS_PARITY_BYTES {
        for (position, byte) in codeword.iter().enumerate() {
            result[row] ^= gf_mul(
                *byte,
                gf_pow(rs_point(position), row as u16),
            );
        }
    }

    result
}

fn solve_matrix(
    mut matrix: Vec<Vec<u8>>,
    mut right: Vec<u8>,
) -> Option<Vec<u8>> {
    let size = right.len();
    if matrix.len() != size
        || matrix.iter().any(|row| row.len() != size)
    {
        return None;
    }

    for column in 0..size {
        let pivot = (column..size)
            .find(|row| matrix[*row][column] != 0)?;

        if pivot != column {
            matrix.swap(pivot, column);
            right.swap(pivot, column);
        }

        let inverse = gf_inverse(matrix[column][column])?;

        for value in &mut matrix[column][column..] {
            *value = gf_mul(*value, inverse);
        }
        right[column] = gf_mul(right[column], inverse);

        for row in 0..size {
            if row == column {
                continue;
            }

            let factor = matrix[row][column];
            if factor == 0 {
                continue;
            }

            for index in column..size {
                matrix[row][index] ^=
                    gf_mul(factor, matrix[column][index]);
            }
            right[row] ^= gf_mul(factor, right[column]);
        }
    }

    Some(right)
}

fn rs_point(position: usize) -> u8 {
    gf_pow(2, position as u16 + 1)
}

fn gf_mul(mut left: u8, mut right: u8) -> u8 {
    let mut result = 0_u8;

    while right != 0 {
        if right & 1 != 0 {
            result ^= left;
        }

        let expanded = (left as u16) << 1;
        left = if left & 0x80 != 0 {
            (expanded ^ 0x11d) as u8
        } else {
            expanded as u8
        };
        right >>= 1;
    }

    result
}

fn gf_pow(mut value: u8, mut exponent: u16) -> u8 {
    let mut result = 1_u8;

    while exponent != 0 {
        if exponent & 1 != 0 {
            result = gf_mul(result, value);
        }

        value = gf_mul(value, value);
        exponent >>= 1;
    }

    result
}

fn gf_inverse(value: u8) -> Option<u8> {
    if value == 0 {
        None
    } else {
        Some(gf_pow(value, 254))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Frame, FrameKind, ACK_REQUESTED};

    #[test]
    fn reed_solomon_corrects_two_unknown_bytes() {
        let mut data = [0_u8; RS_DATA_BYTES];

        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17).wrapping_add(3);
        }

        let mut encoded = encode_rs_block(&data).expect("encoded block");
        encoded[4] ^= 0x93;
        encoded[27] ^= 0x51;

        let confidence = [1.0_f64; RS_BLOCK_BYTES];
        let (decoded, corrections) =
            decode_rs_block(&encoded, &confidence).expect("decoded block");

        assert_eq!(decoded, data);
        assert_eq!(corrections, 2);
    }

    #[test]
    fn reed_solomon_uses_low_confidence_erasures() {
        let data = [0xa5_u8; RS_DATA_BYTES];
        let mut encoded = encode_rs_block(&data).expect("encoded block");
        let damaged = [1, 7, 16, 30];
        let mut confidence = [1.0_f64; RS_BLOCK_BYTES];

        for (index, position) in damaged.iter().enumerate() {
            encoded[*position] ^= 0x21_u8.wrapping_add(index as u8);
            confidence[*position] = 0.01;
        }

        let (decoded, corrections) =
            decode_rs_block(&encoded, &confidence).expect("decoded block");

        assert_eq!(decoded, data);
        assert_eq!(corrections, 4);
    }

    #[test]
    fn comb_markers_are_complementary() {
        for pair in 0..16 {
            let low = pair * 2;
            let high = low + 1;
            let start_low = START_COMB_BINS.contains(&low);
            let start_high = START_COMB_BINS.contains(&high);
            let end_low = END_COMB_BINS.contains(&low);
            let end_high = END_COMB_BINS.contains(&high);

            assert_ne!(start_low, start_high);
            assert_ne!(end_low, end_high);
            assert_ne!(start_low, end_low);
            assert_ne!(start_high, end_high);
        }
    }

    #[test]
    fn rejects_impulses_as_start_marker() {
        let mut samples = vec![0_i16; SAMPLE_RATE as usize];

        for index in (0..samples.len()).step_by(1_379) {
            samples[index] = i16::MAX;
            if index + 1 < samples.len() {
                samples[index + 1] = i16::MIN;
            }
        }

        assert!(find_start(&samples, SAMPLE_RATE).is_none());
    }

    #[test]
    fn requires_start_comb_before_internal_sync() {
        let frame = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            713,
            b"comb gate".to_vec(),
        )
        .expect("valid frame");
        let packet = protocol::encode(&frame).expect("encoded frame");
        let mut samples = modulate(&packet, ChordProfile::Normal)
            .expect("modulated frame");
        let guard = SAMPLE_RATE as usize * GUARD_MS as usize / 1_000;
        let end = guard + COMB_MARKER_SAMPLES;

        samples[guard..end].fill(0);

        assert!(matches!(
            demodulate(&samples),
            Err(ChordError::NoFrame)
        ));
    }

    #[test]
    fn generated_speed_profiles_round_trip() {
        let frame = Frame::new(
            FrameKind::Text,
            ACK_REQUESTED,
            711,
            b"soft chord test".to_vec(),
        )
        .expect("valid frame");
        let packet = protocol::encode(&frame).expect("encoded frame");

        for profile in ChordProfile::ALL {
            let samples =
                modulate(&packet, profile).expect("modulated frame");
            let decoded =
                demodulate(&samples).expect("demodulated frame");

            assert_eq!(decoded.frame, frame);
            assert_eq!(decoded.speed_profile, profile.code());
            assert!(decoded.confidence > 0.5);
            assert!(decoded.end_marker_verified);
            assert!(decoded.frequency_offset_hz.abs() <= 6.0);
            assert!(decoded.timing_drift_ppm.abs() <= 100.0);
        }
    }

    #[test]
    fn uses_six_distinct_frequency_groups() {
        assert_eq!(tone_hz(0, 0), BASE_HZ);
        assert_eq!(
            tone_hz(GROUPS - 1, VALUES - 1),
            BASE_HZ + STEP_HZ * 95.0,
        );
    }
}