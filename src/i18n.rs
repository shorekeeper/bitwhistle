//! External UTF-8 GUI catalogues and bounded formatted-message identities.
//! en_US.lang and ru_RU.lang contain key=value records. Keys are ASCII letters, digits, dots, hyphens and underscores. Values preserve spaces after equals. Values contain literal UTF-8 text. Backslash escapes support newline, carriage return, tab, backslash and equals. Lines beginning with # and empty lines are ignored. Unicode characters require no additional encoding.
//! Catalogue files are read once. Discovery first checks lang beside the executable, then lang in the working directory for source-tree execution. Both files are required. Files are bounded to one MiB, four thousand records and sixteen thousand UTF-8 bytes per decoded value.
//! English is the fallback for missing Russian entries. Widget identity derives from the stable keys callers pass; translated captions are display values. Configured language names remain separate from displayed language labels.
//! Formatted templates use numbered fields such as {0}, with doubled braces for literal braces. Rust formats each argument using its original precision and numeric representation before template substitution. Placeholder sets are checked when both language files contain the same formatted key.
//! A bounded cache retains the identity and arguments of short formatted status messages. GUI display can reformat those retained messages after switching language without repeating codec work. Operator text and unknown strings pass through unchanged. Catalogue lookup serves application-owned keys and status strings.
//! The cache stores at most 512 messages and four MiB of owned string data. Catalogue storage is immutable after initialization. An atomic language choice allows window and CPU workers to create messages without holding a catalogue lock. Formatting-cache locks span bounded string comparison and copying.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::config::ConfigEnum;
use crate::core::{Error, Result};

const MAX_FILE: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4000;
const MAX_VALUE: usize = 16000;
const MAX_MESSAGES: usize = 512;
const MAX_MESSAGE_STORAGE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    English,
    Russian,
}

impl Language {
    pub fn index(self) -> usize {
        match self {
            Self::English => 0,
            Self::Russian => 1,
        }
    }

    pub fn from_index(index: usize) -> Self {
        if index == 1 { Self::Russian } else { Self::English }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::English => "en_US",
            Self::Russian => "ru_RU",
        }
    }
}

impl ConfigEnum for Language {
    fn variants() -> &'static [&'static str] {
        &["en_us", "ru_ru"]
    }

    fn to_config(&self) -> &'static str {
        match self {
            Self::English => "en_us",
            Self::Russian => "ru_ru",
        }
    }

    fn from_config(value: &str) -> Option<Self> {
        match value {
            "en_us" | "en" => Some(Self::English),
            "ru_ru" | "ru" => Some(Self::Russian),
            _ => None,
        }
    }
}

struct Tables {
    english: BTreeMap<String, String>,
    russian: BTreeMap<String, String>,
    /// Static translated states can be rendered again after language selection. Formatted templates are excluded because their arguments are independent.
    static_keys: BTreeMap<String, String>,
}

impl Tables {
    fn value<'a>(&'a self, language: Language, key: &str) -> Option<&'a str> {
        let localized = match language {
            Language::English => self.english.get(key),
            Language::Russian => self.russian.get(key).or_else(|| self.english.get(key)),
        };
        localized.map(String::as_str)
    }
}

static TABLES: OnceLock<Result<Tables>> = OnceLock::new();
static LANGUAGE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct Rendered {
    value: String,
    key: String,
    arguments: Vec<String>,
    bytes: usize,
}

#[derive(Default)]
struct Messages {
    entries: VecDeque<Rendered>,
    bytes: usize,
}

static MESSAGES: OnceLock<Mutex<Messages>> = OnceLock::new();

fn messages() -> &'static Mutex<Messages> {
    MESSAGES.get_or_init(|| Mutex::new(Messages::default()))
}

fn tables() -> Result<&'static Tables> {
    TABLES.get_or_init(load_tables).as_ref().map_err(Clone::clone)
}

/// Loads external language data before the application constructs its views.
pub fn initialize(language: Language) -> Result<()> {
    tables()?;
    set_language(language);
    Ok(())
}

pub fn set_language(language: Language) {
    LANGUAGE.store(language.index(), Ordering::Release);
}

