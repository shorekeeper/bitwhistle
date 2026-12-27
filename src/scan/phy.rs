//! Scan synthesis and incremental monochrome/colour component decoding.
//! Transmission uses independently described BWS5 groups. Reception also admits BWS1 through BWS4. Radio parameter exchange is independent of group acquisition, so MP acquires each group directly.
//! Group tones are 625 + 125*n Hz. Eight acquisition symbols always last 8 ms. Their normal or complementary pattern announces protected data symbols of 8 or 6 ms. Decoded RS/CRC metadata must agree with the announced timing.
//! BWS5 carries dimensions, coordinates, mode, microsecond pixel interval and packed service timing. It admits at most sixty-four rows per group while complete prepared output remains constrained by the configured burst limit. Pixel intervals of 500/750 us are experimental choices; stored source values keep their full range.
//! Monochrome rows contain full-width Y. Colour rows contain full-width Y, ceil(width / 4) Cb values and the same number of Cr values. The 24 ms calibration prefix remains before every component. A configurable protected address follows every prefix, or only Y in row-address mode.
//! Address symbols last six or eight milliseconds and carry four data bytes plus zero, two, four or eight RS check bytes. CRC-16 remains present at every budget. These choices change service overhead only.
//! Header search advances independently of component decoding. Complete preambles reserve their sample range while the protected header arrives. A bounded acquisition lookahead prevents publishing pixels over a header whose preamble has not yet become observable.
//! Missing calibration markers terminate sequential placement. BWS1/BWS2 then require another group header. BWS3 may reacquire a later independently addressed component using retained group identity and its decoded component code. That recovery context expires after a bounded PCM interval and is replaced by any subsequently accepted group header.
//! Component values map linearly from 1500 through 2300 Hz. Black and white references calibrate each component independently. Native oscillator phase remains continuous across header, references, pixels and colour components.
//! Each decoded component is published immediately. The receiver assembly can display Y before either colour component has arrived. Pixel validity remains a finite-window sinusoid-fit decision.
//! Row grouping is reduced when necessary so the entire prepared burst fits its configured duration. Group headers preserve absolute row coordinates and content identity regardless of that grouping.
//! This format is private to Bitwhistle. It is incompatible with VIS, Martin, Scottie and MMSSTV. Ordinary acknowledged transports are separate paths. An externally held PTT stays keyed through audio pauses.

use std::f64::consts::{PI, TAU};
use std::sync::Arc;

use crate::config::{ScanMode, ScanSettings};
use crate::core::{Error, Result};
use crate::image::bmp::Bitmap;

use super::colour::{Component, Planes};
use super::{Raster, MAX_SIDE};

pub const SAMPLE_RATE: usize = 48000;
const SYMBOL: usize = 384;
const PREAMBLE: [u8; 8] = [0, 15, 2, 13, 5, 10, 7, 8];
/// Complementary acquisition pattern selects 6 ms group data symbols. Acquisition itself retains the same symbol count and 8 ms timing.
const FAST_PREAMBLE: [u8; 8] = [15, 0, 13, 2, 10, 5, 8, 7];
const PREAMBLE_SAMPLES: usize = SYMBOL * PREAMBLE.len();
#[cfg(test)]
const HEADER_SAMPLES: usize = SYMBOL * (8 + 64);
const HEADER_HOP: usize = 96;
const TIMING_MARGIN: usize = 192;
const LINE_PREFIX: usize = 1152;
const BLACK_START: usize = 384;
const WHITE_START: usize = 672;
const REFERENCE_SAMPLES: usize = 288;

#[derive(Debug, Clone, Copy)]
pub struct Header {
    pub id: u64,
    pub width: usize,
    pub height: usize,
    pub first_row: usize,
    pub rows: usize,
    pub pixel_us: u32,
    pub mode: ScanMode,
    /// None denotes an unaddressed group. Otherwise these are protected Coding flags, also checked against an accepted P2P parameter description.
    pub address_flags: Option<u8>,
}

impl Header {
    /// Canonical BWS3 image used by address checksum construction.
    /// Pixel interval is a sixteen-bit microsecond count. This canonical byte image excludes Coding flags; addressed formats bind those separately. Transmitted groups use data_with.
    pub(super) fn data(self) -> [u8; 24] {
        let mut data = [0u8; 24];
        data[..4].copy_from_slice(b"BWS3");
        data[4..12].copy_from_slice(&self.id.to_le_bytes());
        data[12..14].copy_from_slice(&(self.width as u16).to_le_bytes());
        data[14..16].copy_from_slice(&(self.height as u16).to_le_bytes());
        data[16..18].copy_from_slice(&(self.first_row as u16).to_le_bytes());
        data[18] = self.rows as u8;
        data[19] = self.mode.wire();
        data[20..22].copy_from_slice(&(self.pixel_us as u16).to_le_bytes());
        let crc = crate::protocol::crc16(&data[..22]);
        data[22..24].copy_from_slice(&crc.to_le_bytes());
        data
    }

    /// BWS5 layout retains the complete RS(32,24) group codeword.
    /// Bytes 0..4 identify BWS5; 4..12 contain the image ID; dimensions and first row occupy 12..18; byte 18 is row count. Byte 19 contains mode in bits 0..1 and Coding flags in bits 2..6; bit 7 must remain zero. Bytes 20..22 contain pixel microseconds, followed by CRC-16 at 22..24.
    fn data_with(self, coding: super::coding::Coding) -> [u8; 24] {
        let mut data = self.data();
        data[..4].copy_from_slice(b"BWS5");
        data[19] = self.mode.wire() | (coding.flags() << 2);
        let crc = crate::protocol::crc16(&data[..22]);
        data[22..24].copy_from_slice(&crc.to_le_bytes());
        data
    }

    fn read(data: &[u8; 24]) -> Option<Self> {
        if crate::protocol::crc16(&data[..22])
            != u16::from_le_bytes([data[22], data[23]])
        {
            return None;
        }

        let id = u64::from_le_bytes(data[4..12].try_into().ok()?);
        let extended = (
            u16::from_le_bytes([data[12], data[13]]) as usize,
            u16::from_le_bytes([data[14], data[15]]) as usize,
            u16::from_le_bytes([data[16], data[17]]) as usize,
            data[18] as usize,
        );
        let microseconds = u16::from_le_bytes([data[20], data[21]]) as u32;

        let (width, height, first_row, rows, pixel_us, mode, address_flags) =
            match &data[..4] {
                b"BWS1" => {
                    if data[18] != 1
                        || data[19..22].iter().any(|value| *value != 0)
                    {
                        return None;
                    }
                    (
                        data[12] as usize,
                        data[13] as usize,
                        data[14] as usize,
                        data[15] as usize,
                        u16::from_le_bytes([data[16], data[17]]) as u32,
                        ScanMode::Mono,
                        None,
                    )
                }
                b"BWS2" => (
                    extended.0, extended.1, extended.2, extended.3,
                    microseconds, ScanMode::from_wire(data[19])?, None,
                ),
                b"BWS3" => (
                    extended.0, extended.1, extended.2, extended.3,
                    microseconds, ScanMode::from_wire(data[19])?,
                    Some(super::coding::Coding::LEGACY.flags()),
                ),
                b"BWS4" => {
                    if data[21] > 15 {
                        return None;
                    }
                    super::coding::Coding::from_flags(data[21])?;
                    (
                        extended.0, extended.1, extended.2, extended.3,
                        data[20] as u32 * 1000,
                        ScanMode::from_wire(data[19])?, Some(data[21]),
                    )
                }
                b"BWS5" => {
                    if data[19] & 128 != 0 {
                        return None;
                    }
                    let flags = data[19] >> 2;
                    super::coding::Coding::from_flags(flags)?;
                    (
                        extended.0, extended.1, extended.2, extended.3,
                        microseconds, ScanMode::from_wire(data[19] & 3)?,
                        Some(flags),
                    )
                }
                _ => return None,
            };

        let modern = &data[..4] == b"BWS5";
        let maximum = if &data[..4] == b"BWS1" { 64 } else { MAX_SIDE };
        if id == 0
            || !(1..=maximum).contains(&width)
            || !(1..=maximum).contains(&height)
            || !(1..=if modern { 64 } else { 16 }).contains(&rows)
            || first_row.checked_add(rows)? > height
            || !ScanSettings::supports_pixel_us(pixel_us)
            || (!modern && (pixel_us < 1000 || pixel_us % 1000 != 0))
        {
            return None;
        }

        Some(Self {
            id, width, height, first_row, rows, pixel_us, mode, address_flags,
        })
    }

