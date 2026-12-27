//! Explicit Scan configuration bundles without automatic transmission.
//! Standard presets pair monochrome and colour choices across resolution, pixel interval and service overhead. Experimental entries select 500 or 750 us pixels. They are selectable parameter combinations.
//! Resilience entries retain longer symbols, larger address check budgets, shorter independent groups or repeated complete sequences. These mechanisms provide additional acquisition opportunities and address redundancy. Analog pixel estimates remain outside FEC protection.
//! Applying a preset preserves topology and synthesized signal level. Native endpoints, output attenuation, VOX settings and Radio control profile belong to their existing owners and stay as set.
//! A preset affects the next preparation only. Previously prepared PCM retains its captured parameters until another image transmission is prepared.

use crate::config::{ScanMode, ScanSettings};

#[derive(Clone, Copy)]
pub(crate) struct Preset {
    pub name: &'static str,
    mode: ScanMode,
    side: u32,
    pixel_us: u32,
    header_ms: u32,
    parity: u32,
    address_ms: u32,
    row_address: bool,
    rows: u32,
    burst_ms: u32,
    pause_ms: u32,
    wake_ms: u32,
    passes: u32,
}

impl Preset {
    pub fn apply(self, settings: &mut ScanSettings) {
        settings.mode = self.mode;
        settings.maximum_side = self.side;
        settings.pixel_us = self.pixel_us;
        settings.header_ms = self.header_ms;
        settings.address_parity = self.parity;
        settings.address_ms = self.address_ms;
        settings.row_address = self.row_address;
        settings.rows_per_burst = self.rows;
        settings.maximum_burst_ms = self.burst_ms;
        settings.pause_ms = self.pause_ms;
        settings.wake_ms = self.wake_ms;
        settings.passes = self.passes;
    }
}

const fn preset(
    name: &'static str,
    mode: ScanMode,
    side: u32,
    pixel_us: u32,
    header_ms: u32,
    parity: u32,
    address_ms: u32,
    row_address: bool,
    rows: u32,
    burst_ms: u32,
    pause_ms: u32,
    wake_ms: u32,
    passes: u32,
) -> Preset {
    Preset {
        name, mode, side, pixel_us, header_ms, parity, address_ms,
        row_address, rows, burst_ms, pause_ms, wake_ms, passes,
    }
}

use ScanMode::{Colour as C, Mono as M};

pub(crate) const STANDARD: [Preset; 20] = [
    preset("gui.s.9bf4d9b14cdb9bf42b96", M, 32, 1000, 6, 2, 6, true, 32, 10000, 100, 100, 1),
    preset("gui.s.07a974ad7a98ca1b5bb3", M, 64, 1000, 6, 2, 6, true, 64, 15000, 100, 100, 1),
    preset("gui.s.2f3bd37554c1d37d02e0", M, 64, 2000, 8, 2, 8, false, 8, 5000, 250, 200, 1),
    preset("gui.s.fe22cf10d465cf676d20", M, 96, 2000, 8, 2, 8, true, 32, 15000, 250, 200, 1),
    preset("gui.s.71404c6bfe8050304f31", M, 128, 2000, 6, 2, 6, true, 32, 15000, 100, 200, 1),
    preset("gui.s.8d02115dc8e78d09be13", M, 192, 2000, 6, 2, 6, true, 64, 20000, 100, 200, 1),
    preset("gui.s.b5271b5f7513455de029", M, 256, 2000, 6, 2, 6, true, 64, 20000, 100, 200, 1),
    preset("gui.s.49d5a2b0a6bc7bc7dcf2", M, 128, 4000, 8, 4, 8, false, 16, 15000, 250, 300, 1),
    preset("gui.s.ee80d57c63c33ddd1fa2", M, 64, 750, 6, 2, 6, true, 64, 10000, 100, 100, 1),
    preset("gui.s.0e780b113895c281e799", M, 64, 500, 6, 2, 6, true, 64, 10000, 100, 100, 1),
    preset("gui.s.a5ffb2a85a7ba534d69a", C, 32, 1000, 6, 2, 6, true, 32, 10000, 100, 100, 1),
    preset("gui.s.3612cc12d7bc0f50544c", C, 64, 1000, 6, 2, 6, true, 32, 15000, 100, 100, 1),
    preset("gui.s.cacbcf617e990617e2ea", C, 64, 2000, 8, 2, 8, false, 4, 5000, 250, 200, 1),
    preset("gui.s.6fddb13a7a60af575b87", C, 96, 2000, 8, 2, 8, false, 16, 15000, 250, 200, 1),
    preset("gui.s.a974de5590267466cccd", C, 128, 2000, 6, 2, 6, true, 32, 15000, 100, 200, 1),
    preset("gui.s.8b7a4c187fc0c2fb9a75", C, 192, 2000, 6, 2, 6, true, 32, 20000, 100, 200, 1),
    preset("gui.s.b0339adfe30275c14026", C, 256, 2000, 6, 2, 6, true, 32, 20000, 100, 200, 1),
    preset("gui.s.53a3c7ce0b8ab6a10ece", C, 128, 4000, 8, 4, 8, false, 8, 15000, 250, 300, 1),
    preset("gui.s.22bc5545dab99b2797c7", C, 64, 750, 6, 2, 6, true, 32, 10000, 100, 100, 1),
    preset("gui.s.e15d5a9f7c5b47d56049", C, 64, 500, 6, 2, 6, true, 32, 10000, 100, 100, 1),
];

