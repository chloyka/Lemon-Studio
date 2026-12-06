// Copyright (C) 2026 thacer13
// Copyright (C) 2026 calvinw
// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! The interface's side of `crate::control::rpc` (step 9: the session's side stays there).

#![allow(unused_imports)]
use serde_json::{json, Value};
use super::{By, Command, Level};
use crate::app::App;
use crate::session::Session;
#[allow(unused_imports)]
use crate::control::rpc::*;

impl App {
    /// Answers one request line from client `c` (`None`: a notification, no answer): on the session, with the views
    /// following and what the user is to decide asked.
    pub fn rpc_line(&mut self, c: &mut Client, line: &str) -> Option<String> {
        if let Ok(req) = serde_json::from_str::<Value>(line) {
            if req.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
                if let Some(m) = req.get("method").and_then(Value::as_str).filter(|m| super::workflow_ui::handles(m)) {
                    let id = req.get("id")?;
                    if !matches!(id, Value::Null | Value::String(_) | Value::Number(_)) {
                        crate::panic_log::record(crate::panic_log::Event::ControlFailed);
                        let error = json!({"code":-32600,"message":"INVALID_WORKFLOW_REQUEST"});
                        return Some(json!({"jsonrpc":"2.0", "id":Value::Null, "error":error}).to_string());
                    }
                    let result = self.client_workflow(c, m, req.get("params").unwrap_or(&Value::Null));
                    return Some(
                        match result {
                            Ok(v) => json!({"jsonrpc":"2.0", "id":id, "result":v}),
                            Err(Fail(code, message)) => {
                                json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
                            }
                        }
                        .to_string(),
                    );
                }
                if let Some(m) = req
                    .get("method")
                    .and_then(Value::as_str)
                    .filter(|m| matches!(*m, "transport" | "play" | "pause" | "stop" | "select"))
                {
                    let id = req.get("id")?;
                    if !matches!(id, Value::Null | Value::String(_) | Value::Number(_)) {
                        crate::panic_log::record(crate::panic_log::Event::ControlFailed);
                        let error = json!({"code":-32600,"message":"INVALID_TRANSPORT_REQUEST"});
                        return Some(json!({"jsonrpc":"2.0", "id":Value::Null, "error":error}).to_string());
                    }
                    let result = self.client_transport(c, m, req.get("params").unwrap_or(&Value::Null));
                    return Some(
                        match result {
                            Ok(v) => json!({"jsonrpc":"2.0", "id":id, "result":v}),
                            Err(Fail(code, message)) => {
                                json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
                            }
                        }
                        .to_string(),
                    );
                }
            }
        }
        let selected = self.state.selected_channel;
        let mut asks = Asks::default();
        let out = self.host(|s| rpc_line_in(s, c, line, selected, &mut asks));
        self.asked(asks);
        out
    }

    /// Method `m` with `params` for client `c`, as `rpc_line` answers it.
    #[cfg_attr(not(test), allow(dead_code))] // used by tests
    pub fn rpc(&mut self, c: &mut Client, m: &str, params: &Value) -> Result<Value, Fail> {
        if super::workflow_ui::handles(m) {
            return self.client_workflow(c, m, params);
        }
        if matches!(m, "transport" | "play" | "pause" | "stop" | "select") {
            return self.client_transport(c, m, params);
        }
        let selected = self.state.selected_channel;
        let mut asks = Asks::default();
        let out = self.host(|s| rpc_in(s, c, m, params, selected, &mut asks));
        self.asked(asks);
        out
    }

    /// What a request left to the user is asked.
    fn asked(&mut self, asks: Asks) {
        if let Some(n) = asks.proposal {
            self.ask_proposal(n);
        }
        if let Some((who, path)) = asks.save {
            self.ask_save(&who, path);
        }
    }
}

impl App {
    /// Asks the user whether client `who` may save the project to `path`.
    pub fn ask_save(&mut self, who: &str, path: std::path::PathBuf) {
        use crate::dialog::{Answer, Kind, Msg, Then};
        let text = vec![(who.to_string(), true), (" asks to save the project to ".into(), false), (path.display().to_string(), true), (".".into(), false)];
        let mut msg = Msg::new(Kind::Warning, "Save", text, &[Answer::Yes, Answer::No], Then::ClientSave(path));
        msg.labels = vec!["Save", "Don't save"];
        self.show_msg(msg);
    }

    /// Asks the user about proposal `n`: what it would change, Apply or Discard (spec: roadmap/control-plane.md
    /// "Proposals").
    pub fn ask_proposal(&mut self, n: u64) {
        use crate::dialog::{Answer, Kind, Msg, Then};
        let Some(p) = self.state.session.control.proposals.iter().find(|p| p.n == n) else { return };
        let who = match &p.by {
            super::By::Client(c) => c.clone(),
            super::By::User => "You".into(),
        };
        const SHOWN: usize = 8;
        let mut lines: Vec<String> = p.changes.iter().take(SHOWN).map(|c| format!("\n  {}: {} > {}", c.path, c.before, c.after)).collect();
        if p.changes.len() > SHOWN {
            lines.push(format!("\n  and {} more", p.changes.len() - SHOWN));
        }
        let head = format!(" proposes \"{}\" ({} change{}):", p.name, p.changes.len(), if p.changes.len() == 1 { "" } else { "s" });
        let text = vec![(who, true), (head, false), (lines.concat(), false)];
        let mut msg = Msg::new(Kind::Info, "Proposal", text, &[Answer::Yes, Answer::No], Then::Proposal(n));
        msg.labels = vec!["Apply", "Discard"];
        self.show_msg(msg);
    }
}

