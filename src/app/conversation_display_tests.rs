//! Byte-budget and observation-time coverage for conversation presentation.
//! Fixtures exercise text preparation in memory. Payload input is unchanged.

use super::*;

#[test]
fn multiline_payload_expansion_respects_the_summary_byte_budget() {
    let source = "x\n".repeat(2000);
    let displayed = transcript_body(&source, 768);
    assert!(displayed.len() <= 768);
    assert!(displayed.ends_with("..."));
    assert!(displayed.contains("\n    "));
    assert_eq!(source.len(), 4000);
}

#[test]
fn summary_truncation_keeps_complete_utf8_scalars() {
    let scalar = char::from_u32(0x0416).unwrap();
    let source = scalar.to_string().repeat(1000);
    let displayed = transcript_body(&source, 767);
    assert!(displayed.len() <= 767);
    assert!(displayed.ends_with("..."));
    assert!(std::str::from_utf8(displayed.as_bytes()).is_ok());
}

#[test]
fn transcript_styles_cover_only_their_published_byte_ranges() {
    let mut text = String::new();
    let mut styles = Vec::new();
    transcript_piece(
        &mut text, &mut styles, "<ONE>", Some(sender_color(17)), false,
    );
    text.push(' ');
    transcript_piece(
        &mut text, &mut styles, "[01:02:03 UTC]", None, true,
    );

    assert_eq!(styles.len(), 2);
    assert_eq!(&text[styles[0].start..styles[0].end], "<ONE>");
    assert_eq!(&text[styles[1].start..styles[1].end], "[01:02:03 UTC]");
    assert!(styles[0].end < styles[1].start);
    assert!(!styles[0].italic);
    assert!(styles[1].italic);
}

#[test]
fn timestamps_use_observation_utc_without_an_invented_remote_clock() {
    assert_eq!(transcript_time(3723000), "01:02:03 UTC");
    assert_eq!(transcript_time(86400000 + 3723000), "01:02:03 UTC");
}

#[test]
fn complete_entries_fit_without_partial_payload_truncation() {
    assert!(TRANSCRIPT_BYTES <= 65536);
    assert!(transcript_fits(0, 16000 + 256, false));
    assert!(transcript_fits(40000, 16000 + 256, true));
    assert!(!transcript_fits(50000, 16000 + 256, true));
    assert!(transcript_fits(TRANSCRIPT_BYTES - 11, 10, true));
    assert!(!transcript_fits(TRANSCRIPT_BYTES - 10, 10, true));
}

#[test]
fn sender_colors_do_not_depend_on_friendly_nickname_spelling() {
    assert_eq!(sender_color(17), sender_color(17));
    assert!(sender_color(17).0[3] == 255);
}