    /// Exact PCM samples per pixel at the fixed 48000 Hz Scan interface.
    /// Every admitted microsecond interval is an exact multiple of one sample.
    fn pixel_samples(self) -> usize {
        self.pixel_us as usize * 48 / 1000
    }

    fn component_samples(self, component: Component) -> usize {
        LINE_PREFIX + component.width(self.width) * self.pixel_samples()
    }

    fn line_samples(self) -> usize {
        let luma = self.component_samples(Component::Luma);
        if self.mode == ScanMode::Mono {
            luma
        } else {
            luma + self.component_samples(Component::Cb)
                + self.component_samples(Component::Cr)
        }
    }
}

pub struct Row {
    pub header: Header,
    pub y: usize,
    /// Each component is published independently after its own marker and data.
    pub component: Component,
    pub gray: Vec<u8>,
    pub usable: Vec<bool>,
    /// Per-pixel quality in 0 through 1; unusable entries remain zero. Publications may contain only the newly decoded portion of a component.
    pub confidence: Vec<f64>,
    /// Mean calibration-marker fit, independent of individual pixel qualities.
    pub quality: f64,
}

pub enum Decoded {
    Header(Header),
    Row(Row),
    /// Sequential placement was abandoned; published pixels remain retained.
    Lost { header: Header, y: usize, component: Component },
}

pub struct Burst {
    pub first_row: usize,
    pub rows: usize,
    pub samples: Arc<[i16]>,
}

pub struct Plan {
    pub image: Arc<Raster>,
    /// Reconstructed sampled planes, before audio modulation and channel errors.
    pub preview: Arc<Bitmap>,
    pub settings: ScanSettings,
    pub id: u64,
    pub bursts: Vec<Burst>,
}

/// Segment sample counts for a complete prepared transmission route.
/// Pixel and service counts include every sequence pass. Pauses count the intervals between route entries, including pass boundaries. Radio Offer/ACK duration and native device scheduling are excluded because they are separate control transmissions.
pub struct Timing {
    pub pixels: usize,
    pub addresses: usize,
    pub calibration: usize,
    pub headers: usize,
    pub wake: usize,
    pub guards: usize,
    pub pauses: usize,
}

impl Timing {
    pub fn total_samples(&self) -> usize {
        self.pixels + self.addresses + self.calibration + self.headers
            + self.wake + self.guards + self.pauses
    }

    pub fn seconds(samples: usize) -> f64 {
        samples as f64 / SAMPLE_RATE as f64
    }
}

impl Plan {
    /// One prepared pass, without inter-group pauses.
    #[cfg(test)]
    pub fn audio_seconds(&self) -> f64 {
        self.bursts.iter().map(|burst| {
            burst.samples.len() as f64 / SAMPLE_RATE as f64
        }).sum()
    }

    pub fn timing(&self) -> Timing {
        let coding = super::coding::Coding::from_settings(self.settings).unwrap();
        let components = if self.settings.mode == ScanMode::Mono { 1 } else { 3 };
        let mut values = self.image.width;
        let mut addresses = coding.samples(Component::Luma);
        if components == 3 {
            values += super::colour::chroma_width(self.image.width) * 2;
            addresses += coding.samples(Component::Cb) + coding.samples(Component::Cr);
        }

        let passes = self.settings.passes as usize;
        let rows = self.image.height * passes;
        let groups = self.bursts.len() * passes;

        Timing {
            pixels: values * rows * self.settings.pixel_us as usize * 48 / 1000,
            addresses: addresses * rows,
            calibration: LINE_PREFIX * components * rows,
            headers: coding.header_samples() * groups,
            wake: self.settings.wake_ms as usize * 48 * groups,
            guards: (60 * 48 + 384 + 60 * 48) * groups,
            pauses: groups.saturating_sub(1) * self.settings.pause_ms as usize * 48,
        }
    }

    pub fn total_seconds(&self) -> f64 {
        Timing::seconds(self.timing().total_samples())
    }
}

struct Oscillator {
    phase: f64,
    amplitude: f64,
    output: Vec<i16>,
}

impl Oscillator {
    fn new(level_dbfs: f32) -> Self {
        Self {
            phase: 0.0,
            amplitude: 32767.0 * 10f64.powf(level_dbfs as f64 / 20.0),
            output: Vec::new(),
        }
    }

    fn silence(&mut self, milliseconds: u32) {
        self.output.resize(self.output.len() + milliseconds as usize * 48, 0);
    }

    fn tone(&mut self, frequency: f64, samples: usize) {
        let step = TAU * frequency / SAMPLE_RATE as f64;
        for _ in 0..samples {
            self.output.push((self.amplitude * self.phase.sin()).round() as i16);
            self.phase = (self.phase + step) % TAU;
        }
    }

    fn finish(mut self) -> Vec<i16> {
        self.tone(1900.0, 384);
        let length = self.output.len();
        for index in 0..384 {
            let mix = 0.5 + 0.5 * (PI * index as f64 / 383.0).cos();
            self.output[length - 384 + index] =
                (self.output[length - 384 + index] as f64 * mix).round() as i16;
        }
        self.silence(60);
        self.output
    }
}

/// Legacy raster entry used by the monochrome regression tests.
/// Real source loading retains colour pixels and calls prepare_source.
#[cfg(test)]
pub fn prepare(source: Arc<Raster>, settings: ScanSettings) -> Result<Arc<Plan>> {
    prepare_source(Arc::new(source.bitmap()), settings)
}

