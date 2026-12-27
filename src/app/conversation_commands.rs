//! Composer command grammar and bounded fuzzy completion.
//! A single slash at byte zero selects a local command. Two leading slashes escape that prefix and retain one slash in the outgoing payload. Commands use exact case-insensitive ASCII names. To and Reply admit complete multiline payload text; other actions occupy one logical line. Argument separators consume leading whitespace and retain payload trailing bytes. Chat changes the selected conversation; To captures a one-shot route.
//! Completion ranks exact matches, prefixes, substrings and ordered subsequences in that order. Ties retain candidate admission order. At most eight candidates are published. Terminal targets use protected numeric identity; reply targets use profile-local history IDs prefixed with a hash.
//! Descriptions and errors come from GUI catalogues. Command spelling and syntax remain stable across language selection. The conversation owner executes each action against its current queue, history and native controller state.

use crate::core::{Error, Result};
use crate::gui::command_menu::Row;
use crate::terminal::{Delivery, Message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    To,
    Chat,
    All,
    Reply,
    Retry,
    Recover,
    Cancel,
    Find,
    Help,
}

pub(super) struct Definition {
    pub command: Command,
    pub name: &'static str,
    pub syntax: &'static str,
    pub description: &'static str,
}

pub(super) const DEFINITIONS: [Definition; 9] = [
    Definition {
        command: Command::To, name: "to",
        syntax: "/to CALLSIGN|ID TEXT",
        description: "gui.s.cmd_to_description",
    },
    Definition {
        command: Command::Chat, name: "chat",
        syntax: "/chat CALLSIGN|ID",
        description: "gui.s.cmd_chat_description",
    },
    Definition {
        command: Command::All, name: "all",
        syntax: "/all",
        description: "gui.s.cmd_all_description",
    },
    Definition {
        command: Command::Reply, name: "reply",
        syntax: "/reply [#local] TEXT",
        description: "gui.s.cmd_reply_description",
    },
    Definition {
        command: Command::Retry, name: "retry",
        syntax: "/retry",
        description: "gui.s.cmd_retry_description",
    },
    Definition {
        command: Command::Recover, name: "recover",
        syntax: "/recover",
        description: "gui.s.cmd_recover_description",
    },
    Definition {
        command: Command::Cancel, name: "cancel",
        syntax: "/cancel",
        description: "gui.s.cmd_cancel_description",
    },
    Definition {
        command: Command::Find, name: "find",
        syntax: "/find TEXT",
        description: "gui.s.cmd_find_description",
    },
    Definition {
        command: Command::Help, name: "help",
        syntax: "/help [command]",
        description: "gui.s.cmd_help_description",
    },
];

impl Command {
    pub fn definition(self) -> &'static Definition {
        DEFINITIONS.iter().find(|definition| definition.command == self)
            .expect("every composer command has a definition")
    }
}

pub(super) fn name(value: &str) -> Option<Command> {
    let value = value.strip_prefix('/').unwrap_or(value);
    DEFINITIONS.iter().find(|definition| {
        definition.name.eq_ignore_ascii_case(value)
    }).map(|definition| definition.command)
}

pub(super) fn is_command(text: &str) -> bool {
    text.starts_with('/') && !text.starts_with("//")
}

pub(super) enum Parsed<'a> {
    Text(&'a str),
    Command { command: Command, arguments: &'a str },
}

/// Parses an executable command independently of completion ranking.
/// Escaped text shares the original allocation after removing one ASCII slash. A malformed command retains the composer through the caller's error path.
pub(super) fn parse(text: &str) -> Result<Parsed<'_>> {
    if text.starts_with("//") {
        return Ok(Parsed::Text(&text[1..]));
    }
    if !is_command(text) {
        return Ok(Parsed::Text(text));
    }
    let tail = &text[1..];
    let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
    let spelling = &tail[..end];
    let command = name(spelling).ok_or_else(|| {
        Error::data(crate::i18n::format(
            "gui.f.cmd_unknown", &[spelling.to_string()],
        ))
    })?;
    if !matches!(command, Command::To | Command::Reply)
        && (text.contains('\n') || text.contains('\r'))
    {
        return Err(Error::data(crate::i18n::tr("gui.s.cmd_single_line")));
    }
    Ok(Parsed::Command {
        command,
        arguments: tail[end..].trim_start(),
    })
}

