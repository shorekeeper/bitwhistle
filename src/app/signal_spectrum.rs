//! Sample-addressed short-time FFT observations for signal diagnostics.
//! The observation window contains 2048 samples. Requested rates from 1 through 120 Hz use a rational sample-clock schedule, independent of native PCM block boundaries. Fractional sample intervals alternate floor and ceiling hops; long-term cadence equals the requested rate.
//! The FIFO retains only samples required by the next observation. A source session, sequence or coordinate discontinuity clears it and seeds a new schedule. Diagnostic spectrum frames contain captured PCM only.
//! Window extraction is shared by CPU and GPU analysis. Every extracted frame carries its actual end coordinate and exactly 2048 application-scaled samples. A native block can produce several overlapping frames; each holds its own sample interval.
//! CPU FFT uses cached bit-reversal and twiddle tables. The Hann window and coherent sum are cached as well. Transform storage is reused between frames. Output contains 257 positive-frequency bins, covering 0 through 6000 Hz at 48000 Hz. Amplitude normalization describes sinusoidal peak dBFS.
//! This module is diagnostic only. Physical decoder windows, radio synchronization, pixel estimates and native audio ownership are independent of it.

use std::f64::consts::TAU;

use crate::audio::{BLOCK_SAMPLES, SAMPLE_RATE};

const SIZE: usize = 2048;
const BINS: usize = 257;

pub(super) struct Observation {
    pub end: u64,
    pub samples: Box<[i16; SIZE]>,
}

pub(super) struct Spectrum {
    pub end: u64,
    pub levels: [f32; BINS],
}

#[derive(Clone, Copy, Default)]
struct Complex {
    real: f64,
    imaginary: f64,
}

pub(super) struct Analyzer {
    session: u64,
    expected_sequence: u64,
    origin: u64,
    pub(super) pending: Vec<i16>,
    rate: u32,
    next_end: u64,
    remainder: u64,
    reverse: [usize; SIZE],
    rotations: [Complex; SIZE / 2],
    window: [f64; SIZE],
    window_sum: f64,
    transform: [Complex; SIZE],
}

impl Analyzer {
    pub fn new() -> Self {
        let mut reverse = [0usize; SIZE];
        for (index, destination) in reverse.iter_mut().enumerate() {
            *destination = (index as u32).reverse_bits() as usize >> (32 - 11);
        }

        let mut rotations = [Complex::default(); SIZE / 2];
        for (index, value) in rotations.iter_mut().enumerate() {
            let (imaginary, real) = (-TAU * index as f64 / SIZE as f64).sin_cos();
            *value = Complex { real, imaginary };
        }

        let mut window = [0.0f64; SIZE];
        for (index, value) in window.iter_mut().enumerate() {
            *value = 0.5 - 0.5 * (TAU * index as f64 / (SIZE - 1) as f64).cos();
        }
        let window_sum = window.iter().sum();

        Self {
            session: 0,
            expected_sequence: 0,
            origin: 0,
            pending: Vec::with_capacity(SIZE + BLOCK_SAMPLES),
            rate: 60,
            next_end: 0,
            remainder: 0,
            reverse,
            rotations,
            window,
            window_sum,
            transform: [Complex::default(); SIZE],
        }
    }

    /// Extracts every complete scheduled window from one contiguous PCM block.
    /// For rates below one nonoverlapping window per block, unused intervals can be discarded immediately. The retained origin still follows absolute sample coordinates, including when the FIFO becomes empty.
    pub fn windows(
        &mut self,
        session: u64,
        sequence: u64,
        samples: &[i16],
        rate: u32,
    ) -> Vec<Observation> {
        let rate = rate.clamp(1, 120);
        let start = sequence.saturating_mul(BLOCK_SAMPLES as u64);
        let reset = self.session != session
            || self.expected_sequence != sequence
            || self.origin.saturating_add(self.pending.len() as u64) != start
            || self.rate != rate;

        if reset {
            self.pending.clear();
            self.origin = start;
            self.next_end = start.saturating_add(SIZE as u64);
            self.remainder = 0;
        }

        self.session = session;
        self.expected_sequence = sequence.saturating_add(1);
        self.rate = rate;
        self.pending.extend_from_slice(samples);
        let available_end = self.origin + self.pending.len() as u64;
        let mut output = Vec::new();

        while self.next_end <= available_end {
            let first = self.next_end.saturating_sub(SIZE as u64);
            if first < self.origin {
                self.next_end = self.origin.saturating_add(SIZE as u64);
                continue;
            }

            let offset = (first - self.origin) as usize;
            let mut window = Box::new([0i16; SIZE]);
            window.copy_from_slice(&self.pending[offset..offset + SIZE]);
            output.push(Observation { end: self.next_end, samples: window });

            self.next_end = self.next_end.saturating_add(
                SAMPLE_RATE as u64 / rate as u64,
            );
            self.remainder += SAMPLE_RATE as u64 % rate as u64;
            if self.remainder >= rate as u64 {
                self.next_end = self.next_end.saturating_add(1);
                self.remainder -= rate as u64;
            }
        }

        let keep_from = self.next_end.saturating_sub(SIZE as u64)
            .min(available_end);
        let discard = keep_from.saturating_sub(self.origin) as usize;
        if discard != 0 {
            self.pending.drain(..discard);
            self.origin += discard as u64;
        }
        output
    }

