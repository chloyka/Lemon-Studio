// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! Bounded, stopped-only native plugin access. Controller readback is an observation, not audio verification.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use os_host::{ParamInfo, SharedPlugin};
use serde::Deserialize;
use serde_json::{json, Value};

use super::rpc::Fail;
use crate::session::Session;

pub const MAX_LIMIT: usize = 128;
const SCAN_BATCH: usize = 16;
const MAX_PARAMS: usize = 65536;
const MAX_OPERATIONS: usize = 64;

pub fn fail(code: &'static str) -> Fail {
    let number = match code {
        "PLUGIN_BUSY" | "PLUGIN_BUSY_PLAYBACK" | "PLUGIN_OPERATION_PENDING" => -32002,
        "PLUGIN_IDENTITY_MISMATCH" | "PLUGIN_INSTANCE_MISMATCH" | "STATE_IDENTITY_MISMATCH" => -32003,
        "PARAM_INDEX_NOT_CACHED" => -32004,
        "PLUGIN_TARGET_INVALID"
        | "PARAM_REQUEST_INVALID"
        | "PARAM_NOT_AVAILABLE"
        | "PARAM_READ_ONLY"
        | "PARAM_VALUE_INVALID"
        | "STATE_EXTENSION_REQUIRED" => -32602,
        "WRITE_ROOT_REQUIRED" | "WRITE_OUTSIDE_ROOT" => -32001,
        _ => -32000,
    };
    Fail(number, code.into())
}

pub fn new_operation_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u8(1);
    format!("{:016x}", h.finish())
}

#[derive(Debug, Clone)]
pub struct Guard {
    pub operation: String,
    pub history_step: Option<u64>,
    pub replay: bool,
    plugin: Weak<Mutex<dyn os_host::Plugin>>,
}

impl Guard {
    pub fn matches(&self, plugin: &SharedPlugin) -> bool {
        self.plugin.upgrade().is_some_and(|p| Arc::ptr_eq(&p, plugin))
    }
}

#[derive(Debug)]
struct Instance {
    plugin: Weak<Mutex<dyn os_host::Plugin>>,
    token: u64,
    index: ParamIndex,
}

/// Only discovery indices are cached. Names, flags and values are always read from the controller again.
#[derive(Debug, Default)]
struct ParamIndex {
    total: usize,
    by_id: HashMap<u32, usize>,
}

#[derive(Debug)]
struct Operation {
    id: String,
    owner: u32,
    instance: u64,
    uid: String,
    remaining: usize,
    applied: usize,
    error: Option<&'static str>,
}

/// Per-session identities and bounded completion records. No plugin payloads or file paths are stored here.
#[derive(Debug, Default)]
pub struct Access {
    instances: HashMap<u32, Instance>,
    operations: VecDeque<Operation>,
    pub state_guards: HashMap<u64, Guard>,
    pub param_guards: HashMap<usize, Guard>,
}

impl Access {
    fn instance(&mut self, owner: u32, plugin: &SharedPlugin) -> u64 {
        self.instances.retain(|_, i| i.plugin.strong_count() != 0);
        if let Some(i) =
            self.instances.get(&owner).filter(|i| i.plugin.upgrade().is_some_and(|p| Arc::ptr_eq(&p, plugin)))
        {
            return i.token;
        }
        // Tokens must also distinguish a newly launched host from a stale client's previous connection.
        let token = loop {
            let token = u64::from_str_radix(&new_operation_id(), 16).unwrap() & ((1u64 << 53) - 1);
            if token != 0 && self.instances.values().all(|i| i.token != token) {
                break token;
            }
        };
        self.instances.insert(owner, Instance { plugin: Arc::downgrade(plugin), token, index: ParamIndex::default() });
        token
    }

    pub fn reset(&mut self) {
        // Fresh random tokens are assigned after opening another project.
        self.instances.clear();
        self.operations.clear();
        self.state_guards.clear();
        self.param_guards.clear();
    }

    fn available(&self, owner: u32) -> Result<(), Fail> {
        // A queued history replay holds the history cursor: report it as pending, not as a failed edit.
        if self.replay_pending() || self.operations.iter().any(|o| o.owner == owner && o.remaining != 0) {
            return Err(fail("PLUGIN_OPERATION_PENDING"));
        }
        if self.operations.len() >= MAX_OPERATIONS && self.operations.iter().all(|o| o.remaining != 0) {
            return Err(fail("PLUGIN_OPERATION_LIMIT"));
        }
        Ok(())
    }

