//! Single-writer coordinator daemon core: locking, SQLite access, RPC routing, and alerts.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::adapter::{ConversationBackend, GET_CONV_FAST_TIMEOUT_MS, run_command_bounded};
use crate::ipc::{constant_time_eq, random_hex_bytes, write_admin_token};
use crate::model::{
    AUDIT_LOG_MAX_ROWS, CtlError, CtlResult, DEFAULT_ALERT_SNOOZE_MIN, DEFAULT_GRANT_BELOW_C,
    DEFAULT_IDLE_GRACE_MS, DEFAULT_MAX_LEASE_MS, DEFAULT_START_USE_TIMEOUT_MS,
    DEFAULT_STUCK_TIMEOUT_MS, DEFAULT_WARN_ABOVE_C, INCIDENT_SUMMARY_MAX_CHARS, PROTOCOL_VERSION,
    PixelSnapshot, SCHEMA_VERSION, now_ms, today_utc, truncate_chars, utc_now_iso,
};
use crate::pixel_meta::{PixelMeta, write_pixel_meta};
use crate::probe::DeviceProber;
use crate::schema::{is_valid_resource_id, open_state_db};

pub const DEFAULT_DAILY_TURNS_CAP: i64 = 20;
pub const DEFAULT_DAILY_SUBAGENTS_CAP: i64 = 12;
pub const DEFAULT_PER_TURN_INVOCATIONS_CAP: i64 = 25;

const ADMIN_METHODS: &[&str] = &[
    "chat.set_mode",
    "chat.set_meta",
    "chat.bulk_demote_stale",
    "audit.run",
    "phone.pause",
    "phone.resume",
    "phone.force_stop",
    "lease.action",
    "rule.upsert",
    "rule.toggle",
    "rule.delete",
    "preset.load",
    "queue.add",
    "queue.cancel",
    "receipt.veto",
    "incident.dismiss",
];

pub type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Debug, Clone)]
pub struct AuditProgress {
    pub running: bool,
    pub phase: String,
    pub started_at_ms: i64,
    pub step_count: usize,
    pub last_updated_count: usize,
    pub last_at_ms: i64,
    pub last_error: String,
    pub active_conv_id: Option<String>,
}

