// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Calls {
    info: AtomicUsize,
    value: AtomicUsize,
    set: AtomicUsize,
    load: AtomicUsize,
}

struct TestPlugin {
    desc: os_host::Descriptor,
    calls: Arc<Calls>,
    values: HashMap<u32, f64>,
    state: Vec<u8>,
    reject_restore: bool,
    id_shift: u32,
}

impl os_engine::Instrument for TestPlugin {
    fn note_on(&mut self, _: u32, _: u8, _: f32) {}
    fn note_off(&mut self, _: u32, _: u8) {}
    fn process(&mut self, _: u32, l: &mut [f32], r: &mut [f32]) {
        l.fill(0.0);
        r.fill(0.0);
    }
}
impl os_engine::HostedEffect for TestPlugin {
    fn process_fx(&mut self, _: u32, _: &mut [f32], _: &mut [f32]) {}
}
impl os_host::Plugin for TestPlugin {
    fn desc(&self) -> &os_host::Descriptor {
        &self.desc
    }
    fn activate(&mut self, _: u32) -> bool {
        true
    }
    fn idle(&mut self) {}
    fn has_editor(&self) -> bool {
        false
    }
    fn editor_open(&self) -> bool {
        false
    }
    fn open_editor(&mut self, _: *mut std::ffi::c_void, _: f32) -> Result<(u32, u32), String> {
        Err("TEST_NO_EDITOR".into())
    }
    fn editor_size(&self) -> Option<(u32, u32)> {
        None
    }
    fn close_editor(&mut self) {}
    fn save_state(&self) -> Option<Vec<u8>> {
        Some(self.state.clone())
    }
    fn load_state(&mut self, state: &[u8]) -> bool {
        self.calls.load.fetch_add(1, Ordering::Relaxed);
        if state == b"reject" || (self.reject_restore && state == b"before") {
            self.state = b"partial".to_vec();
            return false;
        }
        self.state = state.to_vec();
        true
    }
    fn param_count(&self) -> usize {
        4145
    }
    fn param_info(&self, index: usize) -> Option<ParamInfo> {
        self.calls.info.fetch_add(1, Ordering::Relaxed);
        (index < 4145).then(|| ParamInfo {
            id: 1000 + index as u32 + self.id_shift,
            name: format!("Parameter {index}"),
            group: "Test".into(),
            unit: String::new(),
            min: 0.0,
            max: 1.0,
            default: 0.0,
            steps: 0,
            automatable: true,
            read_only: index == 9,
            hidden: index == 7,
            bypass: false,
            enumerated: false,
        })
    }
    fn param_value(&self, id: u32) -> Option<f64> {
        self.calls.value.fetch_add(1, Ordering::Relaxed);
        (1000..5145).contains(&id).then(|| self.values.get(&id).copied().unwrap_or(0.25))
    }
    fn param_text(&self, _: u32, value: f64) -> Option<String> {
        Some(format!("{value}"))
    }
    fn set_param(&mut self, id: u32, value: f64) -> bool {
        self.calls.set.fetch_add(1, Ordering::Relaxed);
        if id == 1010 {
            return false;
        }
        self.values.insert(id, value);
        true
    }
}

fn plugin() -> (SharedPlugin, Arc<Mutex<TestPlugin>>, Arc<Calls>) {
    let calls = Arc::new(Calls::default());
    let plugin = Arc::new(Mutex::new(TestPlugin {
        desc: os_host::Descriptor {
            format: os_host::Format::Vst3,
            id: "0123456789ABCDEF0123456789ABCDEF".into(),
            name: "Synthetic canary-secret plugin".into(),
            vendor: String::new(),
            version: String::new(),
            features: vec![],
            kind: os_host::Kind::Instrument,
            path: Default::default(),
        },
        calls: calls.clone(),
        values: HashMap::new(),
        state: b"before".to_vec(),
        reject_restore: false,
        id_shift: 0,
    }));
    (plugin.clone(), plugin, calls)
}

