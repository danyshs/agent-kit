//! Unit and integration tests for Session Control.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::params;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::adapter::{ConversationBackend, ConversationSummary};
use crate::audit::{
    AuditResult, ChatAuditInput, DeepAuditRequest, TranscriptDigest, build_deep_audit_prompt,
    parse_deep_audit_response, run_deep_flash_audit, run_deterministic_audit,
};
use crate::coordinator::Coordinator;
use crate::hook::{handle_preinv, handle_pretool, inspect_command_text};
use crate::ipc::{IpcServer, ipc_call};
use crate::mcp::{DASHBOARD_URI, handle_mcp_request};
use crate::model::{AuditVerdict, CtlError, CtlResult, PixelSnapshot, SCHEMA_VERSION};
use crate::pixel_meta::{PixelMeta, android_uses_pixel, write_pixel_meta};
use crate::probe::{DeviceProber, parse_temp_c, resolve_apk_label_default};
use crate::schema::{open_state_db, validate_rule_payload};

struct FakeAdapter {
    brain_dir: PathBuf,
    convs: Mutex<HashMap<String, ConversationSummary>>,
    running_children: Mutex<HashMap<String, usize>>,
    wakes: Mutex<Vec<(String, String, String)>>,
    deleted: Mutex<Vec<String>>,
    transcript_lines: Mutex<HashMap<String, usize>>,
    user_input_ms: Mutex<HashMap<String, i64>>,
    create_reply: Mutex<Option<String>>,
}

impl FakeAdapter {
    fn new(brain_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            brain_dir,
            convs: Mutex::new(HashMap::new()),
            running_children: Mutex::new(HashMap::new()),
            wakes: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
            transcript_lines: Mutex::new(HashMap::new()),
            user_input_ms: Mutex::new(HashMap::new()),
            create_reply: Mutex::new(None),
        })
    }

    fn set_running_children(&self, parent_id: &str, count: usize) {
        if let Ok(mut map) = self.running_children.lock() {
            map.insert(parent_id.to_owned(), count);
        }
    }

    fn seed_chat(&self, id: &str, title: &str, run_state: &str) {
        if let Ok(mut map) = self.convs.lock() {
            map.insert(
                id.to_owned(),
                ConversationSummary {
                    conv_id: id.to_owned(),
                    root_conv_id: id.to_owned(),
                    title: title.to_owned(),
                    project_id: "proj-1".to_owned(),
                    archived: false,
                    run_state: run_state.to_owned(),
                    update_time: "2026-12-24T00:00:00Z".to_owned(),
                },
            );
        }
        if let Ok(mut lines) = self.transcript_lines.lock() {
            lines.insert(id.to_owned(), 3);
        }
        if let Ok(mut last_u) = self.user_input_ms.lock() {
            last_u.insert(id.to_owned(), 1_798_070_450_000);
        }
    }

    fn set_user_input_ms(&self, id: &str, ts_ms: i64) {
        if let Ok(mut last_u) = self.user_input_ms.lock() {
            last_u.insert(id.to_owned(), ts_ms);
        }
    }

    fn wake_count(&self) -> usize {
        self.wakes.lock().map_or(0, |w| w.len())
    }
}

impl ConversationBackend for FakeAdapter {
    fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    fn list_conversations(&self, _page_size: u32) -> CtlResult<Vec<ConversationSummary>> {
        let guard = self
            .convs
            .lock()
            .map_err(|_| CtlError::Adapter("lock poisoned".to_owned()))?;
        Ok(guard.values().cloned().collect())
    }

    fn count_running_children(&self, parent_conv_id: &str, _timeout_ms: u64) -> usize {
        self.running_children
            .lock()
            .ok()
            .and_then(|m| m.get(parent_conv_id).copied())
            .unwrap_or(0)
    }

    fn get_conversation(
        &self,
        conv_id: &str,
        _timeout_ms: u64,
    ) -> CtlResult<Option<ConversationSummary>> {
        let guard = self
            .convs
            .lock()
            .map_err(|_| CtlError::Adapter("lock poisoned".to_owned()))?;
        Ok(guard.get(conv_id).cloned())
    }

    fn create_conversation(
        &self,
        _title: &str,
        _prompt_text: &str,
        _model: &str,
        _tags: &[String],
        _timeout_ms: u64,
    ) -> CtlResult<String> {
        let scratch_id = "scratch-audit-01".to_owned();
        if let Ok(Some(reply)) = self.create_reply.lock().map(|g| g.clone()) {
            let log_dir = self
                .brain_dir
                .join(&scratch_id)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&log_dir)?;
            let line = json!({
                "type": "PLANNER_RESPONSE",
                "step_index": 1,
                "content": reply
            });
            fs::write(log_dir.join("transcript.jsonl"), format!("{line}\n"))?;
        }
        self.seed_chat(
            &scratch_id,
            "[session-ctl] Chat Audit (temp)",
            "RUN_STATE_IDLE",
        );
        Ok(scratch_id)
    }

    fn delete_conversation(&self, conv_id: &str, _timeout_ms: u64) -> CtlResult<()> {
        if let Ok(mut del) = self.deleted.lock() {
            del.push(conv_id.to_owned());
        }
        Ok(())
    }

    fn wake_chat_system(&self, conv_id: &str, title: &str, body: &str) -> CtlResult<()> {
        if let Ok(mut wakes) = self.wakes.lock() {
            wakes.push((conv_id.to_owned(), title.to_owned(), body.to_owned()));
        }
        Ok(())
    }

    fn transcript_line_count(&self, conv_id: &str) -> usize {
        self.transcript_lines
            .lock()
            .ok()
            .and_then(|m| m.get(conv_id).copied())
            .unwrap_or(0)
    }

    fn last_user_input_ms(&self, conv_id: &str) -> i64 {
        self.user_input_ms
            .lock()
            .ok()
            .and_then(|m| m.get(conv_id).copied())
            .unwrap_or(0)
    }
}

struct FakeProber {
    snap: Mutex<PixelSnapshot>,
    brightness: Mutex<(i64, i64)>,
    stopped_count: Mutex<usize>,
}

impl FakeProber {
    fn online(temp_c: f64) -> Arc<Self> {
        let mut snap = PixelSnapshot::offline(
            Some("PIXEL-01".to_owned()),
            "usb",
            "device",
            "2026-12-24T00:00:00Z".to_owned(),
        );
        snap.unlocked = true;
        snap.stayon = true;
        snap.skin_temp_c = Some(temp_c);
        snap.on_home_screen = true;
        snap.screen_brightness_mode = Some(1);
        snap.screen_brightness = Some(120);
        Arc::new(Self {
            snap: Mutex::new(snap),
            brightness: Mutex::new((1, 120)),
            stopped_count: Mutex::new(0),
        })
    }

    fn set_temp(&self, temp_c: f64) {
        if let Ok(mut guard) = self.snap.lock() {
            guard.skin_temp_c = Some(temp_c);
        }
    }
}

impl DeviceProber for FakeProber {
    fn probe_pixel(&self, _configured_serial: Option<&str>) -> CtlResult<PixelSnapshot> {
        let guard = self
            .snap
            .lock()
            .map_err(|_| CtlError::Adapter("lock poisoned".to_owned()))?;
        Ok(guard.clone())
    }

