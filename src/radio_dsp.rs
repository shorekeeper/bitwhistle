//! Incremental acquisition and cached spectra for the Radio physical codec.
//! At 48000 Hz, the 46.875 Hz carrier grid occupies FFT bins 10 through 57 in a 1024-sample observation. A 2048-sample observation occupies every second bin beginning at bin 20. These exact-grid observations use one FFT for all candidate frequencies.
//! Nonzero acquired offsets and other supported sample rates retain targeted Goertzel measurements. Coefficients are constructed once for a bank. An acquired offset is additive, as a single-sideband tuning error produces it; each carrier is also measured 6 Hz to either side. The admission screen examines coarse offsets within 46.875 Hz and refinement extends that by 12 Hz. A shift of 93.75 Hz maps the start comb onto the end comb, which bounds the usable range.
//! Acquisition visits complete candidate origins monotonically. A centre comb probe screens an origin before the remaining probes and internal markers are examined. Candidate availability includes the complete forward internal marker search margin and four slow-profile symbols.
//! A comb can pass verification at an origin preceding its actual boundary. Consuming that origin before the forward marker neighborhood arrives would permanently discard a candidate whose correct marker position was not yet readable. Search therefore advances only when that neighborhood is complete. The additional lookahead is 3072 samples, or 64 ms, at 48000 Hz. Each origin with complete required PCM is examined once.
//! Data observations are retained by chord index and analysis shift. Growing the requested byte prefix reconstructs bytes from cached powers, including RS blocks sharing a chord boundary. Sample processing runs once per chord and shift.
//! Persistent-bin detection uses nominal centred observations. Decisions still select the strongest nonsuppressed value in each of three groups and choose the analysis shift with the greatest mean confidence.
//! End-marker search also advances monotonically. All coordinates refer to the decoder's current PCM buffer; search state must be reset after trimming.
//! The module receives contiguous PCM from the existing receiver owner and holds CPU state only.

use std::f64::consts::PI;
use std::sync::OnceLock;

use crate::chord::ChordProfile;
use crate::radio::{BASE_HZ, GROUPS, SAMPLE_RATE, STEP_HZ, VALUES};

const BINS: usize = GROUPS * VALUES;
const FFT_SIZE: usize = 2048;
const COMB_SAMPLES: usize = 16384;
const ANALYSIS: usize = 1024;
const PROBES: [usize; 5] = [2, 5, 8, 11, 14];
const SHIFTS: [i32; 5] = [-192, -96, 0, 96, 192];
/// Coarse offset hypotheses of the admission screen on either side of nought, in steps of 23.4375 Hz. At four steps the start comb coincides with the end comb, and at three an end comb can still pass, so two is the widest unambiguous choice.
const SCREEN_STEPS: i32 = 2;

const START: [usize; 16] = [
    0, 3, 4, 7, 8, 11, 12, 15,
    16, 19, 20, 23, 24, 27, 28, 31,
];
const END: [usize; 16] = [
    1, 2, 5, 6, 9, 10, 13, 14,
    17, 18, 21, 22, 25, 26, 29, 30,
];

type Spectrum = [f64; BINS];

#[derive(Debug, Clone, Copy, Default)]
struct Complex {
    real: f64,
    imaginary: f64,
}

impl Complex {
    fn multiply(self, other: Self) -> Self {
        Self {
            real: self.real * other.real - self.imaginary * other.imaginary,
            imaginary: self.real * other.imaginary + self.imaginary * other.real,
        }
    }

    fn power(self) -> f64 {
        self.real * self.real + self.imaginary * self.imaginary
    }
}

/// Immutable rotations shared by receiver banks.
/// Initialization occurs on the decoder thread. A transform reads these precomputed values inside its butterfly loop.
fn rotations() -> &'static [Complex; FFT_SIZE / 2] {
    static ROTATIONS: OnceLock<[Complex; FFT_SIZE / 2]> = OnceLock::new();
    ROTATIONS.get_or_init(|| {
        let mut values = [Complex::default(); FFT_SIZE / 2];
        for (index, value) in values.iter_mut().enumerate() {
            let angle = -2.0 * PI * index as f64 / FFT_SIZE as f64;
            let (imaginary, real) = angle.sin_cos();
            *value = Complex { real, imaginary };
        }
        values
    })
}

fn fft(values: &mut [Complex]) {
    assert!(values.len().is_power_of_two());
    assert!(values.len() <= FFT_SIZE);

    let mut reversed = 0usize;
    for index in 1..values.len() {
        let mut bit = values.len() / 2;
        while reversed & bit != 0 {
            reversed ^= bit;
            bit >>= 1;
        }
        reversed ^= bit;
        if index < reversed {
            values.swap(index, reversed);
        }
    }

    let rotations = rotations();
    let mut width = 2usize;
    while width <= values.len() {
        let rotation_stride = FFT_SIZE / width;
        for start in (0..values.len()).step_by(width) {
            for offset in 0..width / 2 {
                let first = values[start + offset];
                let second = values[start + offset + width / 2]
                    .multiply(rotations[offset * rotation_stride]);

                values[start + offset] = Complex {
                    real: first.real + second.real,
                    imaginary: first.imaginary + second.imaginary,
                };
                values[start + offset + width / 2] = Complex {
                    real: first.real - second.real,
                    imaginary: first.imaginary - second.imaginary,
                };
            }
        }
        width *= 2;
    }
}

