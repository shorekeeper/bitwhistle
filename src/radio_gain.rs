//! Bounded carrier-power compensation from the known Radio start comb.
//! The start comb announces sixteen equal-amplitude tones in carrier bins zero through thirty-one. Three stable observations provide median power for each announced carrier. Its paired unannounced bin provides a local contamination check.
//! A training point is accepted only when announced power exceeds four times paired-bin power. At least eight points spanning both trained groups are required. Otherwise compensation remains disabled.
//! Accepted powers are interpolated in the logarithmic domain between known carrier positions. The correction normalizes them toward the median accepted pilot power, with a maximum magnitude of twelve decibels.
//! Compensation changes candidate powers used by the data detector. PCM, missing samples and nonlinear distortion are outside its scope. A twelve-decibel bound limits amplification of weak-bin noise and estimation errors. Deep attenuation remains a reception limitation.
//! The third Radio group has no carriers in this comb and remains uncorrected. Extrapolation outside accepted training points holds the nearest estimate. Training uses the known comb alone.
//! Raw centred spectra are retained separately by radio_dsp for diagnostics. Reports can therefore show physical attenuation even when compensated decision powers have a flatter response.

use crate::radio::{GROUPS, VALUES};

const BINS: usize = GROUPS * VALUES;
const TRAINED_BINS: usize = 32;
const PILOTS: [usize; 16] = [
    0, 3, 4, 7, 8, 11, 12, 15,
    16, 19, 20, 23, 24, 27, 28, 31,
];
const MAX_CORRECTION_DB: f64 = 12.0;

#[derive(Debug)]
pub struct Response {
    enabled: bool,
    points: usize,
    weights: [f64; BINS],
}

impl Default for Response {
    fn default() -> Self {
        Self {
            enabled: false,
            points: 0,
            weights: [1.0; BINS],
        }
    }
}

fn median_three(values: [f64; 3]) -> f64 {
    let mut values = values;
    values.sort_by(f64::total_cmp);
    values[1]
}

impl Response {
    /// Estimates a power correction from three stable received comb spectra.
    /// Input powers use the same detector bank as subsequent data observations. Finite positive power and paired-bin separation are checked before logarithms or interpolation are performed.
    pub fn from_comb(observations: &[[f64; BINS]; 3]) -> Self {
        let mut bins = [0usize; PILOTS.len()];
        let mut powers = [0.0f64; PILOTS.len()];
        let mut count = 0usize;
        let mut groups = [0usize; 2];

        for bin in PILOTS {
            let paired = bin ^ 1;
            let announced = median_three([
                observations[0][bin],
                observations[1][bin],
                observations[2][bin],
            ]);
            let alternative = median_three([
                observations[0][paired],
                observations[1][paired],
                observations[2][paired],
            ]);

            if !announced.is_finite()
                || !alternative.is_finite()
                || announced <= 1.0
                || announced <= alternative.max(0.0) * 4.0
            {
                continue;
            }

            bins[count] = bin;
            powers[count] = announced;
            groups[bin / VALUES] += 1;
            count += 1;
        }

        let mut response = Self::default();
        response.points = count;

        if count < 8
            || groups[0] < 3
            || groups[1] < 3
            || bins[0] > 4
            || bins[count - 1] < 27
        {
            return response;
        }

        let mut ordered = powers;
        ordered[..count].sort_by(f64::total_cmp);
        let reference = if count % 2 == 0 {
            (ordered[count / 2 - 1] + ordered[count / 2]) * 0.5
        } else {
            ordered[count / 2]
        };
        let reference_db = 10.0 * reference.log10();

        for bin in 0..TRAINED_BINS {
            let upper = bins[..count].partition_point(|point| *point < bin);
            let measured_db = if upper == 0 {
                10.0 * powers[0].log10()
            } else if upper == count {
                10.0 * powers[count - 1].log10()
            } else {
                let lower = upper - 1;
                let fraction = (bin - bins[lower]) as f64
                    / (bins[upper] - bins[lower]) as f64;
                let low_db = 10.0 * powers[lower].log10();
                let high_db = 10.0 * powers[upper].log10();
                low_db + (high_db - low_db) * fraction
            };

            let correction = (reference_db - measured_db)
                .clamp(-MAX_CORRECTION_DB, MAX_CORRECTION_DB);
            response.weights[bin] = 10f64.powf(correction / 10.0);
        }

        response.enabled = true;
        response
    }