    fn probe_apk_meta(
        &self,
        _serial: &str,
        _preferred_pkg: Option<&str>,
    ) -> (String, Option<String>, Option<u64>) {
        (
            "dev2.winlator".to_owned(),
            Some("a".repeat(64)),
            Some(123_456),
        )
    }

    fn resolve_apk_label(
        &self,
        sha256: Option<&str>,
        size_bytes: Option<u64>,
        package_name: &str,
        explicit_labels: &HashMap<String, String>,
    ) -> (String, String) {
        resolve_apk_label_default(sha256, size_bytes, package_name, explicit_labels)
    }

    fn stop_winlator(&self, _serial: &str, _prefix: &str) -> Vec<String> {
        if let Ok(mut cnt) = self.stopped_count.lock() {
            *cnt = cnt.saturating_add(1);
        }
        vec!["dev2.winlator".to_owned()]
    }

    fn get_brightness(&self, _serial: &str) -> Option<(i64, i64)> {
        self.brightness.lock().ok().map(|b| *b)
    }

    fn set_brightness(&self, _serial: &str, mode: i64, level: i64) -> bool {
        if let Ok(mut b) = self.brightness.lock() {
            *b = (mode, level);
        }
        if let Ok(mut snap) = self.snap.lock() {
            snap.screen_brightness_mode = Some(mode);
            snap.screen_brightness = Some(level);
        }
        true
    }

    fn go_home(&self, _serial: &str) -> bool {
        if let Ok(mut snap) = self.snap.lock() {
            snap.on_home_screen = true;
        }
        true
    }
}

fn open_coord_with(
    state_dir: PathBuf,
    adapter: &Arc<FakeAdapter>,
    prober: &Arc<FakeProber>,
    clock: &Arc<AtomicI64>,
) -> Arc<Coordinator> {
    let plugin_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let clock_clone = Arc::clone(clock);
    let backend: Arc<dyn ConversationBackend> = adapter.clone();
    let dev_prober: Arc<dyn DeviceProber> = prober.clone();
    Coordinator::open(
        state_dir,
        plugin_root,
        backend,
        dev_prober,
        Some(Arc::new(move || clock_clone.load(Ordering::SeqCst))),
    )
    .expect("coordinator open")
}

fn make_coord(
    temp_c: f64,
) -> (
    TempDir,
    Arc<Coordinator>,
    Arc<FakeAdapter>,
    Arc<FakeProber>,
    Arc<AtomicI64>,
) {
    let dir = TempDir::new().expect("tempdir creation");
    let adapter = FakeAdapter::new(dir.path().join("brain"));
    let prober = FakeProber::online(temp_c);
    // 2026-12-24T00:01:00Z — 60s after seeded chat update_time so audits are fresh.
    let clock = Arc::new(AtomicI64::new(1_798_070_460_000));
    let coord = open_coord_with(dir.path().join("state"), &adapter, &prober, &clock);
    (dir, coord, adapter, prober, clock)
}

fn rpc_ok(
    coord: &Arc<Coordinator>,
    method: &str,
    params: Value,
    admin: bool,
) -> Map<String, Value> {
    let mut req = Map::new();
    req.insert("protocol_version".to_owned(), json!(1));
    req.insert("method".to_owned(), json!(method));
    req.insert("params".to_owned(), params);
    if admin {
        req.insert("token".to_owned(), json!(coord.admin_token));
    }
    let resp = coord.handle_rpc(&req);
    assert_eq!(
        resp.get("ok"),
        Some(&json!(true)),
        "rpc {method} failed: {resp}"
    );
    resp.get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn rpc_err_code(coord: &Arc<Coordinator>, method: &str, params: Value, admin: bool) -> String {
    let mut req = Map::new();
    req.insert("protocol_version".to_owned(), json!(1));
    req.insert("method".to_owned(), json!(method));
    req.insert("params".to_owned(), params);
    if admin {
        req.insert("token".to_owned(), json!(coord.admin_token));
    }
    let resp = coord.handle_rpc(&req);
    assert_eq!(
        resp.get("ok"),
        Some(&json!(false)),
        "expected error for {method}"
    );
    resp.get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

#[test]
fn schema_migrations_and_downgrade_skew_fail_closed() {
    let dir = TempDir::new().expect("tempdir");
    let conn = open_state_db(dir.path(), 1).expect("open v1");
    drop(conn);
    let conn = open_state_db(dir.path(), SCHEMA_VERSION).expect("upgrade to v7");
    let ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("version query");
    assert_eq!(ver, SCHEMA_VERSION);
    drop(conn);

    let err = open_state_db(dir.path(), 5).expect_err("downgrade must fail closed");
    assert!(matches!(err, CtlError::SchemaSkew(_)));
}

#[test]
fn closed_template_validation_and_locked_rules_enforced() {
    let bad = json!({
        "rule_id": "bad_cool",
        "name": "Bad Thermal",
        "enforcement": "hook",
        "category": "resource",
        "template_type": "pixel_thermal_cooldown",
        "params_json": { "grant_below_c": 40.0, "warn_above_c": 35.0 }
    });
    let bad_map = bad.as_object().cloned().unwrap_or_default();
    assert!(validate_rule_payload(&bad_map).is_err());

    let (_dir, coord, _, _, _) = make_coord(30.0);
    assert_eq!(
        rpc_err_code(
            &coord,
            "rule.toggle",
            json!({ "rule_id": "no_git_push", "enabled": false }),
            true
        ),
        "LOCKED_RULE"
    );
    assert_eq!(
        rpc_err_code(
            &coord,
            "rule.delete",
            json!({ "rule_id": "no_git_push" }),
            true
        ),
        "LOCKED_RULE"
    );
    assert_eq!(
        rpc_err_code(
            &coord,
            "rule.toggle",
            json!({ "rule_id": "no_git_push", "enabled": false }),
            false
        ),
        "UNAUTHORIZED"
    );
}

#[test]
fn parse_temp_reads_live_hal_and_ignores_stale_cached_section() {
    let dumpsys = "\
Cached temperatures:
    Temperature{mValue=37.1, mType=3, mName=VIRTUAL-SKIN, mStatus=0}
HAL Ready: true
Current temperatures from HAL:
    Temperature{mValue=29.4, mType=3, mName=VIRTUAL-SKIN-CPU, mStatus=0}
    Temperature{mValue=31.2, mType=3, mName=VIRTUAL-SKIN, mStatus=0}
Current cooling devices from HAL:
";
    assert_eq!(parse_temp_c(dumpsys, ""), Some(31.2));

    let cached_only = "\
Cached temperatures:
    Temperature{mValue=37.1, mType=3, mName=VIRTUAL-SKIN, mStatus=0}
";
    assert_eq!(
        parse_temp_c(cached_only, "  temperature: 285\n"),
        Some(28.5)
    );
}

fn dev_field(coord: &Arc<Coordinator>, key: &str) -> Option<Value> {
    rpc_ok(coord, "snapshot.get", json!({}), false)
        .get("device")
        .and_then(|d| d.get(key))
        .cloned()
}

#[test]
fn thermal_schmitt_trigger_40c_to_33c_persists_across_restarts() {
    let (dir, coord, adapter, prober, clock) = make_coord(38.5);
    let _p = rpc_ok(
        &coord,
        "preset.load",
        json!({ "preset_name": "winlator-egm" }),
        true,
    );
    for (id, title) in [("chat-a", "Perf A"), ("chat-b", "Perf B")] {
        adapter.seed_chat(id, title, "RUN_STATE_IDLE");
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }

    coord.probe_pixel_tick();
    assert_eq!(dev_field(&coord, "thermal_warning"), Some(json!(false)));

    prober.set_temp(40.5);
    coord.probe_pixel_tick();
    let _a = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-a", "resource_id": "pixel", "game_name": "P3R" }),
        false,
    );
    let b = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-b", "resource_id": "pixel", "game_name": "Mewgenics" }),
        false,
    );
    assert_eq!(b.get("acquired"), Some(&json!(false)));

    prober.set_temp(35.0);
    let _r = rpc_ok(
        &coord,
        "lease.release",
        json!({ "conv_id": "chat-a", "resource_id": "pixel" }),
        false,
    );
    coord.probe_pixel_tick();
    assert_eq!(dev_field(&coord, "thermal_warning"), Some(json!(true)));
    assert_eq!(
        dev_field(&coord, "phone_state"),
        Some(json!("thermal_recovery"))
    );
    assert_eq!(adapter.wake_count(), 0);

    drop(coord);
    let rebooted = open_coord_with(dir.path().join("state"), &adapter, &prober, &clock);
    assert_eq!(dev_field(&rebooted, "thermal_warning"), Some(json!(true)));

    prober.set_temp(32.8);
    rebooted.probe_pixel_tick();
    assert_eq!(dev_field(&rebooted, "thermal_warning"), Some(json!(false)));
    assert_eq!(adapter.wake_count(), 1);
}

