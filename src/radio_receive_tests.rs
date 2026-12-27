//! Synthetic PCM coverage for search history and rejected burst boundaries.
//! Fixtures compare every accepted record with its generated source. Inputs are generated PCM held in memory. Long idle input exercises search trimming before the largest window arrives.

use super::*;

fn records() -> Vec<[u8; RS_DATA_BYTES]> {
    let mut records = Vec::new();
    for index in 0..MAX_STREAM_CODE_BLOCKS {
        let mut data = [0u8; RS_DATA_BYTES];
        for (position, byte) in data[..RS_DATA_BYTES - 2].iter_mut().enumerate() {
            *byte = (position as u8).wrapping_mul(29)
                .wrapping_add(index as u8 * 7);
        }
        data[0] = if index == 0 { 0xB7 } else { 0xB9 };
        data[1] = if index == 0 {
            (MAX_STREAM_CODE_BLOCKS - 1) as u8
        } else {
            0
        };
        let crc = protocol::crc16(&data[..RS_DATA_BYTES - 2]);
        data[RS_DATA_BYTES - 2..].copy_from_slice(&crc.to_le_bytes());
        records.push(data);
    }
    records
}

#[test]
fn a_full_window_survives_long_idle_search_history_at_every_profile() {
    let expected = records();

    for profile in ChordProfile::ALL {
        let mut decoder = CodeBlockDecoder::new(SAMPLE_RATE).unwrap();
        let idle = vec![0i16; SAMPLE_RATE as usize * 10];

        for chunk in idle.chunks(2048) {
            assert!(matches!(
                decoder.push(chunk).unwrap(),
                CodeBlockStatus::Listening { .. },
            ));
        }

        let samples = modulate_code_blocks(&expected, profile).unwrap();
        let mut seen = vec![false; expected.len()];
        let mut completed = false;

        for chunk in samples.chunks(2048) {
            if let CodeBlockStatus::Events {
                events, burst_complete, ..
            } = decoder.push(chunk).unwrap() {
                for event in events {
                    match event {
                        CodeBlockEvent::Accepted { index, data, .. } => {
                            assert_eq!(expected.get(index), Some(&data));
                            assert!(!seen[index]);
                            seen[index] = true;
                        }
                        CodeBlockEvent::Rejected { index } => {
                            panic!("clean record {} was rejected", index);
                        }
                    }
                }
                if burst_complete {
                    completed = true;
                    break;
                }
            }
        }

        assert!(completed, "profile {} did not close its window", profile.code());
        assert!(seen.iter().all(|seen| *seen));
    }
}

#[test]
fn failed_header_is_reported_once_before_the_unknown_burst_closes() {
    let expected = records();
    let profile = ChordProfile::Fast;
    let mut samples = modulate_code_blocks(&expected, profile).unwrap();
    let first = SAMPLE_RATE as usize * GUARD_MS as usize / 1000
        + COMB_MARKER_SAMPLES
        + START_MARKER_CHORDS * profile.frame_samples();
    let last = first + wire_chords(RS_BLOCK_BYTES) * profile.frame_samples();
    samples[first..last].fill(0);

    let mut decoder = CodeBlockDecoder::new(SAMPLE_RATE).unwrap();
    let mut rejected_headers = 0usize;
    let mut early_rejection = false;
    let mut completed = false;

    for chunk in samples.chunks(2048) {
        if let CodeBlockStatus::Events {
            events, burst_complete, ..
        } = decoder.push(chunk).unwrap() {
            for event in events {
                match event {
                    CodeBlockEvent::Rejected { index: 0 } => {
                        rejected_headers += 1;
                        early_rejection |= !burst_complete;
                    }
                    CodeBlockEvent::Accepted { .. } => {
                        panic!("a failed routing header cannot authorize payload");
                    }
                    CodeBlockEvent::Rejected { index } => {
                        panic!("payload record {} was interpreted without a header", index);
                    }
                }
            }
            if burst_complete {
                completed = true;
                break;
            }
        }
    }

    assert_eq!(rejected_headers, 1);
    assert!(early_rejection);
    assert!(completed);
}

#[test]
fn decoder_value_does_not_embed_four_fft_workspaces() {
    // This bounds the movable decoder value. Detector banks own their FFT data on the heap.
    assert!(std::mem::size_of::<CodeBlockDecoder>() <= 16 * 1024);
}

