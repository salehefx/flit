//! Atomic, no-replace filesystem primitives shared by the HTTP engine and the desktop app.

use std::io;
use std::path::Path;

/// Return the `Name (n).ext` variant of a filename. `n` is 1-based.
pub fn numbered_filename(filename: &str, n: u32) -> String {
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (filename, ""),
    };
    if ext.is_empty() {
        format!("{stem} ({n})")
    } else {
        format!("{stem} ({n}).{ext}")
    }
}

/// Pick the first `filename` / `Name (n).ext` in `dir` whose final path and Flit part path are
/// both absent. This is only a free-name query; callers that create files must reserve them
/// atomically (for example with `OpenOptions::create_new`).
pub fn next_available_filename(dir: &Path, filename: &str) -> String {
    let is_free = |candidate: &str| {
        !dir.join(candidate).exists() && !dir.join(format!("{candidate}.flit.part")).exists()
    };
    if is_free(filename) {
        return filename.to_string();
    }
    for n in 1..10_000u32 {
        let candidate = numbered_filename(filename, n);
        if is_free(&candidate) {
            return candidate;
        }
    }
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (filename, ""),
    };
    if ext.is_empty() {
        format!("{stem} (new)")
    } else {
        format!("{stem} (new).{ext}")
    }
}

/// Rename `from` to `to` without ever replacing an existing `to`.
///
/// On Windows this uses `MoveFileW` (which fails when the destination exists and is atomic on
/// the same volume). On other platforms it uses a hard link followed by removing the source,
/// which also fails when the destination exists.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;

        fn wide(path: &Path) -> Vec<u16> {
            path.as_os_str().encode_wide().chain(Some(0)).collect()
        }
        let from_w = wide(from);
        let to_w = wide(to);
        let ok = unsafe { MoveFileW(from_w.as_ptr(), to_w.as_ptr()) };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(from, to)?;
        if let Err(e) = std::fs::remove_file(from) {
            let _ = std::fs::remove_file(to);
            return Err(e);
        }
        Ok(())
    }
}

/// Atomically replace `to` with `from` (only used after the user explicitly chose Overwrite).
pub fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

        fn wide(path: &Path) -> Vec<u16> {
            path.as_os_str().encode_wide().chain(Some(0)).collect()
        }
        let from_w = wide(from);
        let to_w = wide(to);
        let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flit-fs-ops-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn numbered_names_keep_extension() {
        assert_eq!(numbered_filename("movie.mkv", 1), "movie (1).mkv");
        assert_eq!(numbered_filename("README", 2), "README (2)");
        assert_eq!(numbered_filename(".hidden", 1), ".hidden (1)");
    }

    #[test]
    fn rename_no_replace_refuses_existing_destination() {
        let dir = temp_dir("no-replace");
        let from = dir.join("from.part");
        let to = dir.join("to.bin");
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"existing").unwrap();
        assert!(rename_no_replace(&from, &to).is_err());
        assert_eq!(fs::read(&from).unwrap(), b"new");
        assert_eq!(fs::read(&to).unwrap(), b"existing");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_replace_replaces_existing_destination() {
        let dir = temp_dir("replace");
        let from = dir.join("from.part");
        let to = dir.join("to.bin");
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"existing").unwrap();
        rename_replace(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"new");
        let _ = fs::remove_dir_all(dir);
    }
}
