//! Synthetic PCM coverage for independently described Scan speed choices.
//! Source pixels remain fixed across address budgets and placement policies. Receiver inputs are generated PCM. Tests compare recovered raster values and verify acquisition without Radio offers.

use std::sync::Arc;

use crate::config::{ScanMode, ScanSettings};
use crate::image::bmp::Bitmap;

use super::phy::{self, Decoded};
use super::Picture;

#[test]
fn every_address_speed_choice_describes_and_decodes_its_own_groups() {
    let source = Arc::new(Bitmap {
        width: 16,
        height: 4,
        rgba: [70, 130, 190, 255].repeat(64),
    });

    for parity in [0, 2, 4, 8] {
        for address_ms in [6, 8] {
            for row_address in [false, true] {
                let plan = phy::prepare_source(
                    source.clone(),
                    ScanSettings {
                        mode: ScanMode::Colour,
                        wake_ms: 0,
                        address_parity: parity,
                        address_ms,
                        row_address,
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
                                    if picture.is_none() {
                                        picture = Some(Picture::new(header));
                                    }
                                }
                                Decoded::Row(row) => {
                                    picture.as_mut().unwrap().merge(&row).unwrap();
                                }
                                Decoded::Lost { .. } => {
                                    panic!("clean addressed component was lost");
                                }
                            }
                        }
                    }
                }

                let picture = picture.unwrap();
                assert_eq!(picture.complete_rows(), 4);
                assert_eq!(picture.colour_pixels(), 64);
                let error = picture.bitmap().rgba.iter().zip(&plan.preview.rgba)
                    .map(|(actual, expected)| actual.abs_diff(*expected) as usize)
                    .sum::<usize>();
                assert!((error as f64 / (64 * 4) as f64) < 12.0);
            }
        }
    }
}

#[test]
fn a_late_multipoint_receiver_needs_no_offer_or_initial_radio_comb() {
    let plan = phy::prepare_source(
        Arc::new(Bitmap {
            width: 16, height: 4,
            rgba: [70, 130, 190, 255].repeat(64),
        }),
        ScanSettings {
            mode: ScanMode::Colour,
            rows_per_burst: 2,
            wake_ms: 0,
            row_address: true,
            address_ms: 6,
            ..ScanSettings::default()
        },
    ).unwrap();

    let mut decoder = phy::Decoder::default();
    let mut picture = None;
    for chunk in plan.bursts[1].samples.chunks(2048) {
        for event in decoder.push(chunk) {
            match event {
                Decoded::Header(header) => picture = Some(Picture::new(header)),
                Decoded::Row(row) => {
                    picture.as_mut().unwrap().merge(&row).unwrap();
                }
                Decoded::Lost { .. } => panic!("late clean group lost placement"),
            }
        }
    }

    assert_eq!(picture.unwrap().complete_rows(), 2);
}

#[test]
fn reducing_address_overhead_does_not_change_sampled_image_identity() {
    let source = Arc::new(Bitmap {
        width: 16, height: 4,
        rgba: [70, 130, 190, 255].repeat(64),
    });
    let settings = ScanSettings {
        mode: ScanMode::Colour,
        wake_ms: 0,
        rows_per_burst: 4,
        address_parity: 8,
        ..ScanSettings::default()
    };
    let strong = phy::prepare_source(source.clone(), settings).unwrap();
    let fast = phy::prepare_source(
        source,
        ScanSettings {
            address_parity: 2,
            address_ms: 6,
            row_address: true,
            ..settings
        },
    ).unwrap();

    assert_eq!(strong.id, fast.id);
    assert_eq!(strong.preview.rgba, fast.preview.rgba);
    assert_eq!(strong.image.gray, fast.image.gray);
    assert!(fast.audio_seconds() < strong.audio_seconds());
}