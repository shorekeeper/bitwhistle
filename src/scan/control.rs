//! One-codeword Scan parameter Offers and matching acknowledgments over Radio.
//! Records contain exactly twenty-four RS data bytes. Byte zero is 0xB4 for Offer or 0xB5 for ACK; byte one is zero following code blocks. Bytes 2..6 hold an exchange token, 6..14 the picture identifier and 14/15 dimensions minus one. Byte 16 is mode; 17 contains pixel duration in 250 us units; 18 contains Coding flags; 19 is maximum prepared group rows. Byte 20 stores rounded-up 100 ms pause units in bits 0..5 and passes minus one in bits 6..7. Byte 21 is version two; 22..24 contain CRC-16 of bytes 0 through 21. Integers are little-endian. Version one records use pixel milliseconds, four Coding bits, at most sixteen rows and an unpartitioned pause byte.
//! The existing Radio modulator supplies acquisition, profile markers and RS(32,24). The Scan receiver consumes its physical block events directly. These private record kinds stay within the Scan receiver. Their shape satisfies the physical zero-following-block convention.
//! An ACK echoes every offered parameter and token. It confirms receiver support for the description. A stale or different ACK cannot authorize a retained transmission route.
//! Tokens distinguish retry exchanges; retries reuse the same token. Token and picture identity serve matching only. Multipoint mode accepts an independently described group directly and stays silent on this path.
//! Radio PCM uses the existing profile and native VOX routing. Native device transitions and acknowledgment deadlines belong to the Scan controller.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::chord::ChordProfile;
use crate::core::{Error, Result};

use super::coding::Coding;
use super::phy::{Header, Plan};

const OFFER: u8 = 0xB4;
const ACK: u8 = 0xB5;

/// A validated immutable record. Construction and parsing enforce its layout.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Record {
    data: [u8; 24],
}

#[derive(Clone, Copy)]
pub(crate) struct Received {
    pub record: Record,
    /// Detected Radio profile, used by the receiver's acknowledgment waveform.
    pub profile: ChordProfile,
}

/// Per-process counter mixed with time and PID for nonzero exchange identity.
/// This is collision resistance for ordinary independent application instances.
pub(crate) fn token() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let time = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let mut value = time ^ ((std::process::id() as u64) << 32)
        ^ (count as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 30;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^= value >> 27;
    ((value ^ (value >> 32)) as u32).max(1)
}

impl Record {
    pub(crate) fn offer(plan: &Plan, token: u32) -> Result<Self> {
        let coding = Coding::from_settings(plan.settings)
            .ok_or_else(|| Error::data("unsupported Scan address description"))?;
        let rows = plan.bursts.first()
            .ok_or_else(|| Error::data("prepared Scan has no groups"))?.rows;

        let mut data = [0u8; 24];
        data[0] = OFFER;
        data[2..6].copy_from_slice(&token.to_le_bytes());
        data[6..14].copy_from_slice(&plan.id.to_le_bytes());
        data[14] = (plan.image.width - 1) as u8;
        data[15] = (plan.image.height - 1) as u8;
        data[16] = plan.settings.mode.wire();
        data[17] = (plan.settings.pixel_us / 250) as u8;
        data[18] = coding.flags();
        data[19] = rows as u8;
        data[20] = ((plan.settings.pause_ms + 99) / 100) as u8
            | (((plan.settings.passes - 1) as u8) << 6);
        data[21] = 2;
        Self::seal(data).ok_or_else(|| Error::data("invalid Scan parameter offer"))
    }

    fn seal(mut data: [u8; 24]) -> Option<Self> {
        let crc = crate::protocol::crc16(&data[..22]);
        data[22..].copy_from_slice(&crc.to_le_bytes());
        Self::parse(&data)
    }

    pub(crate) fn parse(data: &[u8; 24]) -> Option<Self> {
        let record = Self { data: *data };
        let modern = data[21] == 2;
        let pixel_us = record.pixel_us();
        if !matches!(data[0], OFFER | ACK)
            || data[1] != 0
            || u32::from_le_bytes(data[2..6].try_into().ok()?) == 0
            || u64::from_le_bytes(data[6..14].try_into().ok()?) == 0
            || crate::config::ScanMode::from_wire(data[16]).is_none()
            || !crate::config::ScanSettings::supports_pixel_us(pixel_us)
            || Coding::from_flags(data[18]).is_none()
            || (!modern && (data[18] > 15 || data[17] > 8))
            || !(1..=if modern { 64 } else { 16 }).contains(&data[19])
            || data[19] as usize > data[15] as usize + 1
            || (if modern { data[20] & 63 } else { data[20] }) > 50
            || !matches!(data[21], 1 | 2)
            || crate::protocol::crc16(&data[..22])
                != u16::from_le_bytes([data[22], data[23]])
        {
            return None;
        }
        Some(record)
    }