fn session() -> (Session, u32, Arc<Mutex<TestPlugin>>, Arc<Calls>) {
    let st = crate::settings_file::SettingsStore::memory();
    let mut ses = Session::new(crate::projects::default_project(&st), crate::transport::Transport::new(None), st);
    ses.control.settle(ses.project.get_mut());
    let owner = ses.project.channels[0].id.0;
    let (shared, plugin, calls) = plugin();
    let mut hosted = crate::plugins::Hosted::new(shared);
    hosted.owner = os_model::Id(owner);
    ses.plugins.hosted.insert(0, hosted);
    (ses, owner, plugin, calls)
}

fn discover(ses: &mut Session, owner: u32) -> Value {
    params(ses, &json!({"owner":owner,"offset":0,"limit":16})).unwrap();
    capabilities(ses, &json!({"owner":owner})).unwrap()
}

#[test]
fn raw_index_page_has_bounded_metadata_and_values_work() {
    let (p, _, calls) = plugin();
    let mut cache = ParamIndex::default();
    let (result, total, next) =
        read_params(&p, &ParamRequest { offset: Some(2000), limit: Some(128), ..Default::default() }, &mut cache)
            .unwrap();
    assert_eq!((result.len(), total, next), (128, 4145, Some(2128)));
    assert_eq!(calls.info.load(Ordering::Relaxed), 128);
    assert_eq!(calls.value.load(Ordering::Relaxed), 128);
    let filtered =
        ParamRequest { offset: Some(2000), limit: Some(10), query: Some("no-match".into()), ..Default::default() };
    assert!(read_params(&p, &filtered, &mut cache).unwrap().0.is_empty());
    assert_eq!(calls.info.load(Ordering::Relaxed), 138);
    assert_eq!(calls.value.load(Ordering::Relaxed), 128);
    for limit in [0, 129] {
        assert_eq!(
            read_params(&p, &ParamRequest { limit: Some(limit), ..Default::default() }, &mut cache).unwrap_err().1,
            "PARAM_REQUEST_INVALID"
        );
    }
}

#[test]
fn query_limit_counts_unicode_characters_like_the_tool_schema() {
    assert!(ParamRequest { query: Some("я".repeat(200)), ..Default::default() }.validate().is_ok());
    assert!(ParamRequest { query: Some("🎵".repeat(200)), ..Default::default() }.validate().is_ok());
    assert_eq!(
        ParamRequest { query: Some("я".repeat(201)), ..Default::default() }.validate().unwrap_err().1,
        "PARAM_REQUEST_INVALID"
    );
}

#[test]
fn discovered_ids_read_only_requested_metadata_and_preserve_order() {
    let (p, _, calls) = plugin();
    let mut cache = ParamIndex::default();
    read_params(&p, &ParamRequest { offset: Some(3000), limit: Some(32), ..Default::default() }, &mut cache).unwrap();
    calls.info.store(0, Ordering::Relaxed);
    calls.value.store(0, Ordering::Relaxed);
    let (rows, _, _) =
        read_params(&p, &ParamRequest { ids: Some(vec![4012, 4001]), ..Default::default() }, &mut cache).unwrap();
    assert_eq!(rows.iter().map(|r| r.info.id).collect::<Vec<_>>(), vec![4012, 4001]);
    assert_eq!(calls.info.load(Ordering::Relaxed), 2);
    assert_eq!(calls.value.load(Ordering::Relaxed), 2);
}

#[test]
fn exact_ids_never_fall_back_to_unbounded_discovery() {
    let (shared, p, calls) = plugin();
    let mut cache = ParamIndex::default();
    let req = ParamRequest { ids: Some(vec![1001]), ..Default::default() };
    assert_eq!(read_params(&shared, &req, &mut cache).unwrap_err().1, "PARAM_INDEX_NOT_CACHED");
    assert_eq!(calls.info.load(Ordering::Relaxed), 0);
    read_params(&shared, &ParamRequest { offset: Some(0), limit: Some(16), ..Default::default() }, &mut cache).unwrap();
    calls.info.store(0, Ordering::Relaxed);
    p.lock().unwrap().id_shift = 1;
    assert_eq!(read_params(&shared, &req, &mut cache).unwrap_err().1, "PARAM_INDEX_NOT_CACHED");
    assert_eq!(calls.info.load(Ordering::Relaxed), 1);
    assert!(cache.by_id.is_empty());
    assert_eq!(read_params(&shared, &req, &mut cache).unwrap_err().1, "PARAM_INDEX_NOT_CACHED");
    assert_eq!(calls.info.load(Ordering::Relaxed), 1);
}