fn coefficient(frequency: f64, sample_rate: u32) -> f64 {
    2.0 * (2.0 * PI * frequency / sample_rate as f64).cos()
}

fn power(samples: &[i16], coefficient: f64) -> f64 {
    let mut previous = 0.0;
    let mut before = 0.0;
    for &sample in samples {
        let current = sample as f64 + coefficient * previous - before;
        before = previous;
        previous = current;
    }
    (
        previous * previous + before * before
            - coefficient * previous * before
    ).max(0.0)
}

fn scaled(reference: usize, sample_rate: u32) -> usize {
    (
        reference as f64 * sample_rate as f64 / SAMPLE_RATE as f64
    ).round().max(1.0) as usize
}

fn step(sample_rate: u32, profile: ChordProfile) -> f64 {
    profile.frame_samples() as f64 * sample_rate as f64 / SAMPLE_RATE as f64
}

fn boundary(origin: usize, index: usize, frame_step: f64) -> usize {
    origin.saturating_add((index as f64 * frame_step).round().max(0.0) as usize)
}

fn analysis_window(
    samples: &[i16],
    origin: usize,
    index: usize,
    sample_rate: u32,
    frame_step: f64,
    shift: i32,
    profile: ChordProfile,
) -> Option<&[i16]> {
    let start = boundary(origin, index, frame_step);
    let end = boundary(origin, index + 1, frame_step);
    if end > samples.len() || end <= start {
        return None;
    }

    let wanted = scaled(profile.analysis_samples(), sample_rate).min(end - start);
    let centre = start + (end - start - wanted) / 2;
    let displacement = (
        shift as f64 * sample_rate as f64 / SAMPLE_RATE as f64
    ).round() as isize;
    let observed_start = if displacement < 0 {
        centre.checked_sub((-displacement) as usize)?
    } else {
        centre.checked_add(displacement as usize)?
    };
    let observed_end = observed_start.checked_add(wanted)?;

    if observed_start < start || observed_end > end {
        return None;
    }
    samples.get(observed_start..observed_end)
}

#[derive(Debug)]
struct Bank {
    sample_rate: u32,
    offset: f64,
    coefficients: [[f64; 3]; BINS],
    /// Fixed-length heap storage owned by this bank. Moving a bank transfers the allocation handle; the 32768-byte FFT workspace stays in place. Measurements reuse that allocation.
    fft: Box<[Complex]>,
}

impl Bank {
    fn new(sample_rate: u32, offset: f64) -> Self {
        // The offset shifts every carrier by the same number of Hz. Sample-clock mismatch scales carriers instead; the 6 Hz neighbours cover about 2200 ppm of it at the 2672 Hz top carrier. A proportional probe is not added: at offsets above 25 Hz it would land on the true tone of an adjacent value in the upper group.
        let mut coefficients = [[0.0; 3]; BINS];
        for (index, values) in coefficients.iter_mut().enumerate() {
            let centre = BASE_HZ + STEP_HZ * index as f64 + offset;
            for (value, local) in values.iter_mut().zip([-6.0, 0.0, 6.0]) {
                *value = coefficient(centre + local, sample_rate);
            }
        }

        Self {
            sample_rate,
            offset,
            coefficients,
            fft: vec![Complex::default(); FFT_SIZE].into_boxed_slice(),
        }
    }

    fn exact_grid(&self, samples: &[i16]) -> bool {
        self.sample_rate == SAMPLE_RATE
            && self.offset == 0.0
            && matches!(samples.len(), 1024 | 2048)
    }

    fn fft_spectrum(&mut self, samples: &[i16]) -> Spectrum {
        for (value, &sample) in self.fft.iter_mut().zip(samples) {
            *value = Complex { real: sample as f64, imaginary: 0.0 };
        }
        fft(&mut self.fft[..samples.len()]);

        let stride = samples.len() / ANALYSIS;
        let mut out = [0.0; BINS];
        for (index, value) in out.iter_mut().enumerate() {
            *value = self.fft[(10 + index) * stride].power();
        }
        out
    }