    /// Applies the retained correction as one multiplication per bin.
    pub fn apply(&self, powers: &mut [f64; BINS]) {
        if self.enabled {
            for (power, weight) in powers.iter_mut().zip(&self.weights) {
                *power *= weight;
            }
        }
    }

    /// Describes power correction ranges while retaining the untrained group.
    pub fn summary(&self) -> String {
        if !self.enabled {
            return format!(
                "Radio compensation unavailable: {} usable comb pilots",
                self.points,
            );
        }

        let range = |group: usize| {
            let values = &self.weights[group * VALUES..(group + 1) * VALUES];
            let low = values.iter().copied().fold(f64::INFINITY, f64::min);
            let high = values.iter().copied().fold(0.0f64, f64::max);
            (10.0 * low.log10(), 10.0 * high.log10())
        };
        let first = range(0);
        let second = range(1);

        format!(
            "Radio compensation: {} pilots; G0 {:+.1}..{:+.1} dB; \
             G1 {:+.1}..{:+.1} dB; G2 untrained",
            self.points,
            first.0, first.1,
            second.0, second.1,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn training(mut power: impl FnMut(usize) -> f64) -> [[f64; BINS]; 3] {
        let mut observations = [[0.0; BINS]; 3];
        for bin in PILOTS {
            let value = power(bin);
            for observation in &mut observations {
                observation[bin] = value;
            }
        }
        observations
    }

    #[test]
    fn flat_comb_keeps_unit_weights() {
        let observations = training(|_| 1_000_000.0);
        let response = Response::from_comb(&observations);

        assert!(response.enabled);
        assert_eq!(response.points, 16);
        for weight in response.weights {
            assert!((weight - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn logarithmic_tilt_is_compensated_between_pilots() {
        let power = |bin: usize| {
            1_000_000.0 * 10f64.powf((-10.0 + bin as f64 * 0.25) / 10.0)
        };
        let response = Response::from_comb(&training(power));
        assert!(response.enabled);

        let mut spectrum = [1.0; BINS];
        for bin in 0..TRAINED_BINS {
            spectrum[bin] = power(bin);
        }
        response.apply(&mut spectrum);

        let reference = spectrum[0];
        for value in &spectrum[..TRAINED_BINS] {
            assert!((*value / reference - 1.0).abs() < 1e-10);
        }
        assert_eq!(&spectrum[TRAINED_BINS..], &[1.0; BINS - TRAINED_BINS]);
    }

    #[test]
    fn weak_training_does_not_enable_compensation() {
        let observations = [[1000.0; BINS]; 3];
        let response = Response::from_comb(&observations);
        assert!(!response.enabled);
    }

    #[test]
    fn correction_is_bounded_in_both_directions() {
        let response = Response::from_comb(&training(|bin| {
            if bin < 8 { 100.0 } else { 100_000_000.0 }
        }));
        assert!(response.enabled);

        for weight in response.weights {
            let db = 10.0 * weight.log10();
            assert!(db >= -MAX_CORRECTION_DB - 1e-9);
            assert!(db <= MAX_CORRECTION_DB + 1e-9);
        }
    }

    #[test]
    fn a_transient_observation_does_not_replace_the_median() {
        let mut observations = training(|_| 1_000_000.0);
        observations[1][0] *= 100.0;

        let response = Response::from_comb(&observations);
        assert!(response.enabled);
        assert!((response.weights[0] - 1.0).abs() < 1e-12);
    }
}