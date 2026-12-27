//! Process launch identity and configuration selection.
//! No arguments select bitwhistle.ini beside the executable. --profile NAME selects bitwhistle-NAME.ini in the same directory. Names contain one through thirty-two ASCII letters, digits, hyphens or underscores and must start with a letter or digit.
//! Profile names are normalized to lowercase because Windows paths normally use case-insensitive matching. Names cannot contain separators or traversal components. A profile selects configuration only; process locking and native audio sharing are unchanged.
//! Concurrent processes should use distinct profiles when their configuration must remain independent. Processes deliberately using the same profile retain the ordinary last-successful-save behavior.
//! The visible title includes profile and process identifier. This distinguishes windows even when several processes intentionally use the same profile. Configuration is loaded read-only by ConfigFile and saved through its existing explicit-save and clean-exit paths.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::core::{Error, Result};

pub struct Launch {
    pub config_path: PathBuf,
    pub title: String,
}

impl Launch {
    pub fn from_environment() -> Result<Self> {
        let executable = std::env::current_exe()
            .map_err(|error| Error::config({
                let __i18n_argument_0 = &(error);
                crate::i18n::format("gui.f.945bc872d59ba98651e8", &[
                    format!("{}", __i18n_argument_0 ),
                ])
            }))?;
        let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
        Self::parse(&executable, &arguments, std::process::id())
    }

    fn parse(executable: &Path, arguments: &[OsString], process: u32) -> Result<Self> {
        let profile = if arguments.is_empty() {
            None
        } else {
            if arguments.len() != 2
                || arguments[0].as_os_str() != std::ffi::OsStr::new("--profile")
            {
                return Err(Error::config(
                    crate::i18n::tr("gui.s.73eef5ded0f02c985ca1"),
                ));
            }

            let name = arguments[1].to_str()
                .ok_or_else(|| Error::config(crate::i18n::tr("gui.s.5606b9687f62fa1346bf")))?;
            let bytes = name.as_bytes();

            if bytes.is_empty()
                || bytes.len() > 32
                || !bytes[0].is_ascii_alphanumeric()
                || !bytes.iter().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_')
                })
            {
                return Err(Error::config(
                    crate::i18n::tr("gui.s.9248dbfd94d1a46539f2"),
                ));
            }
            Some(name.to_ascii_lowercase())
        };

        // Profile labels are normalized launch identifiers. The title remains distinct across processes even before external GUI catalogues have been initialized.
        let (filename, label) = match profile {
            Some(name) => (format!("bitwhistle-{}.ini", name), name),
            None => ("bitwhistle.ini".to_string(), "default".to_string()),
        };

        Ok(Self {
            config_path: executable.with_file_name(filename),
            title: format!("Bitwhistle [{}:{}]", label, process),
        })    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(profile: &str) -> Vec<OsString> {
        vec![OsString::from("--profile"), OsString::from(profile)]
    }

    #[test]
    fn default_launch_retains_the_existing_configuration_path() {
        let executable = Path::new("bitwhistle.exe");
        let launch = Launch::parse(executable, &[], 17).unwrap();

        assert_eq!(launch.config_path, PathBuf::from("bitwhistle.ini"));
        assert_eq!(launch.title, "Bitwhistle [default:17]");
    }

    #[test]
    fn profiles_use_distinct_files_beside_the_same_executable() {
        let executable = Path::new("bitwhistle.exe");
        let first = Launch::parse(executable, &arguments("a"), 101).unwrap();
        let second = Launch::parse(executable, &arguments("b"), 102).unwrap();

        assert_eq!(first.config_path, PathBuf::from("bitwhistle-a.ini"));
        assert_eq!(second.config_path, PathBuf::from("bitwhistle-b.ini"));
        assert_ne!(first.config_path, second.config_path);
        assert_ne!(first.title, second.title);
    }

    #[test]
    fn profile_case_is_normalized() {
        let launch = Launch::parse(
            Path::new("bitwhistle.exe"), &arguments("RX_One"), 7,
        ).unwrap();

        assert_eq!(launch.config_path, PathBuf::from("bitwhistle-rx_one.ini"));
        assert_eq!(launch.title, "Bitwhistle [rx_one:7]");
    }

    #[test]
    fn profile_names_cannot_escape_the_configuration_directory() {
        for name in [
            "", ".", "..", "../a", "a/b", "a\\b",
            "a:b", "-a", "with space", "\u{0416}",
        ] {
            assert!(Launch::parse(
                Path::new("bitwhistle.exe"), &arguments(name), 1,
            ).is_err());
        }

        assert!(Launch::parse(
            Path::new("bitwhistle.exe"), &arguments(&"a".repeat(33)), 1,
        ).is_err());
    }

    #[test]
    fn incomplete_or_unknown_options_are_refused() {
        let executable = Path::new("bitwhistle.exe");

        assert!(Launch::parse(
            executable, &[OsString::from("--profile")], 1,
        ).is_err());

        assert!(Launch::parse(
            executable,
            &[OsString::from("--other"), OsString::from("a")],
            1,
        ).is_err());
    }
}