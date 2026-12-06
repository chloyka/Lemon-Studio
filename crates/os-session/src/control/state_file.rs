// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! Private functional plugin presets. These bytes are never diagnostic artifacts.

use std::io::{Read, Write};
use std::path::Path;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_UID: usize = 1024;
const MAGIC: &[u8; 8] = b"LEMNST01";
const HEADER: usize = 24;

// CRC-32/ISO-HDLC detects damaged preset files; it is not an authentication mechanism.
fn checksum(bytes: impl Iterator<Item = u8>) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

pub fn encode(uid: &str, state: &[u8]) -> Result<Vec<u8>, &'static str> {
    if uid.is_empty() || uid.len() > MAX_UID {
        return Err("STATE_IDENTITY_INVALID");
    }
    if state.is_empty() || state.len() > MAX_BYTES {
        return Err("STATE_SIZE_INVALID");
    }
    let mut out = Vec::with_capacity(HEADER + uid.len() + state.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(uid.len() as u32).to_le_bytes());
    out.extend_from_slice(&(state.len() as u64).to_le_bytes());
    out.extend_from_slice(&checksum(uid.bytes().chain(state.iter().copied())).to_le_bytes());
    out.extend_from_slice(uid.as_bytes());
    out.extend_from_slice(state);
    Ok(out)
}

pub fn decode<'a>(bytes: &'a [u8], expected_uid: &str) -> Result<&'a [u8], &'static str> {
    if bytes.len() < HEADER || &bytes[..8] != MAGIC {
        return Err("STATE_FORMAT_INVALID");
    }
    let uid_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let state_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    if uid_len == 0 || uid_len > MAX_UID || state_len == 0 || state_len > MAX_BYTES as u64 {
        return Err("STATE_SIZE_INVALID");
    }
    if bytes.len() != HEADER + uid_len + state_len as usize {
        return Err("STATE_FORMAT_INVALID");
    }
    let uid = std::str::from_utf8(&bytes[HEADER..HEADER + uid_len]).map_err(|_| "STATE_FORMAT_INVALID")?;
    if uid != expected_uid {
        return Err("STATE_IDENTITY_MISMATCH");
    }
    let crc = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    if checksum(bytes[HEADER..].iter().copied()) != crc {
        return Err("STATE_CORRUPT");
    }
    Ok(&bytes[HEADER + uid_len..])
}

pub fn check_extension(path: &Path) -> Result<(), &'static str> {
    if path.extension().and_then(|x| x.to_str()) != Some("lemonstate") {
        return Err("STATE_EXTENSION_REQUIRED");
    }
    Ok(())
}

pub fn read(path: &Path, uid: &str) -> Result<Vec<u8>, &'static str> {
    check_extension(path)?;
    if !path.is_absolute() {
        return Err("STATE_READ_FAILED");
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| "STATE_READ_FAILED")?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("STATE_READ_FAILED");
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not block if another process replaces a regular file with a FIFO before open.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).map_err(|_| "STATE_READ_FAILED")?;
    let meta = file.metadata().map_err(|_| "STATE_READ_FAILED")?;
    if !meta.is_file() || meta.len() > (HEADER + MAX_UID + MAX_BYTES) as u64 {
        return Err("STATE_SIZE_INVALID");
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((HEADER + MAX_UID + MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "STATE_READ_FAILED")?;
    Ok(decode(&bytes, uid)?.to_vec())
}

pub fn write(path: &Path, uid: &str, state: &[u8], overwrite: bool) -> Result<(), &'static str> {
    check_extension(path)?;
    let bytes = encode(uid, state)?;
    let parent = path.parent().ok_or("WRITE_PATH_INVALID")?;
    let temp = parent.join(format!(".lemonstate-{}.tmp", super::plugin_access::new_operation_id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    // Only clean up a temporary entry that this call actually created.
    let mut file = opts.open(&temp).map_err(|_| "STATE_WRITE_FAILED")?;
    let result = (|| {
        file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| "STATE_WRITE_FAILED")?;
        drop(file);
        if overwrite {
            // Rename replaces the directory entry, never follows a destination symlink.
            std::fs::rename(&temp, path).map_err(|_| "STATE_WRITE_FAILED")?;
        } else {
            std::fs::hard_link(&temp, path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists { "WRITE_TARGET_EXISTS" } else { "STATE_WRITE_FAILED" }
            })?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_refuse_relative_paths_and_nonregular_files() {
        assert_eq!(read(Path::new("relative.lemonstate"), "test"), Err("STATE_READ_FAILED"));
        let dir = std::env::temp_dir().join(format!("lemon-state-nonregular-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let directory = dir.join("directory.lemonstate");
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(read(&directory, "test"), Err("STATE_READ_FAILED"));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let fifo = dir.join("pipe.lemonstate");
            let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: cpath is a valid NUL-terminated pathname in this test's synthetic directory.
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            assert_eq!(read(&fifo, "test"), Err("STATE_READ_FAILED"));
            let link = dir.join("link.lemonstate");
            std::os::unix::fs::symlink(&fifo, &link).unwrap();
            assert_eq!(read(&link, "test"), Err("STATE_READ_FAILED"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn envelope_roundtrip_identity_corruption_and_bounds() {
        assert_eq!(checksum(b"123456789".iter().copied()), 0xcbf43926);
        let blob = encode("vst3:0123", b"functional-preset-canary").unwrap();
        assert_eq!(decode(&blob, "vst3:0123").unwrap(), b"functional-preset-canary");
        assert_eq!(decode(&blob, "vst3:4567"), Err("STATE_IDENTITY_MISMATCH"));
        let mut corrupt = blob.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert_eq!(decode(&corrupt, "vst3:0123"), Err("STATE_CORRUPT"));
        assert_eq!(decode(&blob[..blob.len() - 1], "vst3:0123"), Err("STATE_FORMAT_INVALID"));
        let mut oversized = blob;
        oversized[12..20].copy_from_slice(&((MAX_BYTES as u64) + 1).to_le_bytes());
        assert_eq!(decode(&oversized, "vst3:0123"), Err("STATE_SIZE_INVALID"));
        assert_eq!(decode(b"Kontakt NKI", "vst3:0123"), Err("STATE_FORMAT_INVALID"));
        assert_eq!(check_extension(Path::new("preset.nksn")), Err("STATE_EXTENSION_REQUIRED"));
        assert_eq!(encode("vst3:0123", &[]), Err("STATE_SIZE_INVALID"));
    }
    #[test]
    fn private_files_do_not_overwrite_without_permission() {
        let dir = std::env::temp_dir().join(format!("lemon-state-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("preset.lemonstate");
        write(&path, "clap:test", b"one", false).unwrap();
        assert_eq!(write(&path, "clap:test", b"two", false), Err("WRITE_TARGET_EXISTS"));
        assert_eq!(read(&path, "clap:test").unwrap(), b"one");
        write(&path, "clap:test", b"two", true).unwrap();
        assert_eq!(read(&path, "clap:test").unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
