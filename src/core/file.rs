//! Protected replacement of application-owned files.
//! Data is written into a newly created sibling file. The temporary file is synchronized and closed before rename replaces the destination. A failure before successful rename leaves the existing destination untouched.
//! Temporary names include the process identifier and an atomic counter. create_new prevents collision from opening or truncating another file. Replacement stays within the destination directory and does not require a cross-filesystem move.
//! This protects against partial writes from ordinary I/O failures. Persistence across power failure depends on the filesystem and storage device cache. The filesystem controls rename and durability semantics.
//! The temporary allocation and handle have one owner. Drop closes the handle before attempting removal, including failures during writing or rename.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_FILE: AtomicU64 = AtomicU64::new(1);
const NAME_ATTEMPTS: usize = 64;

struct Temporary {
    path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl Temporary {
    fn create(destination: &Path) -> io::Result<Self> {
        let filename = destination.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "destination has no filename")
        })?;
        let parent = destination.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        for _ in 0..NAME_ATTEMPTS {
            let number = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let mut name = OsString::from(".");
            name.push(filename);
            name.push(format!(".{}.{}.tmp", std::process::id(), number));
            let path = parent.join(name);

            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self { path, file: Some(file), committed: false });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }

        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temporary replacement names are occupied",
        ))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        // Windows rename and removal must not depend on an open local handle.
        self.file.take();
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Writes a complete byte image and replaces destination after successful I/O.
/// The caller supplies an existing parent directory. Parent directories are the caller's responsibility. Target permissions, open foreign handles or an unavailable directory may prevent replacement and are reported as I/O errors.
pub fn write_replace(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = Temporary::create(destination)?;
    let file = temporary.file.as_mut().expect("temporary file owns its handle");
    file.write_all(bytes)?;
    file.sync_all()?;

    temporary.file.take();
    fs::rename(&temporary.path, destination)?;
    temporary.committed = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            for _ in 0..NAME_ATTEMPTS {
                let number = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "bitwhistle-file-test-{}-{}", std::process::id(), number,
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("test directory: {}", error),
                }
            }
            panic!("test directory names are occupied");
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replacement_writes_complete_contents() {
        let directory = Directory::new();
        let path = directory.0.join("document.txt");

        write_replace(&path, b"original").unwrap();
        write_replace(&path, b"replacement").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn failed_rename_removes_the_temporary_file() {
        let directory = Directory::new();
        let destination = directory.0.join("occupied");
        fs::create_dir(&destination).unwrap();

        assert!(write_replace(&destination, b"data").is_err());
        assert!(destination.is_dir());
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn missing_parent_is_not_created() {
        let directory = Directory::new();
        let parent = directory.0.join("missing");
        assert!(write_replace(&parent.join("file.txt"), b"data").is_err());
        assert!(!parent.exists());
    }
}