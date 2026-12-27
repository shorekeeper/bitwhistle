use crate::protocol::Frame;
use std::fmt;

#[derive(Debug)]
pub struct Demodulated {
    pub frame: Frame,
    pub start_sample: usize,
    pub confidence: f32,
    pub corrected_codewords: usize,
    pub frequency_offset_hz: f32,
    pub timing_drift_ppm: f32,
    pub end_marker_verified: bool,
    pub speed_profile: u8,
}

#[derive(Debug)]
pub enum LiveStatus {
    Listening {
        buffered_ms: u64,
    },
    Synchronized {
        confidence: f32,
        progress: f32,
    },
    Rejected {
        reason: &'static str,
        buffered_ms: u64,
        speed_profile: u8,
    },
    Frame(Demodulated),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModemError {
    InvalidSampleRate,
    OutputTooLarge,
}

impl fmt::Display for ModemError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => write!(formatter, "invalid audio sample rate"),
            Self::OutputTooLarge => write!(formatter, "generated audio is too large"),
        }
    }
}

impl std::error::Error for ModemError {}

pub fn encode_wav(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, ModemError> {
    if sample_rate == 0 {
        return Err(ModemError::InvalidSampleRate);
    }

    let data_bytes = samples.len()
        .checked_mul(2)
        .ok_or(ModemError::OutputTooLarge)?;
    let riff_bytes = data_bytes
        .checked_add(36)
        .ok_or(ModemError::OutputTooLarge)?;
    let capacity = data_bytes
        .checked_add(44)
        .ok_or(ModemError::OutputTooLarge)?;
    let data_len = u32::try_from(data_bytes)
        .map_err(|_| ModemError::OutputTooLarge)?;
    let riff_len = u32::try_from(riff_bytes)
        .map_err(|_| ModemError::OutputTooLarge)?;
    let byte_rate = sample_rate
        .checked_mul(2)
        .ok_or(ModemError::OutputTooLarge)?;

    let mut wav = Vec::with_capacity(capacity);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());

    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }

    Ok(wav)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_pcm_wave_header() {
        let wav = encode_wav(&[0, i16::MAX, -1], 48_000)
            .expect("wave file");

        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()),
            6,
        );
        assert_eq!(wav.len(), 50);
    }

    #[test]
    fn rejects_zero_sample_rate() {
        assert_eq!(
            encode_wav(&[], 0),
            Err(ModemError::InvalidSampleRate),
        );
    }
}