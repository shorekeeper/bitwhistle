//! Protected absolute component coordinates for BWS3 and BWS4.
//! BWS4 selects four address data bytes plus zero, two, four or eight RS check bytes. Symbols last six or eight milliseconds. An address may precede every component or Y only. The description is carried by each protected group. BWS3 retains the fixed twelve-byte address representation described below.
//! Twenty leading zero data bytes shorten the retained RS(32,24) code to twelve transmitted bytes: row, component, CRC-16 and eight parity bytes. Omitted positions keep their original field points. Encoding and correction use the existing chord encoder and algebraic errors-and-erasures decoder.
//! Row is an unsigned byte representing 0 through 255. Component codes are zero for Y, one for Cb and two for Cr. CRC-16 covers the complete canonical BWS3 group header followed by those two coordinate bytes. Coordinates from another image, group, mode or pixel duration therefore fail validation.
//! Each transmitted byte uses two eight-millisecond header-tone symbols. The address occupies 192 ms after the component's 24 ms calibration prefix. This protects placement.
//! Correction retains four-unknown-byte or eight-erasure capability within 2E + S <= 8. Confidence selects erasure hypotheses. Padding, coordinate bounds and CRC validate every result.

use crate::core::{Error, Result};

use super::colour::Component;
use super::phy::Header;


pub const WIRE_BYTES: usize = 12;
#[cfg(test)]
pub const SAMPLES: usize = WIRE_BYTES * 2 * 384;

/// Absolute image row and independently identified colour plane.
#[derive(Clone, Copy)]
pub struct Address {
    pub y: usize,
    pub component: Component,
}

impl Address {
    /// Fixed ordering also applies to monochrome, whose component code is zero.
    pub fn ordinal(self) -> usize {
        self.y * 3 + self.component.code() as usize
    }
}

fn checksum(
    header: Header,
    y: u8,
    component: u8,
    coding: super::coding::Coding,
) -> u16 {
    let mut bytes = [0u8; 28];
    bytes[..24].copy_from_slice(&header.data());
    bytes[24] = y;
    bytes[25] = component;

    if coding.legacy {
        crate::protocol::crc16(&bytes[..26])
    } else {
        // The new checksum domain binds parity, symbol timing and placement policy as well as the complete group and absolute coordinates.
        bytes[26] = coding.flags();
        bytes[27] = 4;
        crate::protocol::crc16(&bytes)
    }
}

fn valid_coordinates(
    header: Header,
    address: Address,
    coding: super::coding::Coding,
) -> bool {
    address.y >= header.first_row
        && address.y < header.first_row + header.rows
        && address.y < header.height
        && (header.mode == crate::config::ScanMode::Colour
            || address.component == Component::Luma)
        && coding.addressed(address.component)
}

fn read(
    data: &[u8; 4],
    header: Header,
    coding: super::coding::Coding,
) -> Option<Address> {
    let address = Address {
        y: data[0] as usize,
        component: Component::from_code(data[1])?,
    };
    if !valid_coordinates(header, address, coding)
        || checksum(header, data[0], data[1], coding)
            != u16::from_le_bytes([data[2], data[3]])
    {
        return None;
    }
    Some(address)
}

/// Encodes only the selected transmitted suffix.
/// CRC-16 is always present. Row-address policy refuses Cb/Cr addresses.
pub(super) fn encode_with(
    header: Header,
    address: Address,
    coding: super::coding::Coding,
) -> Result<[u8; WIRE_BYTES]> {
    if address.y > u8::MAX as usize
        || !valid_coordinates(header, address, coding)
    {
        return Err(Error::data("scan address is outside its protected group"));
    }

    let mut data = [0u8; 4];
    data[0] = address.y as u8;
    data[1] = address.component.code();
    let crc = checksum(header, data[0], data[1], coding);
    data[2..4].copy_from_slice(&crc.to_le_bytes());
    super::short_fec::encode(&data, coding.parity)
}

