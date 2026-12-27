//! Synthetic PCM checks for group timing and fractional pixel metadata.
//! Fixtures exercise independent acquisition without an Offer, complete output budgeting, extended row coordinates and exact segment accounting. Fractional pixel tests establish framing behavior.

use std::sync::Arc;

use crate::config::{ScanMode, ScanSettings};
use crate::image::bmp::Bitmap;

use super::phy::{self, Decoded};
use super::Picture;

fn source(width: usize, height: usize) -> Arc<Bitmap> {
    Arc::new(Bitmap {
        width, height,
        rgba: [80, 130, 180, 255].repeat(width * height),
    })
}

#[test]
fn either_header_speed_acquires_without_prior_parameters() {
    for header_ms in [6, 8] {
        let plan = phy::prepare_source(
            source(16, 4),
            ScanSettings {
                mode: ScanMode::Colour,
                header_ms,
                wake_ms: 0,
                rows_per_burst: 2,
                ..ScanSettings::default()
            },
        ).unwrap();
        let mut decoder = phy::Decoder::default();
        let mut picture: Option<Picture> = None;
        for burst in &plan.bursts {
            for chunk in burst.samples.chunks(127) {
                for event in decoder.push(chunk) {
                    match event {
                        Decoded::Header(header) => {
                            assert_eq!(header.pixel_us, 2000);
                            if picture.is_none() {
                                picture = Some(Picture::new(header));
                            }
                        }
                        Decoded::Row(row) => {
                            picture.as_mut().unwrap().merge(&row).unwrap();
                        }
                        Decoded::Lost { .. } => panic!("clean marker was lost"),
                    }
                }
            }
        }
        assert_eq!(picture.unwrap().complete_rows(), 4);
    }
}

#[test]
fn sixty_four_rows_fit_one_group_when_the_complete_output_budget_allows_it() {
    let plan = phy::prepare_source(
        source(8, 64),
        ScanSettings {
            maximum_side: 64,
            rows_per_burst: 64,
            maximum_burst_ms: 60000,
            wake_ms: 0,
            row_address: true,
            ..ScanSettings::default()
        },
    ).unwrap();
    assert_eq!(plan.bursts.len(), 1);
    assert_eq!(plan.bursts[0].rows, 64);

    let mut decoder = phy::Decoder::default();
    let mut seen = [false; 64];
    for chunk in plan.bursts[0].samples.chunks(2048) {
        for event in decoder.push(chunk) {
            if let Decoded::Row(row) = event {
                seen[row.y] = true;
            }
        }
    }
    assert!(seen.iter().all(|seen| *seen));
}

#[test]
fn fractional_pixel_intervals_are_received_from_their_group_metadata() {
    for pixel_us in [500, 750] {
        let plan = phy::prepare_source(
            source(8, 2),
            ScanSettings {
                maximum_side: 8,
                pixel_us,
                header_ms: 6,
                wake_ms: 0,
                row_address: true,
                ..ScanSettings::default()
            },
        ).unwrap();
        let mut decoder = phy::Decoder::default();
        let mut rows = [false; 2];

        for chunk in plan.bursts[0].samples.chunks(127) {
            for event in decoder.push(chunk) {
                match event {
                    Decoded::Header(header) => assert_eq!(header.pixel_us, pixel_us),
                    Decoded::Row(row) => {
                        assert_eq!(row.header.pixel_us, pixel_us);
                        rows[row.y] = true;
                    }
                    Decoded::Lost { .. } => panic!("fractional framing lost a marker"),
                }
            }
        }
        assert!(rows.iter().all(|seen| *seen));
    }
}

#[test]
fn segment_accounting_matches_pcm_and_sequence_passes_exactly() {
    let settings = ScanSettings {
        mode: ScanMode::Colour,
        pixel_us: 750,
        header_ms: 6,
        address_ms: 6,
        row_address: true,
        rows_per_burst: 2,
        wake_ms: 100,
        pause_ms: 250,
        passes: 3,
        ..ScanSettings::default()
    };
    let plan = phy::prepare_source(source(16, 4), settings).unwrap();
    let pcm: usize = plan.bursts.iter().map(|burst| burst.samples.len()).sum();
    let entries = plan.bursts.len() * settings.passes as usize;
    let expected = pcm * settings.passes as usize
        + entries.saturating_sub(1) * settings.pause_ms as usize * 48;

    assert_eq!(plan.timing().total_samples(), expected);
    assert_eq!(plan.total_seconds(), expected as f64 / 48000.0);
}

#[test]
fn service_speed_changes_do_not_change_sampled_image_identity() {
    let settings = ScanSettings { wake_ms: 0, ..ScanSettings::default() };
    let normal = phy::prepare_source(source(16, 4), settings).unwrap();
    let fast = phy::prepare_source(
        source(16, 4),
        ScanSettings { header_ms: 6, ..settings },
    ).unwrap();

    assert_eq!(normal.id, fast.id);
    assert_eq!(normal.preview.rgba, fast.preview.rgba);
    assert_eq!(
        normal.bursts[0].samples.len() - fast.bursts[0].samples.len(),
        128 * 48,
    );
}