/// Prepares full-width luma and optional quarter-width colour components.
/// Settings bound the complete waveform, including selected header and address timing, wake, calibration, fade and guards. rows_per_burst is an upper bound through sixty-four; preparation reduces it to fit the complete output limit. A limit shorter than one complete row is refused. Pixel intervals use exact PCM sample counts at 48000 Hz. Sequence passes reuse these group allocations. Content identity excludes grouping, service-symbol timing, wake and passes.
pub fn prepare_source(
    source: Arc<Bitmap>,
    settings: ScanSettings,
) -> Result<Arc<Plan>> {
    if !(8..=MAX_SIDE as u32).contains(&settings.maximum_side)
        || !ScanSettings::supports_pixel_us(settings.pixel_us)
        || !(1..=64).contains(&settings.rows_per_burst)
        || !(1..=4).contains(&settings.passes)
        || !(2000..=60000).contains(&settings.maximum_burst_ms)
        || settings.pause_ms > 5000
        || settings.wake_ms > 5000
        || super::coding::Coding::from_settings(settings).is_none()
        || !settings.level_dbfs.is_finite()
        || !(-30.0..=-3.0).contains(&settings.level_dbfs)
        || source.width == 0 || source.height == 0
        || source.width > MAX_SIDE || source.height > MAX_SIDE
        || source.rgba.len() != source.width * source.height * 4
    {
        return Err(Error::data("Scan settings or source are outside their bounds"));
    }

    let sampled = source.thumbnail(settings.maximum_side as usize);
    let planes = Planes::new(&sampled, settings.mode);
    let coding = super::coding::Coding::from_settings(settings).unwrap();
    let id = planes.identifier(settings.pixel_us);
    let template = Header {
        id,
        width: planes.luma.width,
        height: planes.luma.height,
        first_row: 0,
        rows: 1,
        pixel_us: settings.pixel_us,
        mode: settings.mode,
        address_flags: Some(coding.flags()),
    };

    let overhead = 60 * 48 + settings.wake_ms as usize * 48
        + coding.header_samples() + 384 + 60 * 48;
    let maximum = settings.maximum_burst_ms as usize * 48;
    let available = maximum.checked_sub(overhead)
        .ok_or_else(|| Error::data("scan wake and header exceed the burst limit"))?;
    let mut address_samples = coding.samples(Component::Luma);
    if settings.mode == ScanMode::Colour {
        address_samples += coding.samples(Component::Cb) + coding.samples(Component::Cr);
    }
    let line_samples = template.line_samples() + address_samples;
    let fitting_rows = available / line_samples;
    if fitting_rows == 0 {
        return Err(Error::data(format!(
            "one Scan row requires {:.3} s including overhead; limit is {:.3} s",
            (overhead + line_samples) as f64 / SAMPLE_RATE as f64,
            settings.maximum_burst_ms as f64 / 1000.0,
        )));
    }

    let rows_per_group = fitting_rows.min(settings.rows_per_burst as usize).min(64);
    let mut bursts = Vec::new();

    for first_row in (0..planes.luma.height).step_by(rows_per_group) {
        let rows = (planes.luma.height - first_row).min(rows_per_group);
        let header = Header { first_row, rows, ..template };
        let expected = overhead + rows * line_samples;
        assert!(expected <= maximum);

        let mut oscillator = Oscillator::new(settings.level_dbfs);
        oscillator.output.reserve(expected);
        oscillator.silence(60);
        oscillator.tone(1000.0, settings.wake_ms as usize * 48);

        let preamble = if coding.header_ms == 6 {
            FAST_PREAMBLE
        } else {
            PREAMBLE
        };
        for symbol in preamble {
            oscillator.tone(625.0 + 125.0 * symbol as f64, SYMBOL);
        }

        let word = crate::chord::encode_rs_block(&header.data_with(coding))
            .map_err(|error| Error::data(error.to_string()))?;
        for byte in word {
            for symbol in [byte >> 4, byte & 15] {
                oscillator.tone(
                    625.0 + 125.0 * symbol as f64,
                    coding.header_symbol_samples(),
                );
            }
        }

        for y in first_row..first_row + rows {
            let mut component = Some(Component::Luma);
            while let Some(current) = component {
                oscillator.tone(1050.0, 384);
                oscillator.tone(1500.0, 288);
                oscillator.tone(2300.0, 288);
                oscillator.tone(1900.0, 192);

                if coding.addressed(current) {
                    let address = super::address::encode_with(
                        header, super::address::Address { y, component: current },
                        coding,
                    )?;
                    for &byte in &address[..coding.bytes()] {
                        for symbol in [byte >> 4, byte & 15] {
                            oscillator.tone(
                                625.0 + 125.0 * symbol as f64,
                                coding.symbol_samples(),
                            );
                        }
                    }
                }

                for &pixel in planes.row(current, y) {
                    oscillator.tone(
                        1500.0 + pixel as f64 * 800.0 / 255.0,
                        header.pixel_samples(),
                    );
                }
                component = current.next(settings.mode);
            }
        }

        let samples = oscillator.finish();
        assert_eq!(samples.len(), expected);
        bursts.push(Burst { first_row, rows, samples: Arc::from(samples) });
    }

    let preview = Arc::new(planes.bitmap());
    let image = Arc::new(planes.luma);
    Ok(Arc::new(Plan { image, preview, settings, id, bursts }))
}

/// Exact finite-window fit for one real sinusoid.
/// Cosine and sine Gram terms remove the phase-dependent negative-frequency contribution that a short real-signal magnitude estimate would retain.
struct Fit {
    coefficient: f64,
    cosine: f64,
    sine: f64,
    final_cosine: f64,
    final_sine: f64,
    inverse: [f64; 3],
}

impl Fit {
    fn new(frequency: f64, count: usize) -> Self {
        let omega = TAU * frequency / SAMPLE_RATE as f64;
        let (sine, cosine) = omega.sin_cos();
        let phase = omega * count.saturating_sub(1) as f64;
        let (final_sine, final_cosine) = phase.sin_cos();
        let factor = (count as f64 * omega).sin() / omega.sin();
        let cc = (count as f64 + factor * phase.cos()) * 0.5;
        let ss = (count as f64 - factor * phase.cos()) * 0.5;
        let cs = factor * phase.sin() * 0.5;
        let determinant = cc * ss - cs * cs;

        Self {
            coefficient: 2.0 * cosine,
            cosine,
            sine,
            final_cosine,
            final_sine,
            inverse: [ss / determinant, -cs / determinant, cc / determinant],
        }
    }

    fn energy(&self, samples: &[i16]) -> f64 {
        let mut previous = 0.0;
        let mut before = 0.0;
        for &sample in samples {
            let current = sample as f64 + self.coefficient * previous - before;
            before = previous;
            previous = current;
        }
        let real = previous - before * self.cosine;
        let imaginary = before * self.sine;
        let c = real * self.final_cosine + imaginary * self.final_sine;
        let s = real * self.final_sine - imaginary * self.final_cosine;
        (
            self.inverse[0] * c * c
                + 2.0 * self.inverse[1] * c * s
                + self.inverse[2] * s * s
        ).max(0.0)
    }
}

fn energy(samples: &[i16]) -> f64 {
    samples.iter().map(|sample| (*sample as f64).powi(2)).sum()
}

fn tone_score(samples: &[i16], frequency: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (Fit::new(frequency, samples.len()).energy(samples)
        / energy(samples).max(1.0)).clamp(0.0, 1.0)
}

/// Screens either fixed-duration acquisition pattern.
/// Both patterns use eight 8 ms symbols. Their complementary ordering announces protected group data timing without first interpreting an unknown header. Interior observations retain the existing independent tone thresholds.
fn pattern_score(
    samples: &[i16],
    origin: usize,
    margin: usize,
    pattern: &[u8; 8],
) -> Option<f64> {
    let mut score = 0.0;
    for (index, &symbol) in pattern.iter().enumerate() {
        let start = origin.checked_add(index * SYMBOL + margin)?;
        let observed = samples.get(start..start + SYMBOL - margin * 2)?;
        let measured = tone_score(observed, 625.0 + 125.0 * symbol as f64);
        if measured < 0.45 {
            return None;
        }
        score += measured;
    }
    Some(score / pattern.len() as f64)
}

fn preamble_score(samples: &[i16], origin: usize, margin: usize) -> Option<f64> {
    match (
        pattern_score(samples, origin, margin, &PREAMBLE),
        pattern_score(samples, origin, margin, &FAST_PREAMBLE),
    ) {
        (Some(normal), Some(fast)) => Some(normal.max(fast)),
        (Some(score), None) | (None, Some(score)) => Some(score),
        (None, None) => None,
    }
}

fn preamble_symbol_samples(samples: &[i16], origin: usize) -> Option<usize> {
    let normal = pattern_score(samples, origin, 24, &PREAMBLE);
    let fast = pattern_score(samples, origin, 24, &FAST_PREAMBLE);
    match (normal, fast) {
        (Some(normal), Some(fast)) => Some(if fast > normal { 288 } else { 384 }),
        (Some(_), None) => Some(384),
        (None, Some(_)) => Some(288),
        (None, None) => None,
    }
}

