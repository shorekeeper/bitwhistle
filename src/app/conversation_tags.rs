//! ASCII callsign mentions and caret-addressed completion ranges.
//! A mention begins with an at sign at the start of text or after whitespace or an opening punctuation boundary. Its token contains up to sixteen ASCII letters, digits, slashes or hyphens, matching terminal callsign storage. Eight hexadecimal digits provide a fallback for a known terminal ID.
//! Ranges contain the at sign and token as half-open UTF-8 byte offsets. Scanning skips complete Unicode scalars outside tokens. Email-like embedded at signs and overlong tokens remain ordinary text. Completion can operate on an empty token directly after an admitted at sign.
//! A resolved mention names one unique known numeric identity. Duplicate friendly callsigns remain available as separate numeric completion choices. The conversation owner supplies known identities and recent activity.

use std::ops::Range;

use crate::terminal::MAX_CALL;

fn token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-')
}

fn boundary(text: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    text[..start].chars().next_back().is_some_and(|ch| {
        ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | ':' | ';' | ',')
    })
}

pub(super) fn ranges(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    let mut at = 0usize;

    while at < bytes.len() {
        if bytes[at] != b'@' || !boundary(text, at) {
            at += text[at..].chars().next().unwrap().len_utf8();
            continue;
        }

        let start = at;
        at += 1;
        let token_start = at;
        while at < bytes.len() && token(bytes[at]) {
            at += 1;
        }
        let length = at - token_start;
        if length != 0 && length <= MAX_CALL {
            result.push(start..at);
        }
    }
    result
}

/// Returns a token replacement range and the query preceding the caret.
/// The complete current token is replaced, including characters following the caret. Surrounding message text retains its original bytes.
pub(super) fn completion(text: &str, caret: usize) -> Option<(Range<usize>, &str)> {
    if caret > text.len() || !text.is_char_boundary(caret) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut first = caret;
    while first > 0 && token(bytes[first - 1]) {
        first -= 1;
    }
    if first == 0 || bytes[first - 1] != b'@' {
        return None;
    }
    let start = first - 1;
    if !boundary(text, start) {
        return None;
    }

    let mut end = caret;
    while end < bytes.len() && token(bytes[end]) {
        end += 1;
    }
    if end - first > MAX_CALL {
        return None;
    }
    Some((start..end, &text[first..caret]))
}

pub(super) fn at(text: &str, offset: usize) -> Option<Range<usize>> {
    ranges(text).into_iter().find(|range| {
        range.start <= offset && offset < range.end
    })
}

pub(super) fn resolve(value: &str, peers: &[(u32, String)]) -> Option<u32> {
    let value = value.strip_prefix('@').unwrap_or(value);
    if value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let id = u32::from_str_radix(value, 16).ok()?;
        if peers.iter().any(|peer| peer.0 == id) {
            return Some(id);
        }
    }

    let mut matches = peers.iter().filter(|(_, call)| {
        !call.is_empty() && call.eq_ignore_ascii_case(value)
    });
    let id = matches.next()?.0;
    if matches.next().is_some() {
        None
    } else {
        Some(id)
    }
}

/// Chooses a unique friendly token or the terminal's eight-digit ID fallback.
pub(super) fn spelling(id: u32, call: &str, peers: &[(u32, String)]) -> String {
    if !call.is_empty()
        && peers.iter().filter(|(_, known)| {
            known.eq_ignore_ascii_case(call)
        }).count() == 1
    {
        format!("@{}", call)
    } else {
        format!("@{:08X}", id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_keep_utf8_byte_boundaries_and_exclude_embedded_at_signs() {
        let scalar = char::from_u32(0x0416).unwrap();
        let text = format!("{} @ONE/A, (@TWO) email@ONE @@THREE", scalar);
        let mentions: Vec<_> = ranges(&text).into_iter()
            .map(|range| text[range].to_string()).collect();
        assert_eq!(mentions, vec!["@ONE/A", "@TWO"]);
    }

    #[test]
    fn completion_replaces_the_token_and_preserves_surrounding_message() {
        let text = "hello @ONEX tail";
        let (range, query) = completion(text, 9).unwrap();
        assert_eq!(query, "ON");
        assert_eq!(&text[range.clone()], "@ONEX");
        assert_eq!(&text[range.end..], " tail");
        assert_eq!(completion("@", 1).unwrap().1, "");
    }

    #[test]
    fn duplicate_callsigns_use_known_numeric_identity() {
        let peers = vec![
            (17, "ONE".to_string()),
            (18, "ONE".to_string()),
            (19, "TWO".to_string()),
        ];
        assert!(resolve("@ONE", &peers).is_none());
        assert_eq!(resolve("@00000011", &peers), Some(17));
        assert_eq!(spelling(17, "ONE", &peers), "@00000011");
        assert_eq!(spelling(19, "TWO", &peers), "@TWO");
    }

    #[test]
    fn overlong_tokens_remain_ordinary_text() {
        let text = format!("@{}", "x".repeat(MAX_CALL + 1));
        assert!(ranges(&text).is_empty());
        assert!(completion(&text, text.len()).is_none());
    }
}