#[test]
fn invalid_hidden_and_duplicate_ids_fail_without_partial_results() {
    let (p, _, calls) = plugin();
    let mut cache = ParamIndex::default();
    assert_eq!(
        read_params(&p, &ParamRequest { ids: Some(vec![1001, 1001]), ..Default::default() }, &mut cache).unwrap_err().1,
        "PARAM_REQUEST_INVALID"
    );
    assert_eq!(calls.info.load(Ordering::Relaxed), 0);
    for ids in [vec![1007], vec![999], vec![1001, 999]] {
        assert_eq!(
            read_params(&p, &ParamRequest { ids: Some(ids), ..Default::default() }, &mut cache).unwrap_err().1,
            "PARAM_INDEX_NOT_CACHED"
        );
    }
    assert_eq!(calls.info.load(Ordering::Relaxed), 0);
    read_params(&p, &ParamRequest { offset: Some(0), limit: Some(16), ..Default::default() }, &mut cache).unwrap();
    assert_eq!(
        read_params(&p, &ParamRequest { ids: Some(vec![1007]), ..Default::default() }, &mut cache).unwrap_err().1,
        "PARAM_NOT_AVAILABLE"
    );
}

#[test]
fn playback_export_and_locked_plugin_fail_before_metadata_scan() {
    let (mut ses, owner, p, calls) = session();
    let _lock = p.lock().unwrap();
    assert_eq!(params(&mut ses, &json!({"owner":owner,"limit":1})).unwrap_err().1, "PLUGIN_BUSY");
    ses.export = Some(("never-collected-canary".into(), 0.0));
    assert_eq!(params(&mut ses, &json!({"owner":owner})).unwrap_err().1, "PLUGIN_BUSY_PLAYBACK");
    ses.export = None;
    ses.transport.pretend_playing();
    assert_eq!(params(&mut ses, &json!({"owner":owner,"ids":[1001]})).unwrap_err().1, "PLUGIN_BUSY_PLAYBACK");
    assert_eq!(calls.info.load(Ordering::Relaxed), 0);
}

#[test]
fn setter_validates_whole_request_and_identity_before_queueing() {
    let (mut ses, owner, _, calls) = session();
    let cap = discover(&mut ses, owner);
    let by = super::super::By::User;
    let request = |changes: Value| {
        json!({"owner":owner,"plugin_uid":cap["plugin_uid"],
        "instance":cap["instance"],"changes":changes})
    };
    assert_eq!(
        set_params(&mut ses, &by, &request(json!([{"id":1001,"value":0.5},{"id":1009,"value":0.5}]))).unwrap_err().1,
        "PARAM_READ_ONLY"
    );
    assert!(ses.control.params.is_empty());
    assert_eq!(calls.set.load(Ordering::Relaxed), 0);
    assert_eq!(
        set_params(&mut ses, &by, &request(json!([{"id":1001,"value":1.1}]))).unwrap_err().1,
        "PARAM_VALUE_INVALID"
    );
    let mut wrong = request(json!([{"id":1001,"value":0.5}]));
    wrong["instance"] = json!(99999);
    assert_eq!(set_params(&mut ses, &by, &wrong).unwrap_err().1, "PLUGIN_INSTANCE_MISMATCH");
}