fn decode_header(
    samples: &[i16],
    origin: usize,
    symbol_samples: usize,
) -> Option<Acquired> {
    let (word, confidence) = decode_bytes::<32>(
        samples, origin + PREAMBLE_SAMPLES, symbol_samples, 32,
    )?;
    let mut valid = |data: &[u8; 24]| {
        let Some(header) = Header::read(data) else {
            return false;
        };
        let coding = header.address_flags
            .and_then(super::coding::Coding::from_flags)
            .unwrap_or(super::coding::Coding::LEGACY);
        coding.header_symbol_samples() == symbol_samples
            && (symbol_samples == SYMBOL || &data[..4] == b"BWS5")
    };
    let (data, _) = crate::rs_fec::decode_rs_block_validated(
        &word, &confidence, &mut valid,
    ).ok()?;
    let header = Header::read(&data)?;
    let mut coding = header.address_flags
        .and_then(super::coding::Coding::from_flags)
        .unwrap_or(super::coding::Coding::LEGACY);
    coding.legacy = &data[..4] == b"BWS3";

    Some(Acquired {
        header,
        addressed: header.address_flags.is_some(),
        coding,
    })
}

/// Decodes a fixed number of byte symbols at the existing header-tone timing.
/// Each symbol excludes one sixth of its samples at both edges: 64 for group and 8 ms address symbols, 48 for 6 ms address symbols. Byte confidence is the lesser winning-versus-runner-up separation of its two nibbles. Zero-energy symbols produce zero confidence for RS erasure selection. Untransmitted suffix entries in the fixed arrays are not supplied to address correction.
fn decode_bytes<const N: usize>(
    samples: &[i16],
    origin: usize,
    symbol_samples: usize,
    bytes: usize,
) -> Option<([u8; N], [f64; N])> {
    if bytes > N || ![288, 384].contains(&symbol_samples) {
        return None;
    }
    let margin = symbol_samples / 6;
    let observed_samples = symbol_samples - margin * 2;
    let bank: Vec<_> = (0..16).map(|value| {
        Fit::new(625.0 + 125.0 * value as f64, observed_samples)
    }).collect();
    let mut word = [0u8; N];
    let mut confidence = [1.0f64; N];

    for index in 0..bytes * 2 {
        let start = origin + index * symbol_samples + margin;
        let observed = samples.get(start..start + observed_samples)?;
        let mut powers = [0.0f64; 16];

        for (power, fit) in powers.iter_mut().zip(&bank) {
            *power = fit.energy(observed);
        }
        let best = (0..16)
            .max_by(|left, right| powers[*left].total_cmp(&powers[*right]))?;
        let second = (0..16).filter(|value| *value != best)
            .map(|value| powers[value]).fold(0.0f64, f64::max);
        let certainty = (powers[best] - second) / (powers[best] + second + 1.0);

        if index % 2 == 0 {
            word[index / 2] = (best as u8) << 4;
            confidence[index / 2] = certainty;
        } else {
            word[index / 2] |= best as u8;
            confidence[index / 2] = confidence[index / 2].min(certainty);
        }
    }
    Some((word, confidence))
}

fn decode_address(
    samples: &[i16],
    origin: usize,
    header: Header,
    coding: super::coding::Coding,
) -> Option<super::address::Address> {
    let (word, confidence) = decode_bytes::<12>(
        samples, origin + LINE_PREFIX, coding.symbol_samples(), coding.bytes(),
    )?;
    super::address::decode_with(
        &word[..coding.bytes()], &confidence[..coding.bytes()], header, coding,
    )
}

/// Screens calibration identity and measures its boundary-sensitive timing fit.
/// Interior observations omit 24 samples at each edge and independently require the expected tone. This rejects a missing segment without requiring clean transitions on a filtered audio path.
/// Timing ranking uses the complete segments, including their boundaries. Interior-only scores have a nearly flat interval around the actual marker: several displaced windows still contain only their expected sinusoid. Selecting within that interval by floating-point score can move the pixel origin even when every calibration tone is otherwise correctly identified.
/// Complete-segment scores favor alignment of the known frequency transitions. Their mean is dimensionless in 0 through 1. It remains signal-fit evidence.
fn row_marker_score(samples: &[i16], origin: usize) -> Option<f64> {
    let mut score = 0.0;

    for (start, count, frequency) in [
        (0, 384, 1050.0),
        (384, 288, 1500.0),
        (672, 288, 2300.0),
        (960, 192, 1900.0),
    ] {
        let begin = origin.checked_add(start)?;
        let end = begin.checked_add(count)?;
        let segment = samples.get(begin..end)?;
        let interior = &segment[24..count - 24];

        if tone_score(interior, frequency) < 0.45 {
            return None;
        }
        score += tone_score(segment, frequency);
    }

    Some(score * 0.25)
}

/// Determines whether timing evidence justifies replacing the current candidate.
/// Differences below 1e-9 are treated as numerical ties. A tie favors the expected sample coordinate, then the earlier origin for deterministic selection. Noise still affects meaningful score differences; this tolerance only prevents roundoff from choosing another position on an exact-fit plateau.
fn marker_better(
    candidate: (usize, f64),
    previous: Option<(usize, f64)>,
    expected: usize,
) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    let difference = candidate.1 - previous.1;

    difference > 1e-9
        || (difference.abs() <= 1e-9
            && (candidate.0.abs_diff(expected), candidate.0)
                < (previous.0.abs_diff(expected), previous.0))
}

/// Locates one complete calibration prefix using coarse and sample-wise search.
/// Coordinates and margin are local PCM sample indices. The search is confined to complete LINE_PREFIX intervals. The twelve-sample coarse grid identifies a neighborhood; its best candidate is refined within twelve samples on either side at single-sample spacing.
/// The returned score uses the same marker admission threshold as streaming reception. Timing ranking uses calibration tones alone. Address validation remains a separate required step for BWS3.
fn find_row_marker(
    samples: &[i16],
    expected: usize,
    margin: usize,
) -> Option<(usize, f64)> {
    const COARSE_STEP: usize = 12;

    let maximum = samples.len().checked_sub(LINE_PREFIX)?;
    let low = expected.saturating_sub(margin);
    let high = expected.saturating_add(margin).min(maximum);
    if low > high {
        return None;
    }

    let mut selected = None;
    for origin in (low..=high).step_by(COARSE_STEP) {
        let Some(score) = row_marker_score(samples, origin) else {
            continue;
        };
        let candidate = (origin, score);
        if score >= 0.60 && marker_better(candidate, selected, expected) {
            selected = Some(candidate);
        }
    }

    let coarse = selected?;
    let fine_low = coarse.0.saturating_sub(COARSE_STEP).max(low);
    let fine_high = coarse.0.saturating_add(COARSE_STEP).min(high);

    for origin in fine_low..=fine_high {
        let Some(score) = row_marker_score(samples, origin) else {
            continue;
        };
        let candidate = (origin, score);
        if score >= 0.60 && marker_better(candidate, selected, expected) {
            selected = Some(candidate);
        }
    }

    selected
}

fn reference_frequency(samples: &[i16], centre: f64) -> f64 {
    let mut best = (centre, -1.0f64);
    for index in -8..=8 {
        let frequency = centre + index as f64 * 5.0;
        let score = Fit::new(frequency, samples.len()).energy(samples);
        if score > best.1 {
            best = (frequency, score);
        }
    }
    best.0
}

#[derive(Clone, Copy)]
struct RowState {
    header: Header,
    row: usize,
    /// Absolute nominal marker position, or accepted marker position after lock.
    next: usize,
    component: Component,
    addressed: bool,
    coding: super::coding::Coding,
    origin: Option<usize>,
    received: usize,
    quality: f64,
    deadline: usize,
}

#[derive(Clone, Copy)]
struct Acquired {
    header: Header,
    addressed: bool,
    coding: super::coding::Coding,
}

#[derive(Clone, Copy)]
struct HeaderCandidate {
    origin: usize,
    header_symbol: usize,
    acquired: Option<Acquired>,
}

