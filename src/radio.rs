//! Incremental Radio codeword reception and unchanged three-voice synthesis.
//! Search consumes continuous PCM and retains a monotonic candidate cursor. Removing old search samples translates that cursor and keeps its completed observations. Source discontinuities require a new decoder.
//! The recording bound measures samples following the acquired internal marker, excluding preceding silence, noise and unrelated search history. It covers the largest retained burst at the slowest supported profile, including its trailing waveform and acquisition margin.
//! A failed first codeword is reported immediately and once. Its unknown following count cannot authorize payload interpretation. The decoder waits for the existing ending-comb detector or its bounded maximum-burst deadline, then publishes completion even when that completion contains no new blocks. Owners rearm search after completion and retain transport assemblies outside this physical decoder.
//! A complete independently verified start can supersede an unfinished burst, including one whose first codeword passed CRC but announced an incorrect following count. Successor search excludes the predecessor's first codeword and acquisition markers. Replacing a lock requires a verified start.
//! Predecessor events are returned before successor records. A retained verified lock permits the next push to process already buffered successor PCM without another acquisition scan. Supersession leaves the predecessor without a completion event. Its admitted logical records remain with transport.
//! Accepted data requires the existing RS parity checks and record CRC. Synchronization, accepted codewords and complete message validation remain separate evidence. This module owns CPU state only.

use crate::{
    chord::{
        self, ChordError, ChordProfile, CodeBlockEvent,
        CodeBlockStatus, MAX_STREAM_CODE_BLOCKS, RS_BLOCK_BYTES,
        RS_DATA_BYTES,
    },
    protocol,
};
use std::f64::consts::PI;

pub const MODE_NAME: &str = "3x16-MFSK";
pub const SAMPLE_RATE: u32 = 48_000;
pub const GROUPS: usize = 3;
pub const VALUES: usize = 16;
pub const BASE_HZ: f64 = 468.75;
pub const STEP_HZ: f64 = 46.875;
pub const MAX_HZ: f64 =
    BASE_HZ + STEP_HZ * (GROUPS * VALUES - 1) as f64;

const BIN_COUNT: usize = GROUPS * VALUES;
const START_MARKER_CHORDS: usize = 4;
const END_MARKERS: [[u8; GROUPS]; 2] = [
    [0, 15, 0],
    [15, 0, 15],
];
const GUARD_MS: u32 = 60;
const COMB_ANALYSIS_SAMPLES: usize = 1_024;
const COMB_MARKER_FRAMES: usize = 16;
const COMB_MARKER_SAMPLES: usize =
    COMB_ANALYSIS_SAMPLES * COMB_MARKER_FRAMES;
const COMB_FADE_SAMPLES: usize = 768;
const COMB_TONES: usize = 16;
const COMB_PROBES: [usize; 5] = [2, 5, 8, 11, 14];
const COMB_REQUIRED_PROBES: usize = 4;
const COMB_MIN_SCORE: f64 = 0.10;
const COMB_MAX_ERRORS: usize = 5;
const MARKER_MIN_SCORE: f64 = 0.08;
const MARKER_MAX_ERRORS: usize = 4;
const SEARCH_SECONDS: usize = 8;
const PERSISTENT_MIN_CHORDS: usize = 7;
const PERSISTENT_PERCENT: usize = 60;
const PERSISTENT_CERTAINTY: f64 = 0.18;
const TIMING_SHIFTS: [i32; 5] = [-192, -96, 0, 96, 192];

const START_COMB_BINS: [usize; COMB_TONES] = [
    0, 3, 4, 7, 8, 11, 12, 15,
    16, 19, 20, 23, 24, 27, 28, 31,
];

const END_COMB_BINS: [usize; COMB_TONES] = [
    1, 2, 5, 6, 9, 10, 13, 14,
    17, 18, 21, 22, 25, 26, 29, 30,
];

const ROBUST_START: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [0, 5, 10],
    [15, 10, 5],
    [2, 7, 12],
    [13, 8, 3],
];

