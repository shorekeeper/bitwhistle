//! Configurable audio lead-in before a modem's canonical start comb.
//! Modem playback retains its original sixty-millisecond leading silence. The configured wake signal is inserted after that silence, immediately before the unchanged protocol waveform. An optional balanced wake comb follows the wake signal without an added silence interval.
//! The canonical start comb passes through unchanged. Its samples and every following protocol sample retain their original order. Decoder synchronization constants are therefore independent of lead-in settings.
//! Balanced wake combs use both members of the first sixteen carrier pairs. This differs from the protocol's asymmetric start pattern. Their frequencies come from the explicitly supplied physical plan.
//! Each synthesized segment is tapered independently and normalized to its configured peak. The level is a PCM peak bound. Output attenuation optionally applies to the lead-in as well as to the existing modem waveform.
//! Playback settings are copied when the audio command is admitted. A prepared native buffer keeps its captured settings. Repeated transmissions synthesize another lead-in into their own buffer; the shared source Arc stays unchanged.
//! Explicitly identified modem playback receives the optional prefix. Generic PCM playback, local inspection and source WAV export bypass it.
//! This module creates audio. Radio VOX, PTT and transmit state belong to the radio.

use std::f64::consts::{PI, TAU};

use crate::config::{PhysicalMode, VoxSettings, VoxSignal};
use crate::core::{Error, Result};

use super::SAMPLE_RATE;

const GUARD_MS: usize = 60;
const COMB_SAMPLES: usize = 16384;
const WAKE_TONES: usize = 32;
const MAX_DURATION_MS: u32 = 5000;

/// Explicit carrier grid for synthesized balanced wake combs.
/// Native modem playback selects WideSix or RadioThree from generated source metadata.
#[derive(Debug, Clone, Copy)]
pub enum Plan {
    WideSix,
    RadioThree,
}

impl Plan {
    pub fn from_physical(physical: PhysicalMode) -> Self {
        match physical {
            PhysicalMode::Acoustic => Self::WideSix,
            PhysicalMode::Radio => Self::RadioThree,
        }
    }

    fn grid(self) -> (f64, f64) {
        match self {
            Self::WideSix => (crate::chord::BASE_HZ, crate::chord::STEP_HZ),
            Self::RadioThree => (crate::radio::BASE_HZ, crate::radio::STEP_HZ),
        }
    }
}

/// Routing policy for modem lead-in application.
/// Data always follows the master switch. Reply and Preview additionally consult their respective settings.
#[derive(Debug, Clone, Copy)]
pub enum Purpose {
    Data,
    Reply,
    Preview,
}

fn sample_count(milliseconds: u32) -> usize {
    SAMPLE_RATE as usize * milliseconds as usize / 1000
}

fn validate(settings: &VoxSettings, output_gain_db: f32) -> Result<()> {
    if settings.duration_ms == 0 || settings.duration_ms > MAX_DURATION_MS {
        return Err(Error::data("VOX lead-in duration must be 1 through 5000 ms"));
    }
    if settings.comb_ms == 0 || settings.comb_ms > MAX_DURATION_MS {
        return Err(Error::data("VOX wake comb duration must be 1 through 5000 ms"));
    }
    if settings.fade_ms > 100 {
        return Err(Error::data("VOX fade must be 0 through 100 ms"));
    }
    if !settings.frequency_hz.is_finite()
        || !(300.0..=2700.0).contains(&settings.frequency_hz)
        || !settings.second_hz.is_finite()
        || !(300.0..=2700.0).contains(&settings.second_hz)
    {
        return Err(Error::data("VOX frequencies must be 300 through 2700 Hz"));
    }
    if !settings.level_dbfs.is_finite()
        || !(-60.0..=-3.0).contains(&settings.level_dbfs)
    {
        return Err(Error::data("VOX peak level must be -60 through -3 dBFS"));
    }
    if !output_gain_db.is_finite() || !(-60.0..=0.0).contains(&output_gain_db) {
        return Err(Error::data("output attenuation is outside its permitted range"));
    }
    Ok(())
}

/// Effective digital peak level after optional output attenuation.
pub fn effective_level(settings: &VoxSettings, output_gain_db: f32) -> f32 {
    settings.level_dbfs + if settings.follow_output_gain {
        output_gain_db
    } else {
        0.0
    }
}

fn scaled(samples: &[i16], gain: f64) -> Vec<i16> {
    samples.iter().map(|sample| {
        (*sample as f64 * gain).round().clamp(-32768.0, 32767.0) as i16
    }).collect()
}