    /// Scores the start comb under coarse additive offsets of step * 23.4375 Hz and returns the best (step, score, errors). Fewer errors win, then the higher score.
    /// At 48000 Hz a 1024-sample observation is zero-padded to 2048 points, so one transform holds every hypothesis at half-bin spacing. Other rates and lengths measure each hypothesis with Goertzel filters. Only the 32 comb bins are evaluated. The offset of this bank is not applied.
    fn screen(&mut self, samples: &[i16], steps: std::ops::RangeInclusive<i32>) -> (i32, f64, usize) {
        let padded = self.sample_rate == SAMPLE_RATE && samples.len() == ANALYSIS;
        if padded {
            for (index, value) in self.fft.iter_mut().enumerate() {
                let real = samples.get(index).map_or(0.0, |sample| *sample as f64);
                *value = Complex { real, imaginary: 0.0 };
            }
            fft(&mut self.fft);
        }

        let mut best = (0, f64::NEG_INFINITY, usize::MAX);
        for step in steps {
            let mut powers = [0.0; BINS];
            for (bin, value) in powers.iter_mut().enumerate().take(32) {
                *value = if padded {
                    // Carrier zero sits at index 20 of the padded transform; one step is one index.
                    self.fft[(20 + 2 * bin as i32 + step) as usize].power()
                } else {
                    let frequency = BASE_HZ + STEP_HZ * (bin as f64 + step as f64 * 0.5);
                    power(samples, coefficient(frequency, self.sample_rate))
                };
            }
            let (score, errors) = comb_score(&powers, &START);
            if errors < best.2 || errors == best.2 && score > best.1 {
                best = (step, score, errors);
            }
        }
        best
    }

    /// Full spectrum with targeted tolerance outside the exact FFT grid.
    fn measure(&mut self, samples: &[i16]) -> Spectrum {
        if self.exact_grid(samples) {
            return self.fft_spectrum(samples);
        }

        let mut out: Spectrum = [0.0; BINS];
        for (index, value) in out.iter_mut().enumerate() {
            for &coefficient in &self.coefficients[index] {
                *value = (*value).max(power(samples, coefficient));
            }
        }
        out
    }

    fn expected(&self, samples: &[i16], bin: usize) -> f64 {
        power(samples, self.coefficients[bin][1])
    }
}

fn comb_score(powers: &Spectrum, pattern: &[usize; 16]) -> (f64, usize) {
    let mut score = 0.0;
    let mut errors = 0usize;

    for pair in 0..16 {
        let low = pair * 2;
        let expected = if pattern.contains(&low) { low } else { low + 1 };
        let other = if expected == low { low + 1 } else { low };
        let difference = powers[expected] - powers[other];

        score += difference / (powers[expected] + powers[other] + 1.0);
        errors += usize::from(difference < 0.0);
    }
    (score / 16.0, errors)
}

fn verify_comb(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    bank: &mut Bank,
    pattern: &[usize; 16],
) -> Option<f64> {
    let wanted = scaled(ANALYSIS, sample_rate);
    let mut accepted = 0usize;
    let mut score = 0.0;

    for probe in PROBES {
        let start = origin.checked_add(scaled(probe * ANALYSIS, sample_rate))?;
        let observed = samples.get(start..start.checked_add(wanted)?)?;
        let (measured, errors) = comb_score(&bank.measure(observed), pattern);

        accepted += usize::from(measured >= 0.10 && errors <= 5);
        score += measured;
    }
    (accepted >= 4).then_some(score / PROBES.len() as f64)
}

/// Refines a coarse additive carrier offset on one stable comb observation.
/// Candidates lie within 12 Hz of coarse in 3 Hz steps, which spans half the 23.4375 Hz screening step; a bank adds its 6 Hz neighbours on top. The result is in Hz. A coarse value of nought can return exactly nought, which keeps the exact-grid transform path. Symbol timing is the nominal Radio timing.
fn estimate_offset(samples: &[i16], sample_rate: u32, coarse: f64) -> f64 {
    let mut best = (coarse, f64::NEG_INFINITY);

    for index in -4..=4 {
        let offset = coarse + index as f64 * 3.0;
        let mut powers = [0.0; BINS];

        for (bin, value) in powers.iter_mut().enumerate().take(32) {
            let frequency = BASE_HZ + STEP_HZ * bin as f64 + offset;
            *value = power(samples, coefficient(frequency, sample_rate));
        }
        let (score, _) = comb_score(&powers, &START);
        if score > best.1 {
            best = (offset, score);
        }
    }
    best.0
}

fn marker_score(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    profile: ChordProfile,
    bank: &mut Bank,
) -> Option<(f64, usize)> {
    let frame_step = step(sample_rate, profile);
    let mut score = 0.0;
    let mut errors = 0usize;

    for (index, chord) in profile.start_markers().iter().enumerate() {
        let observed = analysis_window(
            samples, origin, index, sample_rate, frame_step, 0, profile,
        )?;
        let powers = bank.measure(observed);

        for group in 0..GROUPS {
            let expected = chord[group] as usize;
            let selected = powers[group * VALUES + expected];
            let alternative = (0..VALUES)
                .filter(|value| *value != expected)
                .map(|value| powers[group * VALUES + value])
                .fold(0.0f64, f64::max);
            let difference = selected - alternative;

            score += difference / (selected + alternative + 1.0);
            errors += usize::from(difference < 0.0);
        }
    }
    Some((score / (4 * GROUPS) as f64, errors))
}