impl Default for AuditProgress {
    fn default() -> Self {
        Self {
            running: false,
            phase: "idle".to_owned(),
            started_at_ms: 0,
            step_count: 0,
            last_updated_count: 0,
            last_at_ms: 0,
            last_error: String::new(),
            active_conv_id: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GracefulPreempt {
    pub holder_conv_id: String,
    pub promoted_conv_id: String,
    pub promoted_title: String,
    pub promoted_priority: i64,
    pub deadline_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatBgActivity {
    pub running_subagents: usize,
    pub running_bg_tasks: usize,
}

impl ChatBgActivity {
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.running_subagents > 0 || self.running_bg_tasks > 0
    }
}

pub struct CoordinatorInner {
    pub state_dir: PathBuf,
    pub plugin_root: PathBuf,
    pub active_hooks_dir: PathBuf,
    pub conn: Connection,
    pub _daemon_lock: File,
    pub adapter: Arc<dyn ConversationBackend>,
    pub prober: Arc<dyn DeviceProber>,
    pub clock_ms: ClockFn,
    pub reload_detected_at_ms: Option<i64>,
    pub reload_requested: bool,
    pub pixel_blocked_since_ms: Option<i64>,
    pub release_grace_deadlines: HashMap<String, i64>,
    pub graceful_preempts: HashMap<String, GracefulPreempt>,
    pub unstarted_release_notice: HashMap<String, String>,
    pub yield_nudge_sent: HashSet<(String, String)>,
    pub chat_run_states: HashMap<String, String>,
    pub chat_bg_activity: HashMap<String, ChatBgActivity>,
    pub thermal_warning_active: bool,
    pub watch_mtimes: HashMap<String, (u64, i64)>,
    pub watch_binary_sha256: String,
    pub audit_state: AuditProgress,
    pub last_snapshot: PixelSnapshot,
}

pub struct Coordinator {
    pub admin_token: String,
    pub adapter: Arc<dyn ConversationBackend>,
    pub prober: Arc<dyn DeviceProber>,
    pub inner: Mutex<CoordinatorInner>,
}

impl Coordinator {
    pub fn open(
        state_dir: PathBuf,
        plugin_root: PathBuf,
        adapter: Arc<dyn ConversationBackend>,
        prober: Arc<dyn DeviceProber>,
        clock_ms: Option<ClockFn>,
    ) -> CtlResult<Arc<Self>> {
        let active_hooks_dir = init_state_dirs(&state_dir)?;
        let daemon_lock = acquire_daemon_lock(&state_dir)?;
        let conn = open_state_db(&state_dir, SCHEMA_VERSION)?;
        let admin_token = write_admin_token(&state_dir)?;
        let clock: ClockFn = clock_ms.unwrap_or_else(|| Arc::new(now_ms));
        let watch_mtimes = scan_binary_mtimes(&plugin_root);
        let watch_binary_sha256 = hash_watched_binary(&plugin_root);

        let mut inner = CoordinatorInner {
            state_dir,
            plugin_root,
            active_hooks_dir,
            conn,
            _daemon_lock: daemon_lock,
            adapter: Arc::clone(&adapter),
            prober: Arc::clone(&prober),
            clock_ms: clock,
            reload_detected_at_ms: None,
            reload_requested: false,
            pixel_blocked_since_ms: None,
            release_grace_deadlines: HashMap::new(),
            graceful_preempts: HashMap::new(),
            unstarted_release_notice: HashMap::new(),
            yield_nudge_sent: HashSet::new(),
            chat_run_states: HashMap::new(),
            chat_bg_activity: HashMap::new(),
            thermal_warning_active: false,
            watch_mtimes,
            watch_binary_sha256,
            audit_state: AuditProgress::default(),
            last_snapshot: PixelSnapshot::offline(None, "none", "unknown", String::new()),
        };
        inner.reconcile_on_boot()?;
        inner.thermal_warning_active = inner.load_thermal_latch();

        Ok(Arc::new(Self {
            admin_token,
            adapter,
            prober,
            inner: Mutex::new(inner),
        }))
    }

    pub fn lock_inner(&self) -> CtlResult<std::sync::MutexGuard<'_, CoordinatorInner>> {
        self.inner
            .lock()
            .map_err(|_| CtlError::Adapter("coordinator lock poisoned".to_owned()))
    }

    #[must_use]
    pub fn reload_requested(&self) -> bool {
        self.lock_inner().is_ok_and(|g| g.reload_requested)
    }

    #[must_use]
    pub fn has_pixel_activity(&self) -> bool {
        let Ok(guard) = self.lock_inner() else {
            return false;
        };
        guard
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE resource_id = 'pixel' \
                 AND state IN ('held','reserved','queued') LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn handle_rpc(self: &Arc<Self>, request: &Map<String, Value>) -> Value {
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let token = request.get("token").and_then(Value::as_str).unwrap_or("");
        let is_admin = !token.is_empty() && constant_time_eq(token, &self.admin_token);
        if ADMIN_METHODS.contains(&method) && !is_admin {
            return err_response(
                "UNAUTHORIZED",
                &format!("valid admin.token required for {method}"),
            );
        }
        match self.dispatch(method, &params, is_admin) {
            Ok(result) => json!({
                "protocol_version": PROTOCOL_VERSION,
                "ok": true,
                "result": result
            }),
            Err(CtlError::Validation(msg)) => err_response("INVALID_PARAMS", &msg),
            Err(CtlError::LockedRule(msg)) => err_response("LOCKED_RULE", &msg),
            Err(CtlError::NotFound(msg)) => err_response("NOT_FOUND", &msg),
            Err(other) => err_response("INTERNAL", &other.to_string()),
        }
    }

    fn dispatch(
        self: &Arc<Self>,
        method: &str,
        params: &Map<String, Value>,
        is_admin: bool,
    ) -> CtlResult<Value> {
        match method {
            "snapshot.get" => return self.rpc_snapshot_get(params),
            "audit.run" => return self.rpc_audit_run(params),
            "phone.resume" => return self.rpc_phone_resume(),
            _ => {}
        }
        let mut inner = self.lock_inner()?;
        match method {
            "hook.pretool" => inner.rpc_hook_pretool(params),
            "hook.preinv" => inner.rpc_hook_preinv(params),
            "hook.stop" => inner.rpc_hook_stop(params),
            "shim.check_device" => inner.rpc_shim_check_device(params),
            "shim.pid_add" => inner.rpc_shim_pid_add(params),
            "shim.pid_remove" => inner.rpc_shim_pid_remove(params),
            "lease.acquire" => inner.rpc_lease_acquire(params),
            "lease.acquire_all" => inner.rpc_lease_acquire_all(params),
            "lease.heartbeat" => inner.rpc_lease_heartbeat(params),
            "lease.release" => inner.rpc_lease_release(params),
            "lease.action" => inner.rpc_lease_action(params),
            "lease.hold_for_human" => inner.rpc_lease_hold_for_human(params, is_admin),
            "chat.set_mode" => inner.rpc_chat_set_mode(params),
            "chat.set_meta" => inner.rpc_chat_set_meta(params),
            "chat.defer" => inner.rpc_chat_defer(params),
            "chat.bulk_demote_stale" => inner.rpc_chat_bulk_demote_stale(params),
            "chat.request_human" => inner.rpc_chat_request_human(params),
            "phone.pause" => inner.rpc_phone_pause(),
            "phone.force_stop" => inner.rpc_phone_force_stop(),
            "rule.upsert" => inner.rpc_rule_upsert(params),
            "rule.toggle" => inner.rpc_rule_toggle(params),
            "rule.delete" => inner.rpc_rule_delete(params),
            "preset.load" => inner.rpc_preset_load(params),
            "queue.add" => inner.rpc_queue_add(params),
            "queue.cancel" => inner.rpc_queue_cancel(params),
            "receipt.record" => inner.rpc_receipt_record(params),
            "receipt.veto" => inner.rpc_receipt_veto(params),
            "incident.dismiss" => inner.rpc_incident_dismiss(params),
            _ => Err(CtlError::NotFound(format!("unknown method: {method}"))),
        }
    }
}

pub fn err_response(code: &str, message: &str) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "ok": false,
        "error": { "code": code, "message": message }
    })
}