fn active_language() -> Language {
    Language::from_index(LANGUAGE.load(Ordering::Acquire))
}

/// Resolves a stable resource key for message construction.
/// Immutable catalogue values can share the key borrow's lifetime. Before an explicit initialize call, lookup uses the same bounded lazy discovery. Initialization failures are reported by initialize; a failed lookup returns its key.
pub fn tr<'a>(key: &'a str) -> &'a str {
    tables().ok()
        .and_then(|tables| tables.value(active_language(), key))
        .unwrap_or(key)
}

fn load_tables() -> Result<Tables> {
    let executable = std::env::current_exe()
        .map_err(|error| Error::config(format!("catalogue executable path: {}", error)))?;
    let mut directories = Vec::with_capacity(2);
    if let Some(parent) = executable.parent() {
        directories.push(parent.join("lang"));
    }
    if let Ok(directory) = std::env::current_dir() {
        let source = directory.join("lang");
        if !directories.contains(&source) {
            directories.push(source);
        }
    }

    let directory = directories.into_iter().find(|directory| {
        directory.join("en_US.lang").is_file()
            && directory.join("ru_RU.lang").is_file()
    }).ok_or_else(|| Error::config(
        "GUI catalogues en_US.lang and ru_RU.lang were not found in lang",
    ))?;

    let english = load_file(&directory.join("en_US.lang"))?;
    let russian = load_file(&directory.join("ru_RU.lang"))?;

    // Validate each template independently, including English-only fallback entries. A malformed template fails initialization.
    for (filename, catalogue) in [
        ("en_US.lang", &english),
        ("ru_RU.lang", &russian),
    ] {
        for (key, value) in catalogue {
            if key.starts_with("gui.f.") {
                fields(value).map_err(|error| {
                    Error::config(format!(
                        "{}: template {}: {}",
                        directory.join(filename).display(), key, error.message,
                    ))
                })?;
            }
        }
    }

    for (key, value) in &russian {
        if key.starts_with("gui.f.") {
            if let Some(original) = english.get(key) {
                if fields(original)? != fields(value)? {
                    return Err(Error::config(format!(
                        "translation format fields differ for {}", key,
                    )));
                }
            }
        }
    }

    let mut static_keys = BTreeMap::new();
    for catalogue in [&english, &russian] {
        for (key, value) in catalogue {
            if key.starts_with("gui.s.") || key.starts_with("name.") {
                static_keys.entry(value.clone()).or_insert_with(|| key.clone());
            }
        }
    }
    Ok(Tables { english, russian, static_keys })
}

fn load_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let file = std::fs::File::open(path)
        .map_err(|error| Error::config(format!("{}: {}", path.display(), error)))?;
    let mut bytes = Vec::new();
    file.take((MAX_FILE + 1) as u64).read_to_end(&mut bytes)
        .map_err(|error| Error::config(format!("{}: {}", path.display(), error)))?;
    if bytes.len() > MAX_FILE {
        return Err(Error::config("GUI catalogue exceeds one MiB"));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Error::config("GUI catalogue is not valid UTF-8"))?;
    let bom = char::from_u32(0xFEFF).expect("valid UTF-8 BOM scalar");
    parse(text.strip_prefix(bom).unwrap_or(text)).map_err(|error| {
        Error::config(format!("{}: {}", path.display(), error.message))
    })
}

fn parse(text: &str) -> Result<BTreeMap<String, String>> {
    let mut entries = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')
            .ok_or_else(|| Error::config(format!(
                "catalogue line {} lacks equals", index + 1,
            )))?;
        let key = key.trim();
        if key.is_empty()
            || !key.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
            })
        {
            return Err(Error::config(format!(
                "catalogue line {} has an invalid key", index + 1,
            )));
        }
        let value = unescape(value)?;
        if value.len() > MAX_VALUE || value.contains('\0') {
            return Err(Error::config("catalogue value is too long or contains NUL"));
        }
        if entries.insert(key.to_string(), value).is_some() {
            return Err(Error::config(format!(
                "catalogue line {} duplicates key {}", index + 1, key,
            )));
        }
        if entries.len() > MAX_ENTRIES {
            return Err(Error::config("GUI catalogue has too many entries"));
        }
    }
    Ok(entries)
}