fn quick_marker(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    profile: ChordProfile,
    bank: &Bank,
) -> Option<f64> {
    let frame_step = step(sample_rate, profile);
    let mut score = 0.0;

    for (index, chord) in profile.start_markers().iter().take(2).enumerate() {
        let observed = analysis_window(
            samples, origin, index, sample_rate, frame_step, 0, profile,
        )?;
        let energy = observed.iter().map(|sample| {
            let value = *sample as f64;
            value * value
        }).sum::<f64>();
        if energy <= 1.0 {
            return None;
        }

        let expected = (0..GROUPS).map(|group| {
            bank.expected(observed, group * VALUES + chord[group] as usize)
        }).sum::<f64>();
        score += expected / (observed.len() as f64 * energy);
    }
    Some(score * 0.5)
}

fn internal_marker(
    samples: &[i16],
    expected: usize,
    sample_rate: u32,
    bank: &mut Bank,
) -> Option<(usize, f64, ChordProfile)> {
    let margin = scaled(ANALYSIS * 3, sample_rate);
    let mut selected: Option<(usize, f64, usize, ChordProfile)> = None;

    for profile in ChordProfile::ALL {
        let frame_step = step(sample_rate, profile);
        let length = boundary(0, 4, frame_step);
        let Some(maximum) = samples.len().checked_sub(length) else {
            continue;
        };
        let low = expected.saturating_sub(margin);
        let high = expected.saturating_add(margin).min(maximum);
        if low > high {
            continue;
        }

        let coarse_step = (frame_step / 8.0).round().max(1.0) as usize;
        let mut coarse: Option<(usize, f64)> = None;
        for origin in (low..=high).step_by(coarse_step) {
            let Some(score) = quick_marker(
                samples, origin, sample_rate, profile, bank,
            ) else {
                continue;
            };
            if coarse.map_or(true, |(_, old)| score > old) {
                coarse = Some((origin, score));
            }
        }

        let Some((origin, score)) = coarse else {
            continue;
        };
        if score < 0.08 {
            continue;
        }

        let fine_low = origin.saturating_sub(coarse_step).max(low);
        let fine_high = origin.saturating_add(coarse_step).min(high);
        let fine_step = (frame_step / 64.0).round().max(1.0) as usize;

        for candidate in (fine_low..=fine_high).step_by(fine_step) {
            let Some((score, errors)) = marker_score(
                samples, candidate, sample_rate, profile, bank,
            ) else {
                continue;
            };
            if score < 0.08 || errors > 4 {
                continue;
            }

            let replace = selected.map_or(true, |(_, old_score, old_errors, _)| {
                errors < old_errors || errors == old_errors && score > old_score
            });
            if replace {
                selected = Some((candidate, score, errors, profile));
            }
        }
    }
    selected.map(|(origin, score, _, profile)| (origin, score, profile))
}

/// Append-only search state. Reset it when the underlying PCM buffer is trimmed.
#[derive(Debug, Default)]
pub struct Search {
    sample_rate: u32,
    bank: Option<Bank>,
    next_origin: usize,
    checked: u64,
    candidates: u64,
    best_comb: f64,
}

impl Search {
    /// Moves the monotonic cursor into a buffer with its leading samples removed.
    /// discard is a PCM sample count. Previously checked origins stay consumed. The retained bank and diagnostic counters belong to the same continuous source. If removal passes an unchecked origin, search begins at the new buffer boundary. A source discontinuity still requires a newly constructed Search.
    pub fn rebase(&mut self, discard: usize) {
        self.next_origin = self.next_origin.saturating_sub(discard);
    }

    pub fn summary(&self) -> String {
        format!(
            "Radio scan {} | best comb {:.3} | candidates {}",
            self.checked, self.best_comb, self.candidates,
        )
    }