/// Raised-cosine edges use at most half the segment each.
/// Zero fade deliberately retains abrupt edges. With a nonzero fade the first and last samples are zero, including a segment shorter than twice the requested fade duration.
fn envelope(index: usize, count: usize, fade: usize) -> f64 {
    let fade = fade.min(count / 2);
    if fade == 0 {
        return 1.0;
    }
    let edge = index.min(count - 1 - index);
    if edge >= fade {
        1.0
    } else {
        0.5 - 0.5 * (PI * edge as f64 / fade as f64).cos()
    }
}

/// Synthesizes one independently normalized segment.
/// Oscillators retain phase across the segment. A sweep integrates its linear frequency ramp.
fn append_segment(
    output: &mut Vec<i16>,
    settings: &VoxSettings,
    signal: VoxSignal,
    milliseconds: u32,
    plan: Plan,
    amplitude: f64,
) {
    let count = sample_count(milliseconds);
    let fade = sample_count(settings.fade_ms);
    let mut values = Vec::with_capacity(count);
    let mut phases = [0.0f64; WAKE_TONES];
    let mut steps = [0.0f64; WAKE_TONES];

    let (base, spacing) = plan.grid();
    for index in 0..WAKE_TONES {
        // Quadratic initial phases reduce aligned multi-tone peaks. Segment normalization still measures the actual synthesized peak afterwards.
        phases[index] = -PI * index as f64 * index.saturating_sub(1) as f64
            / WAKE_TONES as f64;
        steps[index] = TAU * (base + spacing * index as f64)
            / SAMPLE_RATE as f64;
    }

    let first_step = TAU * settings.frequency_hz as f64 / SAMPLE_RATE as f64;
    let second_step = TAU * settings.second_hz as f64 / SAMPLE_RATE as f64;
    let mut first_phase = 0.0f64;
    let mut second_phase = 0.0f64;
    let mut peak = 0.0f64;

    // Modem-style signals keep one continuous-phase oscillator in first_phase and switch its step. Sample counts assume 48000 Hz: 21600 per 450 ms phase reversal, 160 per 300 baud bit, 40 per 1200 baud bit, 4800 per 100 ms chirp.
    let answer_step = TAU * 2100.0 / SAMPLE_RATE as f64;
    let mark_step = TAU * 1200.0 / SAMPLE_RATE as f64;
    let space_step = TAU * 2200.0 / SAMPLE_RATE as f64;
    let mut lfsr = 0x7Fu8;
    let mut high = false;
    // FSK training uses a fixed 400 Hz shift in the middle of the voice band, where radio pre-emphasis treats both tones nearly alike.
    let fsk_low = TAU * 1300.0 / SAMPLE_RATE as f64;
    let fsk_high = TAU * 1700.0 / SAMPLE_RATE as f64;
    let mut fsk_step = fsk_low;

    for index in 0..count {
        let value = match signal {
            VoxSignal::Tone => {
                let value = first_phase.sin();
                first_phase = (first_phase + first_step) % TAU;
                value
            }
            VoxSignal::DualTone => {
                let value = (first_phase.sin() + second_phase.sin()) * 0.5;
                first_phase = (first_phase + first_step) % TAU;
                second_phase = (second_phase + second_step) % TAU;
                value
            }
            VoxSignal::Sweep => {
                let value = first_phase.sin();
                let fraction = if count <= 1 {
                    0.0
                } else {
                    index as f64 / (count - 1) as f64
                };
                let frequency = settings.frequency_hz as f64
                    + (settings.second_hz - settings.frequency_hz) as f64 * fraction;
                first_phase = (
                    first_phase + TAU * frequency / SAMPLE_RATE as f64
                ) % TAU;
                value
            }
            VoxSignal::AnswerTone | VoxSignal::Ansam => {
                if index != 0 && index % 21600 == 0 {
                    first_phase = (first_phase + PI) % TAU;
                }
                let mut value = first_phase.sin();
                if signal == VoxSignal::Ansam {
                    value *= 1.0 + 0.2 * (TAU * 15.0 * index as f64 / SAMPLE_RATE as f64).sin();
                }
                first_phase = (first_phase + answer_step) % TAU;
                value
            }
            VoxSignal::FskTraining => {
                // Maximal-length x^7 + x^6 + 1 sequence: 127 bits, 423 ms per period at 300 baud.
                if index % 160 == 0 {
                    let bit = ((lfsr >> 6) ^ (lfsr >> 5)) & 1;
                    lfsr = ((lfsr << 1) | bit) & 0x7F;
                    high = bit == 1;
                }
                // The instantaneous frequency approaches its target with a 24-sample (0.5 ms) time constant, which bounds the occupied bandwidth of each transition.
                fsk_step += ((if high { fsk_high } else { fsk_low }) - fsk_step) / 24.0;
                let value = first_phase.sin();
                first_phase = (first_phase + fsk_step) % TAU;
                value
            }
            VoxSignal::PacketFlags => {
                // NRZI: a zero bit toggles the tone, a one bit holds it. 0x7E is sent least significant bit first.
                if index % 40 == 0 && (0x7Eu8 >> (index / 40 % 8)) & 1 == 0 {
                    high = !high;
                }
                let value = first_phase.sin();
                first_phase = (first_phase + if high { space_step } else { mark_step }) % TAU;
                value
            }
            VoxSignal::ChirpTrain => {
                let value = first_phase.sin();
                let fraction = (index % 4800) as f64 / 4799.0;
                let frequency = settings.frequency_hz as f64
                    + (settings.second_hz - settings.frequency_hz) as f64 * fraction;
                first_phase = (first_phase + TAU * frequency / SAMPLE_RATE as f64) % TAU;
                value
            }
            VoxSignal::WakeComb => {
                let mut value = 0.0;
                for tone in 0..WAKE_TONES {
                    value += phases[tone].sin();
                    phases[tone] = (phases[tone] + steps[tone]) % TAU;
                }
                value / WAKE_TONES as f64
            }
        } * envelope(index, count, fade);

        peak = peak.max(value.abs());
        values.push(value);
    }

    let normalization = if peak > 0.0 { amplitude / peak } else { 0.0 };
    output.extend(values.into_iter().map(|value| {
        (value * normalization).round().clamp(-32768.0, 32767.0) as i16
    }));
}