fn unescape(value: &str) -> Result<String> {
    let mut output = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(ch) = characters.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }
        match characters.next() {
            Some('\\') => output.push('\\'),
            Some('n') => output.push('\n'),
            Some('r') => output.push('\r'),
            Some('t') => output.push('\t'),
            Some('=') => output.push('='),
            // Language characters are written as literal UTF-8.
            _ => return Err(Error::config("unsupported catalogue escape")),
        }
    }
    Ok(output)
}

/// Extracts numbered template fields while respecting escaped literal braces.
fn fields(template: &str) -> Result<BTreeSet<usize>> {
    let mut result = BTreeSet::new();
    let mut at = 0usize;
    let bytes = template.as_bytes();
    while at < bytes.len() {
        match bytes[at] {
            b'{' if bytes.get(at + 1) == Some(&b'{') => at += 2,
            b'}' if bytes.get(at + 1) == Some(&b'}') => at += 2,
            b'{' => {
                let end = template[at + 1..].find('}')
                    .map(|offset| at + 1 + offset)
                    .ok_or_else(|| Error::config("unterminated catalogue format field"))?;
                let number = &template[at + 1..end];
                if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(Error::config("catalogue format fields must be numbered"));
                }
                result.insert(number.parse().map_err(|_| {
                    Error::config("catalogue format field index overflow")
                })?);
                at = end + 1;
            }
            b'}' => return Err(Error::config("unescaped closing catalogue brace")),
            _ => {
                at += template[at..].chars().next().unwrap().len_utf8();
            }
        }
    }
    Ok(result)
}

fn substitute(template: &str, arguments: &[String]) -> String {
    let mut output = String::with_capacity(
        template.len() + arguments.iter().map(String::len).sum::<usize>(),
    );
    let mut at = 0usize;
    let bytes = template.as_bytes();
    while at < bytes.len() {
        if bytes[at] == b'{' && bytes.get(at + 1) == Some(&b'{') {
            output.push('{');
            at += 2;
        } else if bytes[at] == b'}' && bytes.get(at + 1) == Some(&b'}') {
            output.push('}');
            at += 2;
        } else if bytes[at] == b'{' {
            let Some(offset) = template[at + 1..].find('}') else {
                output.push_str(&template[at..]);
                break;
            };
            let end = at + 1 + offset;
            if let Ok(index) = template[at + 1..end].parse::<usize>() {
                if let Some(argument) = arguments.get(index) {
                    output.push_str(argument);
                } else {
                    output.push_str(&template[at..=end]);
                }
            } else {
                output.push_str(&template[at..=end]);
            }
            at = end + 1;
        } else {
            let ch = template[at..].chars().next().unwrap();
            output.push(ch);
            at += ch.len_utf8();
        }
    }
    output
}

/// Formats a catalogue template from already formatted, owned argument strings.
/// The resulting String is ordinary display text. Logs, text documents and saved reports receive this plain text. The bounded cache only retains messages that can fit its storage budget.
pub fn format(key: &str, arguments: &[String]) -> String {
    let value = substitute(tr(key), arguments);
    let bytes = value.len() + key.len()
        + arguments.iter().map(String::len).sum::<usize>();
    if bytes <= MAX_MESSAGE_STORAGE / 4 {
        let mut cache = messages().lock().unwrap_or_else(|error| error.into_inner());
        if !cache.entries.iter().any(|entry| {
            entry.value == value && entry.key == key && entry.arguments == arguments
        }) {
            while cache.entries.len() >= MAX_MESSAGES
                || cache.bytes.saturating_add(bytes) > MAX_MESSAGE_STORAGE
            {
                if let Some(entry) = cache.entries.pop_front() {
                    cache.bytes = cache.bytes.saturating_sub(entry.bytes);
                } else {
                    break;
                }
            }
            cache.bytes += bytes;
            cache.entries.push_back(Rendered {
                value: value.clone(),
                key: key.to_string(),
                arguments: arguments.to_vec(),
                bytes,
            });
        }
    }
    value
}

