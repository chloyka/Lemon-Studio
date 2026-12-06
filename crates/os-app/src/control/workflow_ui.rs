// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! Explicit local workflows using the GUI's live plugin instances. File authority is granted at startup,
//! never by a request. Rendered audio is staged privately and published only after successful encoding.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};
use serde::Deserialize;
use serde_json::{json, Value};
use crate::{
    app::App,
    export::{Options, Tail},
};
use super::{
    Level,
    rpc::{Client, Fail},
    file_access::resolve_write,
};

const HISTORY: usize = 64;
const RENDER_BYTES_LIMIT: u64 = 512 * 1024 * 1024;
fn fail(code: &'static str) -> Fail {
    Fail(-32000, code.into())
}
fn invalid() -> Fail {
    Fail(-32602, "INVALID_WORKFLOW_PARAMETER".into())
}
fn parse<T: serde::de::DeserializeOwned>(p: &Value) -> Result<T, Fail> {
    serde_json::from_value(if p.is_null() { json!({}) } else { p.clone() }).map_err(|_| invalid())
}
fn yes() -> bool {
    true
}
fn ring() -> String {
    "ring".into()
}
fn float32() -> Value {
    json!("float32")
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Start {
    request_id: String,
    path: PathBuf,
    mode: String,
    #[serde(default)]
    pattern: Option<u32>,
    #[serde(default)]
    range: Option<[u32; 2]>,
    #[serde(default = "ring")]
    tail: String,
    #[serde(default = "float32")]
    depth: Value,
    #[serde(default)]
    rate: Option<u32>,
    #[serde(default)]
    split: bool,
    #[serde(default = "yes")]
    split_master: bool,
    #[serde(default = "yes")]
    insert_fx: bool,
    #[serde(default = "yes")]
    master_fx: bool,
    #[serde(default = "yes")]
    hq: bool,
    #[serde(default)]
    overwrite: bool,
}
impl Start {
    fn validate(&self) -> Result<(), Fail> {
        if !valid_request_id(&self.request_id)
            || !extension(&self.path, &["wav"])
            || !matches!(self.mode.as_str(), "song" | "pattern")
            || (self.mode == "pattern") != self.pattern.is_some()
            || self.range.is_some_and(|[a, b]| a >= b)
            || !matches!(self.tail.as_str(), "cut" | "ring" | "wrap")
            || (self.depth != json!(24) && self.depth != json!("float32"))
            || self.rate.is_some_and(|r| !crate::export::RATES.contains(&r))
        {
            return Err(invalid());
        }
        Ok(())
    }
}
fn valid_request_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn extension(p: &Path, allowed: &[&str]) -> bool {
    p.is_absolute()
        && p.extension().and_then(|s| s.to_str()).is_some_and(|s| allowed.contains(&s))
        && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| !s.trim().is_empty() && s.trim() == s)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    #[serde(default)]
    operation: Option<u64>,
    #[serde(default)]
    request_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    operation: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    path: PathBuf,
    #[serde(default)]
    overwrite: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Editor {
    owner: u32,
    open: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

struct Operation {
    id: u64,
    request: Start,
    status: &'static str,
    cancel_requested: bool,
    progress: f32,
    files: Vec<PathBuf>,
    seconds: Option<f64>,
    error: Option<&'static str>,
    staging: PathBuf,
    destination: PathBuf,
    root: PathBuf,
}
impl Operation {
    fn value(&self) -> Value {
        let mut v = json!({
            "operation":self.id,"request_id":self.request.request_id,
            "status":self.status,"progress":self.progress
        });
        if self.cancel_requested {
            v["cancel_requested"] = json!(true);
        }
        if self.status == "completed" || !self.files.is_empty() {
            v["files"] = json!(self.files);
        }
        if self.status == "failed" && !self.files.is_empty() {
            v["partial"] = json!(true);
        }
        if let Some(n) = self.seconds {
            v["seconds"] = json!(n);
        }
        if let Some(e) = self.error {
            v["error_code"] = json!(e);
        }
        v
    }
}
#[derive(Default)]
pub(crate) struct Workflow {
    operations: VecDeque<Operation>,
    active: Option<u64>,
}

impl Workflow {
    /// Random process-local handles also keep stale requests from a previous launch from targeting a new job.
    /// Stay exactly representable in JSON clients that use IEEE-754 numbers.
    fn new_id(&self) -> u64 {
        use std::hash::{BuildHasher, Hasher};
        loop {
            let mut random = std::collections::hash_map::RandomState::new().build_hasher();
            random.write_u8(1);
            let id = random.finish() & ((1u64 << 53) - 1);
            if id != 0 && !self.operations.iter().any(|o| o.id == id) {
                return id;
            }
        }
    }
}

pub fn handles(m: &str) -> bool {
    matches!(
        m,
        "workflow_capabilities" | "export_start" | "export_status" | "export_cancel" | "save_project" | "plugin_editor"
    )
}

impl App {
    fn workflow_busy(&self) -> bool {
        let ses = &self.state.session;
        let control = &ses.control;
        // A preceding command in this same control tick may have moved a row or slot. The normal plugin tick
        // must reconcile ownership before a snapshot or editor can use keys from the edited project.
        let remapping = ses
            .plugins
            .hosted
            .iter()
            .any(|(&key, h)| h.owner.is_none() || super::command::owner_key(ses, h.owner.0) != Some(key));
        let restoring = ses.plugins.stash.iter().any(|(id, _, _, _)| {
            super::command::owner_key(ses, id.0).is_some_and(|key| !ses.plugins.hosted.contains_key(&key))
        });
        self.loading()
            || !control.params.is_empty()
            || !control.states.is_empty()
            || !control.host.is_empty()
            || remapping
            || restoring
    }

    pub(crate) fn client_workflow(&mut self, c: &Client, m: &str, p: &Value) -> Result<Value, Fail> {
        let mutation = !matches!(m, "workflow_capabilities" | "export_status");
        if mutation {
            crate::panic_log::record(crate::panic_log::Event::ControlStart);
        }
        let result = self.workflow_dispatch(c, m, p);
        if mutation || result.is_err() {
            crate::panic_log::record(if result.is_ok() {
                crate::panic_log::Event::ControlDone
            } else {
                crate::panic_log::Event::ControlFailed
            });
        }
        result
    }

    fn workflow_dispatch(&mut self, c: &Client, m: &str, p: &Value) -> Result<Value, Fail> {
        let read = matches!(m, "workflow_capabilities" | "export_status");
        if c.token.is_some() || (!read && c.level < Level::Edit) {
            return Err(Fail(-32001, "CONTROL_NOT_ALLOWED".into()));
        }
        match m {
            "workflow_capabilities" => {
                let _: Empty = parse(p)?;
                Ok(json!({"live_export":true,"export_cancel":true,"plugin_editor":cfg!(plugin_windows),
                    "scoped_writes":self.state.session.control.write_root.is_some(),
                    "save_project":self.state.session.control.write_root.is_some(),
                    "rate_semantics":"output_resample","operation_history":HISTORY,"operation_scope":"process",
                    "export_stopped_only":true,"save_stopped_only":true,
                    "estimated_render_bytes_limit":RENDER_BYTES_LIMIT}))
            }
            "export_start" => self.workflow_export_start(parse(p)?),
            "export_status" => {
                let q: Lookup = parse(p)?;
                if q.operation.is_some() == q.request_id.is_some()
                    || q.request_id.as_deref().is_some_and(|s| !valid_request_id(s))
                {
                    return Err(invalid());
                }
                self.export_tick();
                let op = self
                    .control_workflow
                    .operations
                    .iter_mut()
                    .find(|o| {
                        q.operation == Some(o.id) || q.request_id.as_deref() == Some(o.request.request_id.as_str())
                    })
                    .ok_or_else(|| fail("EXPORT_NOT_FOUND"))?;
                if op.status == "running" && self.control_workflow.active == Some(op.id) {
                    op.progress = self.state.session.export.as_ref().map_or(op.progress, |(_, p)| *p);
                }
                Ok(op.value())
            }
            "export_cancel" => {
                let q: Cancel = parse(p)?;
                self.export_tick();
                let op = self
                    .control_workflow
                    .operations
                    .iter_mut()
                    .find(|o| o.id == q.operation)
                    .ok_or_else(|| fail("EXPORT_NOT_FOUND"))?;
                if op.status == "running" && self.control_workflow.active == Some(op.id) {
                    op.cancel_requested = true;
                    self.state.session.transport.cancel_export();
                }
                Ok(op.value())
            }
            "save_project" => self.workflow_save(parse(p)?),
            "plugin_editor" => self.workflow_editor(parse(p)?),
            _ => unreachable!(),
        }
    }

    fn workflow_export_start(&mut self, request: Start) -> Result<Value, Fail> {
        request.validate()?;
        self.export_tick();
        if let Some(op) = self.control_workflow.operations.iter().find(|o| o.request.request_id == request.request_id) {
            return if op.request == request { Ok(op.value()) } else { Err(fail("REQUEST_ID_CONFLICT")) };
        }
        if self.workflow_busy() || self.state.session.transport.state() != crate::transport::State::Stopped {
            return Err(fail("CONTROL_BUSY"));
        }
        let path = resolve_write(&request.path, self.state.session.control.write_root.as_deref(), request.overwrite)
            .map_err(fail)?;
        let root = self.state.session.control.write_root.clone().ok_or_else(|| fail("WRITE_ROOT_REQUIRED"))?;
        let parent = path.parent().ok_or_else(invalid)?.to_path_buf();
        let name = path.file_stem().and_then(|s| s.to_str()).ok_or_else(invalid)?.to_string();
        let pattern = request
            .pattern
            .map(|id| {
                self.state.session.project.patterns.iter().find(|p| p.id.0 == id).map(|p| p.number).ok_or_else(invalid)
            })
            .transpose()?;
        if request.range.is_none() {
            let empty = match pattern {
                Some(n) => self.state.session.project.pattern(n).is_none_or(|p| p.notes.is_empty()),
                None => crate::edit::playlist::clips(&self.state.session).is_empty(),
            };
            if empty {
                return Err(fail("EXPORT_NOTHING_TO_RENDER"));
            }
        }
        let device_rate = crate::transport::Transport::device_rate().unwrap_or(44100);
        let project = &self.state.session.project;
        let end = match pattern {
            Some(n) => project.pattern_length(n),
            None => crate::edit::playlist::clips(&self.state.session).iter().map(|c| c.end()).max().unwrap_or(0),
        };
        let ticks = match (request.range, pattern) {
            (Some([a, b]), _) => u64::from(b - a),
            (None, Some(_)) => u64::from(end),
            (None, None) => os_engine::engine::rendered_spans(
                project.arrangement().map_or(&[], |a| a.markers.as_slice()),
                u64::from(end),
            )
            .iter()
            .map(|(a, b)| b - a)
            .sum(),
        };
        // The renderer keeps the master and, for Split, every mixer output in memory, including silent tracks.
        // Include its maximum ring-out and a chunk of tick rounding before permitting any worker allocation.
        // Its seek clock also iterates ticks from zero, so a short range at an absurd offset has the same bound.
        // This is a conservative workload estimate, not an RSS guarantee for third-party plugins/encoders.
        let captured = if request.split {
            u64::try_from(project.mixer.len().max(1)).map_err(|_| fail("EXPORT_SIZE_LIMIT"))?
        } else {
            0
        };
        let buffers = captured.checked_add(1).ok_or_else(|| fail("EXPORT_SIZE_LIMIT"))?;
        let output_rate = request.rate.unwrap_or(device_rate);
        for work in [ticks, u64::from(request.range.map_or(end, |[_, end]| end))] {
            let mut bytes = estimated_render_bytes(
                work,
                project.tick_tempo(self.state.tempo()),
                project.ppq,
                device_rate,
                buffers,
                request.tail != "cut",
            )
            .ok_or_else(|| fail("EXPORT_SIZE_LIMIT"))?;
            if output_rate != device_rate {
                // Encoding retains the resampled master while resampling one stem at a time.
                let outputs = if request.split { 2 } else { 1 };
                let extra = estimated_render_bytes(
                    work,
                    project.tick_tempo(self.state.tempo()),
                    project.ppq,
                    output_rate,
                    outputs,
                    request.tail != "cut",
                )
                .ok_or_else(|| fail("EXPORT_SIZE_LIMIT"))?;
                bytes = bytes.checked_add(extra).ok_or_else(|| fail("EXPORT_SIZE_LIMIT"))?;
            }
            if bytes > RENDER_BYTES_LIMIT {
                return Err(fail("EXPORT_SIZE_LIMIT"));
            }
        }
        if request.split {
            check_stems(&parent.join(format!("{name} stems")), &root, request.overwrite)?;
        }
        let id = self.control_workflow.new_id();
        let staging = stage(&parent)?;
        if let Some(n) = pattern {
            crate::patterns::select(&mut self.state, n);
        }
        let song = request.mode == "song";
        let range = request.range.map(|[a, b]| (a, b));
        let options = Options {
            wav_depth: if request.depth == json!(24) { 1 } else { 2 },
            rate: request.rate.unwrap_or(0),
            tail: match request.tail.as_str() {
                "cut" => Tail::Cut,
                "wrap" => Tail::Wrap,
                _ => Tail::Ring,
            },
            split: request.split,
            split_master: request.split_master,
            insert_fx: request.insert_fx,
            master_fx: request.master_fx,
            hq: request.hq,
            ..Options::default()
        };
        let form = crate::export_form::ExportForm {
            name: crate::dialog::Field { text: name, caret: 0, all: false },
            folder: staging.clone(),
            song,
            song_ok: true,
            pat_ok: true,
            selection: range.is_some(),
            song_sel: range,
            pat_sel: range,
            song_secs: 0.0,
            pat_secs: 0.0,
            secs_per_tick: 0.0,
            o: options,
            device_rate,
            list: None,
            to_clip: false,
            armed: false,
            stems: Vec::new(),
            tracks: Vec::new(),
        };
        let job = self.export_job(&form);
        while self.control_workflow.operations.len() >= HISTORY {
            self.control_workflow.operations.pop_front();
        }
        self.control_workflow.operations.push_back(Operation {
            id,
            request,
            status: "running",
            cancel_requested: false,
            progress: 0.0,
            files: Vec::new(),
            seconds: None,
            error: None,
            staging,
            destination: parent,
            root,
        });
        crate::panic_log::record(crate::panic_log::Event::RenderStart);
        self.start_export(job, song);
        self.control_workflow.active = Some(id);
        Ok(self.control_workflow.operations.back().expect("just inserted").value())
    }

    /// Only consumes our operation; ordinary GUI exports retain their existing completion path.
    pub(crate) fn workflow_export_finished(
        &mut self,
        result: Result<(f64, Vec<PathBuf>), String>,
    ) -> Result<(f64, Vec<PathBuf>), String> {
        let Some(id) = self.control_workflow.active.take() else {
            return result;
        };
        let Some(op) = self.control_workflow.operations.iter_mut().find(|o| o.id == id) else {
            return result;
        };
        match result {
            Ok((seconds, files)) => {
                op.seconds = Some(seconds);
                match publish(&op.staging, &op.destination, &op.root, op.request.overwrite, &files, &mut op.files) {
                    Ok(()) => {
                        op.status = "completed";
                        op.progress = 1.0;
                    }
                    Err(()) => {
                        op.status = "failed";
                        op.error = Some("EXPORT_PUBLISH_FAILED");
                    }
                }
            }
            Err(e) => {
                op.status = if e == "EXPORT_CANCELLED" { "cancelled" } else { "failed" };
                op.error = Some(if op.status == "cancelled" { "EXPORT_CANCELLED" } else { "EXPORT_FAILED" });
            }
        }
        let _ = std::fs::remove_dir_all(&op.staging);
        crate::panic_log::record(if op.status == "completed" {
            crate::panic_log::Event::RenderDone
        } else {
            crate::panic_log::Event::RenderFailed
        });
        if op.status == "completed" {
            Ok((op.seconds.unwrap_or(0.0), op.files.clone()))
        } else {
            Err(op.error.unwrap_or("EXPORT_FAILED").into())
        }
    }

    fn workflow_save(&mut self, q: Save) -> Result<Value, Fail> {
        if !extension(&q.path, &["lemon", "flp"]) {
            return Err(invalid());
        }
        if self.workflow_busy() || self.state.session.transport.state() != crate::transport::State::Stopped {
            return Err(fail("CONTROL_BUSY"));
        }
        let root = self.state.session.control.write_root.clone().ok_or_else(|| fail("WRITE_ROOT_REQUIRED"))?;
        let path = resolve_write(&q.path, Some(&root), q.overwrite).map_err(fail)?;
        let parent = path.parent().ok_or_else(invalid)?;
        let backup = crate::data_folder::backup_folder(&self.state.session, Some(&path));
        let staging = stage(parent)?;
        let temp = staging.join(path.file_name().ok_or_else(invalid)?);
        let kept = crate::project_io::Kept::of(&self.state.session);
        let (written, _) = self.write_with(&temp, &mut |_| {}, false);
        if written.is_ok() && q.overwrite {
            // Use the destination, not the unpublished staging path, just as a GUI overwrite does.
            crate::backup::keep_overwritten(&path, backup);
        }
        let mut files = Vec::new();
        let done = written.is_ok() && publish(&staging, parent, &root, q.overwrite, &[temp], &mut files).is_ok();
        let _ = std::fs::remove_dir_all(&staging);
        if !done {
            kept.put(&mut self.state.session);
            return Err(fail("SAVE_FAILED"));
        }
        self.state.session.path = Some(path.clone());
        crate::templates::remember(&path);
        crate::recent::add(&path);
        self.mark_saved();
        self.state.message = Some("Project saved".into());
        self.invalidate();
        Ok(json!({"saved":path,"status":"saved"}))
    }

    fn workflow_editor(&mut self, q: Editor) -> Result<Value, Fail> {
        if self.workflow_busy() {
            return Err(fail("CONTROL_BUSY"));
        }
        let key = super::command::owner_key(&self.state.session, q.owner).ok_or_else(|| fail("PLUGIN_NOT_FOUND"))?;
        if !self.state.session.plugins.hosted.contains_key(&key) {
            return Err(fail("PLUGIN_NOT_FOUND"));
        }
        #[cfg(not(plugin_windows))]
        {
            let _ = (key, q.open);
            Err(fail("PLUGIN_EDITOR_UNAVAILABLE"))
        }
        #[cfg(plugin_windows)]
        {
            if q.open {
                let p = &self.state.session.project;
                let info = crate::app::channel_info(p, key)
                    .or_else(|| crate::mixer::fx_info(p, key))
                    .or_else(|| self.member_infos().remove(&key))
                    .ok_or_else(|| fail("PLUGIN_EDITOR_UNAVAILABLE"))?;
                self.state
                    .editor_host
                    .open_window(&mut self.state.session.plugins, key, info)
                    .map_err(|_| fail("PLUGIN_EDITOR_FAILED"))?;
                self.state.raise(crate::app::Win::Hosted(key));
                self.select_window_track(key);
            } else {
                self.state.editor_host.close_if_open(&mut self.state.session.plugins, key);
                self.state.hide(crate::app::Win::Hosted(key));
            }
            self.invalidate();
            Ok(json!({"owner":q.owner,"open":self.state.editor_host.open_keys().contains(&key)}))
        }
    }
}

fn estimated_render_bytes(ticks: u64, tempo: f64, ppq: u16, rate: u32, buffers: u64, tail: bool) -> Option<u64> {
    if !tempo.is_finite() || tempo <= 0.0 || rate == 0 {
        return None;
    }
    let seconds = ticks.checked_add(32)? as f64 * 60.0 / (f64::from(ppq.max(1)) * tempo);
    let frames = (seconds * f64::from(rate)).ceil();
    if !frames.is_finite() || frames >= u64::MAX as f64 {
        return None;
    }
    let tail = if tail { crate::transport::EXPORT_TAIL_MAX_SECS } else { 0 };
    let frames = (frames as u64).checked_add(u64::from(rate).checked_mul(tail)?)?;
    frames.checked_mul(8)?.checked_mul(buffers)
}

fn stage(parent: &Path) -> Result<PathBuf, Fail> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let path =
            parent.join(format!(".lemon-control-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(fail("EXPORT_STAGE_FAILED")),
        }
    }
    Err(fail("EXPORT_STAGE_FAILED"))
}
fn check_stems(path: &Path, root: &Path, overwrite: bool) -> Result<(), Fail> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(fail("WRITE_TARGET_INVALID"));
            }
            if !overwrite {
                return Err(fail("WRITE_TARGET_EXISTS"));
            }
            if !path.canonicalize().map_err(|_| fail("WRITE_TARGET_INVALID"))?.starts_with(root) {
                return Err(fail("WRITE_OUTSIDE_ROOT"));
            }
            for entry in std::fs::read_dir(path).map_err(|_| fail("WRITE_TARGET_INVALID"))? {
                let entry = entry.map_err(|_| fail("WRITE_TARGET_INVALID"))?;
                resolve_write(&entry.path(), Some(root), true).map_err(fail)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(fail("WRITE_TARGET_INVALID")),
    }
    Ok(())
}
fn publish(
    staging: &Path,
    destination: &Path,
    root: &Path,
    overwrite: bool,
    sources: &[PathBuf],
    published: &mut Vec<PathBuf>,
) -> Result<(), ()> {
    for source in sources {
        let relative = source.strip_prefix(staging).map_err(|_| ())?;
        if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return Err(());
        }
        let target = destination.join(relative);
        let parent = target.parent().ok_or(())?;
        if parent != destination {
            check_stems(parent, root, true).map_err(|_| ())?;
            match std::fs::create_dir(parent) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(()),
            }
        }
        let target = resolve_write(&target, Some(root), overwrite).map_err(|_| ())?;
        if overwrite {
            std::fs::rename(source, &target).map_err(|_| ())?;
        } else {
            std::fs::hard_link(source, &target).map_err(|_| ())?;
            let _ = std::fs::remove_file(source);
        }
        published.push(target);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn app() -> App {
        let mut a = App::new(None);
        a.state.session.project = crate::locked::Locked::new(crate::projects::test_project());
        a.state.session.control.settle(a.state.session.project.get_mut());
        a
    }
    fn client() -> Client {
        Client { name: "Test".into(), level: Level::Edit, saves: false, token: None }
    }
    fn dir() -> PathBuf {
        stage(&std::env::temp_dir()).unwrap_or_else(|_| panic!("test directory")).canonicalize().unwrap()
    }
    fn call(a: &mut App, m: &str, p: Value) -> Value {
        a.rpc(&mut client(), m, &p).unwrap_or_else(|e| panic!("{}", e.1))
    }
    fn code(r: Result<Value, Fail>) -> String {
        r.err().expect("must fail").1
    }
    fn request(a: &App, d: &Path) -> Value {
        json!({"request_id":"test-export","path":d.join("mix.wav"),"mode":"pattern",
            "pattern":a.state.session.project.patterns[0].id.0,"range":[0,24],"tail":"cut"})
    }

    fn finish(a: &mut App, request_id: &str) -> Value {
        let start = std::time::Instant::now();
        loop {
            let status = call(a, "export_status", json!({"request_id":request_id}));
            if status["status"] != "running" {
                return status;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(15));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn operation_handles_do_not_restart_at_one() {
        let ids = (0..128).map(|_| Workflow::default().new_id()).collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), 128);
        assert!(ids.iter().all(|id| *id > 0 && *id < (1u64 << 53)));
    }

    #[test]
    fn malformed_and_untrusted_requests_do_not_start_or_write() {
        let mut a = app();
        let d = dir();
        let mut q = request(&a, &d);
        let mut read = client();
        read.level = Level::Read;
        assert_eq!(code(a.rpc(&mut read, "export_start", &q)), "CONTROL_NOT_ALLOWED");
        let mut pending = client();
        pending.token = Some("not-authenticated".into());
        assert_eq!(code(a.rpc(&mut pending, "workflow_capabilities", &json!({}))), "CONTROL_NOT_ALLOWED");
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "WRITE_ROOT_REQUIRED");
        assert_eq!(call(&mut a, "workflow_capabilities", json!({}))["save_project"], false);
        assert_eq!(
            code(a.rpc(&mut client(), "save_project", &json!({"path":d.join("unscoped.lemon")}))),
            "WRITE_ROOT_REQUIRED"
        );
        a.set_control_write_root(d.clone()).unwrap();
        for field in ["range", "rate", "depth", "split", "unexpected"] {
            let mut bad = q.clone();
            bad[field] = json!("invalid");
            assert_eq!(code(a.rpc(&mut client(), "export_start", &bad)), "INVALID_WORKFLOW_PARAMETER");
        }
        q["range"] = json!([24, 24]);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "INVALID_WORKFLOW_PARAMETER");
        let line = json!({"jsonrpc":"2.0","method":"export_start","params":request(&a,&d)}).to_string();
        assert!(a.rpc_line(&mut client(), &line).is_none());
        let malformed = json!({"jsonrpc":"2.0","id":{},"method":"export_start","params":request(&a,&d)}).to_string();
        let response: Value = serde_json::from_str(&a.rpc_line(&mut client(), &malformed).unwrap()).unwrap();
        assert_eq!(response["error"]["message"], "INVALID_WORKFLOW_REQUEST");
        assert!(a.state.session.export.is_none());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn oversized_export_is_rejected_before_files_selection_or_worker_changes() {
        let mut a = app();
        let d = dir();
        a.set_control_write_root(d.clone()).unwrap();
        let selected = a.state.pattern();
        let mut q = request(&a, &d);
        q["range"] = json!([0, u32::MAX]);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "EXPORT_SIZE_LIMIT");
        q["range"] = json!([u32::MAX - 24, u32::MAX]);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "EXPORT_SIZE_LIMIT");
        a.state.set_tempo(120.0);
        a.state.session.project.get_mut().ppq = 96;
        q["range"] = json!([0, 60000]);
        q["rate"] = json!(192000);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "EXPORT_SIZE_LIMIT");
        assert_eq!(a.state.pattern(), selected);
        assert!(a.state.session.export.is_none());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        assert!(estimated_render_bytes(21600, 85.0, 96, 48000, 1, true).unwrap() < RENDER_BYTES_LIMIT);
        assert!(estimated_render_bytes(u64::MAX, 1.0, 1, 192000, u64::MAX, true).is_none());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn malformed_transport_lines_do_not_change_playback() {
        let mut a = app();
        let lines = [
            json!({"jsonrpc":"2.0","id":{},"method":"play"}),
            json!({"jsonrpc":"2.0","id":1,"method":"play","params":"canary"}),
            json!({"jsonrpc":"2.0","method":"play"}),
        ];
        for line in lines {
            let result = a.rpc_line(&mut client(), &line.to_string());
            if line.get("id").is_some() {
                assert!(serde_json::from_str::<Value>(&result.unwrap()).unwrap().get("error").is_some());
            } else {
                assert!(result.is_none());
            }
            assert_eq!(a.state.session.transport.state(), crate::transport::State::Stopped);
        }
        for (method, params) in [
            ("play", json!({"patern":1})),
            ("select", json!({"mode":"song"})),
            ("transport", json!({"channel":1})),
            ("pause", json!({"from":4})),
            ("stop", json!({"pattern":1})),
        ] {
            assert_eq!(code(a.rpc(&mut client(), method, &params)), "INVALID_TRANSPORT_PARAMETER");
            assert_eq!(a.state.session.transport.state(), crate::transport::State::Stopped);
        }
        // Permission comes before parameter checks, as for every other method.
        let mut pending = client();
        pending.token = Some("not-authenticated".into());
        assert_eq!(code(a.rpc(&mut pending, "play", &json!({"patern":1}))), "CONTROL_NOT_ALLOWED");
    }

    #[test]
    fn export_blocks_transport_and_pending_plugin_changes() {
        let mut a = app();
        let d = dir();
        a.set_control_write_root(d.clone()).unwrap();
        let q = request(&a, &d);
        a.state.session.control.params.push((1, 1, 0.5));
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "CONTROL_BUSY");
        assert_eq!(
            code(a.rpc(&mut client(), "save_project", &json!({"path":d.join("pending.lemon")}))),
            "CONTROL_BUSY"
        );
        assert!(a.state.session.export.is_none());
        a.state.session.control.params.clear();
        a.state.session.export = Some((String::new(), 0.0));
        for method in ["play", "pause", "stop", "select"] {
            let response =
                a.rpc_line(&mut client(), &json!({"jsonrpc":"2.0", "id":1, "method":method}).to_string()).unwrap();
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["message"], "EXPORT_BUSY");
        }
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "CONTROL_BUSY");
        assert!(call(&mut a, "transport", json!({})).is_object());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn snapshots_and_editors_wait_for_hosted_owner_remapping() {
        let mut a = app();
        let d = dir();
        a.set_control_write_root(d.clone()).unwrap();
        let builtin = crate::plugins::builtin().remove(0);
        let plugin = builtin.lib.create(&builtin.desc.id).unwrap();
        let owner = a.state.session.project.channels[0].id;
        let mut hosted = crate::plugins::Hosted::new(plugin);
        hosted.owner = owner;
        a.state.session.plugins.hosted.insert(0, hosted);
        assert!(!a.workflow_busy());
        a.state.session.project.get_mut().channels.swap(0, 1);
        let q = request(&a, &d);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &q)), "CONTROL_BUSY");
        assert_eq!(
            code(a.rpc(&mut client(), "save_project", &json!({"path":d.join("pending.lemon")}))),
            "CONTROL_BUSY"
        );
        assert_eq!(code(a.rpc(&mut client(), "plugin_editor", &json!({"owner":owner.0,"open":true}))), "CONTROL_BUSY");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        a.state.session.project.get_mut().channels.swap(0, 1);
        a.state.session.plugins.hosted.clear();
        a.state.session.plugins.stash.push((owner, false, String::new(), vec![1]));
        assert!(a.workflow_busy());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn scoped_save_creates_a_readable_project_and_preserves_existing_files() {
        let mut a = app();
        let d = dir();
        a.set_control_write_root(d.clone()).unwrap();
        let path = d.join("saved.lemon");
        let out = call(&mut a, "save_project", json!({"path":path}));
        assert_eq!(out["status"], "saved");
        assert_eq!(a.state.session.path.as_deref(), Some(path.as_path()));
        assert!(crate::project_io::read(&path).is_ok());
        let original = std::fs::read(&path).unwrap();
        assert_eq!(code(a.rpc(&mut client(), "save_project", &json!({"path":path}))), "WRITE_TARGET_EXISTS");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(call(&mut a, "save_project", json!({"path":path,"overwrite":true}))["status"], "saved");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        // The legacy method still asks the user even when a scoped root exists.
        assert!(call(&mut a, "save", json!({"path":d.join("legacy.lemon")}))["asked"].is_string());
        assert!(!d.join("legacy.lemon").exists());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn scoped_overwrite_keeps_backup_and_relative_project_references() {
        let mut a = app();
        let d = dir();
        // Test builds keep data-folder backups only under the uncanonicalized temp dir, so on macOS (where it is a
        // symlink) the backup goes to this thread's global backup folder instead. Either place proves the keep.
        let global = d.join("global-backup");
        crate::backup::TEST_DIR.with(|t| *t.borrow_mut() = Some(global.clone()));
        a.set_control_write_root(d.clone()).unwrap();
        let path = d.join("saved.lemon");
        a.state.session.path = Some(path.clone());
        a.state.session.project.get_mut().data_folder =
            Some(os_model::DataFolder { choice: os_model::DataFolder::RELATIVE, folder: String::new() });
        a.state.session.project.get_mut().channels[0].sample_path = Some("Samples/test.wav".into());
        call(&mut a, "save_project", json!({"path":path}));
        let original = std::fs::read(&path).unwrap();
        a.state.set_tempo(99.0);
        call(&mut a, "save_project", json!({"path":path,"overwrite":true}));
        let backups = [d.join("Backup"), global]
            .iter()
            .filter_map(|b| std::fs::read_dir(b).ok())
            .flatten()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        crate::backup::TEST_DIR.with(|t| *t.borrow_mut() = None);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), original);
        let (_, saved, _) = crate::project_io::read(&path).unwrap();
        assert_eq!(crate::data_folder::resolve(&saved, Some(&path)), Some(d.clone()));
        assert_eq!(saved.channels[0].sample_path.as_deref(), Some("Samples/test.wav"));
        // The stored folder is the published project's, never the staging folder it was written in.
        assert_eq!(crate::data_folder::from_text(&saved.data_folder.unwrap().folder), Some(d.clone()));
        assert_ne!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn member_owners_do_not_block_workflows() {
        let mut a = app();
        let builtin = crate::plugins::builtin().remove(0);
        let plugin = builtin.lib.create(&builtin.desc.id).unwrap();
        let channel = a.state.session.project.channels[0].id.0;
        let owner = super::super::command::member_owner(channel, 1).unwrap();
        let key = crate::plugins::MEMBER_KEY;
        a.state.session.plugin_members.insert(key, (0, crate::container::CHANNEL, 1));
        let mut hosted = crate::plugins::Hosted::new(plugin);
        hosted.owner = os_model::Id(owner);
        a.state.session.plugins.hosted.insert(key, hosted);
        assert_eq!(super::super::command::owner_key(&a.state.session, owner), Some(key));
        assert!(!a.workflow_busy());
    }

    #[test]
    fn overwrite_exports_publish_the_primary_file_with_and_without_split() {
        for split in [false, true] {
            let mut a = app();
            let d = dir();
            a.set_control_write_root(d.clone()).unwrap();
            std::fs::write(d.join("mix.wav"), b"previous render").unwrap();
            let mut q = request(&a, &d);
            q["overwrite"] = json!(true);
            q["split"] = json!(split);
            call(&mut a, "export_start", q);
            let status = finish(&mut a, "test-export");
            assert_eq!(status["status"], "completed");
            assert!(status["files"].as_array().unwrap().contains(&json!(d.join("mix.wav"))));
            assert_eq!(&std::fs::read(d.join("mix.wav")).unwrap()[..4], b"RIFF");
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn live_export_is_reconciled_without_a_second_render() {
        let mut a = app();
        let d = dir();
        a.set_control_write_root(d.clone()).unwrap();
        let q = request(&a, &d);
        let first = call(&mut a, "export_start", q.clone());
        let operation = first["operation"].as_u64().unwrap();
        assert_eq!(call(&mut a, "export_start", q.clone())["operation"], operation);
        let mut conflict = q.clone();
        conflict["hq"] = json!(false);
        assert_eq!(code(a.rpc(&mut client(), "export_start", &conflict)), "REQUEST_ID_CONFLICT");
        let finished = finish(&mut a, "test-export");
        assert_eq!(finished["status"], "completed");
        assert_eq!(finished["progress"], 1.0);
        assert_eq!(&std::fs::read(d.join("mix.wav")).unwrap()[..4], b"RIFF");
        assert_eq!(call(&mut a, "export_start", q), finished);
        assert_eq!(call(&mut a, "export_cancel", json!({"operation":operation})), finished);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        assert_eq!(code(a.rpc(&mut client(), "export_status", &json!({"operation":operation+1}))), "EXPORT_NOT_FOUND");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn publishing_never_overwrites_without_permission_and_reports_partial_files() {
        let d = dir();
        let root = d.canonicalize().unwrap();
        let staging = stage(&d).unwrap();
        let first = staging.join("first.wav");
        let second = staging.join("second.wav");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        std::fs::write(d.join("second.wav"), b"existing").unwrap();
        let mut files = Vec::new();
        assert!(publish(&staging, &d, &root, false, &[first, second], &mut files).is_err());
        assert_eq!(files, vec![d.join("first.wav")]);
        assert_eq!(std::fs::read(d.join("second.wav")).unwrap(), b"existing");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_late_cancel_does_not_discard_successfully_encoded_audio() {
        let mut a = app();
        let d = dir();
        let staging = stage(&d).unwrap();
        let source = staging.join("mix.wav");
        std::fs::write(&source, b"encoded audio").unwrap();
        let q: Start = parse(&request(&a, &d)).unwrap_or_else(|_| panic!("valid"));
        a.control_workflow.operations.push_back(Operation {
            id: 1,
            request: q,
            status: "running",
            cancel_requested: true,
            progress: 0.9,
            files: Vec::new(),
            seconds: None,
            error: None,
            staging: staging.clone(),
            destination: d.clone(),
            root: d.clone(),
        });
        a.control_workflow.active = Some(1);
        assert!(a.workflow_export_finished(Ok((1.0, vec![source]))).is_ok());
        let result = call(&mut a, "export_status", json!({"operation":1}));
        assert_eq!(result["status"], "completed");
        assert_eq!(result["files"], json!([d.join("mix.wav")]));
        assert_eq!(std::fs::read(d.join("mix.wav")).unwrap(), b"encoded audio");
        assert!(!staging.exists());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn cancellation_only_becomes_terminal_after_the_worker_finishes() {
        let mut a = app();
        let d = dir();
        let staging = stage(&d).unwrap();
        let q: Start = parse(&request(&a, &d)).unwrap_or_else(|_| panic!("valid"));
        a.control_workflow.operations.push_back(Operation {
            id: 1,
            request: q,
            status: "running",
            cancel_requested: false,
            progress: 0.3,
            files: Vec::new(),
            seconds: None,
            error: None,
            staging: staging.clone(),
            destination: d.clone(),
            root: d.clone(),
        });
        // A normal GUI completion is not claimed merely because an old record says "running".
        assert!(a.workflow_export_finished(Ok((1.0, Vec::new()))).is_ok());
        assert_eq!(a.control_workflow.operations[0].status, "running");
        a.control_workflow.active = Some(1);
        assert_eq!(call(&mut a, "export_cancel", json!({"operation":1}))["status"], "running");
        assert!(a.workflow_export_finished(Err("EXPORT_CANCELLED".into())).is_err());
        assert_eq!(call(&mut a, "export_status", json!({"operation":1}))["status"], "cancelled");
        assert!(!staging.exists());
        std::fs::remove_dir_all(d).unwrap();
    }
}