const NORMAL_START: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [0, 15, 1],
    [15, 0, 14],
    [3, 12, 4],
    [12, 3, 11],
];

const FAST_START: [[u8; GROUPS]; START_MARKER_CHORDS] = [
    [1, 6, 11],
    [14, 9, 4],
    [3, 8, 13],
    [12, 7, 2],
];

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
    search: crate::radio_dsp::Search,
    successor: crate::radio_dsp::Search,
    /// Verified successor internal-marker coordinate in the current PCM buffer. Retention permits publishing predecessor events before changing locks. This coordinate remains valid because locked PCM is not search-trimmed.
    successor_lock: Option<(usize, f64, f64, ChordProfile)>,
    demod: crate::radio_dsp::DataCache,
    end_scan: crate::radio_dsp::EndScanner,
    header_trace: crate::radio_trace::HeaderTrace,
}

impl CodeBlockDecoder {
    /// Returns aggregate admission-screen observations for this search buffer. Candidate counts describe screening.
    pub fn search_summary(&self) -> String {
        match self.locked {
            Some((start, confidence, offset, profile)) => format!(
                "Radio lock profile={} start={} offset={:+.3} Hz confidence={:.3}\n{}\n{}",
                profile.name(), start, offset, confidence,
                self.header_trace.describe(),
                self.demod.header_summary(),
            ),
            None => self.search.summary(),
        }
    }