fn init_state_dirs(state_dir: &Path) -> CtlResult<PathBuf> {
    fs::create_dir_all(state_dir)?;
    fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    let hooks_dir = state_dir.join("active_hooks");
    let alerts_root = state_dir.join("alerts");
    let events_dir = alerts_root.join("events");
    let actions_dir = alerts_root.join("actions");
    for dir in [&hooks_dir, &alerts_root, &events_dir, &actions_dir] {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(hooks_dir)
}

fn acquire_daemon_lock(state_dir: &Path) -> CtlResult<File> {
    let lock_path = state_dir.join("daemon.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    file.try_lock_exclusive().map_err(|err| {
        CtlError::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "another session-ctl daemon holds {}: {err}",
                lock_path.display()
            ),
        ))
    })?;
    Ok(file)
}

#[must_use]
pub fn scan_binary_mtimes(plugin_root: &Path) -> HashMap<String, (u64, i64)> {
    let mut out = HashMap::new();
    let bin_path = plugin_root.join("bin").join("session-ctl");
    if let Ok(meta) = fs::metadata(&bin_path) {
        out.insert(
            bin_path.to_string_lossy().into_owned(),
            (meta.ino(), meta.mtime_nsec()),
        );
    }
    out
}

#[must_use]
pub fn hash_watched_binary(plugin_root: &Path) -> String {
    let bin_path = plugin_root.join("bin").join("session-ctl");
    let Ok(mut file) = File::open(bin_path) else {
        return String::new();
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8_192];
    for _ in 0..32_768 {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(chunk) = buf.get(..n) {
                    hasher.update(chunk);
                }
            }
            Err(_) => return String::new(),
        }
    }
    hex::encode(hasher.finalize())
}

#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let args = ["-0".to_owned(), pid.to_string()];
    matches!(
        run_command_bounded("/bin/kill", &args, 1_000),
        Ok((0, _, _))
    )
}

pub fn send_signal_to_pid(pid: u32, sig: &str) -> bool {
    if pid == 0 {
        return false;
    }
    let args = [format!("-{sig}"), pid.to_string()];
    matches!(
        run_command_bounded("/bin/kill", &args, 1_000),
        Ok((0, _, _))
    )
}

#[must_use]
pub fn parse_pid_list(raw_json: &str) -> Vec<u32> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
        .filter(|&pid| pid > 0)
        .take(64)
        .collect()
}

#[must_use]
pub fn parse_str_list(raw_json: &str) -> Vec<String> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .filter(|s| !s.is_empty())
        .take(64)
        .collect()
}

pub fn atomic_write_json(path: &Path, payload: &Value) -> CtlResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data.json");
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        random_hex_bytes(4)
    ));
    let mut encoded = serde_json::to_vec(payload)?;
    encoded.push(b'\n');
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&encoded)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ChatRow {
    pub conv_id: String,
    pub root_conv_id: String,
    pub mode: String,
    pub bucket: String,
    pub invocation_epoch: i64,
    pub turn_denial_count: i64,
    pub last_denied_epoch: i64,
    pub terminate_turn: i64,
    pub last_seen_step_count: i64,
    pub last_prompt_rules_hash: String,
    pub pinned: i64,
    pub user_note: String,
}