    pub(crate) fn data(self) -> [u8; 24] {
        self.data
    }

    pub(crate) fn is_offer(self) -> bool {
        self.data[0] == OFFER
    }

    pub(crate) fn acknowledge(self) -> Self {
        let mut data = self.data;
        data[0] = ACK;
        Self::seal(data).expect("a validated Offer has a valid echoed ACK")
    }

    pub(crate) fn confirms(self, offer: Self) -> bool {
        self.data[0] == ACK && offer.is_offer()
            && self.data[2..22] == offer.data[2..22]
    }

    /// A receiver activation retains one offered picture description. New tokens for the same description allow manual continuation and repeats.
    pub(crate) fn same_picture(self, other: Self) -> bool {
        self.data[6..22] == other.data[6..22]
    }

    fn pixel_us(self) -> u32 {
        self.data[17] as u32 * if self.data[21] == 2 { 250 } else { 1000 }
    }

    pub(crate) fn allows(self, header: Header) -> bool {
        header.id == u64::from_le_bytes(self.data[6..14].try_into().unwrap())
            && header.width == self.data[14] as usize + 1
            && header.height == self.data[15] as usize + 1
            && header.mode.wire() == self.data[16]
            && header.pixel_us == self.pixel_us()
            && header.address_flags == Some(self.data[18])
            && header.rows <= self.data[19] as usize
    }

    pub(crate) fn description(self) -> String {
        let coding = Coding::from_flags(self.data[18]).unwrap();
        let passes = if self.data[21] == 2 {
            (self.data[20] >> 6) + 1
        } else {
            1
        };

        crate::i18n::format("gui.f.scan_parameters", &[
            (self.data[14] as usize + 1).to_string(),
            (self.data[15] as usize + 1).to_string(),
            crate::config::ScanMode::from_wire(self.data[16]).unwrap().name().to_string(),
            format!("{:.2}", self.pixel_us() as f64 / 1000.0),
            coding.description(),
            passes.to_string(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::config::ScanSettings;
    use crate::image::bmp::Bitmap;

    fn offer(token: u32) -> Record {
        let plan = super::super::phy::prepare_source(
            Arc::new(Bitmap {
                width: 16, height: 8,
                rgba: [10, 20, 30, 255].repeat(128),
            }),
            ScanSettings { wake_ms: 0, ..ScanSettings::default() },
        ).unwrap();
        Record::offer(&plan, token).unwrap()
    }

    #[test]
    fn acknowledgment_echoes_the_exact_description_and_token() {
        let record = offer(71);
        assert!(record.acknowledge().confirms(record));
        assert!(!record.confirms(record));
        assert!(!record.acknowledge().confirms(offer(72)));
        assert!(record.same_picture(offer(72)));
    }

    #[test]
    fn corrupted_or_foreign_records_are_not_scan_controls() {
        let mut data = offer(71).data();
        data[18] ^= 4;
        assert!(Record::parse(&data).is_none());

        data = offer(71).data();
        data[0] = 0xA0;
        assert!(Record::seal(data).is_none());
    }

    #[test]
    fn radio_carries_a_private_offer_as_one_physical_codeword() {
        let record = offer(93);
        let samples = crate::radio::modulate_code_blocks(
            &[record.data()], ChordProfile::Fast,
        ).unwrap();
        let mut decoder = crate::radio::CodeBlockDecoder::new(
            crate::radio::SAMPLE_RATE,
        ).unwrap();
        let mut accepted = None;

        for chunk in samples.chunks(2048) {
            if let crate::chord::CodeBlockStatus::Events { events, .. } =
                decoder.push(chunk).unwrap()
            {
                for event in events {
                    if let crate::chord::CodeBlockEvent::Accepted { data, .. } = event {
                        accepted = Record::parse(&data);
                    }
                }
            }
        }

        assert!(accepted.unwrap().acknowledge().confirms(record));
    }
}