fn synthesize(
    settings: &VoxSettings,
    plan: Plan,
    output_gain_db: f32,
) -> Vec<i16> {
    let count = sample_count(settings.duration_ms)
        + if settings.extra_comb { sample_count(settings.comb_ms) } else { 0 };
    let mut output = Vec::with_capacity(count);
    let amplitude = 32767.0 * 10f64.powf(
        effective_level(settings, output_gain_db) as f64 / 20.0,
    );

    append_segment(
        &mut output, settings, settings.signal,
        settings.duration_ms, plan, amplitude,
    );
    if settings.extra_comb {
        append_segment(
            &mut output, settings, VoxSignal::WakeComb,
            settings.comb_ms, plan, amplitude,
        );
    }
    output
}

/// Prepares complete native playback and returns added sample count.
/// A supplied Plan identifies a generated modem waveform with sixty milliseconds of initial zero PCM and a complete canonical start comb. This structural contract is checked before inserting any prefix. Disabled lead-in and generic playback retain the ordinary scaling path.
pub(super) fn prepare(
    samples: &[i16],
    plan: Option<Plan>,
    settings: &VoxSettings,
    output_gain_db: f32,
    maximum_samples: usize,
) -> Result<(Vec<i16>, usize)> {
    if !output_gain_db.is_finite() || !(-60.0..=0.0).contains(&output_gain_db) {
        return Err(Error::data("output attenuation is outside its permitted range"));
    }
    if samples.len() > maximum_samples {
        return Err(Error::data("output PCM exceeds its allocation limit"));
    }
    let gain = 10f64.powf(output_gain_db as f64 / 20.0);
    let Some(plan) = plan.filter(|_| settings.enabled) else {
        return Ok((scaled(samples, gain), 0));
    };

    validate(settings, output_gain_db)?;
    let guard = SAMPLE_RATE as usize * GUARD_MS / 1000;
    if samples.len() < guard + COMB_SAMPLES
        || samples[..guard].iter().any(|sample| *sample != 0)
    {
        return Err(Error::data(
            "VOX lead-in requires a generated modem buffer with its leading guard",
        ));
    }

    let added = sample_count(settings.duration_ms)
        + if settings.extra_comb { sample_count(settings.comb_ms) } else { 0 };
    let total = samples.len().checked_add(added)
        .filter(|total| *total <= maximum_samples)
        .ok_or_else(|| Error::data("modem PCM plus VOX lead-in exceeds output limit"))?;

    let prefix = synthesize(settings, plan, output_gain_db);
    let mut output = Vec::with_capacity(total);
    output.extend(samples[..guard].iter().map(|sample| {
        (*sample as f64 * gain).round().clamp(-32768.0, 32767.0) as i16
    }));
    output.extend_from_slice(&prefix);
    output.extend(samples[guard..].iter().map(|sample| {
        (*sample as f64 * gain).round().clamp(-32768.0, 32767.0) as i16
    }));
    Ok((output, added))
}