#[test]
fn queued_parameter_changes_reject_replaced_instances_and_report_partial_failure() {
    let (mut ses, owner, _, _) = session();
    let cap = discover(&mut ses, owner);
    let req = json!({"owner":owner,"plugin_uid":cap["plugin_uid"],
        "instance":cap["instance"],"changes":[{"id":1001,"value":0.5}]});
    let out = set_params(&mut ses, &super::super::By::User, &req).unwrap();
    let (replacement, _, calls) = plugin();
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = replacement;
    super::super::host::host_commands(&mut ses);
    let status = ses.control.plugin_access.status(out["operation"].as_str().unwrap()).unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["error_code"], "PLUGIN_INSTANCE_MISMATCH");
    assert_eq!(calls.set.load(Ordering::Relaxed), 0);
    let cap = discover(&mut ses, owner);
    let out = set_params(
        &mut ses,
        &super::super::By::User,
        &json!({"owner":owner,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"],
        "changes":[{"id":1001,"value":0.5},{"id":1010,"value":0.8},{"id":1011,"value":0.6}]}),
    )
    .unwrap();
    super::super::host::host_commands(&mut ses);
    let status = ses.control.plugin_access.status(out["operation"].as_str().unwrap()).unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["error_code"], "PARAM_REJECTED");
    assert_eq!(status["applied_count"], 1);
    assert_eq!(calls.set.load(Ordering::Relaxed), 2);
    assert_eq!(ses.control.param_value(owner, 1010), None);
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert!(crate::history::redo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    // Only the accepted first parameter is replayed in each direction.
    assert_eq!(calls.set.load(Ordering::Relaxed), 4);
}

#[test]
fn state_rejection_restores_previous_state_and_reports_restore_failure() {
    let (_, p, _) = plugin();
    let mut p = p.lock().unwrap();
    assert_eq!(restore_state(&mut *p, b"reject").unwrap_err().code, "STATE_REJECTED");
    assert_eq!(p.state, b"before");
    p.reject_restore = true;
    assert_eq!(restore_state(&mut *p, b"reject").unwrap_err().code, "STATE_RESTORE_FAILED");
}