#[test]
fn a_buffered_successor_is_decoded_without_another_capture_block() {
    let expected = records();
    let profile = ChordProfile::Fast;

    // Acquire the predecessor through ordinary streaming input before exposing another preamble. Streaming input establishes that the start detector acquired the first transmission.
    let mut invalid = expected[0];
    invalid[22] ^= 1;
    let mut predecessor = modulate_code_blocks(&[invalid], profile).unwrap();
    let header_end = SAMPLE_RATE as usize * GUARD_MS as usize / 1000
        + COMB_MARKER_SAMPLES
        + (START_MARKER_CHORDS + wire_chords(RS_BLOCK_BYTES))
            * profile.frame_samples();
    predecessor[header_end..].fill(0);

    let mut decoder = CodeBlockDecoder::new(SAMPLE_RATE).unwrap();
    let mut consumed = 0usize;
    let mut rejected = false;

    for chunk in predecessor.chunks(2048) {
        consumed += chunk.len();
        if let CodeBlockStatus::Events {
            events, burst_complete, ..
        } = decoder.push(chunk).unwrap() {
            assert!(!burst_complete);
            assert_eq!(events.len(), 1);
            assert!(matches!(
                events[0], CodeBlockEvent::Rejected { index: 0 },
            ));
            rejected = true;
            break;
        }
    }
    assert!(rejected, "streamed predecessor header must be rejected");

    let mut remaining = predecessor[consumed..].to_vec();
    remaining.resize(
        remaining.len() + SAMPLE_RATE as usize * 650 / 1000, 0,
    );
    remaining.extend_from_slice(
        &modulate_code_blocks(&expected, profile).unwrap(),
    );

    let next = decoder.push(&remaining).unwrap();
    let CodeBlockStatus::Events {
        events, burst_complete, ..
    } = next else {
        panic!("buffered successor must publish its decoded records");
    };
    assert!(burst_complete);
    assert_eq!(events.len(), expected.len());

    for (expected_index, event) in events.into_iter().enumerate() {
        match event {
            CodeBlockEvent::Accepted { index, data, .. } => {
                assert_eq!(index, expected_index);
                assert_eq!(data, expected[expected_index]);
            }
            CodeBlockEvent::Rejected { index } => {
                panic!("clean successor record {} was rejected", index);
            }
        }
    }
}

#[test]
fn a_verified_successor_preempts_a_crc_valid_truncated_burst() {
    let expected = records();

    for profile in ChordProfile::ALL {
        // The first protected record announces eight following records. Its actual waveform contains no following records. CRC and RS are valid, so recovery relies on successor acquisition.
        let mut samples = modulate_code_blocks(
            &[expected[0]], profile,
        ).unwrap();
        samples.resize(
            samples.len() + SAMPLE_RATE as usize * 650 / 1000, 0,
        );
        samples.extend_from_slice(
            &modulate_code_blocks(&expected, profile).unwrap(),
        );

        let mut decoder = CodeBlockDecoder::new(SAMPLE_RATE).unwrap();
        let mut starts = 0usize;
        let mut seen = vec![false; expected.len()];
        let mut completed = false;

        for chunk in samples.chunks(2048) {
            if let CodeBlockStatus::Events {
                events, burst_complete, ..
            } = decoder.push(chunk).unwrap() {
                for event in events {
                    match event {
                        CodeBlockEvent::Accepted { index: 0, data, .. } => {
                            starts += 1;
                            assert_eq!(data, expected[0]);
                            if starts == 2 {
                                seen[0] = true;
                            }
                        }
                        CodeBlockEvent::Accepted { index, data, .. } => {
                            if starts == 2 {
                                assert_eq!(data, expected[index]);
                                assert!(!seen[index]);
                                seen[index] = true;
                            }
                        }
                        CodeBlockEvent::Rejected { index } => {
                            assert!(
                                starts < 2,
                                "successor record {} rejected at profile {}",
                                index, profile.code(),
                            );
                        }
                    }
                }
                if starts == 2 && burst_complete {
                    completed = true;
                    break;
                }
            }
        }

        assert_eq!(starts, 2, "profile {} missed successor acquisition", profile.code());
        assert!(completed);
        assert!(seen.iter().all(|seen| *seen));
    }
}

#[test]
fn rebasing_keeps_completed_search_observations_completed() {
    let mut search = crate::radio_dsp::Search::default();
    let samples = vec![0i16; SAMPLE_RATE as usize * 2];

    assert!(search.poll(&samples, SAMPLE_RATE).is_none());
    let summary = search.summary();
    search.rebase(2048);
    assert!(search.poll(&samples[2048..], SAMPLE_RATE).is_none());
    assert_eq!(search.summary(), summary);
}