    pub fn poll(
        &mut self,
        samples: &[i16],
        sample_rate: u32,
    ) -> Option<(usize, f64, f64, ChordProfile)> {
        if self.sample_rate != sample_rate {
            *self = Self {
                sample_rate,
                bank: Some(Bank::new(sample_rate, 0.0)),
                ..Self::default()
            };
        }

        let comb = scaled(COMB_SAMPLES, sample_rate);
        // internal_marker examines origins through expected + marker_margin. Each origin also needs four complete symbols. Availability must cover that entire neighborhood at the longest retained profile before the monotonic cursor can consume a candidate.
        let marker_margin = scaled(ANALYSIS * 3, sample_rate);
        let marker_samples = boundary(
            0, 4, step(sample_rate, ChordProfile::Robust),
        );
        let required = comb + marker_margin + marker_samples;
        let maximum = samples.len().checked_sub(required)?;
        let wanted = scaled(ANALYSIS, sample_rate);
        let stride = wanted;

        while self.next_origin <= maximum {
            let origin = self.next_origin;
            self.next_origin = self.next_origin.saturating_add(stride);
            self.checked = self.checked.saturating_add(1);

            let centre = origin + scaled(PROBES[2] * ANALYSIS, sample_rate);
            let observed = samples.get(centre..centre.checked_add(wanted)?)?;
            let bank = self.bank.as_mut()?;
            let (step, score, errors) = bank.screen(observed, -SCREEN_STEPS..=SCREEN_STEPS);
            self.best_comb = self.best_comb.max(score);

            if score < 0.10 || errors > 5 {
                continue;
            }
            // The other probes must show the comb under the same coarse offset before a corrected bank is allocated. The centre probe already counts as one.
            let mut accepted = 1usize;
            for probe in PROBES {
                if probe == PROBES[2] {
                    continue;
                }
                let start = origin + scaled(probe * ANALYSIS, sample_rate);
                let window = samples.get(start..start.checked_add(wanted)?)?;
                let (_, score, errors) = bank.screen(window, step..=step);
                accepted += usize::from(score >= 0.10 && errors <= 5);
            }
            if accepted < 4 {
                continue;
            }
            self.candidates = self.candidates.saturating_add(1);

            let offset = estimate_offset(observed, sample_rate, step as f64 * STEP_HZ * 0.5);
            let mut corrected_bank = Bank::new(sample_rate, offset);
            let Some(confidence) = verify_comb(
                samples, origin, sample_rate, &mut corrected_bank, &START,
            ) else {
                continue;
            };
            if let Some((start, marker_confidence, profile)) = internal_marker(
                samples, origin + comb, sample_rate, &mut corrected_bank,
            ) {
                return Some((
                    start,
                    confidence.min(marker_confidence),
                    offset,
                    profile,
                ));
            }
        }
        None
    }
}

#[derive(Debug)]
struct Observation {
    /// Compensated powers used by symbol decisions.
    powers: [Spectrum; SHIFTS.len()],
    valid: [bool; SHIFTS.len()],
    /// Uncompensated centre observation used by diagnostic readouts.
    raw_centre: Spectrum,
}

#[derive(Debug, Default)]
pub struct DataCache {
    key: Option<(usize, u32, u64, u64, u8)>,
    bank: Option<Bank>,
    observations: Vec<Observation>,
    response: crate::radio_gain::Response,
}

/// Measures three stable parts of the canonical comb preceding data.
/// origin points to the first data chord. Four internal-marker chords and the retained comb duration locate its training interval. Training uses the canonical comb alone. Failure to locate complete observations leaves compensation disabled.
fn estimate_response(
    samples: &[i16],
    origin: usize,
    sample_rate: u32,
    frame_step: f64,
    bank: &mut Bank,
) -> crate::radio_gain::Response {
    let Some(marker_start) = origin.checked_sub(boundary(0, 4, frame_step)) else {
        return crate::radio_gain::Response::default();
    };
    let Some(comb_start) = marker_start.checked_sub(scaled(COMB_SAMPLES, sample_rate)) else {
        return crate::radio_gain::Response::default();
    };

    let wanted = scaled(ANALYSIS, sample_rate);
    let mut observations = [[0.0; BINS]; 3];

    for (observation, probe) in observations.iter_mut().zip([4, 8, 12]) {
        let start = comb_start.saturating_add(scaled(probe * ANALYSIS, sample_rate));
        let Some(observed) = samples.get(start..start.saturating_add(wanted)) else {
            return crate::radio_gain::Response::default();
        };
        *observation = bank.measure(observed);
    }

    crate::radio_gain::Response::from_comb(&observations)
}

fn decisions(
    powers: &Spectrum,
    suppressed: &[u8; GROUPS],
) -> ([u8; GROUPS], [f64; GROUPS]) {
    let mut values = [0u8; GROUPS];
    let mut certainty = [0.0f64; GROUPS];

    for group in 0..GROUPS {
        let mut best = -1.0;
        let mut second = -1.0;
        for value in 0..VALUES {
            if suppressed[group] as usize == value {
                continue;
            }
            let measured = powers[group * VALUES + value];
            if measured > best {
                second = best;
                best = measured;
                values[group] = value as u8;
            } else if measured > second {
                second = measured;
            }
        }
        let second = second.max(0.0);
        certainty[group] = (best - second) / (best + second + 1.0);
    }
    (values, certainty)
}