/// Corrects and validates exactly the selected address byte count.
/// The caller supplies byte confidence from the selected six/eight-millisecond symbol observations. Correction uses the received bytes and their confidence. Group coordinates and the checksum bind candidate admission.
pub(super) fn decode_with(
    wire: &[u8],
    confidence: &[f64],
    header: Header,
    coding: super::coding::Coding,
) -> Option<Address> {
    let (data, _) = super::short_fec::decode_rs_block_validated(
        wire, confidence, coding.parity,
        &mut |data| read(data, header, coding).is_some(),
    ).ok()?;
    read(&data, header, coding)
}

/// Fixed BWS3 entry retained for independently constructed legacy fixtures.
#[cfg(test)]
pub fn encode(header: Header, address: Address) -> Result<[u8; WIRE_BYTES]> {
    encode_with(header, address, super::coding::Coding::LEGACY)
}

#[cfg(test)]
pub fn decode(
    wire: &[u8; WIRE_BYTES],
    confidence: &[f64; WIRE_BYTES],
    header: Header,
) -> Option<Address> {
    decode_with(
        wire, confidence, header, super::coding::Coding::LEGACY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            id: 71,
            width: 256,
            height: 256,
            first_row: 240,
            rows: 16,
            pixel_us: 2000,
            address_flags: None,
            mode: crate::config::ScanMode::Colour,
        }
    }

    #[test]
    fn shortened_address_preserves_the_last_image_row() {
        let address = Address { y: 255, component: Component::Cr };
        let wire = encode(header(), address).unwrap();
        let restored = decode(&wire, &[1.0; WIRE_BYTES], header()).unwrap();

        assert_eq!(restored.y, 255);
        assert_eq!(restored.component, Component::Cr);
    }

    #[test]
    fn four_unknown_transmitted_bytes_are_corrected() {
        let address = Address { y: 247, component: Component::Cb };
        let mut wire = encode(header(), address).unwrap();
        for (index, position) in [0, 3, 7, 11].into_iter().enumerate() {
            wire[position] ^= 0x31 + index as u8;
        }

        let restored = decode(&wire, &[1.0; WIRE_BYTES], header()).unwrap();
        assert_eq!(restored.y, address.y);
        assert_eq!(restored.component, address.component);
    }

    #[test]
    fn eight_transmitted_erasures_are_corrected() {
        let address = Address { y: 250, component: Component::Luma };
        let mut wire = encode(header(), address).unwrap();
        let mut confidence = [1.0; WIRE_BYTES];

        for (index, position) in [0, 1, 3, 4, 6, 8, 9, 11].into_iter().enumerate() {
            wire[position] ^= 0x40 + index as u8;
            confidence[position] = 0.0;
        }

        let restored = decode(&wire, &confidence, header()).unwrap();
        assert_eq!(restored.y, address.y);
        assert_eq!(restored.component, address.component);
    }

    #[test]
    fn address_crc_binds_the_complete_group_context() {
        let original = header();
        let wire = encode(
            original, Address { y: 247, component: Component::Cb },
        ).unwrap();

        for other in [
            Header { id: 72, ..original },
            Header { first_row: 239, ..original },
            Header { pixel_us: 3000, ..original },
            Header { width: 255, ..original },
        ] {
            assert!(decode(&wire, &[1.0; WIRE_BYTES], other).is_none());
        }
    }

    #[test]
    fn invalid_rows_and_monochrome_chroma_are_refused() {
        assert!(encode(
            header(), Address { y: 239, component: Component::Luma },
        ).is_err());
        assert!(encode(
            header(), Address { y: 256, component: Component::Luma },
        ).is_err());

        let mono = Header { mode: crate::config::ScanMode::Mono, ..header() };
        assert!(encode(
            mono, Address { y: 247, component: Component::Cb },
        ).is_err());
    }
}