impl CoordinatorInner {
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        (self.clock_ms)()
    }

    pub fn reconcile_on_boot(&mut self) -> CtlResult<()> {
        self.prune_dead_pids()?;
        self.sync_all_active_hooks()?;
        self.sync_pixel_meta()
    }

    pub fn audit(&self, event: &str, conv_id: &str, detail: &Value) -> CtlResult<()> {
        let ts = self.now_ms();
        let encoded = serde_json::to_string(detail)?;
        self.conn.execute(
            "INSERT INTO audit_log (ts_ms, conv_id, tool_call_id, step_idx, event, detail_json) \
             VALUES (?1, ?2, '', -1, ?3, ?4)",
            params![ts, conv_id, event, encoded],
        )?;
        self.conn.execute(
            "DELETE FROM audit_log WHERE seq <= (SELECT MAX(seq) - ?1 FROM audit_log)",
            params![AUDIT_LOG_MAX_ROWS],
        )?;
        Ok(())
    }

    #[must_use]
    pub fn get_hook_rule_params(
        &self,
        template_type: &str,
        conv_id: Option<&str>,
    ) -> Option<Map<String, Value>> {
        if let Some(cid) = conv_id
            && !cid.is_empty()
            && let Ok(Some(raw)) = self
                .conn
                .query_row(
                    "SELECT params_json FROM rules \
                     WHERE enforcement = 'hook' AND template_type = ?1 \
                       AND scope = ?2 AND enabled = 1 \
                     ORDER BY updated_at_ms DESC LIMIT 1",
                    params![template_type, cid],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw)
        {
            return Some(map);
        }
        let raw = self
            .conn
            .query_row(
                "SELECT params_json FROM rules \
                 WHERE enforcement = 'hook' AND template_type = ?1 \
                   AND scope = 'global' AND enabled = 1 \
                 ORDER BY updated_at_ms DESC LIMIT 1",
                params![template_type],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()?;
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_object().cloned())
    }

    #[must_use]
    pub fn get_stuck_timeouts_ms(&self, conv_id: Option<&str>) -> (i64, i64) {
        let Some(params) = self.get_hook_rule_params("stuck_run_timeout", conv_id) else {
            return (DEFAULT_STUCK_TIMEOUT_MS, DEFAULT_MAX_LEASE_MS);
        };
        let idle_s = params
            .get("timeout_s")
            .and_then(Value::as_i64)
            .unwrap_or(600);
        let max_s = params
            .get("max_lease_s")
            .and_then(Value::as_i64)
            .unwrap_or(3_600);
        (idle_s.saturating_mul(1_000), max_s.saturating_mul(1_000))
    }

    #[must_use]
    pub fn load_thermal_latch(&self) -> bool {
        let raw = self
            .conn
            .query_row(
                "SELECT config_json FROM resources WHERE resource_id = 'pixel'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_else(|| "{}".to_owned());
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("thermal_recovery_active").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn get_thermal_bounds(&self, conv_id: Option<&str>) -> (bool, f64, f64) {
        let Some(params) = self.get_hook_rule_params("pixel_thermal_cooldown", conv_id) else {
            return (false, DEFAULT_GRANT_BELOW_C, DEFAULT_WARN_ABOVE_C);
        };
        let grant = params
            .get("grant_below_c")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_GRANT_BELOW_C);
        let warn = params
            .get("warn_above_c")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_WARN_ABOVE_C);
        (true, grant, warn)
    }

    pub fn update_thermal_latch(&mut self, temp: Option<f64>) -> CtlResult<()> {
        let (cool_enabled, grant_c, trigger_c) = self.get_thermal_bounds(None);
        let mut next_val = self.thermal_warning_active;
        if !cool_enabled {
            next_val = false;
        } else if let Some(t) = temp {
            if t >= trigger_c {
                next_val = true;
            } else if t < grant_c {
                next_val = false;
            }
        }
        if next_val != self.thermal_warning_active {
            self.thermal_warning_active = next_val;
            self.set_pixel_config_key("thermal_recovery_active", json!(next_val))?;
        }
        Ok(())
    }

    #[must_use]
    pub fn needs_thermal_recovery(
        &self,
        temp: Option<f64>,
        grant_below_c: f64,
        trigger_above_c: f64,
    ) -> bool {
        let Some(t) = temp else {
            return false;
        };
        if t >= trigger_above_c {
            return true;
        }
        self.thermal_warning_active && t >= grant_below_c
    }

    #[must_use]
    pub fn get_autopilot_caps(&self, conv_id: &str) -> Option<(i64, i64, i64)> {
        let params = self.get_hook_rule_params("autopilot_turn_cap", Some(conv_id))?;
        let d_turns = params
            .get("daily_turns")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_DAILY_TURNS_CAP);
        let d_sub = params
            .get("daily_subagents")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_DAILY_SUBAGENTS_CAP);
        let per_turn = params
            .get("per_turn_invocations")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_PER_TURN_INVOCATIONS_CAP);
        Some((d_turns, d_sub, per_turn))
    }

    pub fn get_chat_row(&self, conv_id: &str) -> CtlResult<Option<ChatRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, root_conv_id, mode, bucket, invocation_epoch, \
                 turn_denial_count, last_denied_epoch, terminate_turn, \
                 last_seen_step_count, last_prompt_rules_hash, pinned, user_note \
                 FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| {
                    Ok(ChatRow {
                        conv_id: r.get(0)?,
                        root_conv_id: r.get(1)?,
                        mode: r.get(2)?,
                        bucket: r.get(3)?,
                        invocation_epoch: r.get(4)?,
                        turn_denial_count: r.get(5)?,
                        last_denied_epoch: r.get(6)?,
                        terminate_turn: r.get(7)?,
                        last_seen_step_count: r.get(8)?,
                        last_prompt_rules_hash: r.get(9)?,
                        pinned: r.get(10)?,
                        user_note: r.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn ensure_chat(&mut self, conv_id: &str, resolve_remote: bool) -> CtlResult<ChatRow> {
        assert!(!conv_id.is_empty(), "conv_id must be non-empty");
        if let Some(existing) = self.get_chat_row(conv_id)? {
            return Ok(existing);
        }
        let mut root_id = conv_id.to_owned();
        let mut title = String::new();
        let mut project_id = String::new();
        let mut last_turn_ms: i64 = 0;
        if resolve_remote
            && let Ok(Some(summary)) = self
                .adapter
                .get_conversation(conv_id, GET_CONV_FAST_TIMEOUT_MS)
        {
            root_id = summary.root_conv_id;
            title = summary.title;
            project_id = summary.project_id;
            last_turn_ms = crate::adapter::parse_rfc3339_ms(&summary.update_time);
        }
        let ts = self.now_ms();
        self.conn.execute(
            "INSERT OR IGNORE INTO chats ( \
               conv_id, root_conv_id, title, project_id, mode, bucket, \
               last_activity_ms, last_turn_ms, daily_reset_day \
             ) VALUES (?1, ?2, ?3, ?4, 'unmanaged', 'idle', ?5, ?6, ?7)",
            params![
                conv_id,
                root_id,
                title,
                project_id,
                ts,
                last_turn_ms,
                today_utc()
            ],
        )?;
        let created = self
            .get_chat_row(conv_id)?
            .ok_or_else(|| CtlError::NotFound(format!("failed to insert chat {conv_id}")))?;
        if created.root_conv_id != conv_id {
            self.sync_pixel_meta()?;
        }
        Ok(created)
    }

    pub fn reset_daily_counters_if_needed(&self, conv_id: &str) -> CtlResult<()> {
        let today = today_utc();
        self.conn.execute(
            "UPDATE chats SET daily_auto_turns = 0, daily_auto_subagents = 0, \
             daily_reset_day = ?1 WHERE conv_id = ?2 AND daily_reset_day != ?1",
            params![today, conv_id],
        )?;
        Ok(())
    }

    pub fn should_have_active_hook(&self, conv_id: &str) -> bool {
        let chat = self
            .conn
            .query_row(
                "SELECT mode, terminate_turn, turn_denial_count FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten();
        let Some((mode, term, denials)) = chat else {
            return false;
        };
        if mode == "supervised" || mode == "autopilot" || term == 1 || denials > 0 {
            return true;
        }
        self.conn
            .query_row(
                "SELECT 1 FROM leases WHERE conv_id = ?1 AND state IN ('held', 'reserved') LIMIT 1",
                params![conv_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn sync_active_hook_sentinel(&self, conv_id: &str) {
        if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
            return;
        }
        let sentinel = self.active_hooks_dir.join(conv_id);
        if self.should_have_active_hook(conv_id) {
            if !sentinel.exists() {
                drop(fs::write(&sentinel, b""));
            }
        } else if sentinel.exists() {
            drop(fs::remove_file(&sentinel));
        }
    }

    pub fn sync_all_active_hooks(&self) -> CtlResult<()> {
        let mut keep = HashSet::new();
        let mut stmt = self.conn.prepare("SELECT conv_id FROM chats")?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        for cid in ids {
            if self.should_have_active_hook(&cid) {
                keep.insert(cid.clone());
                let sentinel = self.active_hooks_dir.join(&cid);
                if !sentinel.exists() {
                    drop(fs::write(&sentinel, b""));
                }
            }
        }
        if let Ok(entries) = fs::read_dir(&self.active_hooks_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !keep.contains(&name) {
                    drop(fs::remove_file(entry.path()));
                }
            }
        }
        Ok(())
    }

    pub fn read_pixel_config(&self) -> (bool, Option<String>, Map<String, Value>) {
        let row = self
            .conn
            .query_row(
                "SELECT paused_by_user, paused_holder_conv_id, config_json \
                 FROM resources WHERE resource_id = 'pixel'",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten();
        match row {
            Some((paused, holder, cfg_raw)) => {
                let cfg = serde_json::from_str::<Value>(&cfg_raw)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                (paused == 1, holder, cfg)
            }
            None => (false, None, Map::new()),
        }
    }

    pub fn set_pixel_config_key(&self, key: &str, value: Value) -> CtlResult<()> {
        let (_, _, mut cfg) = self.read_pixel_config();
        cfg.insert(key.to_owned(), value);
        let encoded = serde_json::to_string(&Value::Object(cfg))?;
        self.conn.execute(
            "UPDATE resources SET config_json = ?1, updated_at_ms = ?2 WHERE resource_id = 'pixel'",
            params![encoded, self.now_ms()],
        )?;
        Ok(())
    }

    pub fn record_apk_label(&self, sha256: &str, label: &str) -> CtlResult<()> {
        let (_, _, mut cfg) = self.read_pixel_config();
        let mut labels = cfg
            .get("apk_labels")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        labels.insert(sha256.to_owned(), json!(label));
        while labels.len() > 64 {
            if let Some(first_key) = labels.keys().next().cloned() {
                labels.remove(&first_key);
            } else {
                break;
            }
        }
        cfg.insert("apk_labels".to_owned(), Value::Object(labels));
        let encoded = serde_json::to_string(&Value::Object(cfg))?;
        self.conn.execute(
            "UPDATE resources SET config_json = ?1, updated_at_ms = ?2 WHERE resource_id = 'pixel'",
            params![encoded, self.now_ms()],
        )?;
        Ok(())
    }

    pub fn sync_pixel_meta(&self) -> CtlResult<()> {
        let (paused, _, cfg) = self.read_pixel_config();
        let serial = cfg
            .get("pixel_serial")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.last_snapshot.serial.clone());

        let active = self
            .conn
            .query_row(
                "SELECT conv_id, root_conv_id, state, tracked_pids_json, expires_at_ms \
                 FROM leases WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') \
                 ORDER BY granted_at_ms DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()?;

        let mut holder_root = None;
        let mut holder_ids = Vec::new();
        let mut state = "free".to_owned();
        let mut pids = Vec::new();
        let mut expires = 0;

        if let Some((cid, root_id, st, pids_json, exp)) = active {
            state = st;
            pids = parse_pid_list(&pids_json);
            expires = exp.unwrap_or(0);
            let mut set = HashSet::new();
            set.insert(root_id.clone());
            set.insert(cid);
            let mut stmt = self
                .conn
                .prepare("SELECT conv_id FROM chats WHERE root_conv_id = ?1 OR conv_id = ?1")?;
            let children = stmt.query_map(params![&root_id], |r| r.get::<_, String>(0))?;
            for child in children.flatten() {
                set.insert(child);
            }
            holder_ids = set.into_iter().collect();
            holder_ids.sort();
            holder_root = Some(root_id);
        }

        write_pixel_meta(
            &self.state_dir,
            &PixelMeta {
                holder_root_conv_id: holder_root,
                holder_conv_ids: holder_ids,
                state,
                paused_by_user: paused,
                pixel_serial: serial,
                tracked_pids: pids,
                expires_at_ms: expires,
                updated_at_ms: self.now_ms(),
            },
        )
    }

    pub fn prune_dead_pids(&self) -> CtlResult<()> {
        let mut stmt = self.conn.prepare(
            "SELECT lease_id, tracked_pids_json FROM leases WHERE state IN ('held', 'reserved')",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(Result::ok)
            .collect();
        for (lid, raw) in rows {
            let pids = parse_pid_list(&raw);
            let alive: Vec<u32> = pids.iter().copied().filter(|&p| pid_alive(p)).collect();
            if alive != pids {
                self.conn.execute(
                    "UPDATE leases SET tracked_pids_json = ?1 WHERE lease_id = ?2",
                    params![serde_json::to_string(&alive)?, lid],
                )?;
            }
        }
        Ok(())
    }

    pub fn ensure_resource_row(&self, resource_id: &str) -> CtlResult<(i64, i64, Option<String>)> {
        if !is_valid_resource_id(resource_id) {
            return Err(CtlError::Validation(format!(
                "invalid resource_id: {resource_id:?}"
            )));
        }
        let query = "SELECT slots, paused_by_user, paused_holder_conv_id \
                     FROM resources WHERE resource_id = ?1";
        if let Some(found) = self
            .conn
            .query_row(query, params![resource_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
        {
            return Ok(found);
        }
        self.conn.execute(
            "INSERT INTO resources ( \
               resource_id, slots, paused_by_user, config_json, active_snapshot_json, updated_at_ms \
             ) VALUES (?1, 1, 0, '{}', '{}', ?2)",
            params![resource_id, self.now_ms()],
        )?;
        Ok((1, 0, None))
    }

    #[must_use]
    pub fn get_start_use_timeout_ms(&self, conv_id: Option<&str>) -> Option<i64> {
        let params = self.get_hook_rule_params("pixel_start_use_timeout", conv_id)?;
        let timeout_s = params
            .get("timeout_s")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_START_USE_TIMEOUT_MS / 1_000);
        Some(timeout_s.saturating_mul(1_000))
    }

    pub fn get_idle_kill_grace_ms(&self, conv_id: &str) -> i64 {
        let Some(params) = self.get_hook_rule_params("pixel_idle_kill", Some(conv_id)) else {
            return DEFAULT_IDLE_GRACE_MS;
        };
        params
            .get("grace_s")
            .and_then(Value::as_i64)
            .unwrap_or(45)
            .saturating_mul(1_000)
    }

    pub fn has_pending_queue_or_lease(&self, conv_id: &str) -> bool {
        let q = self
            .conn
            .query_row(
                "SELECT 1 FROM chat_queue WHERE conv_id = ?1 AND state = 'pending' LIMIT 1",
                params![conv_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some();
        if q {
            return true;
        }
        self.conn
            .query_row(
                "SELECT 1 FROM leases WHERE conv_id = ?1 AND state IN ('held', 'reserved') LIMIT 1",
                params![conv_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn cleanup_winlator_if_enabled(&self, force: bool) -> CtlResult<Vec<String>> {
        let params = self.get_hook_rule_params("pixel_idle_kill", None);
        if !force && params.is_none() {
            return Ok(Vec::new());
        }
        let prefix = params
            .as_ref()
            .and_then(|p| p.get("package_prefix"))
            .and_then(Value::as_str)
            .unwrap_or("winlator");
        let Some(serial) = self.last_snapshot.serial.as_deref() else {
            return Ok(Vec::new());
        };
        if self.last_snapshot.adb_state != "device" {
            return Ok(Vec::new());
        }
        let stopped = self.prober.stop_winlator(serial, prefix);
        if !stopped.is_empty() {
            self.audit(
                "winlator_stopped",
                "",
                &json!({ "packages": stopped, "serial": serial }),
            )?;
        }
        Ok(stopped)
    }

    pub fn can_wake_chat(&self, conv_id: &str) -> (bool, String) {
        let mode = self
            .conn
            .query_row(
                "SELECT mode FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default();
        if mode != "supervised" && mode != "autopilot" {
            return (false, "chat is not enrolled (unmanaged/exempt)".to_owned());
        }
        if let Ok(Some(summary)) = self.adapter.get_conversation(conv_id, 1_000)
            && summary.archived
        {
            return (false, "chat is archived".to_owned());
        }
        if self.adapter.transcript_line_count(conv_id) == 0 {
            return (false, "chat has 0 prior turns".to_owned());
        }
        (true, String::new())
    }

    pub fn safe_wake_system(&self, conv_id: &str, title: &str, body: &str) -> bool {
        let (ok, why) = self.can_wake_chat(conv_id);
        if !ok {
            drop(self.audit("wake_refused", conv_id, &json!({ "reason": why })));
            return false;
        }
        if let Err(err) = self.adapter.wake_chat_system(conv_id, title, body) {
            drop(self.audit("wake_failed", conv_id, &json!({ "error": err.to_string() })));
            return false;
        }
        drop(self.audit("wake_sent", conv_id, &json!({ "title": title })));
        true
    }

    pub fn park_needs_human(&self, conv_id: &str, reason: &str, dedup_key: &str) -> CtlResult<()> {
        let ts = self.now_ms();
        let trimmed_reason = truncate_chars(reason, INCIDENT_SUMMARY_MAX_CHARS);
        let trimmed_key = truncate_chars(dedup_key, 80);
        self.conn.execute(
            "UPDATE chats SET bucket = 'needs_human', needs_human_reason = ?1, \
             needs_human_dedup_key = ?2, last_activity_ms = ?3 WHERE conv_id = ?4",
            params![trimmed_reason, trimmed_key, ts, conv_id],
        )?;
        let _id = self.raise_incident(
            &trimmed_key,
            "needs_human",
            &trimmed_reason,
            &[conv_id.to_owned()],
        )?;
        Ok(())
    }

    fn incident_chat_labels(&self, affected: &[String]) -> Vec<String> {
        let mut labels = Vec::new();
        for cid in affected.iter().take(4) {
            let title = self
                .conn
                .query_row(
                    "SELECT title FROM chats WHERE conv_id = ?1",
                    params![cid],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default();
            let short = cid.get(..8).unwrap_or(cid);
            if title.trim().is_empty() {
                labels.push(short.to_owned());
            } else {
                labels.push(format!("{} ({short})", title.trim()));
            }
        }
        labels
    }

    pub fn raise_incident(
        &self,
        dedup_key: &str,
        kind: &str,
        summary: &str,
        affected: &[String],
    ) -> CtlResult<i64> {
        let ts = self.now_ms();
        let short_summary = truncate_chars(summary, INCIDENT_SUMMARY_MAX_CHARS);
        let aff_slice: Vec<&String> = affected.iter().take(20).collect();
        let aff_json = serde_json::to_string(&aff_slice)?;

        let existing = self
            .conn
            .query_row(
                "SELECT incident_id, state, snooze_until_ms FROM incidents \
                 WHERE dedup_key = ?1 AND state IN ('open', 'snoozed') \
                 ORDER BY incident_id DESC LIMIT 1",
                params![dedup_key],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((inc_id, state, snooze_until)) = existing {
            if state == "snoozed" && snooze_until.unwrap_or(0) > ts {
                return Ok(inc_id);
            }
            self.conn.execute(
                "UPDATE incidents SET state = 'open', summary = ?1, \
                 affected_conv_ids_json = ?2, updated_at_ms = ?3 WHERE incident_id = ?4",
                params![short_summary, aff_json, ts, inc_id],
            )?;
            return Ok(inc_id);
        }

        self.conn.execute(
            "INSERT INTO incidents ( \
               dedup_key, kind, summary, affected_conv_ids_json, state, created_at_ms, updated_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6)",
            params![dedup_key, kind, short_summary, aff_json, ts, ts],
        )?;
        let inc_id = self.conn.last_insert_rowid();
        assert!(
            inc_id > 0,
            "incident insert must return positive incident_id"
        );
        let labels = self.incident_chat_labels(affected);
        let suffix = if labels.is_empty() {
            dedup_key.to_owned()
        } else {
            labels.join(", ")
        };
        self.emit_alert_event(
            inc_id,
            "raise",
            &format!("[{kind}] {suffix}"),
            &short_summary,
        )?;
        Ok(inc_id)
    }

    pub fn resolve_incidents_by_kind(&self, kind: &str) -> CtlResult<()> {
        let ts = self.now_ms();
        let mut stmt = self.conn.prepare(
            "SELECT incident_id FROM incidents WHERE kind = ?1 AND state IN ('open', 'snoozed')",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![kind], |r| r.get::<_, i64>(0))?
            .filter_map(Result::ok)
            .collect();
        for inc_id in ids {
            self.conn.execute(
                "UPDATE incidents SET state = 'resolved', updated_at_ms = ?1 WHERE incident_id = ?2",
                params![ts, inc_id],
            )?;
            self.emit_alert_event(inc_id, "resolve", "Resolved", "")?;
        }
        Ok(())
    }

    pub fn emit_alert_event(
        &self,
        incident_id: i64,
        ev_type: &str,
        title: &str,
        body: &str,
    ) -> CtlResult<()> {
        let snooze_m = self
            .get_hook_rule_params("alert_debounce", None)
            .and_then(|p| p.get("snooze_minutes").and_then(Value::as_i64))
            .unwrap_or(DEFAULT_ALERT_SNOOZE_MIN);
        let payload = json!({
            "schemaVersion": 1,
            "incidentId": incident_id,
            "dedupKey": format!("inc_{incident_id}"),
            "type": ev_type,
            "title": truncate_chars(title, 160),
            "body": truncate_chars(body, INCIDENT_SUMMARY_MAX_CHARS),
            "actions": ["dismiss", "snooze", "pause", "resume"],
            "snoozeMinutes": snooze_m,
            "createdAt": utc_now_iso(),
        });
        let ev_file = self
            .state_dir
            .join("alerts")
            .join("events")
            .join(format!("{incident_id:08}-{ev_type}.json"));
        atomic_write_json(&ev_file, &payload)
    }
}
