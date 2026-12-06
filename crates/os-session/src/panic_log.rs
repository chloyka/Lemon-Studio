// Copyright (C) 2026 ItsAlphaNeon
// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! Local bounded diagnostic events. Payloads, paths, thread names and stack memory are never collected.

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 262144;
static LOCK: Mutex<()> = Mutex::new(());

struct Run {
    id: u64,
    start: std::time::Instant,
}

static RUN: OnceLock<Run> = OnceLock::new();

fn line(event: Event) -> String {
    let run = RUN.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        Run {
            id: std::collections::hash_map::RandomState::new().build_hasher().finish(),
            start: std::time::Instant::now(),
        }
    });
    let body = entry(event).trim_end().strip_suffix('}').expect("fixed diagnostic object");
    format!(
        "{body},\"run_id\":\"{:016x}\",\"elapsed_ms\":{}}}\n",
        run.id,
        run.start.elapsed().as_millis().min(u64::MAX as u128)
    )
}

#[derive(Clone, Copy)]
pub enum Event {
    Started,
    Panic,
    Audio,
    Play,
    Stop,
    PluginCrash,
    RenderStart,
    RenderDone,
    RenderFailed,
    PluginControlRead,
    PluginStateSave,
    PluginStateLoad,
    PluginControlFailed,
    ControlStart,
    ControlDone,
    ControlFailed,
}

fn entry(event: Event) -> &'static str {
    match event {
        Event::Started => concat!(
            "{\"component\":\"daw\",\"stage\":\"startup\",\"error_code\":\"OK\",\"version\":\"",
            env!("CARGO_PKG_VERSION"),
            "\"}\n"
        ),
        Event::Panic => "{\"component\":\"daw\",\"stage\":\"runtime\",\"error_code\":\"RUST_PANIC\"}\n",
        Event::Audio => "{\"component\":\"audio\",\"stage\":\"runtime\",\"error_code\":\"AUDIO_EVENT\"}\n",
        Event::Play => "{\"component\":\"audio\",\"stage\":\"play\",\"error_code\":\"OK\"}\n",
        Event::Stop => "{\"component\":\"audio\",\"stage\":\"stop\",\"error_code\":\"OK\"}\n",
        Event::PluginCrash => "{\"component\":\"plugin\",\"stage\":\"runtime\",\"error_code\":\"PLUGIN_CRASH\"}\n",
        Event::RenderStart => "{\"component\":\"render\",\"stage\":\"start\",\"error_code\":\"OK\"}\n",
        Event::RenderDone => "{\"component\":\"render\",\"stage\":\"end\",\"error_code\":\"OK\"}\n",
        Event::RenderFailed => "{\"component\":\"render\",\"stage\":\"end\",\"error_code\":\"RENDER_FAILED\"}\n",
        Event::PluginControlRead => "{\"component\":\"plugin_control\",\"stage\":\"read\",\"error_code\":\"OK\"}\n",
        Event::PluginStateSave => "{\"component\":\"plugin_control\",\"stage\":\"state_save\",\"error_code\":\"OK\"}\n",
        Event::PluginStateLoad => {
            "{\"component\":\"plugin_control\",\"stage\":\"state_queued\",\"error_code\":\"OK\"}\n"
        }
        Event::PluginControlFailed => {
            "{\"component\":\"plugin_control\",\"stage\":\"operation\",\"error_code\":\"PLUGIN_CONTROL_FAILED\"}\n"
        }
        Event::ControlStart => "{\"component\":\"control\",\"stage\":\"start\",\"error_code\":\"OK\"}\n",
        Event::ControlDone => "{\"component\":\"control\",\"stage\":\"end\",\"error_code\":\"OK\"}\n",
        Event::ControlFailed => "{\"component\":\"control\",\"stage\":\"end\",\"error_code\":\"CONTROL_FAILED\"}\n",
    }
}

pub fn record(event: Event) {
    // Unit tests and dependent-crate test helpers use synthetic files through `append`, never the user folder.
    if cfg!(any(test, feature = "test-util")) {
        return;
    }
    let _guard = LOCK.lock();
    if let Some(dir) = os_paths::user_dir() {
        let _ = append(&dir.join("Logs/events.jsonl"), event);
    }
}

pub fn install() {
    #[cfg(unix)]
    // SAFETY: this sets a fixed process resource limit and does not read or expose process memory.
    unsafe {
        let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &limit);
    }
    // Do not chain an earlier hook: it may persist raw panic payloads, source paths or stack memory.
    std::panic::set_hook(Box::new(|_| record(Event::Panic)));
    record(Event::Started);
}

fn append(p: &Path, event: Event) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, OpenOptionsExt};
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
        if std::fs::symlink_metadata(d)?.file_type().is_symlink() {
            return Err(std::io::Error::other("DIAGNOSTIC_DIRECTORY_INVALID"));
        }
        #[cfg(unix)]
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    if let Ok(m) = std::fs::symlink_metadata(p) {
        if !m.is_file() || m.file_type().is_symlink() {
            return Err(std::io::Error::other("DIAGNOSTIC_TARGET_INVALID"));
        }
        #[cfg(unix)]
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
        if m.len() >= MAX_BYTES {
            std::fs::rename(p, p.with_extension("jsonl.1"))?;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut file = opts.open(p)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(line(event).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_files_rotate_with_private_permissions() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lemon-safe-test-{}", std::process::id()));
        let p = dir.join("events.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, b"").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        for _ in 0..6000 {
            append(&p, Event::Panic).unwrap();
        }
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.lines().all(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["error_code"] == "RUST_PANIC")
        );
        assert!(std::fs::metadata(&p).unwrap().len() < MAX_BYTES + 300);
        assert!(p.with_extension("jsonl.1").exists());
        #[cfg(unix)]
        {
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(p.with_extension("jsonl.1")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn events_contain_only_allowlisted_fields() {
        for e in [
            Event::Started,
            Event::Panic,
            Event::Audio,
            Event::PluginCrash,
            Event::RenderFailed,
            Event::PluginControlRead,
            Event::PluginStateSave,
            Event::PluginStateLoad,
            Event::PluginControlFailed,
            Event::ControlStart,
            Event::ControlDone,
            Event::ControlFailed,
        ] {
            let text = line(e);
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(v.as_object().unwrap().keys().all(|k| {
                ["component", "stage", "error_code", "version", "run_id", "elapsed_ms"].contains(&k.as_str())
            }));
            assert!(v["elapsed_ms"].as_u64().is_some());
            assert_eq!(v["run_id"].as_str().unwrap().len(), 16);
            assert!(!text.contains("canary-secret"));
        }
    }
}