#[test]
fn low_brightness_at_cool_temp_reports_idle_home_not_thermal_recovery() {
    let (_dir, coord, _adapter, prober, _clock) = make_coord(20.0);
    assert!(prober.set_brightness("PIXEL-01", 0, 4));
    coord.probe_pixel_tick();
    assert_eq!(dev_field(&coord, "thermal_warning"), Some(json!(false)));
    assert_eq!(dev_field(&coord, "cooling_for_queue"), Some(json!(false)));
    assert_eq!(dev_field(&coord, "phone_state"), Some(json!("idle_home")));
    assert_eq!(
        dev_field(&coord, "phone_state_label"),
        Some(json!("Home (Idle)"))
    );
}

fn chat_bucket(coord: &Arc<Coordinator>, cid: &str) -> Option<Value> {
    rpc_ok(coord, "snapshot.get", json!({}), false)
        .get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|c| c.get("conv_id") == Some(&json!(cid))))
        .and_then(|c| c.get("bucket"))
        .cloned()
}

#[test]
fn fifo_fairness_yield_nudge_and_idle_adb_reclaim() {
    let (_dir, coord, adapter, _prober, clock) = make_coord(29.0);
    for (id, title, st) in [
        ("chat-1", "Holder One", "RUN_STATE_RUNNING"),
        ("chat-2", "Waiter Two", "RUN_STATE_IDLE"),
    ] {
        adapter.seed_chat(id, title, st);
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    let _acq1 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-1", "resource_id": "pixel", "game_name": "Oblivion" }),
        false,
    );
    let acq2 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-2", "resource_id": "pixel" }),
        false,
    );
    assert_eq!(acq2.get("acquired"), Some(&json!(false)));
    assert_eq!(chat_bucket(&coord, "chat-1"), Some(json!("active")));
    assert_eq!(chat_bucket(&coord, "chat-2"), Some(json!("auto_queued")));

    // At +35s with no ADB activity: NOT nudged yet (gives room for post-crash logcat pulls).
    clock.fetch_add(35_000, Ordering::SeqCst);
    let pre0 = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "chat-1", "invocation_num": 1, "initial_num_steps": 5 }),
        false,
    );
    assert!(pre0.get("inject_text").is_none());

    // After 65s with no ADB activity (Winlator stopped), PreInvocation injects yield nudge once.
    clock.fetch_add(30_000, Ordering::SeqCst);
    let preinv = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "chat-1", "invocation_num": 2, "initial_num_steps": 5 }),
        false,
    );
    let nudge = preinv
        .get("inject_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        nudge.contains("Waiter Two"),
        "expected yield nudge, got: {nudge}"
    );

    // At +120s total: still held (not prematurely stolen). At +185s: auto-reclaims and wakes chat-2.
    clock.fetch_add(55_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 0);
    clock.fetch_add(65_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 1);
}

#[test]
fn background_task_or_running_winlator_is_not_prematurely_reclaimed() {
    let (_dir, coord, adapter, prober, clock) = make_coord(29.0);
    adapter.seed_chat("obl", "Oblivion", "RUN_STATE_IDLE");
    adapter.seed_chat("next", "Next Chat", "RUN_STATE_IDLE");
    for cid in ["obl", "next"] {
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": cid, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    if let Ok(mut snap) = prober.snap.lock() {
        snap.winlator_running = true;
    }
    let _a1 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "obl", "resource_id": "pixel", "game_name": "Oblivion" }),
        false,
    );
    let _a2 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "next", "resource_id": "pixel" }),
        false,
    );
    // Simulate Antigravity reporting RUN_STATE_IDLE while background benchmark task runs.
    coord.maintenance_tick();
    clock.fetch_add(240_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(
        adapter.wake_count(),
        0,
        "active Winlator must not be preempted mid-run"
    );
    // Even if Stop(fully_idle=true) fires, hook.preinv cancels the 45s grace before it fires.
    let _st = rpc_ok(
        &coord,
        "hook.stop",
        json!({ "conv_id": "obl", "termination_reason": "NO_TOOL_CALL", "fully_idle": true }),
        false,
    );
    clock.fetch_add(25_000, Ordering::SeqCst);
    let _pi = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "obl", "invocation_num": 1 }),
        false,
    );
    clock.fetch_add(30_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(
        adapter.wake_count(),
        0,
        "hook.preinv must cancel idle_grace"
    );
}