    fn begin(
        &mut self,
        target: &Target,
        plugin: &SharedPlugin,
        remaining: usize,
        history_step: Option<u64>,
        replay: bool,
    ) -> Guard {
        self.operations.retain(|o| o.owner != target.owner);
        if self.operations.len() >= MAX_OPERATIONS {
            if let Some(i) = self.operations.iter().position(|o| o.remaining == 0) {
                self.operations.remove(i);
            }
        }
        let id = new_operation_id();
        self.operations.push_back(Operation {
            id: id.clone(),
            owner: target.owner,
            instance: target.instance,
            uid: target.uid.clone(),
            remaining,
            applied: 0,
            error: None,
        });
        Guard { operation: id, plugin: Arc::downgrade(plugin), history_step, replay }
    }

    pub fn failed(&self, guard: &Guard) -> bool {
        self.operations.iter().find(|o| o.id == guard.operation).is_none_or(|o| o.error.is_some())
    }

    /// A queued native history replay owns the history cursor until its host tick finishes.
    pub fn replay_pending(&self) -> bool {
        self.state_guards
            .values()
            .chain(self.param_guards.values())
            .any(|g| g.replay && self.operations.iter().any(|o| o.id == g.operation && o.remaining != 0))
    }

    pub fn finish_one(&mut self, guard: &Guard, result: Result<(), &'static str>) {
        if let Some(o) = self.operations.iter_mut().find(|o| o.id == guard.operation) {
            o.remaining = o.remaining.saturating_sub(1);
            match result {
                Ok(()) => o.applied += 1,
                Err(e) => {
                    o.error.get_or_insert(e);
                }
            }
        }
    }

    pub fn invalidate_params(&mut self, owner: u32) {
        if let Some(i) = self.instances.get_mut(&owner) {
            i.index = ParamIndex::default();
        }
    }

    pub fn status(&self, id: &str) -> Result<Value, Fail> {
        let o = self.operations.iter().find(|o| o.id == id).ok_or_else(|| fail("PLUGIN_OPERATION_UNKNOWN"))?;
        Ok(json!({"operation":o.id,"owner":o.owner,"plugin_uid":o.uid,"instance":o.instance,
            "status":if o.remaining != 0 {"queued"} else if o.error.is_some() {"failed"} else {"applied"},
            "error_code":o.error,"applied_count":o.applied,"verification":"host_acceptance_only"}))
    }

    pub fn latest_operation(&self) -> Option<&str> {
        self.operations.back().map(|o| o.id.as_str())
    }
}

#[derive(Debug, Deserialize)]
pub struct TargetRequest {
    pub owner: u32,
    pub plugin_uid: Option<String>,
    pub instance: Option<u64>,
}

pub struct Target {
    pub owner: u32,
    pub uid: String,
    pub instance: u64,
    name: String,
}

pub fn stopped(ses: &Session) -> Result<(), Fail> {
    if ses.transport.playing() || ses.export.is_some() || ses.pattern_render.is_some() || ses.loading.is_some() {
        return Err(fail("PLUGIN_BUSY_PLAYBACK"));
    }
    Ok(())
}

pub fn target(ses: &mut Session, req: &TargetRequest) -> Result<(SharedPlugin, Target), Fail> {
    stopped(ses)?;
    let key = super::command::owner_key(ses, req.owner).ok_or_else(|| fail("PLUGIN_TARGET_INVALID"))?;
    let h = ses.plugins.hosted.get(&key).ok_or_else(|| fail("PLUGIN_TARGET_INVALID"))?;
    // A moved/deleted owner's instance must never be mistaken for the row now occupying its old key.
    if !h.owner.is_none() && h.owner.0 != req.owner && key < crate::plugins::MEMBER_KEY {
        return Err(fail("PLUGIN_INSTANCE_MISMATCH"));
    }
    let plugin = h.plugin.clone();
    let (uid, name) = {
        let p = plugin.try_lock().map_err(|_| fail("PLUGIN_BUSY"))?;
        (p.desc().uid(), p.desc().name.clone())
    };
    let instance = ses.control.plugin_access.instance(req.owner, &plugin);
    if req.plugin_uid.as_ref().is_some_and(|v| v != &uid) {
        return Err(fail("PLUGIN_IDENTITY_MISMATCH"));
    }
    if req.instance.is_some_and(|v| v != instance) {
        return Err(fail("PLUGIN_INSTANCE_MISMATCH"));
    }
    Ok((plugin, Target { owner: req.owner, uid, instance, name }))
}

#[derive(Default, Deserialize)]
pub struct ParamRequest {
    pub ids: Option<Vec<u32>>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub query: Option<String>,
    pub named_only: Option<bool>,
    pub refresh: Option<bool>,
}