/// Identity retained solely for CRC-validated BWS3 component reacquisition.
/// minimum prevents a later marker from being placed at an earlier guessed coordinate. Pixel positions advance after an address has been accepted.
#[derive(Clone, Copy)]
struct Recovery {
    header: Header,
    coding: super::coding::Coding,
    minimum: usize,
    next: usize,
    deadline: usize,
}

/// Streaming PCM storage, independent of retained receiver pictures.
/// Header origins, component positions and recovery cursors are absolute sample indices. Buffer trimming preserves every still-needed search or data range. Header scanning runs alongside an active component.
pub struct Decoder {
    samples: Vec<i16>,
    base: usize,
    search: usize,
    row: Option<RowState>,
    candidate: Option<HeaderCandidate>,
    recovery: Option<Recovery>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            base: 0,
            search: 0,
            row: None,
            candidate: None,
            recovery: None,
        }
    }
}

impl Decoder {
    /// Consumes contiguous PCM and publishes newly measured plane samples.
    /// Native silence and noise are ordinary input. Missing calibration evidence abandons sequential placement within continuous PCM. A later protected header establishes its own group coordinates.
    /// Preamble lookahead is at most 68 ms at 48000 Hz. The synthesized 8 ms ending fade and 60 ms guard provide that lookahead for final pixels. Partial components publish only complete pixel intervals before a reserved header origin; other entries remain unusable.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Decoded> {
        self.samples.extend_from_slice(samples);
        let mut output = Vec::new();
        let end = self.base + self.samples.len();

        loop {
            self.poll_header(end);

            let Some(mut state) = self.row else {
                if self.poll_recovery(end) {
                    continue;
                }
                if self.install_header(&mut output) {
                    continue;
                }
                break;
            };

            let limit = self.candidate.map_or(end, |candidate| {
                candidate.origin.min(end)
            });
            let address_samples = if state.addressed {
                state.coding.samples(state.component)
            } else {
                0
            };

            if state.origin.is_none() {
                let needed = state.next.saturating_add(
                    LINE_PREFIX + address_samples + TIMING_MARGIN,
                );
                if needed > limit {
                    if self.candidate.map_or(false, |candidate| {
                        candidate.acquired.is_some() && candidate.origin < needed
                    }) {
                        self.row = None;
                        self.recovery = None;
                        self.install_header(&mut output);
                        continue;
                    }
                    break;
                }

                let expected = state.next.saturating_sub(self.base);
                let Some((origin, quality)) = find_row_marker(
                    &self.samples, expected, TIMING_MARGIN,
                ) else {
                    self.lose_row(state, &mut output);
                    continue;
                };

                if state.addressed && state.coding.addressed(state.component) {
                    let Some(address) = decode_address(
                        &self.samples, origin, state.header, state.coding,
                    ) else {
                        self.lose_row(state, &mut output);
                        continue;
                    };
                    let minimum = (state.header.first_row + state.row) * 3
                        + state.component.code() as usize;
                    if address.ordinal() < minimum {
                        self.lose_row(state, &mut output);
                        continue;
                    }
                    state.row = address.y - state.header.first_row;
                    state.component = address.component;
                }

                state.next = self.base + origin;
                state.origin = Some(state.next);
                state.quality = quality;
                self.row = Some(state);
            }

            let origin = state.origin.unwrap();
            let width = state.component.width(state.header.width);
            let pixel_samples = state.header.pixel_samples();
            let data_start = origin + LINE_PREFIX + address_samples;

            // The next unchecked coarse header candidate can refine one hop backwards. Samples before that boundary have been screened.
            let screened = self.candidate.map_or(
                self.search.saturating_sub(HEADER_HOP),
                |candidate| candidate.origin,
            ).min(limit);
            let available = screened.saturating_sub(data_start) / pixel_samples;
            let available = available.min(width);

            if available > state.received {
                let mut row = Row {
                    header: state.header,
                    y: state.header.first_row + state.row,
                    component: state.component,
                    gray: vec![0; width],
                    usable: vec![false; width],
                    confidence: vec![0.0; width],
                    quality: state.quality,
                };
                self.decode_row(
                    origin - self.base, &mut row,
                    state.received, available, address_samples,
                );
                output.push(Decoded::Row(row));
                state.received = available;
                self.row = Some(state);
            }

            if available < width {
                if self.candidate.map_or(false, |candidate| {
                    candidate.acquired.is_some()
                        && candidate.origin < data_start + width * pixel_samples
                }) {
                    self.row = None;
                    self.recovery = None;
                    self.install_header(&mut output);
                    continue;
                }
                break;
            }

            let next = data_start + width * pixel_samples;
            if let Some(component) = state.component.next(state.header.mode) {
                self.row = Some(RowState {
                    next, component, origin: None, received: 0,
                    ..state
                });
            } else if state.row + 1 == state.header.rows {
                self.row = None;
            } else {
                self.row = Some(RowState {
                    row: state.row + 1,
                    next,
                    component: Component::Luma,
                    origin: None,
                    received: 0,
                    ..state
                });
            }
        }

        let mut keep = self.search.saturating_sub(HEADER_HOP + TIMING_MARGIN);
        if let Some(candidate) = self.candidate {
            keep = keep.min(candidate.origin);
        }
        if let Some(state) = self.row {
            keep = keep.min(state.next.saturating_sub(TIMING_MARGIN));
        }
        if let Some(recovery) = self.recovery {
            keep = keep.min(
                recovery.next.saturating_sub(HEADER_HOP + TIMING_MARGIN),
            );
        }