/// Returns command-name input or an exact command's argument completion query.
#[cfg(test)]
pub(super) fn query(text: &str) -> Option<(Option<Command>, &str)> {
    if !is_command(text) || text.contains('\n') || text.contains('\r') {
        return None;
    }
    let tail = &text[1..];
    match tail.find(char::is_whitespace) {
        Some(end) => Some((Some(name(&tail[..end])?), tail[end..].trim())),
        None => Some((None, tail)),
    }
}

/// Caret query and complete replacement range in the current composer.
/// mention selects an at-sign token within ordinary text or a command payload. Other ranges identify the command name or its first target argument. suffix bytes remain with the composer when a choice is accepted.
pub(super) struct InputQuery<'a> {
    pub command: Option<Command>,
    pub query: &'a str,
    pub range: std::ops::Range<usize>,
    pub mention: bool,
}

/// Separates one target from its payload while retaining payload trailing bytes.
pub(super) fn target_body(arguments: &str) -> Result<(&str, &str)> {
    let arguments = arguments.trim_start();
    let end = arguments.find(char::is_whitespace)
        .unwrap_or(arguments.len());
    let target = &arguments[..end];
    let body = arguments[end..].trim_start();
    if target.is_empty() || body.trim().is_empty() {
        return Err(Error::data(crate::i18n::tr("gui.s.cmd_message_required")));
    }
    Ok((target, body))
}

/// Reply text may start with an explicit local history reference.
pub(super) fn reply_body(arguments: &str) -> Result<(&str, &str)> {
    let arguments = arguments.trim_start();
    if arguments.starts_with('#') {
        target_body(arguments)
    } else if arguments.trim().is_empty() {
        Err(Error::data(crate::i18n::tr("gui.s.cmd_message_required")))
    } else {
        Ok(("", arguments))
    }
}

pub(super) fn completion(text: &str, caret: usize) -> Option<InputQuery<'_>> {
    if caret > text.len() || !text.is_char_boundary(caret) {
        return None;
    }
    if let Some((range, query)) = super::conversation_tags::completion(text, caret) {
        return Some(InputQuery {
            command: None, query, range, mention: true,
        });
    }
    if !is_command(text) {
        return None;
    }

    let tail = &text[1..];
    let name_end = 1 + tail.find(char::is_whitespace).unwrap_or(tail.len());
    if caret >= 1 && caret <= name_end {
        return Some(InputQuery {
            command: None,
            query: &text[1..caret],
            range: 0..name_end,
            mention: false,
        });
    }

    let command = name(&text[1..name_end])?;
    let arguments = &text[name_end..];
    let start = text.len() - arguments.trim_start().len();
    let end = start + text[start..].find(char::is_whitespace)
        .unwrap_or(text.len() - start);

    if caret < start || caret > end {
        return None;
    }
    if !matches!(command, Command::To | Command::Chat | Command::Reply | Command::Help) {
        return None;
    }
    if command == Command::Reply && start != end && !text[start..end].starts_with('#') {
        return None;
    }

    Some(InputQuery {
        command: Some(command),
        query: &text[start..caret],
        range: start..end,
        mention: false,
    })
}

/// Adds an argument separator only when the preserved suffix supplies none.
pub(super) fn target_replacement(
    target: &str,
    text: &str,
    end: usize,
    needs_body: bool,
) -> String {
    let separated = text[end..].chars().next().is_some_and(char::is_whitespace);
    if needs_body && !separated {
        format!("{} ", target)
    } else {
        target.to_string()
    }
}

pub(super) struct Suggestion {
    pub replacement: String,
    pub search: String,
    pub row: Row,
}