#[test]
fn defer_yields_pixel_rejects_cycles_and_auto_unblocks() {
    let (_dir, coord, adapter, _prober, _clock) = make_coord(29.0);
    adapter.seed_chat("chat-alpha", "Alpha Build", "RUN_STATE_RUNNING");
    adapter.seed_chat("chat-beta", "Beta Perf", "RUN_STATE_RUNNING");
    let _m1 = rpc_ok(
        &coord,
        "chat.set_mode",
        json!({ "conv_id": "chat-alpha", "mode": "autopilot", "wake": false }),
        true,
    );
    let _m2 = rpc_ok(
        &coord,
        "chat.set_mode",
        json!({ "conv_id": "chat-beta", "mode": "autopilot", "wake": false }),
        true,
    );
    coord.maintenance_tick();

    let _acq = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-beta", "resource_id": "pixel", "game_name": "P3R" }),
        false,
    );
    let def = rpc_ok(
        &coord,
        "chat.defer",
        json!({ "conv_id": "chat-beta", "after_conv_id": "Alpha Build", "reason": "wait for apk" }),
        false,
    );
    assert_eq!(def.get("deferred"), Some(&json!(true)));
    assert_eq!(def.get("queued_pixel"), Some(&json!(true)));

    // Circular defer A -> B must be rejected.
    assert_eq!(
        rpc_err_code(
            &coord,
            "chat.defer",
            json!({ "conv_id": "chat-alpha", "after_conv_id": "chat-beta" }),
            false
        ),
        "INVALID_PARAMS"
    );

    // Alpha stops fully idle -> Beta unblocks and gets reserved on Pixel!
    let _stop = rpc_ok(
        &coord,
        "hook.stop",
        json!({ "conv_id": "chat-alpha", "termination_reason": "NO_TOOL_CALL", "fully_idle": true }),
        false,
    );
    coord.probe_pixel_tick();
    assert!(adapter.wake_count() >= 1);
}

#[test]
fn direct_acquire_clears_stale_defer_wait_after() {
    let (_dir, coord, adapter, _prober, _clock) = make_coord(29.0);
    adapter.seed_chat("chat-alpha", "Alpha Build", "RUN_STATE_RUNNING");
    adapter.seed_chat("chat-beta", "Beta Perf", "RUN_STATE_RUNNING");
    coord.maintenance_tick();
    let _def = rpc_ok(
        &coord,
        "chat.defer",
        json!({ "conv_id": "chat-beta", "after_conv_id": "Alpha Build", "reason": "wait" }),
        false,
    );
    let _acq = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "chat-beta", "resource_id": "pixel", "game_name": "Oblivion" }),
        false,
    );
    let snap = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let beta_wait = snap
        .get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("conv_id") == Some(&json!("chat-beta")))
        })
        .and_then(|c| c.get("wait_after_conv_id"))
        .and_then(Value::as_str);
    assert_eq!(beta_wait, Some(""));
}

