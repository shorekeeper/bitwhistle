//! Synthetic PCM coverage for independent transmission after a failed header.
//! The terminal worker receives sequential capture blocks through its ordinary bounded channel. A producer and consumer run concurrently so the fixture delivers every block in order.
//! The initial burst has no admissible terminal routing header. The following burst must establish its own header and publish exactly its generated data. Fixtures use a nonexistent history directory; loading reads its absence and leaves the filesystem unchanged.

use super::*;

fn expected_window() -> (Header, Arc<[u8]>, Vec<[u8; crate::chord::RS_DATA_BYTES]>) {
    let message = Message {
        local: 0,
        source: 0x12345678,
        destination: 0,
        id: 0x718293A4,
        reply: 0,
        source_call: "ONE".to_string(),
        destination_call: String::new(),
        kind: Kind::Text,
        payload: Arc::from(&b"independent broadcast after failed acquisition"[..]),
        delivery: Delivery::Preparing,
    };
    let wire = terminal::encode(&message).unwrap();
    let header = Header::for_message(&message, &wire, 0).unwrap();
    let mut records = vec![header.encode(header.mask())];

    for offset in 0..header.span as usize {
        let sequence = header.base as usize + offset;
        let first = sequence * DATA_BYTES;
        let last = (first + DATA_BYTES).min(wire.len());
        records.push(terminal::data_record(
            header, sequence, &wire[first..last],
        ));
    }
    (header, wire, records)
}

fn observe_successor(first: Vec<i16>, expected: Header, wire: Arc<[u8]>, next: &[i16]) {
    let directory = std::env::temp_dir().join(format!(
        "bitwhistle-dialog-read-only-test-{}-{}",
        std::process::id(), terminal::new_id(),
    ));
    assert!(!directory.exists());
    let worker = Worker::new(directory.clone()).unwrap();
    worker.activate(7);

    let mut samples = first;
    samples.resize(samples.len() + SAMPLE_RATE as usize * 650 / 1000, 0);
    samples.extend_from_slice(next);

    let sender = worker.sender.as_ref().unwrap().clone();
    let mut found = false;

    std::thread::scope(|scope| {
        scope.spawn(move || {
            for (sequence, samples) in samples.chunks(2048).enumerate() {
                sender.send(Work::Receive {
                    generation: 7,
                    session: 1,
                    sequence: sequence as u64,
                    samples: samples.to_vec(),
                }).unwrap();
            }
        });

        loop {
            let reply = worker.replies.as_ref().unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("terminal worker must publish the independent successor");

            if let Reply::Burst { generation, burst } = reply {
                assert_eq!(generation, 7);
                if burst.header != Some(expected) || !burst.complete {
                    continue;
                }

                assert_eq!(burst.rejected, 0);
                assert_eq!(burst.chunks.len(), expected.span as usize);
                assert!(burst.ack.is_none());
                assert!(burst.request.is_none());

                for (offset, chunk) in burst.chunks.iter().enumerate() {
                    let sequence = expected.base as usize + offset;
                    let first = sequence * DATA_BYTES;
                    let last = (first + DATA_BYTES).min(wire.len());
                    assert_eq!(chunk.sequence, sequence);
                    assert_eq!(chunk.bytes.as_slice(), &wire[first..last]);
                }
                found = true;
                break;
            }
        }
    });

    assert!(found);
    drop(worker);
    assert!(!directory.exists());
}

#[test]
fn unsupported_protected_first_record_does_not_capture_the_next_broadcast() {
    let (header, wire, records) = expected_window();
    let profile = ChordProfile::Fast;

    // The protected first record announces eight following records, but its tag belongs to no admitted terminal record. Its CRC and RS remain valid. Physical synthesis intentionally contains only that first record.
    let mut unidentified = header.encode(u8::MAX);
    unidentified[0] = 0xEE;
    unidentified[1] = 8;
    let crc = crate::protocol::crc16(&unidentified[..22]);
    unidentified[22..].copy_from_slice(&crc.to_le_bytes());

    let first = crate::radio::modulate_code_blocks(
        &[unidentified], profile,
    ).unwrap();
    let next = crate::radio::modulate_code_blocks(
        &records, profile,
    ).unwrap();

    observe_successor(first, header, wire, &next);
}

#[test]
fn lost_first_codeword_and_ending_comb_do_not_capture_the_next_broadcast() {
    let (header, wire, records) = expected_window();
    let profile = ChordProfile::Fast;
    let mut first = crate::radio::modulate_code_blocks(
        &[header.encode(header.mask())], profile,
    ).unwrap();

    // Keep canonical acquisition and internal markers. Remove the first codeword and all trailing evidence, including the ending comb. Without application rearming, the unknown burst can retain its lock until the maximum following-record deadline consumes the successor.
    let first_codeword = SAMPLE_RATE as usize * 60 / 1000
        + 16384
        + 4 * profile.frame_samples();
    first[first_codeword..].fill(0);

    let next = crate::radio::modulate_code_blocks(
        &records, profile,
    ).unwrap();

    observe_successor(first, header, wire, &next);
}