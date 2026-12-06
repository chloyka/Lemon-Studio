// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! File writes authorized by the trusted process startup, never by an RPC assertion.

use std::path::{Path, PathBuf};

/// Resolve an absolute destination inside an explicitly configured directory. The caller must use the returned
/// path, and still create the file atomically: this check does not reserve a filename.
pub fn resolve_write(path: &Path, root: Option<&Path>, overwrite: bool) -> Result<PathBuf, &'static str> {
    let root = root.ok_or("WRITE_ROOT_REQUIRED")?.canonicalize().map_err(|_| "WRITE_ROOT_INVALID")?;
    if !root.is_dir() {
        return Err("WRITE_ROOT_INVALID");
    }
    if !path.is_absolute() {
        return Err("WRITE_PATH_ABSOLUTE_REQUIRED");
    }
    let name = path.file_name().ok_or("WRITE_PATH_INVALID")?;
    let parent = path.parent().ok_or("WRITE_PATH_INVALID")?.canonicalize().map_err(|_| "WRITE_PARENT_INVALID")?;
    if !parent.is_dir() || !parent.starts_with(&root) {
        return Err("WRITE_OUTSIDE_ROOT");
    }
    let resolved = parent.join(name);
    match std::fs::symlink_metadata(&resolved) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => return Err("WRITE_TARGET_INVALID"),
        Ok(_) if !overwrite => return Err("WRITE_TARGET_EXISTS"),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("WRITE_TARGET_INVALID"),
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_overwrite_and_symlinks_are_checked_before_writing() {
        let dir = std::env::temp_dir().join(format!("lemon-write-scope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.lemonstate");
        assert_eq!(resolve_write(&file, None, false), Err("WRITE_ROOT_REQUIRED"));
        assert_eq!(resolve_write(Path::new("relative"), Some(&dir), false), Err("WRITE_PATH_ABSOLUTE_REQUIRED"));
        assert_eq!(resolve_write(&dir.join("../escape"), Some(&dir), false), Err("WRITE_OUTSIDE_ROOT"));
        std::fs::write(&file, b"existing").unwrap();
        assert_eq!(resolve_write(&file, Some(&dir), false), Err("WRITE_TARGET_EXISTS"));
        assert!(resolve_write(&file, Some(&dir), true).is_ok());
        #[cfg(unix)]
        {
            let link = dir.join("link.lemonstate");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(resolve_write(&link, Some(&dir), true), Err("WRITE_TARGET_INVALID"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