impl DataCache {
    /// Summarizes the centred observations covering the first RS header.
    /// Winning power is averaged within each group and expressed relative to the strongest group. Gap is the mean winning-versus-runner-up ratio. Low confidence uses 0.40. These are observed winners from the received signal.
    /// This reads existing cached spectra. The persistent-bin suppression mask is left empty.
    pub fn header_summary(&self) -> String {
        use std::fmt::Write;

        let mut winning = [0.0f64; GROUPS];
        let mut gaps = [0.0f64; GROUPS];
        let mut low = [0usize; GROUPS];
        let mut count = 0usize;

        for observation in self.observations.iter().take(22) {
            if !observation.valid[2] {
                continue;
            }
            count += 1;
            let powers = &observation.raw_centre;
            let (values, confidence) = decisions(powers, &[u8::MAX; GROUPS]);

            for group in 0..GROUPS {
                let selected = values[group] as usize;
                let best = powers[group * VALUES + selected];
                let second = (0..VALUES)
                    .filter(|value| *value != selected)
                    .map(|value| powers[group * VALUES + value])
                    .fold(0.0f64, f64::max);

                winning[group] += best;
                gaps[group] += 10.0 * ((best + 1.0) / (second + 1.0)).log10();
                low[group] += usize::from(confidence[group] < 0.40);
            }
        }

        if count == 0 {
            return "Radio header spectra unavailable".to_string();
        }
        let reference = winning.iter().copied().fold(0.0f64, f64::max);
        let mut text = String::with_capacity(256);

        for group in 0..GROUPS {
            if group != 0 {
                text.push('\n');
            }
            let relative = 10.0 * (
                (winning[group] + 1.0) / (reference + 1.0)
            ).log10();
            let _ = write!(
                text,
                "Header group {}: power={:+.1} dB relative; gap={:.1} dB; low={}/{}",
                group,
                relative,
                gaps[group] / count as f64,
                low[group],
                count,
            );
        }
        text.push('\n');
        text.push_str(&self.response.summary());
        text
    }

    pub fn decode(
        &mut self,
        samples: &[i16],
        origin: usize,
        byte_count: usize,
        sample_rate: u32,
        offset: f64,
        frame_step: f64,
        profile: ChordProfile,
    ) -> Option<(Vec<u8>, Vec<f64>)> {
        let key = (
            origin, sample_rate, offset.to_bits(),
            frame_step.to_bits(), profile.code(),
        );
        if self.key != Some(key) {
            self.key = Some(key);
            self.bank = Some(Bank::new(sample_rate, offset));
            self.observations.clear();
            self.response = estimate_response(
                samples, origin, sample_rate, frame_step,
                self.bank.as_mut().unwrap(),
            );
        }
        let nibbles = byte_count.checked_mul(2)?;
        let chords = nibbles / GROUPS + usize::from(nibbles % GROUPS != 0);

        while self.observations.len() < chords {
            let index = self.observations.len();
            let mut observation = Observation {
                powers: [[0.0; BINS]; SHIFTS.len()],
                valid: [false; SHIFTS.len()],
                raw_centre: [0.0; BINS],
            };

            for (slot, &shift) in SHIFTS.iter().enumerate() {
                if let Some(observed) = analysis_window(
                    samples, origin, index, sample_rate,
                    frame_step, shift, profile,
                ) {
                    let mut powers = self.bank.as_mut().unwrap().measure(observed);
                    if slot == 2 {
                        observation.raw_centre = powers;
                    }
                    self.response.apply(&mut powers);
                    observation.powers[slot] = powers;
                    observation.valid[slot] = true;
                }
            }
            if !observation.valid.iter().any(|valid| *valid) {
                return None;
            }
            self.observations.push(observation);
        }

        let mut counts = [[0usize; VALUES]; GROUPS];
        let mut confident = [0usize; GROUPS];
        for observation in self.observations.iter().take(chords) {
            if !observation.valid[2] {
                continue;
            }
            let (values, certainty) =
                decisions(&observation.powers[2], &[u8::MAX; GROUPS]);
            for group in 0..GROUPS {
                if certainty[group] >= 0.18 {
                    counts[group][values[group] as usize] += 1;
                    confident[group] += 1;
                }
            }
        }

        let mut suppressed = [u8::MAX; GROUPS];
        for group in 0..GROUPS {
            if confident[group] < 7 {
                continue;
            }
            let (value, count) = counts[group].iter().copied()
                .enumerate().max_by_key(|(_, count)| *count)?;
            if count * 100 >= confident[group] * 60 {
                suppressed[group] = value as u8;
            }
        }

        let mut values = Vec::with_capacity(chords * GROUPS);
        let mut certainty = Vec::with_capacity(chords * GROUPS);

        for observation in self.observations.iter().take(chords) {
            let mut selected = None;
            for slot in 0..SHIFTS.len() {
                if !observation.valid[slot] {
                    continue;
                }
                let (decoded, confidence) =
                    decisions(&observation.powers[slot], &suppressed);
                let quality = confidence.iter().sum::<f64>() / GROUPS as f64;
                if selected.as_ref().map_or(
                    true,
                    |(_, _, old): &([u8; GROUPS], [f64; GROUPS], f64)| quality > *old,
                ) {
                    selected = Some((decoded, confidence, quality));
                }
            }
            let (decoded, confidence, _) = selected?;
            values.extend_from_slice(&decoded);
            certainty.extend_from_slice(&confidence);
        }

        let mut wire = Vec::with_capacity(byte_count);
        let mut confidence = Vec::with_capacity(byte_count);
        for index in 0..byte_count {
            wire.push(
                ((values[index * 2] << 4) | values[index * 2 + 1])
                    ^ whitening(index),
            );
            confidence.push(certainty[index * 2].min(certainty[index * 2 + 1]));
        }
        Some((wire, confidence))
    }
}