impl ParamRequest {
    fn validate(&self) -> Result<(), Fail> {
        if self.limit.is_some_and(|l| l == 0 || l > MAX_LIMIT)
            || self.query.as_ref().is_some_and(|q| q.chars().count() > 200)
        {
            return Err(fail("PARAM_REQUEST_INVALID"));
        }
        if let Some(ids) = &self.ids {
            if ids.is_empty()
                || ids.len() > MAX_LIMIT
                || ids.iter().collect::<HashSet<_>>().len() != ids.len()
                || self.offset.is_some()
                || self.limit.is_some()
                || self.query.is_some()
                || self.named_only.is_some()
                || self.refresh == Some(true)
            {
                return Err(fail("PARAM_REQUEST_INVALID"));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Observed {
    pub info: ParamInfo,
    pub value: Option<f64>,
    text: Option<String>,
}

impl Observed {
    fn json(&self) -> Value {
        let i = &self.info;
        json!({"id":i.id,"name":i.name,"group":i.group,"unit":i.unit,"value":self.value,"text":self.text,
            "min":i.min,"max":i.max,"default":i.default,"steps":i.steps,"list":i.enumerated,
            "automatable":i.automatable,"read_only":i.read_only})
    }
}

/// Each lock covers at most SCAN_BATCH metadata queries, and only matching parameters have their values read.
/// Paged requests inspect exactly their raw index page; filtering never secretly scans the remaining plugin.
fn read_params(
    plugin: &SharedPlugin,
    req: &ParamRequest,
    cache: &mut ParamIndex,
) -> Result<(Vec<Observed>, usize, Option<usize>), Fail> {
    req.validate()?;
    let total = plugin.try_lock().map_err(|_| fail("PLUGIN_BUSY"))?.param_count() as usize;
    if total > MAX_PARAMS {
        return Err(fail("PARAM_COUNT_LIMIT"));
    }
    if cache.total != total || req.refresh == Some(true) {
        *cache = ParamIndex { total, ..Default::default() };
    }
    let paged = req.offset.is_some() || req.limit.is_some() || req.query.is_some() || req.named_only.is_some();
    let start = req.offset.unwrap_or(0).min(total);
    let end = if paged { start.saturating_add(req.limit.unwrap_or(MAX_LIMIT)).min(total) } else { total };
    let query = req.query.as_ref().map(|s| s.to_lowercase());
    let mut found = HashSet::new();
    let mut out = Vec::new();
    let discovered =
        req.ids.as_ref().and_then(|ids| ids.iter().map(|id| cache.by_id.get(id).copied()).collect::<Option<Vec<_>>>());
    if req.ids.is_some() && discovered.is_none() {
        return Err(fail("PARAM_INDEX_NOT_CACHED"));
    }
    let direct = discovered.is_some();
    let positions = discovered.unwrap_or_else(|| (start..end).collect());
    for batch in positions.chunks(SCAN_BATCH) {
        let p = plugin.try_lock().map_err(|_| fail("PLUGIN_BUSY"))?;
        for &index in batch {
            let Some(info) = p.param_info(index) else {
                if direct {
                    *cache = ParamIndex::default();
                    return Err(fail("PARAM_INDEX_NOT_CACHED"));
                }
                continue;
            };
            if direct && cache.by_id.get(&info.id) != Some(&index) {
                *cache = ParamIndex::default();
                return Err(fail("PARAM_INDEX_NOT_CACHED"));
            }
            cache.by_id.insert(info.id, index);
            if info.hidden
                || req.ids.as_ref().is_some_and(|ids| !ids.contains(&info.id))
                || (req.named_only == Some(true) && info.name.trim().is_empty())
                || query
                    .as_ref()
                    .is_some_and(|q| !info.name.to_lowercase().contains(q) && !info.group.to_lowercase().contains(q))
            {
                continue;
            }
            if !found.insert(info.id) {
                return Err(fail("PARAM_METADATA_INVALID"));
            }
            let value = p.param_value(info.id).filter(|v| v.is_finite());
            let text = value.and_then(|v| p.param_text(info.id, v));
            out.push(Observed { info, value, text });
        }
        drop(p);
        if req.ids.as_ref().is_some_and(|ids| ids.len() == found.len()) {
            break;
        }
    }
    if let Some(ids) = &req.ids {
        if ids.len() != found.len() {
            return Err(fail("PARAM_NOT_AVAILABLE"));
        }
        out.sort_by_key(|p| ids.iter().position(|id| *id == p.info.id).unwrap());
    }
    Ok((out, total, (paged && end < total).then_some(end)))
}

pub fn params(ses: &mut Session, value: &Value) -> Result<Value, Fail> {
    let req: ParamRequest = serde_json::from_value(value.clone()).map_err(|_| fail("PARAM_REQUEST_INVALID"))?;
    req.validate()?;
    let t: TargetRequest = serde_json::from_value(value.clone()).map_err(|_| fail("PLUGIN_TARGET_INVALID"))?;
    let (plugin, target) = target(ses, &t)?;
    let cache = &mut ses.control.plugin_access.instances.get_mut(&t.owner).unwrap().index;
    let (observed, total, next) = read_params(&plugin, &req, cache)?;
    for p in &observed {
        if let Some(v) = p.value {
            ses.control.saw_param(t.owner, p.info.id, v);
        }
    }
    Ok(json!({"owner":target.owner,"plugin":target.name,"plugin_uid":target.uid,"instance":target.instance,
        "params":observed.iter().map(Observed::json).collect::<Vec<_>>(),"total":total,
        "offset":req.offset.unwrap_or(0).min(total),
        "next_offset":next,"value_source":"controller","metadata_cached":false}))
}

pub fn capabilities(ses: &mut Session, value: &Value) -> Result<Value, Fail> {
    let req = serde_json::from_value(value.clone()).map_err(|_| fail("PLUGIN_TARGET_INVALID"))?;
    let (plugin, t) = target(ses, &req)?;
    let count = plugin.try_lock().map_err(|_| fail("PLUGIN_BUSY"))?.param_count();
    Ok(json!({"owner":t.owner,"plugin":t.name,"plugin_uid":t.uid,"instance":t.instance,"parameter_count":count,
        "params_max_limit":MAX_LIMIT,"state_format":"lemonstate","state_max_bytes":super::state_file::MAX_BYTES,
        "stopped_only":true,"lua_bridge":false,"value_source":"controller",
        "state_write_enabled":ses.control.write_root.is_some()}))
}

#[derive(Deserialize)]
struct Change {
    id: u32,
    value: f64,
}

pub fn set_params(ses: &mut Session, by: &super::By, value: &Value) -> Result<Value, Fail> {
    let req: TargetRequest = serde_json::from_value(value.clone()).map_err(|_| fail("PLUGIN_TARGET_INVALID"))?;
    if req.plugin_uid.is_none() || req.instance.is_none() {
        return Err(fail("PARAM_REQUEST_INVALID"));
    }
    let changes: Vec<Change> = serde_json::from_value(value.get("changes").cloned().unwrap_or(Value::Null))
        .map_err(|_| fail("PARAM_REQUEST_INVALID"))?;
    let ids = changes.iter().map(|c| c.id).collect::<Vec<_>>();
    let selection = ParamRequest { ids: Some(ids), ..Default::default() };
    selection.validate()?;
    if changes.iter().any(|c| !c.value.is_finite() || !(0.0..=1.0).contains(&c.value)) {
        return Err(fail("PARAM_VALUE_INVALID"));
    }
    let (plugin, t) = target(ses, &req)?;
    ses.control.plugin_access.available(t.owner)?;
    let cache = &mut ses.control.plugin_access.instances.get_mut(&t.owner).unwrap().index;
    let (observed, _, _) = read_params(&plugin, &selection, cache)?;
    let mut commands = Vec::new();
    for (change, before) in changes.iter().zip(&observed) {
        if before.info.read_only {
            return Err(fail("PARAM_READ_ONLY"));
        }
        let from = before.value.ok_or_else(|| fail("PARAM_NOT_AVAILABLE"))?;
        ses.control.saw_param(t.owner, change.id, from);
        commands.push(super::Command::SetParam {
            owner: t.owner,
            param: change.id,
            value: change.value,
            from: Some(from),
        });
    }
    let base = ses.control.params.len();
    super::apply_in(ses, by, Some("Set plugin parameters"), commands).map_err(|_| fail("PLUGIN_EDIT_FAILED"))?;
    let history_step = crate::history::guard_newest_plugin_step(ses, t.owner, &t.uid);
    let guard = ses.control.plugin_access.begin(&t, &plugin, changes.len(), history_step, false);
    for index in base..ses.control.params.len() {
        ses.control.plugin_access.param_guards.insert(index, guard.clone());
    }
    Ok(json!({"status":"queued","operation":guard.operation,"owner":t.owner,"plugin_uid":t.uid,"instance":t.instance,
        "requested":changes.iter().map(|c|json!({"id":c.id,"value":c.value})).collect::<Vec<_>>(),
        "verification":"pending_controller_readback"}))
}

pub fn save_state(ses: &mut Session, value: &Value) -> Result<Value, Fail> {
    let req = serde_json::from_value(value.clone()).map_err(|_| fail("PLUGIN_TARGET_INVALID"))?;
    let path = value.get("path").and_then(Value::as_str).ok_or_else(|| fail("WRITE_PATH_INVALID"))?;
    let overwrite = match value.get("overwrite") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| fail("PARAM_REQUEST_INVALID"))?,
    };
    let path =
        super::file_access::resolve_write(std::path::Path::new(path), ses.control.write_root.as_deref(), overwrite)
            .map_err(fail)?;
    super::state_file::check_extension(&path).map_err(fail)?;
    let (plugin, t) = target(ses, &req)?;
    ses.control.plugin_access.available(t.owner)?;
    let state =
        plugin.try_lock().map_err(|_| fail("PLUGIN_BUSY"))?.save_state().ok_or_else(|| fail("STATE_CAPTURE_FAILED"))?;
    super::state_file::write(&path, &t.uid, &state, overwrite).map_err(fail)?;
    Ok(json!({"owner":t.owner,"plugin_uid":t.uid,"instance":t.instance,"saved":path,"bytes":state.len()}))
}

pub fn load_state(ses: &mut Session, by: &super::By, value: &Value) -> Result<Value, Fail> {
    let req: TargetRequest = serde_json::from_value(value.clone()).map_err(|_| fail("PLUGIN_TARGET_INVALID"))?;
    if req.plugin_uid.is_none() || req.instance.is_none() {
        return Err(fail("PARAM_REQUEST_INVALID"));
    }
    let path = value.get("path").and_then(Value::as_str).ok_or_else(|| fail("STATE_READ_FAILED"))?;
    let (plugin, t) = target(ses, &req)?;
    ses.control.plugin_access.available(t.owner)?;
    let state = super::state_file::read(std::path::Path::new(path), &t.uid).map_err(fail)?;
    let bytes = state.len();
    super::apply_in(ses, by, Some("Load plugin state"), vec![super::Command::SetPluginState { owner: t.owner, state }])
        .map_err(|_| fail("PLUGIN_EDIT_FAILED"))?;
    let fill = ses.control.states.last().ok_or_else(|| fail("PLUGIN_EDIT_FAILED"))?.2;
    let history_step = crate::history::guard_newest_plugin_step(ses, t.owner, &t.uid);
    let guard = ses.control.plugin_access.begin(&t, &plugin, 1, history_step, false);
    ses.control.plugin_access.state_guards.insert(fill, guard.clone());
    Ok(json!({"status":"queued","operation":guard.operation,"owner":t.owner,
            "plugin_uid":t.uid,"instance":t.instance,"bytes":bytes}))
}

/// Capture rollback state before changing a plugin. A rejecting plugin may already have changed internally.
#[derive(Debug, PartialEq)]
pub struct RestoreError {
    pub code: &'static str,
    pub before: Option<Vec<u8>>,
}

pub fn restore_state(plugin: &mut dyn os_host::Plugin, state: &[u8]) -> Result<Vec<u8>, RestoreError> {
    let before = plugin
        .save_state()
        .filter(|s| !s.is_empty() && s.len() <= super::state_file::MAX_BYTES)
        .ok_or(RestoreError { code: "STATE_CAPTURE_FAILED", before: None })?;
    if !plugin.load_state(state) {
        let code = if plugin.load_state(&before) { "STATE_REJECTED" } else { "STATE_RESTORE_FAILED" };
        return Err(RestoreError { code, before: Some(before) });
    }
    Ok(before)
}

pub fn prepare_history(ses: &mut Session, owner: u32, uid: String) -> Result<(SharedPlugin, Target), Fail> {
    let result = target(ses, &TargetRequest { owner, plugin_uid: Some(uid), instance: None })?;
    ses.control.plugin_access.available(owner)?;
    Ok(result)
}

pub fn guard_history_queues(
    ses: &mut Session,
    plugin: &SharedPlugin,
    target: &Target,
    step: u64,
    start: (usize, usize),
) {
    let remaining = ses.control.params.len() - start.0 + ses.control.states.len() - start.1;
    if remaining == 0 {
        return;
    }
    let guard = ses.control.plugin_access.begin(target, plugin, remaining, Some(step), true);
    for index in start.0..ses.control.params.len() {
        ses.control.plugin_access.param_guards.insert(index, guard.clone());
    }
    for (_, _, fill) in &ses.control.states[start.1..] {
        ses.control.plugin_access.state_guards.insert(*fill, guard.clone());
    }
}

#[cfg(test)]
#[path = "plugin_access_tests.rs"]
mod tests;