/// A catalogue selection is copied into Ui between frame declarations.
pub struct Catalog {
    language: Language,
}

impl Catalog {
    pub fn language(&self) -> &'static str {
        self.language.code()
    }

    pub fn get<'a>(&'a self, key: &'a str) -> Cow<'a, str> {
        let Ok(tables) = tables() else {
            return Cow::Borrowed(key);
        };
        if let Some(value) = tables.value(self.language, key) {
            return Cow::Borrowed(value);
        }
        if let Some(identity) = tables.static_keys.get(key) {
            if let Some(value) = tables.value(self.language, identity) {
                return Cow::Borrowed(value);
            }
        }

        let identity = {
            let cache = messages().lock().unwrap_or_else(|error| error.into_inner());
            cache.entries.iter().rev().find(|entry| entry.value == key).cloned()
        };
        if let Some(identity) = identity {
            if let Some(template) = tables.value(self.language, &identity.key) {
                return Cow::Owned(substitute(template, &identity.arguments));
            }
        }
        Cow::Borrowed(key)
    }
}

pub fn current() -> Catalog {
    Catalog { language: active_language() }
}

/// Re-renders an application-owned diagnostic message in the active language.
pub fn display(value: &str) -> String {
    current().get(value).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_parser_preserves_literal_utf8_and_control_escapes() {
        let entries = parse(
            "# language data\nkey = padded \nru=Язык\n\
             report=first\\nsecond\\tthird\n",
        ).unwrap();
        assert_eq!(entries["key"], " padded ");
        assert_eq!(entries["ru"], "Язык");
        assert_eq!(entries["report"], "first\nsecond\tthird");
    }

    #[test]
    fn malformed_records_and_unsupported_escapes_are_refused() {
        for text in [
            "key=value\nkey=other\n",
            "bad key=value\n",
            "missing equals\n",
            "key=value\0\n",
            "key=\\q\n",
            "key=unfinished\\",
        ] {
            assert!(parse(text).is_err());
        }
    }

    #[test]
    fn translated_templates_can_reorder_numbered_arguments() {
        let arguments = vec!["17".to_string(), "64".to_string()];
        assert_eq!(substitute("{1}: {0}", &arguments), "64: 17");
        assert_eq!(substitute("{{{0}}}", &arguments), "{17}");
        assert_eq!(fields("{1}: {0}").unwrap(), fields("{0} / {1}").unwrap());
    }

    #[test]
    fn payload_arguments_are_not_interpreted_as_template_fields() {
        let arguments = vec!["{0} \\ user payload".to_string()];
        assert_eq!(
            substitute("Value: {0}", &arguments),
            "Value: {0} \\ user payload",
        );
    }

    #[test]
    fn language_configuration_names_remain_ascii_and_stable() {
        assert_eq!(Language::Russian.to_config(), "ru_ru");
        assert_eq!(Language::from_config("en_us"), Some(Language::English));
        assert_eq!(Language::Russian.code(), "ru_RU");
        assert!(Language::from_config("unknown").is_none());
    }

    #[test]
    fn external_catalogues_load_and_resolve_formatted_resources() {
        // Read the actual separate files. A local table keeps parallel tests independent.
        let tables = load_tables().expect("external GUI catalogues must load");

        assert!(!tables.english.contains_key("0"));
        assert!(!tables.russian.contains_key("0"));

        let mut templates = 0usize;
        for (key, value) in &tables.english {
            if key.starts_with("gui.f.") {
                let expected = fields(value).expect("valid English format fields");
                let translated = tables.value(Language::Russian, key)
                    .expect("Russian entry or English fallback");
                assert_eq!(
                    expected,
                    fields(translated).expect("valid translated format fields"),
                    "format fields differ for {}", key,
                );
                templates += 1;
            }
        }
        assert!(templates > 0);
    }

    #[test]
    fn catalogue_paths_are_ordinary_separate_language_files() {
        let directory = PathBuf::from("lang");
        assert_eq!(directory.join("en_US.lang"), PathBuf::from("lang/en_US.lang"));
        assert_eq!(directory.join("ru_RU.lang"), PathBuf::from("lang/ru_RU.lang"));
    }
}