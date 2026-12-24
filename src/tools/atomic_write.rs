//! Safe replacement writes shared by the `edit` and `write` tools.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
const TEMP_MODE: u32 = 0o600;
const MAX_TEMP_ATTEMPTS: usize = 128;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `bytes` to `path`, replacing a safe existing regular file atomically.
///
/// Existing files that cannot safely be replaced retain the tools' historical
/// in-place behavior. A staged replacement is used only after a writable,
/// single-link regular target has passed the preflight checks.
pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_file_with(path, bytes, replace_with_rename)
}

fn replace_with_rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

fn write_file_with(
    path: &Path,
    bytes: &[u8],
    replace: fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let link_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return fs::write(path, bytes),
    };
    let target = if link_metadata.file_type().is_symlink() {
        match fs::canonicalize(path) {
            Ok(target) => target,
            Err(_) => return fs::write(path, bytes),
        }
    } else {
        path.to_path_buf()
    };
    let metadata = match fs::metadata(&target) {
        Ok(metadata) => metadata,
        Err(_) => return fs::write(path, bytes),
    };
    if !metadata.is_file() {
        return fs::write(path, bytes);
    }

    // This check must happen before any staging. It preserves the historical
    // error for read-only targets and avoids replacing a file merely because
    // the containing directory is writable.
    let writable = OpenOptions::new().write(true).open(&target)?;
    let link_count = hard_link_count(&writable, &metadata)?;
    drop(writable);
    if link_count > 1 {
        return fs::write(path, bytes);
    }

    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let (temporary_path, mut temporary) = match create_temporary(parent) {
        Ok(file) => file,
        Err(error) if can_fall_back_from_create(error.kind()) => return fs::write(path, bytes),
        Err(error) => return Err(error),
    };
    let guard = TemporaryPath::new(temporary_path.clone());
    temporary.write_all(bytes)?;
    temporary.set_permissions(metadata.permissions())?;
    temporary.sync_all()?;
    drop(temporary);

    match replace(&temporary_path, &target) {
        Ok(()) => {
            guard.disarm();
            Ok(())
        }
        Err(error) if can_fall_back_from_replace(error.kind()) => {
            drop(guard);
            fs::write(path, bytes)
        }
        Err(error) => Err(error),
    }
}

fn create_temporary(parent: &Path) -> io::Result<(PathBuf, File)> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".leg-write-{}-{serial}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(TEMP_MODE);
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

fn can_fall_back_from_create(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

fn can_fall_back_from_replace(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
    )
}

#[cfg(unix)]
fn hard_link_count(_file: &File, metadata: &fs::Metadata) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    Ok(metadata.nlink())
}

#[cfg(windows)]
fn hard_link_count(file: &File, _metadata: &fs::Metadata) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let success = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) };
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(u64::from(information.nNumberOfLinks))
    }
}

struct TemporaryPath(Option<PathBuf>);

impl TemporaryPath {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for TemporaryPath {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "leg-atomic-write-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn safe_replacement_preserves_mode() {
        let dir = temp_dir("mode");
        let file = dir.join("file.txt");
        fs::write(&file, b"old").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        write_file(&file, b"new").unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"new");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn replacement_refusal_falls_back_in_place() {
        let dir = temp_dir("replace-refusal");
        let file = dir.join("file.txt");
        fs::write(&file, b"old").unwrap();
        let result = write_file_with(&file, b"new", |_temporary, _target| {
            Err(io::Error::new(io::ErrorKind::ResourceBusy, "busy"))
        });

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert_eq!(names(&dir), vec!["file.txt"]);
    }

    #[test]
    fn non_fallback_replacement_error_cleans_the_temporary_file() {
        let dir = temp_dir("replacement-error");
        let file = dir.join("file.txt");
        fs::write(&file, b"old").unwrap();
        let before = names(&dir);
        let result = write_file_with(&file, b"new", |_temporary, _target| {
            Err(io::Error::other("not replaced"))
        });

        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert_eq!(names(&dir), before);
    }

    #[cfg(unix)]
    #[test]
    fn staging_name_does_not_depend_on_a_long_target_name() {
        let dir = temp_dir("long-name");
        let file = dir.join("x".repeat(240));
        fs::write(&file, b"old").unwrap();

        write_file(&file, b"new").unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"new");
    }
}