pub(crate) const RESILIENT: [Preset; 8] = [
    preset("gui.s.e3ff5d80af801535e22d", M, 64, 2000, 8, 8, 8, false, 8, 10000, 500, 400, 1),
    preset("gui.s.cc133962efefbf8c652c", M, 64, 2000, 8, 8, 8, false, 8, 10000, 500, 400, 2),
    preset("gui.s.74fcf057c24f4c4eb155", M, 128, 3000, 8, 8, 8, false, 4, 10000, 500, 500, 2),
    preset("gui.s.b43d36f5b9ae1b5ec55a", M, 128, 6000, 8, 8, 8, false, 4, 15000, 750, 500, 2),
    preset("gui.s.199ca3b97ea654fb8832", C, 64, 2000, 8, 8, 8, false, 4, 10000, 500, 400, 1),
    preset("gui.s.7a3aef4bfcbaa2401a55", C, 64, 2000, 8, 8, 8, false, 4, 10000, 500, 400, 2),
    preset("gui.s.0c88025f0539bf988c35", C, 128, 3000, 8, 8, 8, false, 2, 10000, 500, 500, 2),
    preset("gui.s.eeb4656c05f19ec7a36a", C, 128, 6000, 8, 8, 8, false, 2, 15000, 750, 500, 2),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::image::bmp::Bitmap;

    #[test]
    fn preset_counts_and_parameter_bounds_are_explicit() {
        assert_eq!(STANDARD.len(), 20);
        assert_eq!(RESILIENT.len(), 8);
        for preset in STANDARD.iter().chain(&RESILIENT) {
            let mut settings = ScanSettings::default();
            preset.apply(&mut settings);
            assert!(ScanSettings::supports_pixel_us(settings.pixel_us));
            assert!((1..=64).contains(&settings.rows_per_burst));
            assert!((1..=4).contains(&settings.passes));
            assert!(super::super::coding::Coding::from_settings(settings).is_some());
        }
    }

    #[test]
    fn presets_do_not_change_topology_or_signal_level() {
        let mut settings = ScanSettings {
            link_mode: crate::config::ScanLinkMode::P2P,
            level_dbfs: -18.0,
            ..ScanSettings::default()
        };
        for preset in STANDARD.iter().chain(&RESILIENT) {
            preset.apply(&mut settings);
            assert_eq!(settings.link_mode, crate::config::ScanLinkMode::P2P);
            assert_eq!(settings.level_dbfs, -18.0);
        }
    }

    #[test]
    fn every_preset_can_prepare_a_bounded_small_source() {
        let source = Arc::new(Bitmap {
            width: 8, height: 8,
            rgba: [80, 120, 160, 255].repeat(64),
        });
        for preset in STANDARD.iter().chain(&RESILIENT) {
            let mut settings = ScanSettings::default();
            preset.apply(&mut settings);
            let plan = super::super::phy::prepare_source(source.clone(), settings).unwrap();
            assert!(plan.bursts.iter().all(|burst| {
                burst.samples.len() <= settings.maximum_burst_ms as usize * 48
            }));
        }
    }
}