// Local adaptation of calvinw/Lemon-Studio control-plane-transport to the current session API.
impl App {
    fn client_transport(&mut self, c: &Client, m: &str, p: &Value) -> Result<Value, Fail> {
        use crate::app::{Action, Win};
        use crate::transport::State as T;
        let bad = || Fail(-32602, "INVALID_TRANSPORT_PARAMETER".into());
        if !p.is_object() && !p.is_null() {
            return Err(bad());
        }
        if c.token.is_some() || (m != "transport" && c.level < Level::Edit) {
            return Err(Fail(-32001, "CONTROL_NOT_ALLOWED".into()));
        }
        let allowed: &[&str] = match m {
            "select" => &["pattern", "channel", "piano_roll"],
            "play" => &["mode", "pattern", "from"],
            _ => &[],
        };
        if p.as_object().is_some_and(|p| p.keys().any(|key| !allowed.contains(&key.as_str()))) {
            return Err(bad());
        }
        if m == "transport" {
            return Ok(self.transport_json());
        }
        if self.state.session.export.is_some() {
            return Err(Fail(-32000, "EXPORT_BUSY".into()));
        }
        // Validate every optional field before changing playback or selection.
        let pattern = match p.get("pattern").filter(|v| !v.is_null()) {
            Some(v) => Some(
                self.state
                    .session
                    .project
                    .patterns
                    .iter()
                    .find(|q| Some(u64::from(q.id.0)) == v.as_u64())
                    .ok_or_else(bad)?
                    .number,
            ),
            None => None,
        };
        let channel = match p.get("channel").filter(|v| !v.is_null()) {
            Some(v) => Some(
                self.state
                    .session
                    .project
                    .channels
                    .iter()
                    .position(|q| Some(u64::from(q.id.0)) == v.as_u64())
                    .ok_or_else(bad)?,
            ),
            None => None,
        };
        let piano = p.get("piano_roll").filter(|v| !v.is_null()).map(|v| v.as_bool().ok_or_else(bad)).transpose()?;
        let song = p
            .get("mode")
            .filter(|v| !v.is_null())
            .map(|v| match v.as_str() {
                Some("song") => Ok(true),
                Some("pattern") => Ok(false),
                _ => Err(bad()),
            })
            .transpose()?;
        let from = p
            .get("from")
            .filter(|v| !v.is_null())
            .map(|v| v.as_u64().filter(|n| *n <= u64::from(u32::MAX)).map(|n| n as u32).ok_or_else(bad))
            .transpose()?;
        match m {
            "select" => {
                if let Some(n) = pattern {
                    crate::patterns::select(&mut self.state, n);
                }
                if let Some(row) = channel {
                    self.state.rack.select_only(row);
                    self.focus_channel(row);
                }
                match piano {
                    Some(true) => {
                        self.state.piano.clear_selection();
                        self.state.raise(Win::PianoRoll);
                    }
                    Some(false) => self.state.hide(Win::PianoRoll),
                    _ => {}
                }
                if self.state.shown(Win::PianoRoll) {
                    crate::piano::center_keys(&mut self.state, 700.0);
                }
                self.invalidate();
                let project = &self.state.session.project;
                return Ok(json!({
                    "pattern": project.pattern(self.state.pattern()).map(|q| q.id.0),
                    "channel": project.channels.get(self.state.selected_channel).map(|q| q.id.0),
                    "piano_roll": self.state.shown(Win::PianoRoll),
                }));
            }
            "play" => {
                let target_song = song.unwrap_or(self.state.song_mode());
                if target_song && self.state.session.project.arrangement().is_none_or(|a| a.clips.is_empty()) {
                    return Err(Fail(-32000, "PLAYLIST_EMPTY".into()));
                }
                if from.is_some() || pattern.is_some() || song.is_some_and(|v| v != self.state.song_mode()) {
                    self.act(Action::Stop);
                }
                if let Some(v) = song {
                    self.act(Action::PatSong(v));
                }
                if let Some(n) = pattern {
                    crate::patterns::select(&mut self.state, n);
                }
                if let Some(t) = from {
                    if self.state.song_mode() {
                        self.state.session.song_pos = t;
                    } else {
                        self.state.session.pat_pos = t;
                    }
                }
                if self.state.session.transport.state() != T::Playing && !self.state.session.rec.waiting {
                    self.act(Action::Play);
                }
            }
            "pause" => {
                if self.state.session.transport.state() == T::Playing {
                    self.act(Action::Play);
                }
            }
            "stop" => self.act(Action::Stop),
            _ => return Err(Fail(-32601, "UNKNOWN_METHOD".into())),
        }
        self.invalidate();
        Ok(self.transport_json())
    }
    fn transport_json(&self) -> Value {
        use crate::transport::State as T;
        let s = &self.state;
        let tp = &s.session.transport;
        let state = match tp.state() {
            T::Playing => "playing",
            T::Paused => "paused",
            T::Stopped if s.session.rec.waiting => "waiting",
            T::Stopped => "stopped",
        };
        let position = if s.song_mode() { s.session.song_pos } else { s.session.pat_pos };
        json!({
            "state": state,
            "mode": if s.song_mode() { "song" } else { "pattern" },
            "pattern": s.session.project.pattern(s.pattern()).map(|p| p.id.0),
            "tick": if tp.playing() { tp.tick() } else { f64::from(position) },
            "ppq": s.session.project.ppq,
            "bpm": s.tempo(),
        })
    }
}