    pub fn new(sample_rate: u32) -> Result<Self, ChordError> {
        validate_sample_rate(sample_rate)?;

        let maximum_data_chords = wire_chords(
            MAX_STREAM_CODE_BLOCKS * RS_BLOCK_BYTES,
        );
        let maximum_chords = START_MARKER_CHORDS
            + maximum_data_chords
            + END_MARKERS.len();
        let recording_limit = profile_sample_offset(
            maximum_chords + 2,
            sample_rate,
            ChordProfile::Robust,
        )
        .saturating_add(
            comb_marker_sample_count(sample_rate).saturating_mul(2),
        );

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
            recording_limit,
            search: crate::radio_dsp::Search::default(),
            successor: crate::radio_dsp::Search::default(),
            successor_lock: None,
            demod: crate::radio_dsp::DataCache::default(),
            end_scan: crate::radio_dsp::EndScanner::default(),
            header_trace: crate::radio_trace::HeaderTrace::default(),
        })
    }

    pub fn push(
        &mut self,
        chunk: &[i16],
    ) -> Result<CodeBlockStatus, ChordError> {
        self.samples.extend_from_slice(chunk);

        // A verified successor replaces an unknown failed burst in this loop. Input is appended once. Restarting interpretation reuses this decoder value and its retained PCM.
        'receive: loop {
        if self.locked.is_some_and(|(start, _, _, _)| {
            self.samples.len().saturating_sub(start) > self.recording_limit
        }) {
            return Err(ChordError::RecordingTooLong);
        }

        if self.locked.is_none() {
            self.trim_search_buffer();
            self.locked = self.search.poll(&self.samples, self.sample_rate);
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

            if wire_chords(next * RS_BLOCK_BYTES) > available_chords {
                break;
            }

            available_blocks = next;
        }

        if let Some(expected) = self.expected_blocks {
            available_blocks = available_blocks.min(expected);
        }

        let after_header = data_origin.saturating_add(timed_sample_offset(
            wire_chords(RS_BLOCK_BYTES), frame_step,
        ));
        let unfinished = self.expected_blocks
            .map_or(true, |expected| self.next_block < expected);

        // The announced following count of a CRC-valid first record can differ from the physical transmission. A verified independent start can supersede either a failed header or an unfinished declared payload.
        if self.next_block != 0 && unfinished
            && self.successor_ready(after_header)
        {
            self.adopt_successor(after_header);
            continue 'receive;
        }

        let mut events = Vec::new();

        while self.next_block < available_blocks && !self.header_rejected {
            // A large input chunk may contain the predecessor header and the complete successor acquisition. Publish predecessor evidence first, retaining the new lock for the next push. Each event batch holds records of one physical burst.
            if self.next_block != 0 && self.successor_ready(after_header) {
                if !events.is_empty() {
                    return Ok(CodeBlockStatus::Events {
                        profile,
                        events,
                        burst_complete: false,
                    });
                }
                self.adopt_successor(after_header);
                continue 'receive;
            }

            let block_index = self.next_block;
            let wire_len = (block_index + 1) * RS_BLOCK_BYTES;
            let Some((wire, wire_confidence)) = self.demod.decode(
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
            // Encoding and parity checks are unchanged. Candidate validation is CRC-based.
            if block_index == 0 {
                let header_end = data_origin.saturating_add(timed_sample_offset(
                    wire_chords(RS_BLOCK_BYTES),
                    frame_step,
                ));
                let header_pcm = self.samples.get(data_origin..header_end)
                    .unwrap_or(&[]);
                self.header_trace.observe(
                    &wire[start..end],
                    &wire_confidence[start..end],
                    header_pcm,
                );
            }

            let decoded = crate::rs_fec::decode_rs_block_validated(
                &wire[start..end],
                &wire_confidence[start..end],
                &mut |data| {
                    let crc_valid = stream_block_crc_valid(data);
                    let count_valid = block_index != 0
                        || (data[1] as usize) < MAX_STREAM_CODE_BLOCKS;

                    if block_index == 0 {
                        self.header_trace.candidate(data, crc_valid, count_valid);
                    }
                    crc_valid && count_valid
                },
            );

            match decoded {
                Ok((data, corrected_bytes)) => {
                    if block_index == 0 {
                        self.header_trace.accepted(&data, corrected_bytes);
                    }
                    let block_confidence = wire_confidence[start..end]
                        .iter()
                        .sum::<f64>()
                        / RS_BLOCK_BYTES as f64;

                    if block_index == 0 {
                        let following = data[1] as usize;

                        if following >= MAX_STREAM_CODE_BLOCKS
                            || !stream_block_crc_valid(&data)
                        {
                            self.header_rejected = true;
                            events.push(CodeBlockEvent::Rejected { index: 0 });
                            self.next_block += 1;
                            break;
                        }

                        self.expected_blocks = Some(1 + following);
                    }

                    events.push(CodeBlockEvent::Accepted {
                        index: block_index,
                        data,
                        corrected_bytes,
                        confidence: block_confidence as f32,
                    });
                }
                Err(_) => {
                    if block_index == 0 {
                        self.header_trace.rejected();
                        self.header_rejected = true;
                        events.push(CodeBlockEvent::Rejected { index: 0 });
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
            let complete = self.end_scan.poll(
                &self.samples,
                start_sample,
                self.sample_rate,
                profile,
                frequency_offset_hz,
            );

            if complete || !events.is_empty() {
                return Ok(CodeBlockStatus::Events {
                    profile,
                    events,
                    burst_complete: complete,
                });
            }

            return Ok(CodeBlockStatus::Synchronized {
                profile,
                confidence: confidence as f32,
                progress: 0.5,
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

        return Ok(CodeBlockStatus::Synchronized {
            profile,
            confidence: confidence as f32,
            progress: progress.clamp(0.0, 1.0) as f32,
        });
        }
    }

    /// Searches for a complete independent start after the first codeword.
    /// after_header is a sample coordinate in the current PCM buffer. The old acquisition range is excluded. Search uses the ordinary comb and marker checks. A verified result is retained until predecessor events have been returned.
    fn successor_ready(&mut self, after_header: usize) -> bool {
        if self.successor_lock.is_some() {
            return true;
        }
        let Some(tail) = self.samples.get(after_header..) else {
            return false;
        };
        if let Some((start, confidence, offset, profile)) =
            self.successor.poll(tail, self.sample_rate)
        {
            self.successor_lock = Some((
                after_header + start, confidence, offset, profile,
            ));
        }
        self.successor_lock.is_some()
    }

    /// Installs verified successor state in place.
    /// Removing the predecessor prefix retains Vec capacity and translates the internal-marker coordinate into the remaining buffer. All physical observation caches belong to the predecessor and are reset. Transport assemblies remain outside this decoder.
    /// The predecessor ends without a completion event. Its sender can retry through the existing acknowledgment timeout policy.
    fn adopt_successor(&mut self, after_header: usize) {
        let (start, confidence, offset, profile) = self.successor_lock.take()
            .expect("successor adoption requires independently verified acquisition");
        assert!(start >= after_header && after_header <= self.samples.len());

        self.samples.drain(..after_header);
        self.locked = Some((
            start - after_header, confidence, offset, profile,
        ));
        self.next_block = 0;
        self.expected_blocks = None;
        self.header_rejected = false;
        self.last_search_len = 0;
        self.search = crate::radio_dsp::Search::default();
        self.successor = crate::radio_dsp::Search::default();
        self.demod = crate::radio_dsp::DataCache::default();
        self.end_scan = crate::radio_dsp::EndScanner::default();
        self.header_trace = crate::radio_trace::HeaderTrace::default();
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
        self.search.rebase(discard);
    }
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
        wire.extend_from_slice(&chord::encode_rs_block(block)?);
    }

    let mut symbols = Vec::with_capacity(
        START_MARKER_CHORDS
            + wire_chords(wire.len())
            + END_MARKERS.len(),
    );
    symbols.extend_from_slice(start_markers(profile));
    symbols.extend(bytes_to_chords(&wire));
    symbols.extend_from_slice(&END_MARKERS);

    synthesize(&symbols, profile)
}

fn start_markers(
    profile: ChordProfile,
) -> &'static [[u8; GROUPS]; START_MARKER_CHORDS] {
    match profile {
        ChordProfile::Robust => &ROBUST_START,
        ChordProfile::Normal => &NORMAL_START,
        ChordProfile::Fast => &FAST_START,
    }
}

fn bytes_to_chords(bytes: &[u8]) -> Vec<[u8; GROUPS]> {
    let mut nibbles = Vec::with_capacity(bytes.len() * 2);

    for (index, byte) in bytes.iter().enumerate() {
        let value = *byte ^ whitening_byte(index);
        nibbles.push(value >> 4);
        nibbles.push(value & 0x0f);
    }

    let mut chords = Vec::with_capacity(ceil_div(nibbles.len(), GROUPS));

    for part in nibbles.chunks(GROUPS) {
        let mut chord = [0_u8; GROUPS];

        for (index, value) in part.iter().enumerate() {
            chord[index] = *value;
        }

        chords.push(chord);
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
    let total_samples = chord_samples
        .checked_add(marker_samples)
        .and_then(|value| value.checked_add(guard_samples * 2))
        .ok_or(ChordError::OutputTooLarge)?;

    let mut output = Vec::with_capacity(total_samples);
    output.resize(guard_samples, 0);

    let mut phases = [0.0_f64; BIN_COUNT];
    let mut steps = [0.0_f64; BIN_COUNT];

    for (index, step) in steps.iter_mut().enumerate() {
        *step = 2.0 * PI * frequency_hz(index) / SAMPLE_RATE as f64;
    }

    render_comb_marker(
        &mut output,
        &START_COMB_BINS,
        &mut phases,
        &steps,
    );

    let scale = 0.72 * i16::MAX as f64 / 3.5;
    let mut previous: Option<[u8; GROUPS]> = None;

    for chord in chords {
        for sample_index in 0..profile.frame_samples() {
            let mut weights = [0.0_f64; BIN_COUNT];

            if sample_index < profile.fade_samples() {
                let ratio =
                    (sample_index + 1) as f64
                    / profile.fade_samples() as f64;
                let current_mix = 0.5 - 0.5 * (PI * ratio).cos();
                let previous_mix = 1.0 - current_mix;

                if let Some(old) = previous {
                    add_weights(
                        &mut weights,
                        &old,
                        previous_mix,
                    );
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
                (sample_index + 1) as f64
                / profile.fade_samples() as f64;
            let mix = 0.5 + 0.5 * (PI * ratio).cos();
            let mut weights = [0.0_f64; BIN_COUNT];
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

fn add_weights(
    weights: &mut [f64; BIN_COUNT],
    chord: &[u8; GROUPS],
    scale: f64,
) {
    for (group, value) in chord.iter().enumerate() {
        weights[group * VALUES + *value as usize] += scale;
    }
}

fn render_comb_marker(
    output: &mut Vec<i16>,
    bins: &[usize; COMB_TONES],
    phases: &mut [f64; BIN_COUNT],
    steps: &[f64; BIN_COUNT],
) {
    let mut weights = [0.0_f64; BIN_COUNT];

    for bin in bins {
        weights[*bin] = 1.0;
    }

    let fade = COMB_FADE_SAMPLES
        .min(COMB_MARKER_SAMPLES / 2)
        .max(1);
    let scale = 0.50 * i16::MAX as f64 / 12.0;

    for index in 0..COMB_MARKER_SAMPLES {
        let edge = (index + 1).min(COMB_MARKER_SAMPLES - index);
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

fn render_sample(
    weights: &[f64; BIN_COUNT],
    phases: &mut [f64; BIN_COUNT],
    steps: &[f64; BIN_COUNT],
    scale: f64,
) -> i16 {
    let mut value = 0.0;

    for index in 0..BIN_COUNT {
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

fn decode_bytes(
    samples: &[i16],
    origin: usize,
    byte_count: usize,
    sample_rate: u32,
    frequency_offset_hz: f64,
    frame_step: f64,
    profile: ChordProfile,
) -> Option<(Vec<u8>, Vec<f64>)> {
    let chord_count = wire_chords(byte_count);
    let suppressed = detect_persistent_bins(
        samples,
        origin,
        chord_count,
        sample_rate,
        frequency_offset_hz,
        frame_step,
        profile,
    );
    let mut nibbles = Vec::with_capacity(chord_count * GROUPS);
    let mut nibble_confidence = Vec::with_capacity(chord_count * GROUPS);

    for chord_index in 0..chord_count {
        let (values, confidence) = decode_chord(
            samples,
            origin,
            chord_index,
            sample_rate,
            frequency_offset_hz,
            frame_step,
            profile,
            &suppressed,
        )?;

        nibbles.extend_from_slice(&values);
        nibble_confidence.extend_from_slice(&confidence);
    }

    nibbles.truncate(byte_count * 2);
    nibble_confidence.truncate(byte_count * 2);

    let mut bytes = Vec::with_capacity(byte_count);
    let mut confidence = Vec::with_capacity(byte_count);

    for index in 0..byte_count {
        let high = nibbles[index * 2];
        let low = nibbles[index * 2 + 1];
        bytes.push(
            ((high << 4) | low) ^ whitening_byte(index),
        );
        confidence.push(
            nibble_confidence[index * 2]
                .min(nibble_confidence[index * 2 + 1]),
        );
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
        let Some(window) = timed_window(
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

            if certainty >= PERSISTENT_CERTAINTY {
                counts[group][best_value] += 1;
                decisions[group] += 1;
            }
        }
    }

    let mut suppressed = [u8::MAX; GROUPS];

    for group in 0..GROUPS {
        if decisions[group] < PERSISTENT_MIN_CHORDS {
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

        if count * 100 >= decisions[group] * PERSISTENT_PERCENT {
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
    suppressed: &[u8; GROUPS],
) -> Option<([u8; GROUPS], [f64; GROUPS])> {
    let mut best: Option<([u8; GROUPS], [f64; GROUPS], f64)> = None;

    for shift in TIMING_SHIFTS {
        let shift = scaled_signed_samples(shift, sample_rate);
        let Some(window) = timed_window(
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
                if suppressed[group] as usize == value {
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
            let second = second_power.max(0.0);
            certainty[group] = (best_power - second)
                / (best_power + second + 1.0);
        }

        let quality =
            certainty.iter().sum::<f64>() / GROUPS as f64;

        if best.as_ref().map_or(
            true,
            |(_, _, old_quality)| quality > *old_quality,
        ) {
            best = Some((values, certainty, quality));
        }
    }

    best.map(|(values, certainty, _)| (values, certainty))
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
        scaled_samples(COMB_ANALYSIS_SAMPLES, sample_rate).max(1);
    let maximum_origin = samples.len() - required;
    let mut best: Option<(usize, f64, usize)> = None;

    for origin in (0..=maximum_origin).step_by(analysis_samples) {
        let Some((score, errors)) = comb_score(
            samples,
            origin,
            sample_rate,
            &START_COMB_BINS,
            0.0,
        ) else {
            continue;
        };

        let replace = best.map_or(
            true,
            |(_, old_score, old_errors)| {
                errors < old_errors
                    || errors == old_errors && score > old_score
            },
        );

        if replace {
            best = Some((origin, score, errors));
        }
    }

    let (comb_origin, comb_confidence, _) = best?;
    let frequency_offset_hz = estimate_frequency_offset(
        samples,
        comb_origin,
        sample_rate,
        &START_COMB_BINS,
    )
    .unwrap_or(0.0);
    let expected_internal = comb_origin.saturating_add(comb_samples);
    let margin = analysis_samples.saturating_mul(3);
    let (internal_origin, internal_confidence, profile) =
        find_internal_marker(
            samples,
            expected_internal,
            margin,
            sample_rate,
            frequency_offset_hz,
        )?;

    Some((
        internal_origin,
        comb_confidence.min(internal_confidence),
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

        if errors > MARKER_MAX_ERRORS || score < MARKER_MIN_SCORE {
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
        start_markers(profile).iter().enumerate()
    {
        let window = profile_window(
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

    Some((
        score / (START_MARKER_CHORDS * GROUPS) as f64,
        errors,
    ))
}

fn comb_score(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    bins: &[usize; COMB_TONES],
    frequency_offset_hz: f64,
) -> Option<(f64, usize)> {
    let analysis_samples =
        scaled_samples(COMB_ANALYSIS_SAMPLES, sample_rate).max(1);
    let mut score_sum = 0.0;
    let mut error_sum = 0;
    let mut accepted = 0;

    for probe in COMB_PROBES {
        let offset = scaled_samples(
            probe * COMB_ANALYSIS_SAMPLES,
            sample_rate,
        );
        let start = origin.saturating_add(offset);
        let end = start.saturating_add(analysis_samples);
        let window = samples.get(start..end)?;
        let (score, errors) = comb_window_score(
            window,
            sample_rate,
            bins,
            frequency_offset_hz,
        );

        score_sum += score;
        error_sum += errors;

        if score >= COMB_MIN_SCORE && errors <= COMB_MAX_ERRORS {
            accepted += 1;
        }
    }

    if accepted < COMB_REQUIRED_PROBES {
        return None;
    }

    Some((score_sum / COMB_PROBES.len() as f64, error_sum))
}

fn comb_window_score(
    samples: &[i16],
    sample_rate: u32,
    bins: &[usize; COMB_TONES],
    frequency_offset_hz: f64,
) -> (f64, usize) {
    let mut score = 0.0;
    let mut errors = 0;

    for pair in 0..COMB_TONES {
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

    (score / COMB_TONES as f64, errors)
}

fn estimate_frequency_offset(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    bins: &[usize; COMB_TONES],
) -> Option<f64> {
    let mut best: Option<(f64, f64, usize)> = None;

    for index in -12_i32..=12 {
        let offset = index as f64 * 3.0;
        let Some((score, errors)) = comb_score(
            samples,
            origin,
            sample_rate,
            bins,
            offset,
        ) else {
            continue;
        };

        let replace = best.map_or(
            true,
            |(_, old_score, old_errors)| {
                errors < old_errors
                    || errors == old_errors && score > old_score
            },
        );

        if replace {
            best = Some((offset, score, errors));
        }
    }

    best.map(|(offset, _, _)| offset)
}

fn unknown_burst_complete(
    samples: &[i16],
    start_sample: usize,
    sample_rate: u32,
    profile: ChordProfile,
    frequency_offset_hz: f64,
) -> bool {
    let frame_step = nominal_frame_step(sample_rate, profile);
    let fade = scaled_samples(profile.fade_samples(), sample_rate);
    let minimum = start_sample
        .saturating_add(timed_sample_offset(
            START_MARKER_CHORDS
                + wire_chords(RS_BLOCK_BYTES)
                + END_MARKERS.len(),
            frame_step,
        ))
        .saturating_add(fade);
    let maximum = start_sample
        .saturating_add(timed_sample_offset(
            START_MARKER_CHORDS
                + wire_chords(MAX_STREAM_CODE_BLOCKS * RS_BLOCK_BYTES)
                + END_MARKERS.len(),
            frame_step,
        ))
        .saturating_add(fade);
    let comb_samples = comb_marker_sample_count(sample_rate);

    if samples.len() < minimum.saturating_add(comb_samples) {
        return false;
    }

    let step = (scaled_samples(COMB_ANALYSIS_SAMPLES, sample_rate) / 2)
        .max(1);
    let high = maximum.min(samples.len().saturating_sub(comb_samples));

    if minimum <= high {
        for origin in (minimum..=high).step_by(step) {
            if comb_score(
                samples,
                origin,
                sample_rate,
                &END_COMB_BINS,
                frequency_offset_hz,
            )
            .is_some()
            {
                return true;
            }
        }
    }

    samples.len() >= maximum.saturating_add(comb_samples)
}

fn profile_window<'a>(
    samples: &'a [i16],
    origin: usize,
    index: usize,
    sample_rate: u32,
    profile: ChordProfile,
) -> Option<&'a [i16]> {
    let start = origin.saturating_add(profile_sample_offset(
        index,
        sample_rate,
        profile,
    ));
    let end = origin.saturating_add(profile_sample_offset(
        index + 1,
        sample_rate,
        profile,
    ));

    centered_window(
        samples,
        start,
        end,
        scaled_samples(profile.analysis_samples(), sample_rate),
        0,
    )
}

fn timed_window<'a>(
    samples: &'a [i16],
    origin: usize,
    index: usize,
    sample_rate: u32,
    frame_step: f64,
    shift: isize,
    profile: ChordProfile,
) -> Option<&'a [i16]> {
    let start = origin.saturating_add(timed_sample_offset(
        index,
        frame_step,
    ));
    let end = origin.saturating_add(timed_sample_offset(
        index + 1,
        frame_step,
    ));

    centered_window(
        samples,
        start,
        end,
        scaled_samples(profile.analysis_samples(), sample_rate),
        shift,
    )
}

fn centered_window<'a>(
    samples: &'a [i16],
    frame_start: usize,
    frame_end: usize,
    wanted: usize,
    shift: isize,
) -> Option<&'a [i16]> {
    if frame_end > samples.len() || frame_end <= frame_start {
        return None;
    }

    let frame_len = frame_end - frame_start;
    let wanted = wanted.min(frame_len);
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
    let mut best = 0.0_f64;

    for center in centers {
        for local in [-6.0_f64, 0.0, 6.0] {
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

fn validate_sample_rate(sample_rate: u32) -> Result<(), ChordError> {
    if !(8_000..=192_000).contains(&sample_rate)
        || sample_rate as f64 <= (MAX_HZ + 40.0) * 2.0
    {
        return Err(ChordError::InvalidSampleRate);
    }

    Ok(())
}

fn stream_block_crc_valid(data: &[u8; RS_DATA_BYTES]) -> bool {
    let body = RS_DATA_BYTES - 2;
    let transmitted =
        u16::from_le_bytes([data[body], data[body + 1]]);

    protocol::crc16(&data[..body]) == transmitted
}

fn wire_chords(byte_count: usize) -> usize {
    ceil_div(byte_count.saturating_mul(2), GROUPS)
}

fn frequency_hz(index: usize) -> f64 {
    BASE_HZ + STEP_HZ * index as f64
}

fn tone_hz(group: usize, value: usize) -> f64 {
    frequency_hz(group * VALUES + value)
}

fn nominal_frame_step(
    sample_rate: u32,
    profile: ChordProfile,
) -> f64 {
    profile.frame_samples() as f64
        * sample_rate as f64
        / SAMPLE_RATE as f64
}

fn timed_sample_offset(count: usize, frame_step: f64) -> usize {
    (count as f64 * frame_step).round().max(0.0) as usize
}

fn profile_sample_offset(
    count: usize,
    sample_rate: u32,
    profile: ChordProfile,
) -> usize {
    let numerator = count as u64
        * profile.frame_samples() as u64
        * sample_rate as u64
        + SAMPLE_RATE as u64 / 2;

    (numerator / SAMPLE_RATE as u64) as usize
}

fn comb_marker_sample_count(sample_rate: u32) -> usize {
    scaled_samples(COMB_MARKER_SAMPLES, sample_rate)
}

fn scaled_samples(reference: usize, sample_rate: u32) -> usize {
    let numerator = reference as u64
        * sample_rate as u64
        + SAMPLE_RATE as u64 / 2;

    (numerator / SAMPLE_RATE as u64) as usize
}

fn scaled_signed_samples(reference: i32, sample_rate: u32) -> isize {
    (reference as f64 * sample_rate as f64 / SAMPLE_RATE as f64)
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

#[cfg(test)]
#[path = "radio_receive_tests.rs"]
mod receive_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::FrameKind,
        stream,
    };

    #[test]
    fn fits_common_transceiver_audio_band() {
        assert_eq!(BASE_HZ, 468.75);
        assert_eq!(MAX_HZ, 2_671.875);
    }

    #[test]
    fn clean_stream_blocks_round_trip() {
        for profile in ChordProfile::ALL {
            let burst = stream::start_send(
                FrameKind::Text,
                b"narrowband stream",
                profile,
            )
            .expect("stream burst");
            let session_id = burst.session_id;
            let samples = modulate_code_blocks(
                &burst.blocks,
                profile,
            )
            .expect("radio samples");
            stream::close_send(session_id);

            let mut decoder = CodeBlockDecoder::new(SAMPLE_RATE)
                .expect("radio decoder");
            let mut accepted = 0;

            for chunk in samples.chunks(4_096) {
                if let CodeBlockStatus::Events { events, .. } =
                    decoder.push(chunk).expect("decoder update")
                {
                    accepted += events.into_iter()
                        .filter(|event| {
                            matches!(
                                event,
                                CodeBlockEvent::Accepted { .. }
                            )
                        })
                        .count();
                }
            }

            assert_eq!(accepted, burst.blocks.len());
        }
    }

    #[test]
    fn markers_use_complementary_bins() {
        for pair in 0..COMB_TONES {
            let low = pair * 2;
            let high = low + 1;

            assert_ne!(
                START_COMB_BINS.contains(&low),
                START_COMB_BINS.contains(&high),
            );
            assert_ne!(
                END_COMB_BINS.contains(&low),
                END_COMB_BINS.contains(&high),
            );
            assert_ne!(
                START_COMB_BINS.contains(&low),
                END_COMB_BINS.contains(&low),
            );
        }
    }
}