/// ASCII-case-insensitive ranking for command names, callsigns and ID captions.
/// The ordered-subsequence tier accumulates gaps and starting displacement. Query and candidate iteration use character boundaries throughout.
fn score(query: &str, candidate: &str) -> Option<(u8, usize)> {
    let query = query.to_ascii_lowercase();
    let candidate = candidate.to_ascii_lowercase();

    if query.is_empty() {
        return Some((0, 0));
    }
    if query == candidate {
        return Some((0, 0));
    }
    if candidate.starts_with(&query) {
        return Some((1, 0));
    }
    if let Some(position) = candidate.find(&query) {
        return Some((2, position));
    }

    let mut wanted = query.chars();
    let mut next = wanted.next()?;
    let mut first = None;
    let mut previous = 0usize;
    let mut gaps = 0usize;

    for (position, ch) in candidate.chars().enumerate() {
        if ch != next {
            continue;
        }
        if first.is_some() {
            gaps += position.saturating_sub(previous + 1);
        } else {
            first = Some(position);
        }
        previous = position;
        match wanted.next() {
            Some(ch) => next = ch,
            None => return Some((3, first.unwrap() + gaps)),
        }
    }
    None
}

pub(super) fn ranked(
    query: &str,
    suggestions: Vec<Suggestion>,
) -> Vec<Suggestion> {
    let mut ranked: Vec<_> = suggestions.into_iter().enumerate()
        .filter_map(|(index, suggestion)| {
            score(query, &suggestion.search)
                .map(|score| (score, index, suggestion))
        }).collect();

    ranked.sort_by(|left, right| {
        left.0.cmp(&right.0).then(left.1.cmp(&right.1))
    });
    ranked.into_iter().take(8)
        .map(|(_, _, suggestion)| suggestion).collect()
}

/// Resolves a unique known callsign or an explicit hexadecimal terminal ID.
/// Eight hexadecimal digits and 0x-prefixed values select numeric identity. Other input selects one known callsign, optionally prefixed with an at sign. Ambiguous friendly names require choosing an ID from completion.
pub(super) fn peer(value: &str, peers: &[(u32, String)]) -> Result<u32> {
    let value = value.trim();
    let explicit = value.strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"));
    let hexadecimal = value.len() == 8
        && value.bytes().all(|byte| byte.is_ascii_hexdigit());

    if let Some(digits) = explicit.or_else(|| hexadecimal.then_some(value)) {
        let id = u32::from_str_radix(digits, 16)
            .map_err(|_| Error::data(crate::i18n::tr("gui.s.cmd_invalid_peer")))?;
        if id == 0 {
            return Err(Error::data(crate::i18n::tr("gui.s.cmd_use_all")));
        }
        return Ok(id);
    }

    let value = value.strip_prefix('@').unwrap_or(value);
    let mut matches = peers.iter().filter(|(_, call)| {
        !call.is_empty() && call.eq_ignore_ascii_case(value)
    });
    let first = matches.next()
        .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.cmd_peer_unknown")))?;
    if matches.next().is_some() {
        return Err(Error::data(crate::i18n::tr("gui.s.cmd_peer_ambiguous")));
    }
    Ok(first.0)
}

pub(super) fn reply_id(value: &str) -> Result<u64> {
    value.strip_prefix('#')
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value != 0)
        .ok_or_else(|| Error::data(crate::i18n::tr("gui.s.cmd_invalid_reply")))
}

pub(super) fn reply_available(message: &Message, own: u32) -> bool {
    message.source != own && message.delivery == Delivery::Received
}