    /// Measures one extracted window using retained FFT geometry and storage.
    pub fn measure(&mut self, observation: &Observation) -> Spectrum {
        for index in 0..SIZE {
            self.transform[index] = Complex {
                real: observation.samples[index] as f64 / 32768.0 * self.window[index],
                imaginary: 0.0,
            };
        }

        for index in 0..SIZE {
            let destination = self.reverse[index];
            if destination > index {
                self.transform.swap(index, destination);
            }
        }

        let mut width = 2usize;
        while width <= SIZE {
            let half = width / 2;
            let stride = SIZE / width;
            for base in (0..SIZE).step_by(width) {
                for offset in 0..half {
                    let rotation = self.rotations[offset * stride];
                    let first = self.transform[base + offset];
                    let second = self.transform[base + offset + half];
                    let real = second.real * rotation.real
                        - second.imaginary * rotation.imaginary;
                    let imaginary = second.real * rotation.imaginary
                        + second.imaginary * rotation.real;

                    self.transform[base + offset] = Complex {
                        real: first.real + real,
                        imaginary: first.imaginary + imaginary,
                    };
                    self.transform[base + offset + half] = Complex {
                        real: first.real - real,
                        imaginary: first.imaginary - imaginary,
                    };
                }
            }
            width *= 2;
        }

        let mut levels = [-120.0f32; BINS];
        for (index, value) in levels.iter_mut().enumerate() {
            let bin = self.transform[index];
            let factor = if index == 0 { 1.0 } else { 2.0 };
            let amplitude = bin.real.hypot(bin.imaginary) * factor / self.window_sum;
            *value = (20.0 * amplitude.max(1e-6).log10())
                .clamp(-120.0, 0.0) as f32;
        }
        Spectrum { end: observation.end, levels }
    }

    #[cfg(test)]
    pub fn push(
        &mut self,
        session: u64,
        sequence: u64,
        samples: &[i16],
        rate: u32,
    ) -> Vec<Spectrum> {
        self.windows(session, sequence, samples, rate).iter()
            .map(|observation| self.measure(observation)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_blocks_produce_multiple_distinct_overlapping_windows() {
        let mut analyzer = Analyzer::new();
        let first = analyzer.windows(1, 0, &[0; BLOCK_SAMPLES], 120);
        assert_eq!(first.len(), 1);
        let next = analyzer.windows(1, 1, &[1; BLOCK_SAMPLES], 120);

        assert_eq!(next.len(), 5);
        for pair in next.windows(2) {
            assert_eq!(pair[1].end - pair[0].end, 400);
            assert_ne!(pair[0].samples, pair[1].samples);
        }
    }

    #[test]
    fn rational_schedule_preserves_requested_rate_without_candidate_rounding() {
        for rate in [5, 40, 60, 100, 119, 120] {
            let mut analyzer = Analyzer::new();
            let mut count = 0usize;
            for sequence in 0..240 {
                count += analyzer.windows(
                    1, sequence, &[0; BLOCK_SAMPLES], rate,
                ).len();
            }

            let duration = (240 * BLOCK_SAMPLES - SIZE) as f64
                / SAMPLE_RATE as f64;
            let expected = (duration * rate as f64).floor() as usize + 1;
            assert!(count.abs_diff(expected) <= 1);
            assert!(analyzer.pending.len() < SIZE);
        }
    }

    #[test]
    fn lost_blocks_restart_the_schedule_instead_of_fabricating_windows() {
        let mut analyzer = Analyzer::new();
        analyzer.windows(1, 0, &[0; BLOCK_SAMPLES], 100);
        let result = analyzer.windows(1, 3, &[1; BLOCK_SAMPLES], 100);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].end, (4 * BLOCK_SAMPLES) as u64);
        assert!(result[0].samples.iter().all(|sample| *sample == 1));
    }

    #[test]
    fn fft_peak_matches_coherent_hann_normalization() {
        let samples: Vec<i16> = (0..SIZE).map(|index| {
            (32768.0 * 0.2 * (TAU * 64.0 * index as f64 / SIZE as f64).sin())
                .round() as i16
        }).collect();
        let result = Analyzer::new().push(1, 0, &samples, 100);
        assert!((result[0].levels[64] + 13.9794).abs() < 0.1);
    }
}