#[test]
fn audit_auto_enqueues_autopilot_waiting_phone_and_respects_revoke() {
    let (_dir, coord, adapter, _prober, clock) = make_coord(29.0);
    adapter.seed_chat("chat-w", "Waiting Chat", "RUN_STATE_IDLE");
    let _m = rpc_ok(
        &coord,
        "chat.set_mode",
        json!({ "conv_id": "chat-w", "mode": "autopilot", "wake": false }),
        true,
    );
    // Write a transcript stating waiting on phone.
    let log_dir = adapter
        .brain_dir()
        .join("chat-w")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&log_dir).expect("log dir");
    let entry = json!({
        "type": "PLANNER_RESPONSE",
        "content": "Mac-only queue DONE. Waiting on the Pixel phone to run live bench."
    });
    fs::write(log_dir.join("transcript.jsonl"), format!("{entry}\n")).expect("write log");

    let res = rpc_ok(
        &coord,
        "audit.run",
        json!({ "scope": "all", "stale_hours": 24, "deep": false }),
        true,
    );
    assert_eq!(res.get("audited"), Some(&json!(1)));

    // Confirm queued lease created and chat moved out of idle.
    let snap = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let leases = snap
        .get("leases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(leases.len(), 1);
    let lease_id = leases
        .first()
        .and_then(|l| l.get("lease_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    // Revoke lease and verify maintenance_tick does NOT resurrect it!
    clock.fetch_add(1_000, Ordering::SeqCst);
    let _rev = rpc_ok(
        &coord,
        "lease.action",
        json!({ "lease_id": lease_id, "action": "revoke" }),
        true,
    );
    coord.maintenance_tick();
    let snap2 = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let leases2 = snap2
        .get("leases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        leases2.is_empty(),
        "revoked lease must not be auto-resurrected"
    );
}

#[test]
fn deep_flash_prompt_forbids_tools_and_cleans_scratch_on_timeout() {
    let dir = TempDir::new().expect("tempdir");
    let adapter = FakeAdapter::new(dir.path().to_path_buf());
    let chat = ChatAuditInput {
        conv_id: "c1".to_owned(),
        title: "P3R".to_owned(),
        mode: "autopilot".to_owned(),
        bucket: "auto_queued".to_owned(),
        last_turn_ms: 1_000,
        last_activity_ms: 1_000,
        has_active_lease: false,
        has_queued_lease: true,
        running_subagents: 0,
        running_bg_tasks: 0,
    };
    let mut digests = HashMap::new();
    digests.insert("c1".to_owned(), TranscriptDigest::default());
    let mut det = HashMap::new();
    det.insert(
        "c1".to_owned(),
        AuditResult {
            verdict: AuditVerdict::WaitingPhone,
            summary: "queued".to_owned(),
        },
    );
    let prompt = build_deep_audit_prompt(std::slice::from_ref(&chat), &digests, &det, 5_000, 24.0);
    assert!(prompt.contains("DO NOT call ANY tools"));
    assert!(prompt.contains("queued_pixel=yes"));

    if let Ok(mut rep) = adapter.create_reply.lock() {
        *rep = Some(
            r#"```json
{"verdicts":[{"conv_id":"c1","verdict":"waiting_phone","summary":"Queued on Pixel"}]}
```"#
                .to_owned(),
        );
    }
    let req = DeepAuditRequest {
        chats: std::slice::from_ref(&chat),
        digests: &digests,
        det_results: &det,
        now_ms_val: 5_000,
        stale_hours: 24.0,
        timeout_s: 2,
    };
    let parsed = run_deep_flash_audit(adapter.as_ref(), &req, &|_| {}, &|_, _| {})
        .expect("deep flash parse");
    assert_eq!(
        parsed.get("c1").map(|r| r.verdict),
        Some(AuditVerdict::WaitingPhone)
    );
    assert_eq!(
        adapter.deleted.lock().map_or(0, |d| d.len()),
        1,
        "RAII ScratchCleanup must delete temp conversation"
    );

    // Parser sanity check
    let valid: std::collections::HashSet<String> = ["c1".to_owned()].into_iter().collect();
    let p = parse_deep_audit_response(
        r#"{"verdicts":[{"conv_id":"c1","verdict":"done","summary":"ok"},{"conv_id":"bad","verdict":"done","summary":"drop"}]}"#,
        &valid,
    );
    assert_eq!(p.len(), 1);
}

#[test]
fn incident_includes_chat_title_and_600_char_summary() {
    let (dir, coord, adapter, _, _) = make_coord(29.0);
    adapter.seed_chat("chat-inc-1234", "Streaming Phase 4", "RUN_STATE_IDLE");
    coord.maintenance_tick();
    let long_reason = "Phase 4 ".repeat(60);
    let _req = rpc_ok(
        &coord,
        "chat.request_human",
        json!({ "conv_id": "chat-inc-1234", "reason": long_reason }),
        false,
    );
    let events_dir = dir.path().join("state").join("alerts").join("events");
    let first_event = fs::read_dir(&events_dir)
        .expect("events dir")
        .flatten()
        .next()
        .expect("alert event written")
        .path();
    let decoded: Value =
        serde_json::from_str(&fs::read_to_string(first_event).expect("read event")).expect("json");
    let title = decoded.get("title").and_then(Value::as_str).unwrap_or("");
    let body = decoded.get("body").and_then(Value::as_str).unwrap_or("");
    assert!(
        title.contains("Streaming Phase 4"),
        "incident alert title must name the chat: {title}"
    );
    assert!(
        body.len() > 300,
        "incident summary must not truncate at 240 chars"
    );
}

#[test]
fn hook_command_inspection_fast_path_and_fail_closed_fallback() {
    assert_eq!(
        inspect_command_text("adb shell dumpsys battery", 0),
        (true, false)
    );
    assert_eq!(inspect_command_text("rg adb src/", 0), (false, false));
    assert_eq!(
        inspect_command_text("while sleep 5; do adb devices; done", 0),
        (true, true)
    );
    assert!(android_uses_pixel(&["run".to_owned()]));
    assert!(!android_uses_pixel(&["sdk".to_owned(), "list".to_owned()]));

    let dir = TempDir::new().expect("tempdir");
    // Unenrolled chat with no sentinel -> fast-path empty JSON with zero socket contact.
    let preinv_res = handle_preinv(
        json!({ "conversationId": "unenrolled-1" })
            .as_object()
            .expect("obj"),
        dir.path(),
    );
    assert_eq!(preinv_res, json!({}));

    // Daemon offline + pixel.meta.json paused -> PreToolUse fails closed!
    write_pixel_meta(
        dir.path(),
        &PixelMeta {
            holder_root_conv_id: None,
            holder_conv_ids: Vec::new(),
            state: "free".to_owned(),
            paused_by_user: true,
            pixel_serial: Some("PIXEL-01".to_owned()),
            tracked_pids: Vec::new(),
            expires_at_ms: 0,
            updated_at_ms: 1_000,
        },
    )
    .expect("write pixel meta");
    let pretool_res = handle_pretool(
        json!({
            "conversationId": "chat-x",
            "toolCall": { "name": "run_command", "args": { "CommandLine": "adb devices" } }
        })
        .as_object()
        .expect("obj"),
        dir.path(),
    );
    assert_eq!(pretool_res.get("decision"), Some(&json!("deny")));
}

fn mcp_req(state_dir: &Path, plugin_root: &Path, id: i32, method: &str, params: &Value) -> Value {
    handle_mcp_request(
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
            .as_object()
            .expect("obj"),
        state_dir,
        plugin_root,
    )
    .expect("mcp response")
}

#[test]
fn ipc_server_and_mcp_server_round_trip() {
    let (dir, coord, _, _, _) = make_coord(29.0);
    let state_dir = dir.path().join("state");
    let sock_path = state_dir.join("daemon.sock");
    let rpc_coord = Arc::clone(&coord);
    let mut server = IpcServer::start(
        sock_path.clone(),
        Arc::new(move |req| rpc_coord.handle_rpc(req)),
    )
    .expect("ipc start");

    let snap = ipc_call(&sock_path, "snapshot.get", json!({}), 2_000, None).expect("ipc call");
    assert!(snap.contains_key("device"));

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let init_resp = mcp_req(&state_dir, &root, 1, "initialize", &json!({}));
    assert_eq!(
        init_resp
            .get("result")
            .and_then(|r| r.get("serverInfo"))
            .and_then(|s| s.get("name")),
        Some(&json!("session-ctl"))
    );
    let tools_resp = mcp_req(&state_dir, &root, 2, "tools/list", &json!({}));
    assert_eq!(
        tools_resp
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(24)
    );
    let read_resp = mcp_req(
        &state_dir,
        &root,
        3,
        "resources/read",
        &json!({ "uri": DASHBOARD_URI }),
    );
    let html = read_resp
        .get("result")
        .and_then(|r| r.get("contents"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(html.contains("Session Control"));

    let call_resp = mcp_req(
        &state_dir,
        &root,
        4,
        "tools/call",
        &json!({ "name": "ctl_snapshot", "arguments": {} }),
    );
    assert!(
        call_resp
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("device"))
            .is_some()
    );
    server.stop();
}

#[test]
fn bulk_demote_respects_pinned_and_active_leases() {
    let (_dir, coord, adapter, _, clock) = make_coord(29.0);
    adapter.seed_chat("old-free", "Old Free", "RUN_STATE_IDLE");
    adapter.seed_chat("old-pinned", "Old Pinned", "RUN_STATE_IDLE");
    adapter.seed_chat("old-leased", "Old Leased", "RUN_STATE_IDLE");

    for cid in ["old-free", "old-pinned", "old-leased"] {
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": cid, "mode": "supervised" }),
            true,
        );
    }
    let _pin = rpc_ok(
        &coord,
        "chat.set_meta",
        json!({ "conv_id": "old-pinned", "pinned": true, "user_note": "keep" }),
        true,
    );
    let _acq = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "old-leased", "resource_id": "pixel" }),
        false,
    );

    // Backdate last_activity_ms / last_turn_ms by 48h.
    let old_ts = clock.load(Ordering::SeqCst) - 48 * 3_600_000;
    if let Ok(inner) = coord.lock_inner() {
        inner
            .conn
            .execute(
                "UPDATE chats SET last_activity_ms = ?1, last_turn_ms = ?1",
                params![old_ts],
            )
            .expect("backdate");
    }

    let dem = rpc_ok(
        &coord,
        "chat.bulk_demote_stale",
        json!({ "older_than_hours": 24 }),
        true,
    );
    assert_eq!(dem.get("demoted"), Some(&json!(["old-free"])));
    assert_eq!(dem.get("skipped_pinned"), Some(&json!(1)));
    assert_eq!(dem.get("skipped_active_lease"), Some(&json!(1)));
}

#[test]
fn phone_pause_preempts_and_resume_restores_pinned_holder() {
    let (_dir, coord, adapter, prober, _clock) = make_coord(29.0);
    let _p = rpc_ok(
        &coord,
        "preset.load",
        json!({ "preset_name": "winlator-egm" }),
        true,
    );
    for (id, title) in [("h1", "Holder"), ("q2", "Queued")] {
        adapter.seed_chat(id, title, "RUN_STATE_IDLE");
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    let _a1 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "h1", "resource_id": "pixel", "game_name": "P3R" }),
        false,
    );
    let _dev = rpc_ok(
        &coord,
        "hook.pretool",
        json!({ "conv_id": "h1", "tool_name": "run_command" }),
        false,
    );
    coord.probe_pixel_tick();
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((0, 1)));

    let paused = rpc_ok(&coord, "phone.pause", json!({}), true);
    assert_eq!(paused.get("paused"), Some(&json!(true)));
    assert_eq!(paused.get("paused_holder_conv_id"), Some(&json!("h1")));
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((1, 120)));

    let blocked = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "q2", "resource_id": "pixel" }),
        false,
    );
    assert_eq!(blocked.get("acquired"), Some(&json!(false)));

    let resumed = rpc_ok(&coord, "phone.resume", json!({}), true);
    assert_eq!(resumed.get("paused"), Some(&json!(false)));
    assert_eq!(adapter.wake_count(), 1);
    let wakes = adapter.wakes.lock().expect("wakes lock");
    assert_eq!(wakes.first().map(|w| w.0.as_str()), Some("h1"));
}

#[test]
fn autopilot_caps_and_egm_stage_safety_floor() {
    let (_dir, coord, adapter, _prober, _clock) = make_coord(29.0);
    adapter.seed_chat("auto-1", "Auto Chat", "RUN_STATE_RUNNING");
    let _m = rpc_ok(
        &coord,
        "chat.set_mode",
        json!({ "conv_id": "auto-1", "mode": "autopilot", "wake": false }),
        true,
    );
    let _r = rpc_ok(
        &coord,
        "rule.upsert",
        json!({
            "rule": {
                "rule_id": "cap_test",
                "name": "Tight Cap",
                "enforcement": "hook",
                "category": "autopilot",
                "template_type": "autopilot_turn_cap",
                "params_json": { "daily_turns": 2, "daily_subagents": 1, "per_turn_invocations": 5 }
            }
        }),
        true,
    );
    let allow_sub = rpc_ok(
        &coord,
        "hook.pretool",
        json!({ "conv_id": "auto-1", "tool_name": "invoke_subagent" }),
        false,
    );
    assert_eq!(allow_sub.get("decision"), Some(&json!("allow")));
    let deny_sub = rpc_ok(
        &coord,
        "hook.pretool",
        json!({ "conv_id": "auto-1", "tool_name": "invoke_subagent" }),
        false,
    );
    assert_eq!(deny_sub.get("decision"), Some(&json!("deny")));

    let term = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "auto-1", "invocation_num": 5, "initial_num_steps": 10 }),
        false,
    );
    assert_eq!(term.get("terminate"), Some(&json!(true)));

    assert_eq!(
        rpc_err_code(
            &coord,
            "queue.add",
            json!({ "conv_id": "auto-1", "kind": "egm_stage", "payload_text": "/egm-approve spec.md", "prearmed": true }),
            true
        ),
        "LOCKED_RULE"
    );
}

#[test]
fn manual_hold_for_human_requires_presence_protects_lease_and_restores_brightness() {
    let (_dir, coord, adapter, prober, clock) = make_coord(29.0);
    let _p = rpc_ok(
        &coord,
        "preset.load",
        json!({ "preset_name": "winlator-egm" }),
        true,
    );
    for (id, title) in [("rp", "Remote Play"), ("q2", "Queued Next")] {
        adapter.seed_chat(id, title, "RUN_STATE_RUNNING");
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    let _a1 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "rp", "resource_id": "pixel", "game_name": "Mewgenics" }),
        false,
    );
    let _dev = rpc_ok(
        &coord,
        "hook.pretool",
        json!({ "conv_id": "rp", "tool_name": "run_command" }),
        false,
    );
    let _a2 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "q2", "resource_id": "pixel" }),
        false,
    );
    coord.probe_pixel_tick();
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((0, 1)));

    // Unattended overnight wakeup (last USER_INPUT 2h ago) MUST fail closed.
    let now = clock.load(Ordering::SeqCst);
    adapter.set_user_input_ms("rp", now - 2 * 3_600_000);
    let hold_args = json!({ "conv_id": "rp", "duration_min": 15, "reason": "Live Mewgenics test", "human_confirmed": true });
    assert_eq!(
        rpc_err_code(&coord, "lease.hold_for_human", hold_args.clone(), false),
        "INVALID_PARAMS"
    );

    // Recent human presence succeeds, restores screen brightness, and suppresses Stop + idle reapers.
    adapter.set_user_input_ms("rp", now - 60_000);
    let held = rpc_ok(&coord, "lease.hold_for_human", hold_args, false);
    assert_eq!(held.get("manual_hold_remaining_s"), Some(&json!(900)));
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((1, 120)));

    // Simulate Winlator live stream running while human tests manually.
    if let Ok(mut snap) = prober.snap.lock() {
        snap.winlator_running = true;
    }
    let _st = rpc_ok(
        &coord,
        "hook.stop",
        json!({ "conv_id": "rp", "termination_reason": "NO_TOOL_CALL", "fully_idle": true }),
        false,
    );
    clock.fetch_add(10 * 60_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 0);
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((1, 120)));
    assert_eq!(chat_bucket(&coord, "rp"), Some(json!("active")));
    assert_eq!(prober.stopped_count.lock().map_or(99, |c| *c), 0);

    // After the 15-min manual hold expires: first tick arms 45s grace, second tick +50s reclaims cleanly even with Winlator running.
    clock.fetch_add(5 * 60_000 + 5_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 0);
    clock.fetch_add(50_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 1);
    assert!(prober.stopped_count.lock().map_or(0, |c| *c) >= 1);
}

fn active_lease_count(coord: &Arc<Coordinator>) -> Option<usize> {
    rpc_ok(coord, "snapshot.get", json!({}), false)
        .get("leases")
        .and_then(Value::as_array)
        .map(Vec::len)
}

#[test]
fn unstarted_pixel_lease_auto_releases_and_disarms_on_first_device_use() {
    let (_dir, coord, adapter, prober, clock) = make_coord(29.0);
    let _p = rpc_ok(
        &coord,
        "preset.load",
        json!({ "preset_name": "winlator-egm" }),
        true,
    );
    adapter.seed_chat("builder", "Pre-Booking Chat", "RUN_STATE_RUNNING");
    let _m = rpc_ok(
        &coord,
        "chat.set_mode",
        json!({ "conv_id": "builder", "mode": "autopilot", "wake": false }),
        true,
    );

    // 1. Eager acquire with zero adb calls: brightness stays restored; heartbeat does NOT disarm 120s timer.
    let acq = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "builder", "resource_id": "pixel", "game_name": "Steam" }),
        false,
    );
    let lid = acq
        .get("leases")
        .and_then(|v| v.get(0))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    coord.probe_pixel_tick();
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((1, 120)));
    clock.fetch_add(60_000, Ordering::SeqCst);
    let _hb = rpc_ok(&coord, "lease.heartbeat", json!({ "lease_id": lid }), false);
    coord.probe_pixel_tick();
    assert_eq!(active_lease_count(&coord), Some(1));

    // At +125s uncontested while RUN_STATE_RUNNING: auto-releases without stopping Winlator, injects one-shot notice.
    clock.fetch_add(65_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(active_lease_count(&coord), Some(0));
    assert_eq!(prober.stopped_count.lock().map_or(99, |c| *c), 0);
    let pi = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "builder", "invocation_num": 2 }),
        false,
    );
    assert!(
        pi.get("inject_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("unused Pixel lease")
    );

    // 2. Same chat re-acquires later and runs a headless probe (no Winlator) -> timer disarms permanently.
    let _acq2 = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "builder", "resource_id": "pixel", "game_name": "pvr_probe" }),
        false,
    );
    let _shim = rpc_ok(
        &coord,
        "shim.check_device",
        json!({ "conv_id": "builder" }),
        false,
    );
    coord.probe_pixel_tick();
    assert_eq!(prober.get_brightness("PIXEL-01"), Some((0, 1)));
    clock.fetch_add(150_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(active_lease_count(&coord), Some(1));
}

fn write_transcript(brain: &Path, cid: &str, lines: &[Value]) {
    let dir = brain.join(cid).join(".system_generated").join("logs");
    fs::create_dir_all(&dir).expect("mkdir logs");
    let mut body = String::new();
    for v in lines {
        body.push_str(&v.to_string());
        body.push('\n');
    }
    fs::write(dir.join("transcript.jsonl"), body).expect("write transcript");
}

fn chat_in(cid: &str, mode: &str, bucket: &str, age_h: i64, now_ms: i64) -> ChatAuditInput {
    let ts = now_ms - age_h * 3_600_000;
    ChatAuditInput {
        conv_id: cid.to_owned(),
        title: format!("Chat {cid}"),
        mode: mode.to_owned(),
        bucket: bucket.to_owned(),
        last_turn_ms: ts,
        last_activity_ms: ts,
        has_active_lease: bucket == "active",
        has_queued_lease: false,
        running_subagents: 0,
        running_bg_tasks: 0,
    }
}

#[test]
fn free_audit_extracts_steps_focus_and_closing_asks() {
    let dir = TempDir::new().expect("tempdir");
    let brain = dir.path();
    let now_ms: i64 = 1_798_140_000_000;

    // Active chat with >40KiB trailing GENERIC output still surfaces steps + focus.
    write_transcript(
        brain,
        "c-active",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>ship v9</USER_REQUEST><ADDITIONAL_METADATA>t</ADDITIONAL_METADATA>"}),
            json!({"type":"PLANNER_RESPONSE","content":"**Built** [audit.rs](file:///Users/u/dev/repo/audit.rs).","tool_calls":[
                {"name":"update_focus","args":{"focus":"\"Running Stage 9 review\""}},
                {"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"A\"},{\"status\":\"in_progress\",\"title\":\"B\"}]"}}
            ]}),
            json!({"type":"GENERIC","content": "x".repeat(42_000)}),
        ],
    );
    // Long reply whose closing ask sits past 400 chars triggers NeedsInput with the ask surfaced.
    let mid = "Details confirmed cleanly. ".repeat(18);
    write_transcript(
        brain,
        "c-ask",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>run wave 1</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","content": format!("**4 SUBMITTED** visually confirmed. {mid} Let me know which of Warp or Manulife you want next.")}),
        ],
    );
    let inputs = vec![
        chat_in("c-active", "autopilot", "active", 0, now_ms),
        chat_in("c-ask", "unmanaged", "idle", 2, now_ms),
    ];
    let (res, _) = run_deterministic_audit(&inputs, brain, now_ms, 24.0);
    assert_eq!(
        res.get("c-active").map(|r| r.verdict),
        Some(AuditVerdict::Active)
    );
    let act_s = res.get("c-active").map_or("", |r| r.summary.as_str());
    assert!(
        act_s.contains("1/2 steps") && act_s.contains("Running Stage 9 review"),
        "{act_s}"
    );
    assert_eq!(
        res.get("c-ask").map(|r| r.verdict),
        Some(AuditVerdict::NeedsInput)
    );
    assert!(
        res.get("c-ask")
            .map_or("", |r| r.summary.as_str())
            .contains("Warp or Manulife")
    );
}

#[test]
fn free_audit_classifies_done_qa_incomplete_and_exempt_accurately() {
    let dir = TempDir::new().expect("tempdir");
    let brain = dir.path();
    let now_ms: i64 = 1_798_140_000_000;

    write_transcript(
        brain,
        "c-done",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>ship it</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","content":"Committed and pushed to origin/main as b7fc836.","tool_calls":[
                {"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"Push\"}]"}}
            ]}),
        ],
    );
    write_transcript(
        brain,
        "c-qa",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>what is a sidecar</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","content":"A sidecar is a companion process that runs alongside a main service."}),
        ],
    );
    write_transcript(
        brain,
        "c-half",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>check report</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","content":"Good find, HALF-DONE against template with 2 contradictions."}),
        ],
    );
    write_transcript(
        brain,
        "c-exempt",
        &[
            json!({"type":"USER_INPUT","content":"<USER_REQUEST>roadmap?</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","content":"PERFECT. Next: run T14 once the phone is free."}),
        ],
    );
    let inputs = vec![
        chat_in("c-done", "unmanaged", "idle", 96, now_ms),
        chat_in("c-qa", "exempt", "idle", 120, now_ms),
        chat_in("c-half", "unmanaged", "idle", 72, now_ms),
        chat_in("c-exempt", "exempt", "idle", 3, now_ms),
    ];
    let (res, _) = run_deterministic_audit(&inputs, brain, now_ms, 24.0);
    assert_eq!(
        res.get("c-done").map(|r| r.verdict),
        Some(AuditVerdict::Done)
    );
    assert_eq!(res.get("c-qa").map(|r| r.verdict), Some(AuditVerdict::Done));
    assert_eq!(
        res.get("c-half").map(|r| r.verdict),
        Some(AuditVerdict::Stale)
    );
    assert_eq!(
        res.get("c-exempt").map(|r| r.verdict),
        Some(AuditVerdict::Ready)
    );
}

#[test]
fn identical_binary_inode_copy_does_not_trigger_reload() {
    let dir = TempDir::new().expect("tempdir");
    let fake_root = dir.path().join("plugin");
    let bin_dir = fake_root.join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let bin = bin_dir.join("session-ctl");
    fs::write(&bin, b"binary-v1-bytes").expect("write bin");

    let adapter = FakeAdapter::new(dir.path().join("brain"));
    let prober = FakeProber::online(28.0);
    let clock = Arc::new(AtomicI64::new(1_798_070_460_000));
    let clock_clone = Arc::clone(&clock);
    let backend: Arc<dyn ConversationBackend> = adapter;
    let dev_prober: Arc<dyn DeviceProber> = prober;
    let coord = Coordinator::open(
        dir.path().join("state"),
        fake_root,
        backend,
        dev_prober,
        Some(Arc::new(move || clock_clone.load(Ordering::SeqCst))),
    )
    .expect("open");

    // Replace with identical bytes at a new inode (simulating sync-antigravity.py copy).
    let tmp = bin_dir.join("session-ctl.tmp");
    fs::write(&tmp, b"binary-v1-bytes").expect("write tmp");
    fs::rename(&tmp, &bin).expect("rename same bytes");
    coord.maintenance_tick();
    assert!(!coord.reload_requested());

    // Replace with DIFFERENT bytes -> must request reload.
    fs::write(&tmp, b"binary-v2-changed").expect("write tmp2");
    fs::rename(&tmp, &bin).expect("rename diff bytes");
    coord.maintenance_tick();
    assert!(coord.reload_requested());
}

#[test]
fn promote_lease_nudges_holder_and_hands_off_on_cooperative_yield() {
    let (_dir, coord, adapter, _prober, _clock) = make_coord(29.0);
    coord.probe_pixel_tick();
    for (id, title) in [("a", "Holder A"), ("b", "Queued B"), ("c", "Promoted C")] {
        adapter.seed_chat(id, title, "RUN_STATE_RUNNING");
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    for id in ["a", "b", "c"] {
        let _l = rpc_ok(
            &coord,
            "lease.acquire",
            json!({ "conv_id": id, "resource_id": "pixel" }),
            false,
        );
    }

    // Promote C past B -> returns preempting holder A and injects PRIORITY HANDOFF on A's PreInvocation.
    let prom = rpc_ok(
        &coord,
        "lease.action",
        json!({ "conv_id": "c", "action": "promote" }),
        true,
    );
    assert_eq!(prom.get("priority"), Some(&json!(10)));
    let snap = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let a_lease = snap
        .get("leases")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|l| l.get("conv_id") == Some(&json!("a"))));
    assert_eq!(
        a_lease.and_then(|l| l.get("yielding_for_conv_id")),
        Some(&json!("c"))
    );
    assert_eq!(
        a_lease.and_then(|l| l.get("yielding_for_title")),
        Some(&json!("Promoted C"))
    );
    let pi = rpc_ok(
        &coord,
        "hook.preinv",
        json!({ "conv_id": "a", "invocation_num": 2 }),
        false,
    );
    let txt = pi.get("inject_text").and_then(Value::as_str).unwrap_or("");
    assert!(
        txt.contains("PRIORITY HANDOFF") && txt.contains("Promoted C"),
        "{txt}"
    );

    // A cooperates and releases -> C (not B!) wakes immediately.
    let _rel = rpc_ok(
        &coord,
        "lease.release",
        json!({ "conv_id": "a", "resource_id": "pixel" }),
        false,
    );
    let wakes = adapter.wakes.lock().expect("wakes lock");
    assert_eq!(wakes.first().map(|w| w.0.as_str()), Some("c"));
}

#[test]
fn promote_lease_gracefully_requeues_holder_after_90s_deadline() {
    let (_dir, coord, adapter, prober, clock) = make_coord(29.0);
    let _p = rpc_ok(
        &coord,
        "preset.load",
        json!({ "preset_name": "winlator-egm" }),
        true,
    );
    for (id, title) in [("a", "Holder A"), ("c", "Promoted C")] {
        adapter.seed_chat(id, title, "RUN_STATE_RUNNING");
        let _m = rpc_ok(
            &coord,
            "chat.set_mode",
            json!({ "conv_id": id, "mode": "autopilot", "wake": false }),
            true,
        );
    }
    if let Ok(mut snap) = prober.snap.lock() {
        snap.winlator_running = true;
    }
    let _a = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "a", "resource_id": "pixel" }),
        false,
    );
    let _c = rpc_ok(
        &coord,
        "lease.acquire",
        json!({ "conv_id": "c", "resource_id": "pixel" }),
        false,
    );
    let _prom = rpc_ok(
        &coord,
        "lease.action",
        json!({ "conv_id": "c", "action": "promote" }),
        true,
    );

    // At +45s: holder still gets cleanup window (not yet preempted).
    clock.fetch_add(45_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert_eq!(adapter.wake_count(), 0);

    // At +95s total: deadline fires -> Winlator stopped, A requeued behind C, C woken!
    clock.fetch_add(50_000, Ordering::SeqCst);
    coord.probe_pixel_tick();
    assert!(prober.stopped_count.lock().map_or(0, |n| *n) >= 1);
    assert_eq!(
        adapter
            .wakes
            .lock()
            .expect("wakes")
            .first()
            .map(|w| w.0.as_str()),
        Some("c")
    );
    let snap = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let a_state = snap
        .get("leases")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|l| l.get("conv_id") == Some(&json!("a"))))
        .and_then(|l| l.get("state"))
        .and_then(Value::as_str);
    assert_eq!(a_state, Some("queued"));
}

fn find_snap_chat(snap: &Map<String, Value>, id: &str) -> Value {
    snap.get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|c| c.get("conv_id") == Some(&json!(id))))
        .cloned()
        .expect("chat present in snapshot")
}

fn write_bg_task_transcript(brain: &Path, cid: &str, open_line: &str, done_line: Option<&str>) {
    let mut rows = vec![json!({
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": "2026-12-24T00:00:01Z",
        "content": open_line
    })];
    if let Some(done) = done_line {
        rows.push(json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-24T00:01:00Z",
            "content": done
        }));
    } else {
        rows.push(json!({"type": "PLANNER_RESPONSE", "content": "Round 3 rhinos running."}));
    }
    write_transcript(brain, cid, &rows);
}

#[test]
fn running_subagents_and_open_bg_tasks_keep_idle_parent_active() {
    let (dir, coord, adapter, _prober, _clock) = make_coord(29.0);
    let brain = dir.path().join("brain");
    adapter.seed_chat("sub-parent", "Perf Project Work", "RUN_STATE_IDLE");
    adapter.seed_chat("bg-parent", "DiscWhisper Rust", "RUN_STATE_IDLE");
    adapter.seed_chat("quoted-idle", "Done Quoting Task", "RUN_STATE_IDLE");
    adapter.set_running_children("sub-parent", 3);

    let bg_open = "Created At: 2026-12-24T00:00:01Z\nTool is running as a background task with task id: bg-parent/task-492\nTask Description: rhino run";
    write_bg_task_transcript(&brain, "bg-parent", bg_open, None);
    write_transcript(
        &brain,
        "quoted-idle",
        &[json!({
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-24T00:00:01Z",
            "content": "Completed At: 2026-12-24T00:00:02Z\nTool is running as a background task with task id: quoted-idle/task-99\n"
        })],
    );

    coord.refresh_conversations();
    let snap = rpc_ok(&coord, "snapshot.get", json!({}), false);
    let sub = find_snap_chat(&snap, "sub-parent");
    let bg = find_snap_chat(&snap, "bg-parent");
    let quoted = find_snap_chat(&snap, "quoted-idle");
    assert_eq!(sub.get("bucket"), Some(&json!("active")));
    assert_eq!(sub.get("running_subagents"), Some(&json!(3)));
    assert_eq!(bg.get("bucket"), Some(&json!("active")));
    assert_eq!(bg.get("running_bg_tasks"), Some(&json!(1)));
    assert_eq!(quoted.get("bucket"), Some(&json!("idle")));

    let aud = rpc_ok(&coord, "audit.run", json!({"scope": "all"}), true);
    let vs = aud.get("verdicts").and_then(Value::as_object).expect("v");
    let v_of = |id: &str| vs.get(id).and_then(|x| x.get("verdict"));
    assert_eq!(v_of("sub-parent"), Some(&json!("active")));
    assert_eq!(v_of("bg-parent"), Some(&json!("active")));

    adapter.set_running_children("sub-parent", 0);
    let bg_done = "[Message] sender=bg-parent/task-492 Task id \"bg-parent/task-492\" finished with result: ok";
    write_bg_task_transcript(&brain, "bg-parent", bg_open, Some(bg_done));
    coord.refresh_conversations();
    let snap2 = rpc_ok(&coord, "snapshot.get", json!({}), false);
    assert_eq!(
        find_snap_chat(&snap2, "sub-parent").get("bucket"),
        Some(&json!("idle"))
    );
    assert_eq!(
        find_snap_chat(&snap2, "bg-parent").get("bucket"),
        Some(&json!("idle"))
    );
}
