//! Radio first-header observations from received evidence.
//! The receiver retains its dewhitened hard codeword, confidence and candidate validation counts. Acquisition, frequency decisions, erasure selection and correction run independently of these diagnostic records.
//! PCM statistics cover the acquired header symbol interval after application input gain. Separate native-input meters describe samples before that gain. Rail occupancy counts exact signed 16-bit endpoints. It is evidence of saturated PCM values.
//! Hard codeword bytes are observations. Candidate bytes become accepted after the existing CRC and header-count checks.
//! Each new header observation clears previous candidate statistics. Storage uses fixed arrays. Description strings are constructed after a decoder operation, outside sample and tone loops.

use std::fmt::Write;

use crate::chord::{RS_BLOCK_BYTES, RS_DATA_BYTES};

#[derive(Debug)]
pub struct HeaderTrace {
    state: &'static str,
    wire: Option<[u8; RS_BLOCK_BYTES]>,
    confidence: [f64; RS_BLOCK_BYTES],
    candidate: Option<[u8; RS_DATA_BYTES]>,
    attempts: usize,
    bad_crc: usize,
    bad_count: usize,
    corrected: usize,
    pcm_samples: usize,
    pcm_rms_dbfs: f64,
    pcm_peak_dbfs: f64,
    pcm_rails: usize,
}

impl Default for HeaderTrace {
    fn default() -> Self {
        Self {
            state: "pending",
            wire: None,
            confidence: [0.0; RS_BLOCK_BYTES],
            candidate: None,
            attempts: 0,
            bad_crc: 0,
            bad_count: 0,
            corrected: 0,
            pcm_samples: 0,
            pcm_rms_dbfs: -120.0,
            pcm_peak_dbfs: -120.0,
            pcm_rails: 0,
        }
    }
}

impl HeaderTrace {
    /// Records hard decisions before any correction candidate is evaluated.
    /// pcm covers complete header symbols, including their transition samples. Recorded audio is already scaled by the application's input gain.
    pub fn observe(&mut self, wire: &[u8], confidence: &[f64], pcm: &[i16]) {
        assert_eq!(wire.len(), RS_BLOCK_BYTES);
        assert_eq!(confidence.len(), RS_BLOCK_BYTES);
        *self = Self::default();

        let mut recorded = [0u8; RS_BLOCK_BYTES];
        recorded.copy_from_slice(wire);
        self.wire = Some(recorded);
        self.confidence.copy_from_slice(confidence);
        self.state = "observed";
        self.pcm_samples = pcm.len();

        if !pcm.is_empty() {
            let mut energy = 0.0f64;
            let mut peak = 0.0f64;
            for &sample in pcm {
                let value = sample as f64 / 32768.0;
                energy += value * value;
                peak = peak.max(value.abs());
                self.pcm_rails += usize::from(
                    sample == i16::MIN || sample == i16::MAX,
                );
            }
            self.pcm_rms_dbfs =
                20.0 * (energy / pcm.len() as f64).sqrt().max(1e-6).log10();
            self.pcm_peak_dbfs = 20.0 * peak.max(1e-6).log10();
        }
    }

    /// Counts candidate checks; acceptance stays with the caller.
    pub fn candidate(
        &mut self,
        data: &[u8; RS_DATA_BYTES],
        crc_valid: bool,
        count_valid: bool,
    ) {
        self.attempts += 1;
        self.bad_crc += usize::from(!crc_valid);
        self.bad_count += usize::from(!count_valid);
        self.candidate = Some(*data);
    }

    pub fn accepted(&mut self, data: &[u8; RS_DATA_BYTES], corrected: usize) {
        self.state = "accepted";
        self.corrected = corrected;
        self.candidate = Some(*data);
    }

    pub fn rejected(&mut self) {
        self.state = if self.bad_crc != 0 {
            "crc-candidates"
        } else if self.bad_count != 0 {
            "count-candidates"
        } else {
            "rs"
        };
    }

    /// Emits bounded lines suitable for the existing receive journal.
    /// Low-confidence positions use the RS erasure-selection threshold 0.40. Their count is a confidence statistic.
    pub fn describe(&self) -> String {
        let mut text = String::with_capacity(512);
        let low = self.confidence.iter().filter(|confidence| {
            !confidence.is_finite() || **confidence < 0.40
        }).count();

        let _ = writeln!(
            text,
            "Radio header={} candidates={} bad-CRC={} bad-count={} corrected={} low={}",
            self.state, self.attempts, self.bad_crc, self.bad_count,
            self.corrected, low,
        );

        let rail_share = if self.pcm_samples == 0 {
            0.0
        } else {
            self.pcm_rails as f64 * 100.0 / self.pcm_samples as f64
        };
        let _ = writeln!(
            text,
            "Header PCM after gain: {:.1} RMS / {:.1} peak dBFS; rails={}/{} ({:.3}%)",
            self.pcm_rms_dbfs, self.pcm_peak_dbfs,
            self.pcm_rails, self.pcm_samples, rail_share,
        );

        if let Some(wire) = &self.wire {
            text.push_str("Hard codeword: ");
            for byte in wire {
                let _ = write!(text, "{:02X}", byte);
            }
            text.push('\n');
        }
        if let Some(candidate) = &self.candidate {
            text.push_str("Last candidate: ");
            for byte in candidate {
                let _ = write!(text, "{:02X}", byte);
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_statistics_distinguish_rails_and_candidate_rejection() {
        let mut trace = HeaderTrace::default();
        let mut confidence = [1.0; RS_BLOCK_BYTES];
        confidence[7] = 0.0;

        trace.observe(
            &[0; RS_BLOCK_BYTES], &confidence,
            &[i16::MIN, 0, i16::MAX],
        );
        trace.candidate(&[0; RS_DATA_BYTES], false, true);
        trace.rejected();

        assert_eq!(trace.pcm_rails, 2);
        assert_eq!(trace.pcm_samples, 3);
        assert_eq!(trace.bad_crc, 1);
        assert_eq!(trace.bad_count, 0);
        assert!(trace.describe().contains("header=crc-candidates"));
        assert!(trace.describe().contains("low=1"));
    }

    #[test]
    fn another_header_does_not_retain_previous_failure_counters() {
        let mut trace = HeaderTrace::default();
        trace.observe(&[0; RS_BLOCK_BYTES], &[1.0; RS_BLOCK_BYTES], &[0; 8]);
        trace.candidate(&[0; RS_DATA_BYTES], false, false);
        trace.rejected();

        trace.observe(&[1; RS_BLOCK_BYTES], &[1.0; RS_BLOCK_BYTES], &[0; 8]);
        trace.candidate(&[2; RS_DATA_BYTES], true, true);
        trace.accepted(&[2; RS_DATA_BYTES], 3);

        assert_eq!(trace.attempts, 1);
        assert_eq!(trace.bad_crc, 0);
        assert_eq!(trace.bad_count, 0);
        assert_eq!(trace.corrected, 3);
        assert_eq!(trace.state, "accepted");
    }
}