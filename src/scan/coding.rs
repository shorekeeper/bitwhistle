//! Protected Scan address and group-header timing description.
//! Five bits encode address parity count, six/eight-millisecond address symbols, per-component/per-row address placement and group data-symbol duration. Reserved bits must be zero. Analog pixel intervals remain independent.
//! Bit four selects a six-millisecond protected group data symbol. The eight acquisition symbols retain their eight-millisecond timing. Complementary normal/fast acquisition sequences announce the group data timing before those data symbols are interpreted. Protected metadata must agree with it.
//! BWS3 uses twelve address bytes and 8 ms symbols. BWS4 supports the low four bits and retains 8 ms group data symbols. BWS5 supports all five bits. BWS1/BWS2 have no component addresses.
//! Row-address mode sends an address only before Y. Sequential Cb/Cr still require calibration markers. After marker loss only a protected Y restores coordinates. Source plane samples are independent of address overhead.

use crate::config::ScanSettings;

use super::colour::Component;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Coding {
    pub parity: usize,
    pub symbol_ms: usize,
    pub row_only: bool,
    pub header_ms: usize,
    pub legacy: bool,
}

impl Coding {
    pub const LEGACY: Self = Self {
        parity: 8,
        symbol_ms: 8,
        row_only: false,
        header_ms: 8,
        legacy: true,
    };

    pub fn from_settings(settings: ScanSettings) -> Option<Self> {
        if ![0, 2, 4, 8].contains(&settings.address_parity)
            || ![6, 8].contains(&settings.address_ms)
            || ![6, 8].contains(&settings.header_ms)
        {
            return None;
        }
        Some(Self {
            parity: settings.address_parity as usize,
            symbol_ms: settings.address_ms as usize,
            row_only: settings.row_address,
            header_ms: settings.header_ms as usize,
            legacy: false,
        })
    }

    /// Bits 0..1 select parity, bit 2 selects 6 ms addresses, bit 3 selects Y-only addressing and bit 4 selects 6 ms group data symbols.
    pub fn flags(self) -> u8 {
        let parity = match self.parity {
            0 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => unreachable!("validated Scan address parity"),
        };
        parity | (u8::from(self.symbol_ms == 6) << 2)
            | (u8::from(self.row_only) << 3)
            | (u8::from(self.header_ms == 6) << 4)
    }

    pub fn from_flags(flags: u8) -> Option<Self> {
        if flags & !31 != 0 {
            return None;
        }
        Some(Self {
            parity: [0, 2, 4, 8][(flags & 3) as usize],
            symbol_ms: if flags & 4 != 0 { 6 } else { 8 },
            row_only: flags & 8 != 0,
            header_ms: if flags & 16 != 0 { 6 } else { 8 },
            legacy: false,
        })
    }

    pub fn bytes(self) -> usize {
        4 + self.parity
    }

    pub fn symbol_samples(self) -> usize {
        self.symbol_ms * 48
    }

    pub fn addressed(self, component: Component) -> bool {
        !self.row_only || component == Component::Luma
    }

    pub fn samples(self, component: Component) -> usize {
        if self.addressed(component) {
            self.bytes() * 2 * self.symbol_samples()
        } else {
            0
        }
    }

    pub fn header_symbol_samples(self) -> usize {
        self.header_ms * 48
    }

    pub fn header_samples(self) -> usize {
        8 * 384 + 64 * self.header_symbol_samples()
    }

    pub fn description(self) -> String {
        let protection = if self.parity == 0 {
            "CRC-16".to_string()
        } else {
            format!("RS({},{})", self.bytes(), 4)
        };
        let placement = crate::i18n::tr(if self.row_only {
            "gui.s.address_y"
        } else {
            "gui.s.address_all"
        });

        crate::i18n::format("gui.f.address_description", &[
            protection,
            self.symbol_ms.to_string(),
            self.header_ms.to_string(),
            placement.to_string(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_description_round_trips() {
        for parity in [0, 2, 4, 8] {
            for symbol_ms in [6, 8] {
                for header_ms in [6, 8] {
                    for row_only in [false, true] {
                        let coding = Coding {
                            parity, symbol_ms, row_only, header_ms, legacy: false,
                        };
                        assert_eq!(Coding::from_flags(coding.flags()), Some(coding));
                    }
                }
            }
        }
        assert!(Coding::from_flags(32).is_none());
    }

    #[test]
    fn row_addresses_and_fast_headers_have_exact_sample_counts() {
        let coding = Coding {
            parity: 2,
            symbol_ms: 6,
            row_only: true,
            header_ms: 6,
            legacy: false,
        };
        assert_eq!(coding.samples(Component::Luma), 72 * 48);
        assert_eq!(coding.samples(Component::Cb), 0);
        assert_eq!(coding.samples(Component::Cr), 0);
        assert_eq!(coding.header_samples(), (64 + 384) * 48);
    }
}