/// Produces only the configured wake audio for the explicit Test warm-up action.
/// The test runs at any master enable setting and contains wake audio only. It is prepared on the audio owner thread.
pub(super) fn test_signal(
    settings: &VoxSettings,
    plan: Plan,
    output_gain_db: f32,
) -> Result<Vec<i16>> {
    validate(settings, output_gain_db)?;
    Ok(synthesize(settings, plan, output_gain_db))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_lead_in_retains_ordinary_pcm_scaling() {
        let source = [0, 1000, -1000, i16::MIN, i16::MAX];
        let settings = VoxSettings::default();
        let (prepared, added) = prepare(
            &source, Some(Plan::RadioThree), &settings, -12.0, 1000,
        ).unwrap();

        assert_eq!(added, 0);
        assert_eq!(
            prepared,
            scaled(&source, 10f64.powf(-12.0 / 20.0)),
        );
    }

    #[test]
    fn canonical_source_samples_follow_the_prefix_without_reordering() {
        let guard = SAMPLE_RATE as usize * GUARD_MS / 1000;
        let mut source = vec![0i16; guard + COMB_SAMPLES + 128];
        for (index, sample) in source[guard..].iter_mut().enumerate() {
            *sample = (index % 1000) as i16 - 500;
        }

        let settings = VoxSettings {
            enabled: true,
            extra_comb: true,
            duration_ms: 250,
            comb_ms: 100,
            ..VoxSettings::default()
        };
        let (prepared, added) = prepare(
            &source, Some(Plan::RadioThree), &settings, 0.0, 100000,
        ).unwrap();

        assert_eq!(added, sample_count(350));
        assert_eq!(&prepared[..guard], &source[..guard]);
        assert_eq!(&prepared[guard + added..], &source[guard..]);
        assert_eq!(prepared.len(), source.len() + added);
    }

    #[test]
    fn signal_types_have_bounded_peaks_and_exact_durations() {
        for signal in [
            VoxSignal::Tone,
            VoxSignal::DualTone,
            VoxSignal::Sweep,
            VoxSignal::WakeComb,
            VoxSignal::AnswerTone,
            VoxSignal::Ansam,
            VoxSignal::FskTraining,
            VoxSignal::PacketFlags,
            VoxSignal::ChirpTrain,
        ] {
            let settings = VoxSettings {
                signal,
                level_dbfs: -6.0,
                follow_output_gain: false,
                duration_ms: 100,
                extra_comb: false,
                ..VoxSettings::default()
            };
            let samples = test_signal(&settings, Plan::RadioThree, -12.0).unwrap();
            let peak = samples.iter().map(|sample| (*sample as i32).abs())
                .max().unwrap();
            let expected = 32767.0 * 10f64.powf(-6.0 / 20.0);

            assert_eq!(samples.len(), sample_count(100));
            assert!((peak as f64 - expected).abs() <= 1.0);
            assert_eq!(samples[0], 0);
            assert_eq!(*samples.last().unwrap(), 0);
        }
    }

    #[test]
    fn generic_playback_does_not_insert_a_modem_prefix() {
        let settings = VoxSettings { enabled: true, ..VoxSettings::default() };
        let source = [100i16; 16];
        let (prepared, added) = prepare(&source, None, &settings, 0.0, 1000).unwrap();

        assert_eq!(prepared, source);
        assert_eq!(added, 0);
    }

    #[test]
    fn invalid_source_or_total_length_is_refused() {
        let settings = VoxSettings { enabled: true, ..VoxSettings::default() };
        assert!(prepare(
            &[1; 32], Some(Plan::WideSix), &settings, 0.0, 100000,
        ).is_err());

        let guard = SAMPLE_RATE as usize * GUARD_MS / 1000;
        let source = vec![0; guard + COMB_SAMPLES];
        assert!(prepare(
            &source, Some(Plan::WideSix), &settings, 0.0, source.len(),
        ).is_err());
    }

    #[test]
    fn radio_decoder_accepts_a_prefix_before_the_unchanged_start_comb() {
        let burst = crate::stream::start_send(
            crate::protocol::FrameKind::Text,
            b"VOX prefix",
            crate::chord::ChordProfile::Normal,
        ).unwrap();
        let source = crate::radio::modulate_code_blocks(
            &burst.blocks, burst.profile,
        ).unwrap();
        crate::stream::close_send(burst.session_id);

        let settings = VoxSettings {
            enabled: true,
            duration_ms: 200,
            extra_comb: true,
            comb_ms: 100,
            ..VoxSettings::default()
        };
        let (prepared, _) = prepare(
            &source, Some(Plan::RadioThree), &settings, 0.0, 1000000,
        ).unwrap();
        let mut decoder = crate::radio::CodeBlockDecoder::new(SAMPLE_RATE).unwrap();
        let mut accepted = 0usize;

        for chunk in prepared.chunks(2048) {
            if let crate::chord::CodeBlockStatus::Events { events, .. } =
                decoder.push(chunk).unwrap()
            {
                accepted += events.iter().filter(|event| {
                    matches!(event, crate::chord::CodeBlockEvent::Accepted { .. })
                }).count();
            }
        }
        assert_eq!(accepted, burst.blocks.len());
    }
}