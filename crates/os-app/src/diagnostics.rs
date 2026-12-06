// Copyright (C) 2026 ItsAlphaNeon
// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! HELP ▸ Diagnostics (Lemon Studio's design: the original's entry was not examined, and its support tools are the
//! maker's own): an allowlisted JSON report of the version and numeric runtime counts,
//! written to "Diagnostics.txt" in the user folder and opened in the system's text viewer, ready to paste
//! into a bug report. It reads only what the program already knows: no device is opened and no plugin loaded for it.
// spec: ui/menus.md "HELP"

use std::path::PathBuf;

use crate::app::App;

/// Where the report goes: the user folder's "Diagnostics.txt" (tests: a temporary file of the test's own thread).
fn report_path() -> Option<PathBuf> {
    if cfg!(test) {
        let thread = format!("{:?}", std::thread::current().id()).chars().filter(char::is_ascii_digit).collect::<String>();
        return Some(std::env::temp_dir().join(format!("lemon-diagnostics-{}-{thread}.txt", std::process::id())));
    }
    os_paths::user_file("Diagnostics.txt")
}

impl App {
    /// The report's text.
    pub fn diagnostics(&self) -> String {
        let s = &self.state;
        let p = &s.session.project;
        let cfg = crate::audio_cfg::AudioCfg::current();
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        serde_json::json!({
            "component": "daw", "version": env!("CARGO_PKG_VERSION"), "stage": "diagnostic_export",
            "logical_processors": cpus, "sample_rate": cfg.rate, "buffer_frames": cfg.buffer,
            "instrument_count": s.session.plugins.available.len(), "effect_count": s.session.plugins.effects.len(),
            "hosted_count": s.session.plugins.hosted.len(), "channel_count": p.channels.len(),
            "pattern_count": p.patterns.len(), "mixer_count": p.mixer.len()
        })
        .to_string()
    }

    /// HELP ▸ Diagnostics: the report written and opened.
    pub fn save_diagnostics(&mut self) {
        let Some(path) = report_path() else { return };
        let text = self.diagnostics();
        let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file() || m.file_type().is_symlink()) {
                return Err(std::io::Error::other("DIAGNOSTIC_TARGET_INVALID"));
            }
            let mut file = options.open(&path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.set_len(0)?;
            file.write_all(text.as_bytes())
        });
        self.state.message = Some(match written {
            Ok(()) => {
                crate::help_links::open(&path.to_string_lossy());
                format!("Saved {}", path.display())
            }
            Err(e) => format!("Could not write {}: {e}", path.display()),
        });
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use crate::app::App;
    use crate::views::menus::{item_at, works, HELP_MENU};

    /// HELP ▸ Diagnostics exports only safe fields, including when the project contains private text.
    #[test]
    fn diagnostics_writes_the_report() {
        let mut app = App::new(None);
        app.state.session.project = crate::locked::Locked::new(crate::projects::test_project());
        app.state.session.path = Some(std::path::PathBuf::from("/CANARY_PRIVATE_PROJECT/secret.lemon"));
        app.state.session.project.get_mut().channels[0].name = Some("CANARY_PRIVATE_CHANNEL".into());
        let at = (0..20).find(|&i| item_at(HELP_MENU, i).is_some_and(|it| it.label == "Diagnostics")).unwrap();
        assert!(works(HELP_MENU, item_at(HELP_MENU, at).unwrap()));
        app.menu_item(HELP_MENU, at);
        let path = super::report_path().unwrap();
        assert_eq!(app.state.message, Some(format!("Saved {}", path.display())));
        let text = std::fs::read_to_string(&path).unwrap();
        let report: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["component"], "daw");
        assert_eq!(report["channel_count"], 5);
        assert!(!text.contains("User folder") && !text.contains("Project:"));
        assert!(!text.contains("CANARY_PRIVATE"));
        assert!(report.as_object().unwrap().keys().all(|k| {
            [
                "component",
                "version",
                "stage",
                "logical_processors",
                "sample_rate",
                "buffer_frames",
                "instrument_count",
                "effect_count",
                "hosted_count",
                "channel_count",
                "pattern_count",
                "mixer_count",
            ]
            .contains(&k.as_str())
        }));
        let _ = std::fs::remove_file(path);
    }
}
