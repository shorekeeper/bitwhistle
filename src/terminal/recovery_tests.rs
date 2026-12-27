//! Record-level coverage for sparse addressed recovery and atomic admission.
//! Tests operate on protected records and envelopes. Everything runs on records in memory. Every repair reuses the original source, message and envelope byte image.

use super::*;

fn message(destination: u32) -> Message {
    let payload: Vec<u8> = (0..320usize).map(|index| {
        32 + ((index * 37 + index * index * 11 + index / 7) % 95) as u8
    }).collect();
    Message {
        local: 1,
        source: 11,
        destination,
        id: 71,
        reply: 0,
        source_call: "ONE".to_string(),
        destination_call: String::new(),
        kind: Kind::Text,
        payload: Arc::from(payload),
        delivery: Delivery::Preparing,
    }
}

fn window(message: &Message, wire: &[u8], base: usize) -> (Header, Vec<Data>) {
    let header = Header::for_message(message, wire, base).unwrap();
    let chunks = (base..base + header.span as usize).map(|sequence| {
        let first = sequence * DATA_BYTES;
        let last = (first + DATA_BYTES).min(wire.len());
        read_data(
            &data_record(header, sequence, &wire[first..last]),
            header,
        ).unwrap()
    }).collect();
    (header, chunks)
}

#[test]
fn broadcast_holes_can_be_repaired_without_repeating_admitted_records() {
    let original = message(0);
    let wire = encode(&original).unwrap();
    assert!(wire.len() > DATA_BYTES * WINDOW * 2);

    let (first_header, _) = window(&original, &wire, 0);
    let mut assembly = Assembly::new(first_header);
    let count = wire.len().div_ceil(DATA_BYTES);
    let mut delivered = None;

    for base in (0..count).step_by(WINDOW) {
        let (header, chunks) = window(&original, &wire, base);
        let kept: Vec<_> = chunks.into_iter()
            .filter(|chunk| chunk.sequence != 3 && chunk.sequence != WINDOW + 2)
            .collect();
        let (_, message) = assembly.merge(header, &kept).unwrap();
        assert!(message.is_none());
    }

    let (header, missing) = assembly.missing_window().unwrap();
    assert_eq!(header.base, 0);
    assert_eq!(missing, 1 << 3);

    let request = RepeatRequest::for_header(header, 22, missing);
    let parsed = RepeatRequest::read(&request.encode()).unwrap();
    assert_eq!(parsed.window.source, 22);
    assert_eq!(parsed.window.destination, original.source);
    assert_eq!(parsed.window.message, original.id);
    assert_eq!(parsed.window.mask, missing);
    assert!(Ack::read(&request.encode()).is_none());

    while let Some((requested, missing)) = assembly.missing_window() {
        let (header, chunks) = window(
            &original, &wire, requested.base as usize,
        );
        assert_eq!(header.span, requested.span);
        let chunks: Vec<_> = chunks.into_iter().filter(|chunk| {
            let offset = chunk.sequence - header.base as usize;
            missing & (1 << offset) != 0
        }).collect();
        let (_, message) = assembly.merge(header, &chunks).unwrap();
        if message.is_some() {
            delivered = message;
        }
    }

    let delivered = delivered.unwrap();
    assert_eq!(delivered.payload, original.payload);
    assert_eq!(delivered.source, original.source);
    assert_eq!(delivered.destination, 0);
    assert_eq!(delivered.id, original.id);
    assert!(assembly.missing_window().is_none());
}

#[test]
fn a_conflicting_window_does_not_commit_its_earlier_valid_record() {
    let original = message(22);
    let wire = encode(&original).unwrap();
    let (header, chunks) = window(&original, &wire, 0);
    let mut assembly = Assembly::new(header);
    assembly.merge(header, &[chunks[1].clone()]).unwrap();
    let before = assembly.preview(header).unwrap().received;

    let mut conflict = chunks[1].clone();
    conflict.bytes[0] ^= 1;
    assert!(assembly.merge(
        header, &[chunks[0].clone(), conflict],
    ).is_err());

    assert_eq!(assembly.preview(header).unwrap().received, before);
    assert!(assembly.parts[0].is_none());
    assert_eq!(assembly.parts[1].as_ref(), Some(&chunks[1].bytes));
}

#[test]
fn bad_complete_envelope_does_not_commit_the_final_record() {
    let original = message(22);
    let wire = encode(&original).unwrap();
    let count = wire.len().div_ceil(DATA_BYTES);
    let (first_header, _) = window(&original, &wire, 0);
    let mut assembly = Assembly::new(first_header);

    for base in (0..count).step_by(WINDOW) {
        let (header, chunks) = window(&original, &wire, base);
        let kept: Vec<_> = chunks.into_iter()
            .filter(|chunk| chunk.sequence + 1 != count).collect();
        assembly.merge(header, &kept).unwrap();
    }

    let base = (count - 1) / WINDOW * WINDOW;
    let (header, chunks) = window(&original, &wire, base);
    let final_chunk = chunks.last().unwrap().clone();
    let mut damaged = final_chunk.clone();
    *damaged.bytes.last_mut().unwrap() ^= 1;

    assert!(assembly.merge(header, &[damaged]).is_err());
    assert!(assembly.parts[count - 1].is_none());
    assert!(!assembly.completed);

    let (_, delivered) = assembly.merge(header, &[final_chunk]).unwrap();
    assert_eq!(delivered.unwrap().payload, original.payload);
}

#[test]
fn envelope_length_exposes_windows_whose_headers_never_arrived() {
    let original = message(0);
    let wire = encode(&original).unwrap();
    let (header, chunks) = window(&original, &wire, 0);
    let mut assembly = Assembly::new(header);
    assembly.merge(header, &chunks).unwrap();

    let (missing, mask) = assembly.missing_window().unwrap();
    assert_eq!(missing.base as usize, WINDOW);
    assert_eq!(missing.span as usize, WINDOW);
    assert_eq!(mask, u8::MAX);
}

#[test]
fn requests_require_a_nonempty_protected_mask_and_real_addresses() {
    let original = message(0);
    let wire = encode(&original).unwrap();
    let header = Header::for_message(&original, &wire, 0).unwrap();

    let valid = RepeatRequest::for_header(header, 22, 1);
    assert!(RepeatRequest::read(&valid.encode()).is_some());
    assert!(RepeatRequest::read(
        &RepeatRequest::for_header(header, 22, 0).encode(),
    ).is_none());
    assert!(RepeatRequest::read(
        &RepeatRequest::for_header(header, 0, 1).encode(),
    ).is_none());

    let mut damaged = valid.encode();
    damaged[17] ^= 1;
    assert!(RepeatRequest::read(&damaged).is_none());
}

#[test]
fn text_that_cannot_enter_a_document_is_refused_before_transmission() {
    let mut original = message(22);
    original.payload = Arc::from(&b"one\0two"[..]);
    assert!(encode(&original).is_err());
}