#[test]
fn complete_state_load_reports_completion_and_preserves_undo_redo() {
    let (mut ses, owner, p, _) = session();
    let cap = discover(&mut ses, owner);
    let dir = std::env::temp_dir().join(format!("lemon-state-undo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("preset.lemonstate");
    super::super::state_file::write(&path, cap["plugin_uid"].as_str().unwrap(), b"after", false).unwrap();
    let out = load_state(
        &mut ses,
        &super::super::By::User,
        &json!({"owner":owner,"path":path,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"]}),
    )
    .unwrap();
    let id = out["operation"].as_str().unwrap();
    assert_eq!(ses.control.plugin_access.status(id).unwrap()["status"], "queued");
    super::super::host::host_commands(&mut ses);
    assert_eq!(ses.control.plugin_access.status(id).unwrap()["status"], "applied");
    assert_eq!(p.lock().unwrap().state, b"after");
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"before");
    assert!(crate::history::redo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"after");
    let done = ses.history.done;
    let (other, other_p, other_calls) = plugin();
    other_p.lock().unwrap().desc.id = "OTHER_CLASS".into();
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = other;
    assert!(crate::history::undo_in(&mut ses).is_none());
    assert_eq!(ses.history.done, done);
    super::super::host::host_commands(&mut ses);
    assert_eq!(other_calls.load.load(Ordering::Relaxed), 0);
    let (same, same_p, _) = plugin();
    same_p.lock().unwrap().state = b"after".to_vec();
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = same;
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(same_p.lock().unwrap().state, b"before");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parameter_steps_before_a_state_load_stay_undoable() {
    let (mut ses, owner, p, _) = session();
    let cap = discover(&mut ses, owner);
    let by = super::super::By::User;
    let guards = json!({"owner":owner,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"]});
    let mut edit = guards.clone();
    edit["changes"] = json!([{"id":1001,"value":0.75}]);
    set_params(&mut ses, &by, &edit).unwrap();
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().values[&1001], 0.75);

    let dir = std::env::temp_dir().join(format!("lemon-state-param-undo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("preset.lemonstate");
    super::super::state_file::write(&path, cap["plugin_uid"].as_str().unwrap(), b"after", false).unwrap();
    let mut load = guards.clone();
    load["path"] = json!(path);
    load_state(&mut ses, &by, &load).unwrap();
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"after");

    // Undo the state load, then the parameter edit before it: the owner's known values were forgotten by the load.
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"before");
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().values[&1001], 0.25);
    assert!(crate::history::redo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().values[&1001], 0.75);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_state_replay_restores_history_and_allows_retry() {
    use super::super::rpc::{Asks, Client, rpc_in};
    let (mut ses, owner, p, _) = session();
    let cap = discover(&mut ses, owner);
    let dir = std::env::temp_dir().join(format!("lemon-state-replay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("preset.lemonstate");
    super::super::state_file::write(&path, cap["plugin_uid"].as_str().unwrap(), b"after", false).unwrap();
    load_state(
        &mut ses,
        &super::super::By::User,
        &json!({"owner":owner,"path":path,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"]}),
    )
    .unwrap();
    super::super::host::host_commands(&mut ses);
    let done = ses.history.done;

    let mut client = Client { name: "Test".into(), level: super::super::Level::Edit, saves: false, token: None };
    let queued = rpc_in(&mut ses, &mut client, "undo", &json!({}), 0, &mut Asks::default()).unwrap();
    let operation = queued["operation"].as_str().unwrap();
    assert_eq!(queued["status"], "queued");
    assert!(ses.control.plugin_access.replay_pending());
    assert!(crate::history::undo_in(&mut ses).is_none());
    assert_eq!(
        super::super::apply_in(&mut ses, &super::super::By::User, None, Vec::new()).unwrap_err(),
        "PLUGIN_OPERATION_PENDING"
    );
    let lock = p.lock().unwrap();
    super::super::host::host_commands(&mut ses);
    assert_eq!(ses.history.done, done);
    assert!(!ses.control.plugin_access.replay_pending());
    let failed = ses.control.plugin_access.status(operation).unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error_code"], "PLUGIN_BUSY");
    assert_eq!(lock.state, b"after");
    drop(lock);

    p.lock().unwrap().reject_restore = true;
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(ses.history.done, done);
    assert_eq!(p.lock().unwrap().state, b"after");
    assert!(!ses.control.plugin_access.replay_pending());
    p.lock().unwrap().reject_restore = false;

    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"before");
    assert!(crate::history::redo_in(&mut ses).is_some());
    ses.export = Some((String::new(), 0.0));
    super::super::host::host_commands(&mut ses);
    assert_eq!(ses.history.done, done - 1);
    assert_eq!(p.lock().unwrap().state, b"before");
    assert!(!ses.control.plugin_access.replay_pending());
    ses.export = None;
    assert!(crate::history::redo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"after");
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"before");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exact_parameter_ids_cannot_invalidate_their_discovery_index() {
    let (p, _, calls) = plugin();
    let mut cache = ParamIndex::default();
    let result =
        read_params(&p, &ParamRequest { ids: Some(vec![1001]), refresh: Some(true), ..Default::default() }, &mut cache);
    assert_eq!(result.unwrap_err().1, "PARAM_REQUEST_INVALID");
    assert_eq!(calls.info.load(Ordering::Relaxed), 0);
}

#[test]
fn state_save_requires_edit_and_explicit_write_scope() {
    let (mut ses, owner, _, _) = session();
    let path = std::env::temp_dir().join("canary-secret.lemonstate");
    assert_eq!(save_state(&mut ses, &json!({"owner":owner,"path":path})).unwrap_err().1, "WRITE_ROOT_REQUIRED");
    let mut client =
        super::super::rpc::Client { name: "test".into(), level: super::super::Level::Read, saves: true, token: None };
    assert_eq!(
        super::super::rpc::rpc_in(
            &mut ses,
            &mut client,
            "plugin_state_save",
            &json!({"owner":owner,"path":path}),
            0,
            &mut Default::default()
        )
        .unwrap_err()
        .0,
        -32001
    );
    assert!(!path.exists());
}

#[test]
fn queued_state_is_never_loaded_into_a_replacement_and_rejection_is_observable() {
    let (mut ses, owner, _, _) = session();
    let cap = discover(&mut ses, owner);
    let dir = std::env::temp_dir().join(format!("lemon-state-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("preset.lemonstate");
    super::super::state_file::write(&path, cap["plugin_uid"].as_str().unwrap(), b"reject", false).unwrap();
    let req = json!({"owner":owner,"path":path,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"]});
    let out = load_state(&mut ses, &super::super::By::User, &req).unwrap();
    let (replacement, p, calls) = plugin();
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = replacement;
    super::super::host::host_commands(&mut ses);
    let status = ses.control.plugin_access.status(out["operation"].as_str().unwrap()).unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["error_code"], "PLUGIN_INSTANCE_MISMATCH");
    assert_eq!(calls.load.load(Ordering::Relaxed), 0);
    let cap = discover(&mut ses, owner);
    let out = load_state(
        &mut ses,
        &super::super::By::User,
        &json!({"owner":owner,"path":path,"plugin_uid":cap["plugin_uid"],"instance":cap["instance"]}),
    )
    .unwrap();
    super::super::host::host_commands(&mut ses);
    let status = ses.control.plugin_access.status(out["operation"].as_str().unwrap()).unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["error_code"], "STATE_REJECTED");
    assert_eq!(p.lock().unwrap().state, b"before");
    assert!(!status.to_string().contains("canary-secret"));
    assert!(crate::history::undo_in(&mut ses).is_none());
    assert!(crate::history::redo_in(&mut ses).is_none());
    super::super::host::host_commands(&mut ses);
    assert_eq!(p.lock().unwrap().state, b"before");
    assert_eq!(calls.load.load(Ordering::Relaxed), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guarded_history_rejects_other_classes_but_accepts_a_recreated_same_class() {
    let (mut ses, owner, _, _) = session();
    let cap = discover(&mut ses, owner);
    set_params(
        &mut ses,
        &super::super::By::User,
        &json!({"owner":owner,"plugin_uid":cap["plugin_uid"],
        "instance":cap["instance"],"changes":[{"id":1001,"value":0.5}]}),
    )
    .unwrap();
    super::super::host::host_commands(&mut ses);
    let done = ses.history.done;
    let (other, other_p, other_calls) = plugin();
    other_p.lock().unwrap().desc.id = "DIFFERENT_CLASS".into();
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = other;
    assert!(crate::history::undo_in(&mut ses).is_none());
    assert_eq!(ses.history.done, done);
    super::super::host::host_commands(&mut ses);
    assert_eq!(other_calls.set.load(Ordering::Relaxed), 0);
    let (same, same_p, same_calls) = plugin();
    same_p.lock().unwrap().values.insert(1001, 0.5);
    ses.plugins.hosted.get_mut(&0).unwrap().plugin = same;
    assert!(crate::history::undo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(same_p.lock().unwrap().values[&1001], 0.25);
    assert!(crate::history::redo_in(&mut ses).is_some());
    super::super::host::host_commands(&mut ses);
    assert_eq!(same_p.lock().unwrap().values[&1001], 0.5);
    assert_eq!(same_calls.set.load(Ordering::Relaxed), 2);
}

#[test]
fn operation_records_are_bounded_and_reset_does_not_reuse_instance_tokens() {
    let (p, _, _) = plugin();
    let mut access = Access::default();
    let first = access.instance(1, &p);
    for owner in 1..=100 {
        access.available(owner).unwrap();
        let target =
            Target { owner, uid: "vst3:test".into(), instance: access.instance(owner, &p), name: String::new() };
        let guard = access.begin(&target, &p, 1, None, false);
        access.finish_one(&guard, Ok(()));
    }
    assert_eq!(access.operations.len(), MAX_OPERATIONS);
    access.reset();
    assert_ne!(access.instance(1, &p), first);
    let restarted = Access::default().instance(1, &p);
    assert_ne!(restarted, first);
    assert!((1..(1u64 << 53)).contains(&restarted));
    assert!(access.operations.is_empty());
}