        let discard = keep.saturating_sub(self.base).min(self.samples.len());
        if discard >= 16384 {
            self.samples.drain(..discard);
            self.base += discard;
        }
        output
    }

    /// Reserves an observable preamble before attempting its complete header.
    /// Failed protected headers resume monotonically after the candidate. A valid pending header remains available while preceding component pixels are published in chronological order.
    fn poll_header(&mut self, end: usize) {
        self.search = self.search.max(self.base);

        loop {
            if let Some(mut candidate) = self.candidate {
                if candidate.acquired.is_some()
                    || candidate.origin.saturating_add(
                        PREAMBLE_SAMPLES + 64 * candidate.header_symbol,
                    ) > end
                {
                    return;
                }

                if let Some(acquired) = decode_header(
                    &self.samples, candidate.origin - self.base, candidate.header_symbol,
                ) {
                    candidate.acquired = Some(acquired);
                    self.candidate = Some(candidate);
                    return;
                }

                self.candidate = None;
                self.search = self.search.max(candidate.origin + HEADER_HOP);
            }

            if self.search.saturating_add(PREAMBLE_SAMPLES + HEADER_HOP) > end {
                return;
            }

            let expected = self.search - self.base;
            self.search += HEADER_HOP;

            let Some(score) = preamble_score(&self.samples, expected, 96) else {
                continue;
            };
            if score < 0.72 {
                continue;
            }

            let low = expected.saturating_sub(HEADER_HOP);
            let high = expected + HEADER_HOP;
            let mut selected: Option<(usize, f64)> = None;
            for origin in (low..=high).step_by(12) {
                if let Some(score) = preamble_score(&self.samples, origin, 24) {
                    if selected.map_or(true, |(_, previous)| score > previous) {
                        selected = Some((origin, score));
                    }
                }
            }

            if let Some((origin, _)) = selected {
                if let Some(header_symbol) = preamble_symbol_samples(&self.samples, origin) {
                    self.candidate = Some(HeaderCandidate {
                        origin: self.base + origin,
                        header_symbol,
                        acquired: None,
                    });
                }
            }
        }
    }

    fn install_header(&mut self, output: &mut Vec<Decoded>) -> bool {
        let Some(candidate) = self.candidate else {
            return false;
        };
        let Some(acquired) = candidate.acquired else {
            return false;
        };

        self.candidate = None;
        self.recovery = None;
        self.search = candidate.origin + PREAMBLE_SAMPLES + 64 * candidate.header_symbol;
        self.row = Some(RowState {
            header: acquired.header,
            row: 0,
            next: self.search,
            component: Component::Luma,
            addressed: acquired.addressed,
            coding: acquired.coding,
            origin: None,
            received: 0,
            quality: 0.0,
            // Retained identity cannot interpret arbitrarily late markers. New group headers remain searchable throughout this interval.
            deadline: self.search.saturating_add(60 * SAMPLE_RATE),
        });
        output.push(Decoded::Header(acquired.header));
        true
    }

    fn lose_row(&mut self, state: RowState, output: &mut Vec<Decoded>) {
        self.row = None;
        output.push(Decoded::Lost {
            header: state.header,
            y: state.header.first_row + state.row,
            component: state.component,
        });

        self.recovery = state.addressed.then_some(Recovery {
            header: state.header,
            coding: state.coding,
            minimum: (state.header.first_row + state.row) * 3
                + state.component.code() as usize,
            next: state.next.saturating_sub(TIMING_MARGIN) + HEADER_HOP,
            deadline: state.deadline,
        });
    }

    /// Searches later addressed components and places them by decoded coordinates.
    /// Marker fit screens candidates, but only a corrected header-bound address admits them. A complete later group preamble bounds this search even while its protected header is still arriving.
    fn poll_recovery(&mut self, end: usize) -> bool {
        let Some(mut recovery) = self.recovery else {
            return false;
        };
        let limit = self.candidate.map_or(end, |candidate| {
            candidate.origin.min(end)
        }).min(recovery.deadline);
        recovery.next = recovery.next.max(self.base);

        while recovery.next.saturating_add(
            LINE_PREFIX + recovery.coding.samples(Component::Luma) + HEADER_HOP,
        ) <= limit {
            let expected = recovery.next - self.base;
            recovery.next += HEADER_HOP;

            if row_marker_score(&self.samples, expected)
                .map_or(true, |score| score < 0.60)
            {
                continue;
            }

            let Some((origin, quality)) = find_row_marker(
                &self.samples, expected, HEADER_HOP,
            ) else {
                continue;
            };
            let Some(address) = decode_address(
                &self.samples, origin, recovery.header, recovery.coding,
            ) else {
                continue;
            };
            if address.ordinal() < recovery.minimum {
                continue;
            }

            let origin = self.base + origin;
            self.row = Some(RowState {
                header: recovery.header,
                row: address.y - recovery.header.first_row,
                next: origin,
                component: address.component,
                addressed: true,
                coding: recovery.coding,
                origin: Some(origin),
                received: 0,
                quality,
                deadline: recovery.deadline,
            });
            self.recovery = None;
            return true;
        }

        self.recovery = if end >= recovery.deadline {
            None
        } else {
            Some(recovery)
        };
        false
    }

    /// Measures only complete pixel intervals not published by an earlier call.
    /// References retain their physical prefix positions. The BWS3 address shifts only the pixel origin, not black/white calibration observations.

    /// Measures only complete pixel intervals not published by an earlier call.
    /// References retain their physical prefix positions. The BWS3 address shifts only the pixel origin, not black/white calibration observations.
    fn decode_row(
        &self,
        origin: usize,
        row: &mut Row,
        first: usize,
        count: usize,
        address_samples: usize,
    ) {
        let black = &self.samples[
            origin + BLACK_START + 48..origin + BLACK_START + REFERENCE_SAMPLES - 48
        ];
        let white = &self.samples[
            origin + WHITE_START + 48..origin + WHITE_START + REFERENCE_SAMPLES - 48
        ];
        let black_frequency = reference_frequency(black, 1500.0);
        let white_frequency = reference_frequency(white, 2300.0);
        if white_frequency - black_frequency < 700.0 {
            return;
        }

        let pixel_samples = row.header.pixel_samples();
        let margin = (pixel_samples / 8).max(2);
        let observed_samples = pixel_samples - margin * 2;
        let frequency_step = (white_frequency - black_frequency) / 32.0;
        let bank: Vec<_> = (0..33).map(|index| {
            Fit::new(
                black_frequency + index as f64 * frequency_step,
                observed_samples,
            )
        }).collect();
        let reference_energy = (
            energy(black) / black.len() as f64
        ).min(energy(white) / white.len() as f64);

        let reference_quality = tone_score(black, black_frequency)
            .min(tone_score(white, white_frequency));
        for x in first..count {
            let start = origin + LINE_PREFIX + address_samples
                + x * pixel_samples + margin;
            let observed = &self.samples[start..start + observed_samples];
            let signal_energy = energy(observed);
            if signal_energy < reference_energy * observed_samples as f64 * 0.01
                || signal_energy < observed_samples as f64
            {
                continue;
            }

            let mut powers = [0.0f64; 33];
            for (power, fit) in powers.iter_mut().zip(&bank) {
                *power = fit.energy(observed);
            }
            let best = (0..33).max_by(|left, right| {
                powers[*left].total_cmp(&powers[*right])
            }).unwrap();

            let fit = (powers[best] / signal_energy).clamp(0.0, 1.0);
            if fit < 0.55 {
                continue;
            }

            let fraction = if best > 0 && best < 32 {
                let denominator = powers[best - 1] - 2.0 * powers[best] + powers[best + 1];
                if denominator < -1e-9 {
                    (
                        0.5 * (powers[best - 1] - powers[best + 1]) / denominator
                    ).clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };

            row.gray[x] = (
                (best as f64 + fraction) * 255.0 / 32.0
            ).round().clamp(0.0, 255.0) as u8;
            let rails = observed.iter().filter(|sample| {
                **sample == i16::MIN || **sample == i16::MAX
            }).count();
            let headroom = 1.0 - rails as f64 / observed.len() as f64;
            let quality = fit.min(reference_quality).min(row.quality) * headroom;
            if quality.is_finite() && quality > 0.0 {
                row.confidence[x] = quality.clamp(0.0, 1.0);
                row.usable[x] = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_settings() -> ScanSettings {
        ScanSettings {
            address_parity: 8,
            address_ms: 8,
            row_address: false,
            ..ScanSettings::default()
        }
    }

    #[test]
    fn header_round_trips_and_rejects_invalid_coordinates() {
        let header = Header {
            id: 17, width: 64, height: 64,
            first_row: 16, rows: 16, pixel_us: 2000,
            address_flags: None,
            mode: ScanMode::Mono,
        };
        assert_eq!(Header::read(&header.data()).unwrap().first_row, 16);

        let invalid = Header { first_row: 60, rows: 16, ..header };
        assert!(Header::read(&invalid.data()).is_none());
    }

    #[test]
    fn burst_limit_reduces_group_size_before_playback() {
        let source = Arc::new(Raster {
            width: 64, height: 64, gray: vec![128; 4096],
        });
        let settings = ScanSettings {
            pixel_us: 8000,
            rows_per_burst: 16,
            maximum_burst_ms: 2000,
            ..test_settings()
        };
        let plan = prepare(source, settings).unwrap();

        assert_eq!(plan.bursts.len(), 64);
        assert!(plan.bursts.iter().all(|burst| burst.rows == 1));
        assert!(plan.bursts.iter().all(|burst| {
            burst.samples.len() <= settings.maximum_burst_ms as usize * 48
        }));
    }

    #[test]
    fn extended_header_preserves_256_pixel_dimensions_and_colour_mode() {
        let header = Header {
            id: 123,
            width: 256,
            height: 256,
            first_row: 240,
            rows: 16,
            pixel_us: 2000,
            address_flags: None,
            mode: ScanMode::Colour,
        };
        let data = header.data();
        assert_eq!(&data[..4], b"BWS3");

        let restored = Header::read(&data).unwrap();
        assert_eq!(restored.width, 256);
        assert_eq!(restored.height, 256);
        assert_eq!(restored.first_row, 240);
        assert_eq!(restored.mode, ScanMode::Colour);
        assert_eq!(restored.line_samples(), (72 + 384 * 2) * 48);
    }

    #[test]
    fn legacy_monochrome_groups_remain_receivable() {
        let source = Raster {
            width: 16,
            height: 4,
            gray: (0..64).map(|index| (index * 3) as u8).collect(),
        };

        // Independent BWS1 fixture: no BWS3 addresses are transmitted.
        let mut data = [0u8; 24];
        data[..4].copy_from_slice(b"BWS1");
        data[4..12].copy_from_slice(&source.identifier(2000).to_le_bytes());
        data[12] = 16;
        data[13] = 4;
        data[15] = 4;
        data[16..18].copy_from_slice(&2000u16.to_le_bytes());
        data[18] = 1;
        let crc = crate::protocol::crc16(&data[..22]);
        data[22..24].copy_from_slice(&crc.to_le_bytes());
        let word = crate::chord::encode_rs_block(&data).unwrap();

        let mut legacy = Oscillator::new(-6.0);
        legacy.silence(60);
        for symbol in PREAMBLE {
            legacy.tone(625.0 + 125.0 * symbol as f64, SYMBOL);
        }
        for byte in word {
            for symbol in [byte >> 4, byte & 15] {
                legacy.tone(625.0 + 125.0 * symbol as f64, SYMBOL);
            }
        }
        for y in 0..4 {
            legacy.tone(1050.0, 384);
            legacy.tone(1500.0, 288);
            legacy.tone(2300.0, 288);
            legacy.tone(1900.0, 192);
            for &pixel in &source.gray[y * 16..(y + 1) * 16] {
                legacy.tone(1500.0 + pixel as f64 * 800.0 / 255.0, 96);
            }
        }

        let samples = legacy.finish();
        let mut decoder = Decoder::default();
        let mut picture = None;

        for chunk in samples.chunks(127) {
            for event in decoder.push(chunk) {
                match event {
                    Decoded::Header(header) => {
                        picture = Some(crate::scan::Picture::new(header));
                    }
                    Decoded::Row(row) => {
                        picture.as_mut().unwrap().merge(&row).unwrap();
                    }
                    Decoded::Lost { .. } => panic!("clean legacy marker was lost"),
                }
            }
        }

        let picture = picture.unwrap();
        assert_eq!(picture.complete_rows(), 4);
        let bitmap = picture.bitmap();
        let error = bitmap.rgba.chunks_exact(4).zip(&source.gray)
            .map(|(pixel, expected)| pixel[0].abs_diff(*expected) as usize)
            .sum::<usize>();
        assert!((error as f64 / 64.0) < 10.0);
    }

    #[test]
    fn colour_components_publish_separately_and_merge_into_a_picture() {
        let mut rgba = Vec::new();
        for y in 0..8 {
            for x in 0..16 {
                let pixel = if x < 8 {
                    [220, 30 + y * 5, 40, 255]
                } else {
                    [20, 190, 160, 255]
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        let source = Arc::new(Bitmap { width: 16, height: 8, rgba });
        let plan = prepare_source(source, ScanSettings {
            mode: ScanMode::Colour,
            maximum_side: 16,
            wake_ms: 0,
            rows_per_burst: 4,
            ..test_settings()
        }).unwrap();

        let mut decoder = Decoder::default();
        let mut picture: Option<crate::scan::Picture> = None;
        let mut components = [0usize; 3];
        let mut seen = [[false; 3]; 8];

        for burst in &plan.bursts {
            for chunk in burst.samples.chunks(2048) {
                for event in decoder.push(chunk) {
                    match event {
                        Decoded::Header(header) => {
                            if picture.is_none() {
                                picture = Some(crate::scan::Picture::new(header));
                            }
                        }
                        Decoded::Row(row) => {
                            let component = row.component.code() as usize;
                            if !seen[row.y][component] {
                                seen[row.y][component] = true;
                                components[component] += 1;
                            }
                            picture.as_mut().unwrap().merge(&row).unwrap();
                        }
                        Decoded::Lost { .. } => panic!("clean colour marker was lost"),
                    }
                }
            }
        }

        assert_eq!(components, [8, 8, 8]);
        let picture = picture.unwrap();
        assert!(picture.pixels() >= 120);
        assert!(picture.colour_pixels() >= 112);

        let decoded = picture.bitmap();
        let error = decoded.rgba.chunks_exact(4)
            .zip(plan.preview.rgba.chunks_exact(4))
            .map(|(actual, expected)| {
                (0..3).map(|channel| {
                    actual[channel].abs_diff(expected[channel]) as usize
                }).sum::<usize>()
            }).sum::<usize>();
        assert!((error as f64 / (16 * 8 * 3) as f64) < 15.0);
    }

    #[test]
    fn local_scan_decodes_rows_from_chunked_pcm() {
        let mut gray = Vec::new();
        for y in 0..8 {
            for x in 0..16 {
                gray.push(((x * 13 + y * 7) % 256) as u8);
            }
        }
        let source = Arc::new(Raster { width: 16, height: 8, gray: gray.clone() });
        let plan = prepare(source, ScanSettings {
            wake_ms: 0,
            rows_per_burst: 4,
            ..test_settings()
        }).unwrap();

        let mut decoder = Decoder::default();
        let mut received = 0usize;
        let mut error = 0usize;
        let mut seen = [false; 128];

        for burst in &plan.bursts {
            for chunk in burst.samples.chunks(2048) {
                for event in decoder.push(chunk) {
                    if let Decoded::Row(row) = event {
                        for x in 0..row.header.width {
                            let pixel = row.y * 16 + x;
                            if row.usable[x] && !seen[pixel] {
                                seen[pixel] = true;
                                received += 1;
                                error += row.gray[x].abs_diff(gray[pixel]) as usize;
                            }
                        }
                    }
                }
            }
        }

        assert!(received >= 120, "only {} pixels received", received);
        assert!((error as f64 / received.max(1) as f64) < 10.0);
    }

    #[test]
    fn marker_timing_resolves_trimmed_window_plateaus() {
        for phase in [0.13, 0.77, 2.4, 4.9] {
            let mut oscillator = Oscillator::new(-6.0);
            oscillator.phase = phase;
            oscillator.tone(1875.0, 541);
            let origin = oscillator.output.len();

            oscillator.tone(1050.0, 384);
            oscillator.tone(1500.0, 288);
            oscillator.tone(2300.0, 288);
            oscillator.tone(1900.0, 192);
            oscillator.tone(625.0, 512);

            for displacement in [-144isize, -36, 0, 36, 144] {
                let expected = (origin as isize + displacement) as usize;
                let selected = find_row_marker(
                    &oscillator.output, expected, TIMING_MARGIN,
                ).unwrap();

                // A continuous oscillator emits the first next-segment sample at the boundary phase. One sample of boundary ambiguity is therefore allowed, but not the trimmed-window plateau.
                assert!(
                    selected.0.abs_diff(origin) <= 1,
                    "marker {} selected as {} from expected {}",
                    origin, selected.0, expected,
                );
                assert!(selected.1 > 0.99);
            }
        }
    }

    #[test]
    fn marker_ties_keep_the_expected_sample_coordinate() {
        assert!(marker_better((100, 1.0), Some((112, 1.0)), 100));
        assert!(!marker_better((112, 1.0), Some((100, 1.0)), 100));
        assert!(!marker_better(
            (112, 1.0), Some((100, 1.0 - 1e-12)), 100,
        ));
        assert!(marker_better(
            (112, 1.0), Some((100, 0.95)), 100,
        ));
    }

    #[test]
    fn refined_marker_search_still_requires_every_calibration_segment() {
        let mut oscillator = Oscillator::new(-6.0);
        oscillator.tone(1900.0, 256);
        let origin = oscillator.output.len();

        oscillator.tone(1050.0, 384);
        oscillator.tone(1500.0, 288);
        oscillator.tone(2300.0, 288);
        oscillator.tone(1900.0, 192);
        oscillator.tone(625.0, 512);

        oscillator.output[origin..origin + 384].fill(0);
        assert!(find_row_marker(
            &oscillator.output, origin, TIMING_MARGIN,
        ).is_none());
    }

    #[test]
    fn one_millisecond_colour_components_retain_their_marker_boundaries() {
        let mut rgba = Vec::new();
        for _ in 0..3 {
            for colour in [
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255, 255, 0, 255],
            ] {
                for _ in 0..4 {
                    rgba.extend_from_slice(&colour);
                }
            }
        }

        let plan = prepare_source(
            Arc::new(Bitmap { width: 16, height: 3, rgba }),
            ScanSettings {
                mode: ScanMode::Colour,
                maximum_side: 16,
                pixel_us: 1000,
                wake_ms: 0,
                rows_per_burst: 3,
                ..test_settings()
            },
        ).unwrap();

        let header = Header {
            id: plan.id,
            width: 16,
            height: 3,
            first_row: 0,
            rows: 3,
            pixel_us: 1000,
            address_flags: None,
            mode: ScanMode::Colour,
        };
        let samples = &plan.bursts[0].samples;
        let mut origin = 60 * 48 + HEADER_SAMPLES;

        for _ in 0..3 {
            for component in [Component::Luma, Component::Cb, Component::Cr] {
                let selected = find_row_marker(
                    samples, origin + 36, TIMING_MARGIN,
                ).unwrap();
                assert!(selected.0.abs_diff(origin) <= 1);
                origin += header.component_samples(component)
                    + super::super::address::SAMPLES;
            }
        }

        for chunk_size in [127, 2048] {
            let (picture, losses) = receive_picture(samples, chunk_size);
            assert!(losses.is_empty());
            assert_eq!(picture.pixels(), 48);
            assert_eq!(picture.colour_pixels(), 48);
            assert_eq!(picture.complete_rows(), 3);
        }
    }

    fn colour_plan() -> Arc<Plan> {
        prepare_source(
            Arc::new(Bitmap {
                width: 16,
                height: 8,
                rgba: [80, 140, 190, 255].repeat(128),
            }),
            ScanSettings {
                mode: ScanMode::Colour,
                maximum_side: 16,
                wake_ms: 0,
                rows_per_burst: 4,
                ..test_settings()
            },
        ).unwrap()
    }

    fn receive_picture(
        samples: &[i16],
        chunk_size: usize,
    ) -> (crate::scan::Picture, Vec<(usize, Component)>) {
        let mut decoder = Decoder::default();
        let mut picture: Option<crate::scan::Picture> = None;
        let mut losses = Vec::new();

        for chunk in samples.chunks(chunk_size) {
            for event in decoder.push(chunk) {
                match event {
                    Decoded::Header(header) => {
                        if picture.is_none() {
                            picture = Some(crate::scan::Picture::new(header));
                        } else {
                            assert_eq!(picture.as_ref().unwrap().id, header.id);
                        }
                    }
                    Decoded::Row(row) => {
                        picture.as_mut().unwrap().merge(&row).unwrap();
                    }
                    Decoded::Lost { y, component, .. } => {
                        losses.push((y, component));
                    }
                }
            }
        }
        (picture.unwrap(), losses)
    }

    #[test]
    fn missing_cb_sync_reacquires_cr_without_relabeling_it() {
        let plan = colour_plan();
        let header = Header {
            id: plan.id,
            width: 16,
            height: 8,
            first_row: 0,
            rows: 4,
            pixel_us: 2000,
            address_flags: None,
            mode: ScanMode::Colour,
        };
        let luma = header.component_samples(Component::Luma)
            + super::super::address::SAMPLES;
        let cb_marker = 60 * 48 + HEADER_SAMPLES + luma;
        let mut samples = plan.bursts[0].samples.to_vec();
        samples[cb_marker..cb_marker + 384].fill(0);

        let (picture, losses) = receive_picture(&samples, 127);
        assert!(losses.contains(&(0, Component::Cb)));
        assert_eq!(picture.pixels(), 64);
        assert_eq!(picture.colour_pixels(), 48);
        assert_eq!(picture.complete_rows(), 3);
    }

    #[test]
    fn continuous_noise_after_cutoff_does_not_block_the_next_group() {
        let plan = colour_plan();
        let first_marker = 60 * 48 + HEADER_SAMPLES;
        let luma = LINE_PREFIX + super::super::address::SAMPLES + 16 * 96;
        let cut = first_marker + luma + LINE_PREFIX
            + super::super::address::SAMPLES + 2 * 96;

        let mut samples = plan.bursts[0].samples[..cut].to_vec();
        let mut random = 0x1234_5678u32;
        for _ in 0..SAMPLE_RATE * 2 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            samples.push(((random & 2047) as i32 - 1024) as i16);
        }
        samples.extend_from_slice(&plan.bursts[1].samples);

        for chunk_size in [127, 2048, 8191] {
            let (picture, losses) = receive_picture(&samples, chunk_size);
            assert!(!losses.is_empty());
            assert!(picture.pixels() >= 80);
            assert!(picture.colour_pixels() >= 64);
            assert_eq!(picture.complete_rows(), 4);
        }
    }

    #[test]
    fn a_new_header_preempts_an_incomplete_component_without_a_pcm_gap() {
        let plan = colour_plan();
        let pixel_start = 60 * 48 + HEADER_SAMPLES + LINE_PREFIX
            + super::super::address::SAMPLES;
        let cut = pixel_start + 8 * 96;
        let mut samples = plan.bursts[0].samples[..cut].to_vec();

        // Splice directly at the new preamble. No inserted silence, PCM reset or application sequence discontinuity assists acquisition.
        samples.extend_from_slice(&plan.bursts[1].samples[60 * 48..]);

        for chunk_size in [127, 2048, 8191] {
            let (picture, _) = receive_picture(&samples, chunk_size);
            assert!(picture.pixels() >= 72);
            assert_eq!(picture.colour_pixels(), 64);
            assert_eq!(picture.complete_rows(), 4);
        }
    }

    #[test]
    fn a_repeated_group_completes_an_interrupted_picture() {
        let plan = colour_plan();
        let cut = 60 * 48 + HEADER_SAMPLES + LINE_PREFIX
            + super::super::address::SAMPLES + 8 * 96;
        let mut samples = plan.bursts[0].samples[..cut].to_vec();
        samples.resize(samples.len() + SAMPLE_RATE, 0);
        samples.extend_from_slice(&plan.bursts[1].samples);
        samples.extend_from_slice(&plan.bursts[0].samples);

        let (picture, _) = receive_picture(&samples, 2048);
        assert_eq!(picture.pixels(), 128);
        assert_eq!(picture.colour_pixels(), 128);
        assert_eq!(picture.complete_rows(), 8);
    }

    #[test]
    fn independent_search_storage_stays_bounded_during_silence() {
        let mut decoder = Decoder::default();
        for _ in 0..2000 {
            assert!(decoder.push(&[0; 2048]).is_empty());
            assert!(decoder.samples.len() < 20000);
        }
        assert!(decoder.base > 0);
    }

    #[test]
    fn separate_groups_can_be_received_without_the_first_group() {
        let source = Arc::new(Raster {
            width: 8, height: 8, gray: vec![100; 64],
        });
        let plan = prepare(source, ScanSettings {
            wake_ms: 0,
            rows_per_burst: 4,
            ..test_settings()
        }).unwrap();
        let mut decoder = Decoder::default();
        let mut rows = Vec::new();

        for chunk in plan.bursts[1].samples.chunks(2048) {
            for event in decoder.push(chunk) {
                if let Decoded::Row(row) = event {
                    if !rows.contains(&row.y) {
                        rows.push(row.y);
                    }
                }
            }
        }
        assert_eq!(rows, vec![4, 5, 6, 7]);
    }
}