pub(super) fn help(command: Option<Command>) -> String {
    let mut text = String::new();
    for definition in &DEFINITIONS {
        if command.is_some_and(|command| command != definition.command) {
            continue;
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(definition.syntax);
        text.push('\n');
        text.push_str(crate::i18n::tr(definition.description));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_targets_preserve_complete_message_text() {
        let (target, body) = target_body("9714DE28 ale\nsecond line  ").unwrap();
        assert_eq!(target, "9714DE28");
        assert_eq!(body, "ale\nsecond line  ");
        assert!(target_body("9714DE28").is_err());

        assert_eq!(reply_body("#17 answer  ").unwrap(), ("#17", "answer  "));
        assert_eq!(reply_body("answer to latest").unwrap(), ("", "answer to latest"));
        assert!(reply_body("#17").is_err());
        assert!(matches!(
            parse("/to ONE first\nsecond").unwrap(),
            Parsed::Command { command: Command::To, .. },
        ));
    }

    #[test]
    fn completing_a_target_keeps_the_existing_payload_suffix() {
        let text = "/to ONEX ale";
        let query = completion(text, 6).unwrap();
        assert_eq!(query.command, Some(Command::To));
        assert_eq!(query.query, "ON");
        assert_eq!(&text[query.range.clone()], "ONEX");
        assert_eq!(&text[query.range.end..], " ale");
        assert_eq!(
            target_replacement("00000011", text, query.range.end, true),
            "00000011",
        );
        assert_eq!(target_replacement("#17", "/reply ", 7, true), "#17 ");
    }

    #[test]
    fn mention_completion_works_inside_a_one_shot_payload() {
        let text = "/to ONE hello @TW";
        let query = completion(text, text.len()).unwrap();
        assert!(query.mention);
        assert_eq!(query.query, "TW");
        assert_eq!(&text[query.range], "@TW");
        assert!(completion("/reply ordinary answer", 22).is_none());
    }

    #[test]
    fn escaped_slash_preserves_literal_outgoing_text() {
        let Parsed::Text(text) = parse("//reply ordinary text").unwrap() else {
            panic!("escaped slash must produce text");
        };
        assert_eq!(text, "/reply ordinary text");
        assert!(!is_command("//help"));
    }

    #[test]
    fn execution_requires_an_exact_command_name() {
        assert!(parse("/rpl").is_err());
        let Parsed::Command { command, arguments } =
            parse("/RePlY   #17 answer  ").unwrap()
        else {
            panic!("reply command expected");
        };
        assert_eq!(command, Command::Reply);
        assert_eq!(arguments, "#17 answer  ");

        // Command separators consume leading whitespace. Payload trailing spaces remain part of the queued reply's complete text.
        let (reference, body) = reply_body(arguments).unwrap();
        assert_eq!(reference, "#17");
        assert_eq!(reply_id(reference).unwrap(), 17);
        assert_eq!(body, "answer  ");
        assert!(reply_body("#17 ").is_err());
        assert!(parse("/help\nsecond line").is_err());
    }

    #[test]
    fn fuzzy_tiers_preserve_exact_prefix_and_substring_priority() {
        assert!(score("reply", "reply") < score("reply", "reply #17"));
        assert!(score("re", "reply") < score("re", "a reply"));
        assert!(score("rep", "a reply") < score("rep", "r e p"));
        assert!(score("rpl", "reply").is_some());
        assert!(score("xyz", "reply").is_none());
    }

    #[test]
    fn duplicate_callsigns_require_a_numeric_choice() {
        let peers = vec![
            (17, "ONE".to_string()),
            (18, "ONE".to_string()),
            (19, "TWO/A".to_string()),
        ];
        assert!(peer("ONE", &peers).is_err());
        assert_eq!(peer("@two/a", &peers).unwrap(), 19);
        assert_eq!(peer("00000011", &peers).unwrap(), 17);
        assert_eq!(peer("0x12", &peers).unwrap(), 18);
        assert!(peer("00000000", &peers).is_err());
    }

    #[test]
    fn reply_completion_uses_stable_local_history_identity() {
        assert_eq!(reply_id("#17").unwrap(), 17);
        for value in ["17", "#0", "#-1", "#unknown"] {
            assert!(reply_id(value).is_err());
        }
    }

    #[test]
    fn argument_completion_requires_an_exact_command_prefix() {
        assert_eq!(query("/rep"), Some((None, "rep")));
        assert_eq!(query("/reply  ONE"), Some((Some(Command::Reply), "ONE")));
        assert!(query("/rep ONE").is_none());
        assert!(query("//reply").is_none());
    }

    #[test]
    fn completion_retains_stable_order_and_eight_entry_bound() {
        let suggestions = (0..20).map(|index| Suggestion {
            replacement: index.to_string(),
            search: "reply".to_string(),
            row: Row {
                caption: index.to_string(),
                detail: String::new(),
                enabled: true,
            },
        }).collect();

        let ranked = ranked("", suggestions);
        assert_eq!(ranked.len(), 8);
        assert_eq!(ranked[0].replacement, "0");
        assert_eq!(ranked[7].replacement, "7");
    }
}