fn whitening(index: usize) -> u8 {
    let mut value = index as u32 ^ 0x9E37_79B9;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    value as u8
}

#[derive(Debug, Default)]
pub struct EndScanner {
    next_origin: Option<usize>,
    bank: Option<Bank>,
}

impl EndScanner {
    pub fn poll(
        &mut self,
        samples: &[i16],
        start: usize,
        sample_rate: u32,
        profile: ChordProfile,
        offset: f64,
    ) -> bool {
        let frame_step = step(sample_rate, profile);
        let fade = scaled(profile.fade_samples(), sample_rate);
        let minimum = boundary(start, 4 + 22 + 2, frame_step) + fade;
        let maximum = boundary(start, 4 + 192 + 2, frame_step) + fade;
        let comb = scaled(COMB_SAMPLES, sample_rate);
        let wanted = scaled(ANALYSIS, sample_rate);
        let scan_step = (wanted / 2).max(1);

        if self.bank.is_none() {
            self.bank = Some(Bank::new(sample_rate, offset));
        }
        let bank = self.bank.as_mut().unwrap();
        let mut origin = self.next_origin.unwrap_or(minimum);

        while origin <= maximum && origin.saturating_add(comb) <= samples.len() {
            let centre = origin + scaled(PROBES[2] * ANALYSIS, sample_rate);
            let observed = &samples[centre..centre + wanted];
            let (score, errors) = comb_score(&bank.measure(observed), &END);

            if score >= 0.10 && errors <= 5
                && verify_comb(samples, origin, sample_rate, bank, &END).is_some()
            {
                self.next_origin = Some(origin);
                return true;
            }
            origin = origin.saturating_add(scan_step);
        }
        self.next_origin = Some(origin);
        samples.len() >= maximum.saturating_add(comb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bank_value_excludes_its_fixed_fft_workspace() {
        assert!(std::mem::size_of::<Bank>() <= 4096);

        let mut bank = Bank::new(SAMPLE_RATE, 0.0);
        assert_eq!(bank.fft.len(), FFT_SIZE);
        let address = bank.fft.as_ptr();

        for length in [1024, 2048, 1024] {
            let samples = vec![0i16; length];
            let spectrum = bank.measure(&samples);
            assert!(spectrum.iter().all(|power| *power == 0.0));
            assert_eq!(bank.fft.as_ptr(), address);
            assert_eq!(bank.fft.len(), FFT_SIZE);
        }
    }

    #[test]
    fn exact_radio_fft_bins_match_goertzel_power() {
        for length in [1024, 2048] {
            let samples: Vec<i16> = (0..length).map(|index| {
                let time = index as f64 / SAMPLE_RATE as f64;
                (
                    4000.0 * (2.0 * PI * 843.75 * time + 0.37).sin()
                        + 1700.0 * (2.0 * PI * 2109.375 * time + 1.1).sin()
                ).round() as i16
            }).collect();

            let mut bank = Bank::new(SAMPLE_RATE, 0.0);
            let measured = bank.measure(&samples);

            for index in 0..BINS {
                let expected = power(
                    &samples,
                    coefficient(BASE_HZ + STEP_HZ * index as f64, SAMPLE_RATE),
                );
                let error = (measured[index] - expected).abs();
                assert!(
                    error / expected.max(1.0) < 1e-5,
                    "FFT mismatch at Radio bin {}", index,
                );
            }
        }
    }

    #[test]
    fn candidate_cursor_waits_for_the_complete_forward_marker_neighborhood() {
        let comb = scaled(COMB_SAMPLES, SAMPLE_RATE);
        let margin = scaled(ANALYSIS * 3, SAMPLE_RATE);
        let markers = boundary(
            0, 4, step(SAMPLE_RATE, ChordProfile::Robust),
        );
        let required = comb + margin + markers;
        let mut search = Search::default();

        // The comb and nominal symbols cover less than the neighborhood used by internal_marker, so the cursor stays at origin zero.
        let mut samples = vec![0i16; comb + markers];
        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        assert_eq!(search.next_origin, 0);
        assert_eq!(search.checked, 0);

        samples.resize(required - 1, 0);
        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        assert_eq!(search.next_origin, 0);
        assert_eq!(search.checked, 0);

        // One complete origin is now available. Silence rejects it normally, and repeated polling leaves the checked count at one.
        samples.push(0);
        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        assert_eq!(search.checked, 1);
        assert_eq!(search.next_origin, scaled(ANALYSIS, SAMPLE_RATE));

        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        assert_eq!(search.checked, 1);
    }

    #[test]
    fn streamed_acquisition_survives_origins_shifted_against_the_search_grid() {
        // One CRC-protected control codeword provides a complete waveform built directly from a record.
        let mut record = [0u8; crate::chord::RS_DATA_BYTES];
        record[0] = 0xA1;
        let crc = crate::protocol::crc16(&record[..22]);
        record[22..].copy_from_slice(&crc.to_le_bytes());

        for profile in ChordProfile::ALL {
            let waveform = crate::radio::modulate_code_blocks(
                &[record], profile,
            ).unwrap();

            for leading_samples in [0usize, 127, 701, 1023] {
                let mut samples = vec![0i16; leading_samples];
                samples.extend_from_slice(&waveform);

                let mut search = Search::default();
                let mut end = 0usize;
                let mut acquired = None;

                for chunk in samples.chunks(2048) {
                    end += chunk.len();
                    if let Some(lock) = search.poll(&samples[..end], SAMPLE_RATE) {
                        acquired = Some(lock);
                        break;
                    }
                }

                let lock = acquired.unwrap_or_else(|| {
                    panic!(
                        "profile {} with {} leading samples missed acquisition: {}",
                        profile.code(), leading_samples, search.summary(),
                    )
                });
                assert_eq!(lock.3, profile);

                let expected = leading_samples
                    + SAMPLE_RATE as usize * 60 / 1000
                    + COMB_SAMPLES;
                assert!(
                    lock.0.abs_diff(expected) <= scaled(ANALYSIS * 3, SAMPLE_RATE),
                    "internal marker coordinate {} differs from expected {}",
                    lock.0, expected,
                );
            }
        }
    }

    #[test]
    fn additive_carrier_offsets_pass_the_screen_and_are_estimated() {
        for shift in [-55.0f64, -35.0, 0.0, 20.0, 35.0, 55.0] {
            let samples: Vec<i16> = (0..ANALYSIS).map(|index| {
                let time = index as f64 / SAMPLE_RATE as f64;
                START.iter().map(|&bin| {
                    let frequency = BASE_HZ + STEP_HZ * bin as f64 + shift;
                    1000.0 * (2.0 * PI * frequency * time + bin as f64 * 1.7).sin()
                }).sum::<f64>().round() as i16
            }).collect();

            let mut bank = Bank::new(SAMPLE_RATE, 0.0);
            let (step, score, errors) = bank.screen(&samples, -SCREEN_STEPS..=SCREEN_STEPS);
            assert!(score >= 0.10 && errors <= 5, "screen rejected {} Hz", shift);

            let offset = estimate_offset(&samples, SAMPLE_RATE, step as f64 * STEP_HZ * 0.5);
            assert!((offset - shift).abs() <= 6.0, "{} Hz estimated as {}", shift, offset);
        }
    }

    #[test]
    fn silence_search_does_not_repeat_complete_positions() {
        let samples = vec![0i16; SAMPLE_RATE as usize * 2];
        let mut search = Search::default();
        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        let checked = search.checked;
        assert!(checked > 0);

        assert!(search.poll(&samples, SAMPLE_RATE).is_none());
        assert_eq!(search.checked, checked);
    }

    #[test]
    fn each_radio_profile_has_acquirable_start_markers() {
        let burst = crate::stream::start_send(
            crate::protocol::FrameKind::Text,
            b"Radio acquisition",
            ChordProfile::Normal,
        ).unwrap();
        crate::stream::close_send(burst.session_id);

        for profile in ChordProfile::ALL {
            let samples = crate::radio::modulate_code_blocks(
                &burst.blocks, profile,
            ).unwrap();
            let lock = Search::default().poll(&samples, SAMPLE_RATE).unwrap();
            assert_eq!(lock.3, profile);
        }
    }

    #[test]
    fn requested_prefix_reuses_cached_chord_observations() {
        let samples = vec![0i16; 8192];
        let mut cache = DataCache::default();

        cache.decode(
            &samples, 0, 3, SAMPLE_RATE, 0.0, 2048.0, ChordProfile::Normal,
        ).unwrap();
        assert_eq!(cache.observations.len(), 2);

        cache.decode(
            &samples, 0, 6, SAMPLE_RATE, 0.0, 2048.0, ChordProfile::Normal,
        ).unwrap();
        assert_eq!(cache.observations.len(), 4);

        cache.decode(
            &samples, 0, 3, SAMPLE_RATE, 0.0, 2048.0, ChordProfile::Normal,
        ).unwrap();
        assert_eq!(cache.observations.len(), 4);
    }
}