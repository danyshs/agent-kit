//! Staged SQLite v1..v7 migrations, permissions, and closed-template rule validation.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use crate::model::{
    CtlError, CtlResult, GAME_NAME_MAX_CHARS, HookTemplate, PROMPT_RULE_MAX_CHARS, RuleEnforcement,
    RuleRecord, SCHEMA_VERSION, now_ms,
};

static SHA256_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{64}$").expect("invariant: static sha256 regex compiles")
});
static RESOURCE_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._:-]{0,127}$")
        .expect("invariant: static resource_id regex compiles")
});
static PACKAGE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-zA-Z][a-zA-Z0-9_]*(\.[a-zA-Z0-9_]+)+$")
        .expect("invariant: static package regex compiles")
});

const VALID_RULE_CATEGORIES: &[&str] = &[
    "resource",
    "handoff",
    "autopilot",
    "park",
    "alert",
    "safety_floor",
];
const ALLOWED_EGM_STAGES: &[&str] = &["egm-draft", "egm-review", "egm-resolve"];

const V1_DDL: &str = r"
CREATE TABLE IF NOT EXISTS chats (
  conv_id TEXT PRIMARY KEY,
  root_conv_id TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  project_id TEXT NOT NULL DEFAULT '',
  mode TEXT NOT NULL DEFAULT 'unmanaged'
    CHECK(mode IN ('unmanaged','exempt','supervised','autopilot')),
  bucket TEXT NOT NULL DEFAULT 'idle'
    CHECK(bucket IN ('active','auto_queued','needs_human','idle')),
  needs_human_reason TEXT NOT NULL DEFAULT '',
  needs_human_dedup_key TEXT NOT NULL DEFAULT '',
  last_prompt_rules_hash TEXT NOT NULL DEFAULT '',
  last_seen_step_count INTEGER NOT NULL DEFAULT 0,
  invocation_epoch INTEGER NOT NULL DEFAULT 0,
  turn_denial_count INTEGER NOT NULL DEFAULT 0,
  last_denied_epoch INTEGER NOT NULL DEFAULT -1,
  terminate_turn INTEGER NOT NULL DEFAULT 0 CHECK(terminate_turn IN (0,1)),
  enrolled_at_ms INTEGER,
  last_activity_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS resources (
  resource_id TEXT PRIMARY KEY,
  slots INTEGER NOT NULL CHECK(slots >= 1),
  paused_by_user INTEGER NOT NULL DEFAULT 0 CHECK(paused_by_user IN (0,1)),
  paused_holder_conv_id TEXT,
  config_json TEXT NOT NULL DEFAULT '{}',
  active_snapshot_json TEXT NOT NULL DEFAULT '{}',
  updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS leases (
  lease_id TEXT PRIMARY KEY,
  resource_id TEXT NOT NULL REFERENCES resources(resource_id),
  conv_id TEXT NOT NULL,
  root_conv_id TEXT NOT NULL,
  state TEXT NOT NULL
    CHECK(state IN ('queued','reserved','held','released','expired','preempted')),
  needs_cooled_temp INTEGER NOT NULL DEFAULT 1 CHECK(needs_cooled_temp IN (0,1)),
  priority INTEGER NOT NULL DEFAULT 0,
  tracked_pids_json TEXT NOT NULL DEFAULT '[]',
  wake_retries INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  granted_at_ms INTEGER,
  heartbeat_at_ms INTEGER,
  expires_at_ms INTEGER,
  wake_sent_at_ms INTEGER,
  wake_acked_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_leases_res_state
  ON leases(resource_id, state, priority DESC, created_at_ms ASC);

CREATE TABLE IF NOT EXISTS rules (
  rule_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  enforcement TEXT NOT NULL CHECK(enforcement IN ('hook','prompt')),
  category TEXT NOT NULL
    CHECK(category IN ('resource','handoff','autopilot','park','alert','safety_floor')),
  scope TEXT NOT NULL DEFAULT 'global',
  template_type TEXT NOT NULL DEFAULT '',
  params_json TEXT NOT NULL DEFAULT '{}',
  prompt_text TEXT NOT NULL DEFAULT '' CHECK(length(prompt_text) <= 400),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
  locked INTEGER NOT NULL DEFAULT 0 CHECK(locked IN (0,1)),
  preset_pack TEXT NOT NULL DEFAULT '',
  updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  ts_ms INTEGER NOT NULL,
  conv_id TEXT NOT NULL DEFAULT '',
  tool_call_id TEXT NOT NULL DEFAULT '',
  step_idx INTEGER NOT NULL DEFAULT -1,
  event TEXT NOT NULL,
  detail_json TEXT NOT NULL DEFAULT '{}'
);
";

const V2_DDL: &str = r"
CREATE TABLE IF NOT EXISTS chat_queue (
  item_id TEXT PRIMARY KEY,
  conv_id TEXT NOT NULL REFERENCES chats(conv_id),
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('prompt','egm_stage','veto_reopen')),
  payload_text TEXT NOT NULL CHECK(length(payload_text) <= 2000),
  prearmed INTEGER NOT NULL DEFAULT 0 CHECK(prearmed IN (0,1)),
  state TEXT NOT NULL CHECK(state IN ('pending','dispatched','done','canceled')),
  created_at_ms INTEGER NOT NULL,
  dispatched_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_chat_queue_conv_state
  ON chat_queue(conv_id, state, seq ASC);

CREATE TABLE IF NOT EXISTS veto_receipts (
  receipt_id TEXT PRIMARY KEY,
  conv_id TEXT NOT NULL,
  decision_summary TEXT NOT NULL CHECK(length(decision_summary) <= 240),
  tradeoff_summary TEXT NOT NULL CHECK(length(tradeoff_summary) <= 240),
  target_ref TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL CHECK(status IN ('adopted','vetoed')),
  created_at_ms INTEGER NOT NULL
);
";

const V3_DDL: &str = r"
CREATE TABLE IF NOT EXISTS incidents (
  incident_id INTEGER PRIMARY KEY AUTOINCREMENT,
  dedup_key TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('pixel_unavailable','stuck_run','needs_human')),
  summary TEXT NOT NULL,
  affected_conv_ids_json TEXT NOT NULL DEFAULT '[]',
  state TEXT NOT NULL CHECK(state IN ('open','snoozed','dismissed','resolved')),
  snooze_until_ms INTEGER,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_incidents_dedup_state
  ON incidents(dedup_key, state);
";

const V5_CHATS_DDL: &str = r"
CREATE TABLE chats_v5 (
  conv_id TEXT PRIMARY KEY,
  root_conv_id TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  project_id TEXT NOT NULL DEFAULT '',
  mode TEXT NOT NULL DEFAULT 'unmanaged'
    CHECK(mode IN ('unmanaged','exempt','supervised','autopilot')),
  bucket TEXT NOT NULL DEFAULT 'idle'
    CHECK(bucket IN ('active','auto_queued','needs_human','idle')),
  needs_human_reason TEXT NOT NULL DEFAULT '',
  needs_human_dedup_key TEXT NOT NULL DEFAULT '',
  last_prompt_rules_hash TEXT NOT NULL DEFAULT '',
  last_seen_step_count INTEGER NOT NULL DEFAULT 0,
  invocation_epoch INTEGER NOT NULL DEFAULT 0,
  turn_denial_count INTEGER NOT NULL DEFAULT 0,
  last_denied_epoch INTEGER NOT NULL DEFAULT -1,
  terminate_turn INTEGER NOT NULL DEFAULT 0 CHECK(terminate_turn IN (0,1)),
  enrolled_at_ms INTEGER,
  last_activity_ms INTEGER NOT NULL,
  daily_auto_turns INTEGER NOT NULL DEFAULT 0,
  daily_auto_subagents INTEGER NOT NULL DEFAULT 0,
  daily_reset_day TEXT NOT NULL DEFAULT '',
  last_turn_ms INTEGER NOT NULL DEFAULT 0,
  pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1)),
  user_note TEXT NOT NULL DEFAULT '' CHECK(length(user_note) <= 240),
  audit_verdict TEXT NOT NULL DEFAULT '' CHECK(audit_verdict IN (
    '','active','waiting_phone','needs_input','ready','superseded','done','stale'
  )),
  audit_summary TEXT NOT NULL DEFAULT '' CHECK(length(audit_summary) <= 240),
  audit_at_ms INTEGER NOT NULL DEFAULT 0
)
";

const V5_CHAT_COLS: &str = "conv_id, root_conv_id, title, project_id, mode, bucket, \
needs_human_reason, needs_human_dedup_key, last_prompt_rules_hash, last_seen_step_count, \
invocation_epoch, turn_denial_count, last_denied_epoch, terminate_turn, enrolled_at_ms, \
last_activity_ms, daily_auto_turns, daily_auto_subagents, daily_reset_day, last_turn_ms, \
pinned, user_note, audit_verdict, audit_summary, audit_at_ms";

#[must_use]
pub fn is_valid_resource_id(raw: &str) -> bool {
    RESOURCE_ID_RE.is_match(raw)
}

#[must_use]
pub fn is_valid_package_name(raw: &str) -> bool {
    PACKAGE_NAME_RE.is_match(raw)
}

pub fn validate_hex_sha256(value: &str) -> CtlResult<String> {
    let cleaned = value.trim().to_ascii_lowercase();
    if !SHA256_RE.is_match(&cleaned) {
        return Err(CtlError::Validation(format!(
            "invalid sha256 digest: {value:?}"
        )));
    }
    Ok(cleaned)
}

pub fn validate_game_name(value: Option<&Value>) -> CtlResult<String> {
    let Some(val) = value else {
        return Ok(String::new());
    };
    if val.is_null() {
        return Ok(String::new());
    }
    let Some(raw) = val.as_str() else {
        return Err(CtlError::Validation(
            "game_name must be a string or null".to_owned(),
        ));
    };
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().any(char::is_control) {
        return Err(CtlError::Validation(
            "game_name must not contain control characters".to_owned(),
        ));
    }
    let char_count = cleaned.chars().count();
    if char_count > GAME_NAME_MAX_CHARS {
        return Err(CtlError::Validation(format!(
            "game_name exceeds max length {GAME_NAME_MAX_CHARS} ({char_count})"
        )));
    }
    Ok(cleaned)
}

fn require_str(obj: &Map<String, Value>, key: &str, max_len: usize) -> CtlResult<String> {
    let Some(raw) = obj.get(key).and_then(Value::as_str) else {
        return Err(CtlError::Validation(format!("{key} must be a string")));
    };
    let text = raw.trim().to_owned();
    let count = text.chars().count();
    if count > max_len {
        return Err(CtlError::Validation(format!(
            "{key} exceeds max length {max_len} ({count})"
        )));
    }
    Ok(text)
}

fn require_i64_range(obj: &Map<String, Value>, key: &str, low: i64, high: i64) -> CtlResult<i64> {
    let Some(raw) = obj.get(key) else {
        return Err(CtlError::Validation(format!("{key} must be an integer")));
    };
    if raw.is_boolean() {
        return Err(CtlError::Validation(format!("{key} must be an integer")));
    }
    let Some(val) = raw.as_i64() else {
        return Err(CtlError::Validation(format!("{key} must be an integer")));
    };
    if val < low || val > high {
        return Err(CtlError::Validation(format!(
            "{key} must be in [{low}, {high}], got {val}"
        )));
    }
    Ok(val)
}

fn require_f64_range(obj: &Map<String, Value>, key: &str, low: f64, high: f64) -> CtlResult<f64> {
    let Some(raw) = obj.get(key) else {
        return Err(CtlError::Validation(format!("{key} must be a number")));
    };
    if raw.is_boolean() {
        return Err(CtlError::Validation(format!("{key} must be a number")));
    }
    let Some(val) = raw.as_f64() else {
        return Err(CtlError::Validation(format!("{key} must be a number")));
    };
    if !val.is_finite() || val < low || val > high {
        return Err(CtlError::Validation(format!(
            "{key} must be in [{low}, {high}], got {val}"
        )));
    }
    Ok(val)
}

fn validate_resource_lease_params(params: &Map<String, Value>) -> CtlResult<Value> {
    let res_id = require_str(params, "resource_id", 128)?;
    if !is_valid_resource_id(&res_id) {
        return Err(CtlError::Validation(format!(
            "invalid resource_id: {res_id:?}"
        )));
    }
    let slots = require_i64_range(params, "slots", 1, 64)?;
    let apk_pkg = match params.get("apk_package") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if is_valid_package_name(s.trim()) => {
            Value::String(s.trim().to_owned())
        }
        Some(other) => {
            return Err(CtlError::Validation(format!(
                "invalid apk_package: {other}"
            )));
        }
    };
    Ok(json!({ "apk_package": apk_pkg, "resource_id": res_id, "slots": slots }))
}

fn validate_egm_stages(params: &Map<String, Value>) -> CtlResult<Value> {
    let Some(raw_stages) = params.get("allowed_stages").and_then(Value::as_array) else {
        return Err(CtlError::Validation(
            "allowed_stages must be a non-empty list".to_owned(),
        ));
    };
    if raw_stages.is_empty() {
        return Err(CtlError::Validation(
            "allowed_stages must be a non-empty list".to_owned(),
        ));
    }
    let mut stages: Vec<String> = Vec::with_capacity(raw_stages.len().min(8));
    for item in raw_stages.iter().take(8) {
        let Some(s) = item.as_str() else {
            return Err(CtlError::Validation(format!(
                "invalid prearmed stage: {item}"
            )));
        };
        if !ALLOWED_EGM_STAGES.contains(&s) {
            return Err(CtlError::Validation(format!(
                "invalid prearmed stage: {s:?}"
            )));
        }
        if !stages.iter().any(|existing| existing == s) {
            stages.push(s.to_owned());
        }
    }
    Ok(json!({ "allowed_stages": stages }))
}

fn validate_pixel_hook_params(
    template: HookTemplate,
    params: &Map<String, Value>,
) -> Option<CtlResult<Value>> {
    let res = match template {
        HookTemplate::PixelIdleKill => (|| {
            let grace_s = require_i64_range(params, "grace_s", 5, 300)?;
            let prefix = require_str(params, "package_prefix", 128)?;
            if prefix != "winlator" && !is_valid_package_name(&prefix) {
                return Err(CtlError::Validation(format!(
                    "invalid package_prefix: {prefix:?}"
                )));
            }
            Ok(json!({ "grace_s": grace_s, "package_prefix": prefix }))
        })(),
        HookTemplate::PixelStartUseTimeout => (|| {
            let timeout_s = require_i64_range(params, "timeout_s", 30, 600)?;
            Ok(json!({ "timeout_s": timeout_s }))
        })(),
        HookTemplate::PixelScreenDim => (|| {
            let brightness = require_i64_range(params, "brightness", 0, 255)?;
            Ok(json!({ "brightness": brightness }))
        })(),
        HookTemplate::PixelThermalCooldown => (|| {
            let grant_c = require_f64_range(params, "grant_below_c", 20.0, 55.0)?;
            let warn_c = require_f64_range(params, "warn_above_c", 25.0, 65.0)?;
            if warn_c <= grant_c {
                return Err(CtlError::Validation(
                    "warn_above_c must exceed grant_below_c".to_owned(),
                ));
            }
            Ok(json!({ "grant_below_c": grant_c, "warn_above_c": warn_c }))
        })(),
        HookTemplate::PixelUnplannedAutoresume => (|| {
            let Some(enabled) = params.get("enabled").and_then(Value::as_bool) else {
                return Err(CtlError::Validation(
                    "pixel_unplanned_autoresume.enabled must be bool".to_owned(),
                ));
            };
            Ok(json!({ "enabled": enabled }))
        })(),
        HookTemplate::ResourceLease
        | HookTemplate::StuckRunTimeout
        | HookTemplate::AutopilotTurnCap
        | HookTemplate::PrearmedEgmAdvance
        | HookTemplate::AlertDebounce => return None,
    };
    Some(res)
}

fn validate_hook_params(template: HookTemplate, params: &Map<String, Value>) -> CtlResult<Value> {
    if let Some(pixel_res) = validate_pixel_hook_params(template, params) {
        return pixel_res;
    }
    match template {
        HookTemplate::ResourceLease => validate_resource_lease_params(params),
        HookTemplate::StuckRunTimeout => {
            let timeout_s = require_i64_range(params, "timeout_s", 60, 3600)?;
            let max_lease_s = require_i64_range(params, "max_lease_s", 600, 14400)?;
            if max_lease_s < timeout_s {
                return Err(CtlError::Validation(
                    "max_lease_s must be >= timeout_s".to_owned(),
                ));
            }
            Ok(json!({ "max_lease_s": max_lease_s, "timeout_s": timeout_s }))
        }
        HookTemplate::AutopilotTurnCap => {
            let daily_turns = require_i64_range(params, "daily_turns", 1, 100)?;
            let daily_subagents = require_i64_range(params, "daily_subagents", 1, 50)?;
            let per_turn = require_i64_range(params, "per_turn_invocations", 5, 60)?;
            Ok(json!({
                "daily_subagents": daily_subagents,
                "daily_turns": daily_turns,
                "per_turn_invocations": per_turn
            }))
        }
        HookTemplate::PrearmedEgmAdvance => validate_egm_stages(params),
        HookTemplate::AlertDebounce => {
            let blocked_s = require_i64_range(params, "blocked_seconds", 15, 600)?;
            let snooze_m = require_i64_range(params, "snooze_minutes", 5, 240)?;
            Ok(json!({ "blocked_seconds": blocked_s, "snooze_minutes": snooze_m }))
        }
        HookTemplate::PixelIdleKill
        | HookTemplate::PixelStartUseTimeout
        | HookTemplate::PixelScreenDim
        | HookTemplate::PixelThermalCooldown
        | HookTemplate::PixelUnplannedAutoresume => {
            unreachable!("pixel templates handled by validate_pixel_hook_params")
        }
    }
}

fn canonical_json(value: &Value) -> CtlResult<String> {
    if let Value::Object(map) = value {
        let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
        return Ok(serde_json::to_string(&sorted)?);
    }
    Ok(serde_json::to_string(value)?)
}

fn parse_enabled_flag(rule: &Map<String, Value>) -> CtlResult<i64> {
    match rule.get("enabled") {
        None => Ok(1),
        Some(Value::Bool(flag)) => Ok(i64::from(*flag)),
        Some(Value::Number(num)) if num.as_i64() == Some(0) => Ok(0),
        Some(Value::Number(num)) if num.as_i64() == Some(1) => Ok(1),
        Some(_) => Err(CtlError::Validation(
            "enabled must be 0, 1, or bool".to_owned(),
        )),
    }
}

fn parse_hook_rule_params(rule: &Map<String, Value>) -> CtlResult<(String, String)> {
    let template_str = require_str(rule, "template_type", 64)?;
    let template = HookTemplate::parse(&template_str)?;
    let parsed_val: Value = match rule.get("params_json") {
        None => json!({}),
        Some(Value::String(raw)) => serde_json::from_str(raw)
            .map_err(|err| CtlError::Validation(format!("invalid params_json: {err}")))?,
        Some(val) => val.clone(),
    };
    let Some(params_obj) = parsed_val.as_object() else {
        return Err(CtlError::Validation(
            "params_json must decode to a JSON object".to_owned(),
        ));
    };
    let cleaned = validate_hook_params(template, params_obj)?;
    Ok((template.as_str().to_owned(), canonical_json(&cleaned)?))
}

fn validate_rule_header(
    rule: &Map<String, Value>,
) -> CtlResult<(String, String, RuleEnforcement, String, String, i64, String)> {
    let rule_id = require_str(rule, "rule_id", 128)?;
    if rule_id.is_empty() || !is_valid_resource_id(&rule_id) {
        return Err(CtlError::Validation(format!(
            "invalid rule_id: {rule_id:?}"
        )));
    }
    let name = require_str(rule, "name", 120)?;
    if name.is_empty() {
        return Err(CtlError::Validation(
            "rule name must be non-empty".to_owned(),
        ));
    }
    let enforcement = RuleEnforcement::parse(&require_str(rule, "enforcement", 16)?)?;
    let category = require_str(rule, "category", 32)?;
    if !VALID_RULE_CATEGORIES.contains(&category.as_str()) || category == "safety_floor" {
        return Err(CtlError::Validation(format!(
            "invalid mutable category: {category:?}"
        )));
    }
    let scope = match rule.get("scope") {
        Some(_) => {
            let s = require_str(rule, "scope", 128)?;
            if s.is_empty() { "global".to_owned() } else { s }
        }
        None => "global".to_owned(),
    };
    if matches!(
        rule.get("locked"),
        Some(Value::Bool(true) | Value::Number(_))
    ) && rule.get("locked").and_then(Value::as_i64) != Some(0)
    {
        return Err(CtlError::Validation(
            "cannot create or mutate locked safety-floor rows".to_owned(),
        ));
    }
    let enabled = parse_enabled_flag(rule)?;
    let preset_pack = if rule.contains_key("preset_pack") {
        require_str(rule, "preset_pack", 64)?
    } else {
        String::new()
    };
    Ok((
        rule_id,
        name,
        enforcement,
        category,
        scope,
        enabled,
        preset_pack,
    ))
}

pub fn validate_rule_payload(rule: &Map<String, Value>) -> CtlResult<RuleRecord> {
    let (rule_id, name, enforcement, category, scope, enabled, preset_pack) =
        validate_rule_header(rule)?;
    match enforcement {
        RuleEnforcement::Hook => {
            let (template_type, params_json) = parse_hook_rule_params(rule)?;
            Ok(RuleRecord {
                rule_id,
                name,
                enforcement: enforcement.as_str().to_owned(),
                category,
                scope,
                template_type,
                params_json,
                prompt_text: String::new(),
                enabled,
                locked: 0,
                preset_pack,
            })
        }
        RuleEnforcement::Prompt => {
            let prompt_text = require_str(rule, "prompt_text", PROMPT_RULE_MAX_CHARS)?;
            if prompt_text.is_empty() {
                return Err(CtlError::Validation(
                    "prompt rule requires non-empty prompt_text".to_owned(),
                ));
            }
            Ok(RuleRecord {
                rule_id,
                name,
                enforcement: enforcement.as_str().to_owned(),
                category,
                scope,
                template_type: String::new(),
                params_json: "{}".to_owned(),
                prompt_text,
                enabled,
                locked: 0,
                preset_pack,
            })
        }
    }
}

fn locked_safety_seeds() -> [RuleRecord; 5] {
    [
        RuleRecord {
            rule_id: "no_git_push".to_owned(),
            name: "No Autonomous Git Push".to_owned(),
            enforcement: "prompt".to_owned(),
            category: "safety_floor".to_owned(),
            scope: "global".to_owned(),
            template_type: String::new(),
            params_json: "{}".to_owned(),
            prompt_text: "Never run git push or create/update remote PRs autonomously.".to_owned(),
            enabled: 1,
            locked: 1,
            preset_pack: String::new(),
        },
        RuleRecord {
            rule_id: "no_destructive_delete".to_owned(),
            name: "No Destructive Deletes".to_owned(),
            enforcement: "prompt".to_owned(),
            category: "safety_floor".to_owned(),
            scope: "global".to_owned(),
            template_type: String::new(),
            params_json: "{}".to_owned(),
            prompt_text:
                "Never delete branches, worktrees, or data without explicit human confirmation."
                    .to_owned(),
            enabled: 1,
            locked: 1,
            preset_pack: String::new(),
        },
        RuleRecord {
            rule_id: "no_resurrection".to_owned(),
            name: "Zero Chat Resurrection".to_owned(),
            enforcement: "hook".to_owned(),
            category: "safety_floor".to_owned(),
            scope: "global".to_owned(),
            template_type: "safety_floor".to_owned(),
            params_json: r#"{"invariant": "no_resurrection"}"#.to_owned(),
            prompt_text: String::new(),
            enabled: 1,
            locked: 1,
            preset_pack: String::new(),
        },
        RuleRecord {
            rule_id: "no_discord_exec".to_owned(),
            name: "No Arbitrary Discord Commands".to_owned(),
            enforcement: "hook".to_owned(),
            category: "safety_floor".to_owned(),
            scope: "global".to_owned(),
            template_type: "safety_floor".to_owned(),
            params_json: r#"{"invariant": "no_discord_exec"}"#.to_owned(),
            prompt_text: String::new(),
            enabled: 1,
            locked: 1,
            preset_pack: String::new(),
        },
        RuleRecord {
            rule_id: "human_spec_approval".to_owned(),
            name: "Human Spec Sign-Off Only".to_owned(),
            enforcement: "hook".to_owned(),
            category: "safety_floor".to_owned(),
            scope: "global".to_owned(),
            template_type: "safety_floor".to_owned(),
            params_json: r#"{"invariant": "human_spec_approval"}"#.to_owned(),
            prompt_text: String::new(),
            enabled: 1,
            locked: 1,
            preset_pack: String::new(),
        },
    ]
}

fn table_columns(conn: &Connection, table: &str) -> CtlResult<HashSet<String>> {
    assert!(
        table == "chats" || table == "leases",
        "table_columns only inspects allowlisted tables, got {table}"
    );
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for item in rows {
        cols.insert(item?);
    }
    Ok(cols)
}

fn apply_v2_v4_columns(conn: &Connection, table: &str, cols_def: &[(&str, &str)]) -> CtlResult<()> {
    let existing = table_columns(conn, table)?;
    for (col_name, col_def) in cols_def {
        if !existing.contains(*col_name) {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {col_name} {col_def}"
            ))?;
        }
    }
    Ok(())
}

fn apply_v5_waiting_phone(conn: &Connection) -> CtlResult<()> {
    conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE;")?;
    let step = (|| -> CtlResult<()> {
        conn.execute_batch("DROP TABLE IF EXISTS chats_v5;")?;
        conn.execute_batch(V5_CHATS_DDL)?;
        conn.execute_batch(&format!(
            "INSERT INTO chats_v5 ({V5_CHAT_COLS}) SELECT {V5_CHAT_COLS} FROM chats;"
        ))?;
        conn.execute_batch("DROP TABLE chats; ALTER TABLE chats_v5 RENAME TO chats; COMMIT;")?;
        Ok(())
    })();
    if let Err(err) = step {
        drop(conn.execute_batch("ROLLBACK; PRAGMA foreign_keys = ON;"));
        return Err(err);
    }
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let fk_err = fk_stmt.exists([])?;
    assert!(!fk_err, "v5 migration broke SQLite foreign keys");
    Ok(())
}

fn seed_defaults(conn: &Connection, ts_ms: i64) -> CtlResult<()> {
    conn.execute(
        "INSERT OR IGNORE INTO resources (
           resource_id, slots, paused_by_user, paused_holder_conv_id,
           config_json, active_snapshot_json, updated_at_ms
         ) VALUES ('pixel', 1, 0, NULL, '{}', '{}', ?1)",
        params![ts_ms],
    )?;
    for seed in locked_safety_seeds() {
        conn.execute(
            "INSERT OR IGNORE INTO rules (
               rule_id, name, enforcement, category, scope, template_type,
               params_json, prompt_text, enabled, locked, preset_pack, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                seed.rule_id,
                seed.name,
                seed.enforcement,
                seed.category,
                seed.scope,
                seed.template_type,
                seed.params_json,
                seed.prompt_text,
                seed.enabled,
                seed.locked,
                seed.preset_pack,
                ts_ms,
            ],
        )?;
    }
    Ok(())
}

fn run_v1_to_v4_migrations(
    conn: &Connection,
    mut current_version: i32,
    target_version: i32,
    ts_ms: i64,
) -> CtlResult<i32> {
    if current_version < 1 && target_version >= 1 {
        conn.execute_batch(V1_DDL)?;
        seed_defaults(conn, ts_ms)?;
        conn.execute_batch("PRAGMA user_version = 1;")?;
        current_version = 1;
    }
    if current_version < 2 && target_version >= 2 {
        apply_v2_v4_columns(
            conn,
            "chats",
            &[
                ("daily_auto_turns", "INTEGER NOT NULL DEFAULT 0"),
                ("daily_auto_subagents", "INTEGER NOT NULL DEFAULT 0"),
                ("daily_reset_day", "TEXT NOT NULL DEFAULT ''"),
            ],
        )?;
        conn.execute_batch(V2_DDL)?;
        conn.execute_batch("PRAGMA user_version = 2;")?;
        current_version = 2;
    }
    if current_version < 3 && target_version >= 3 {
        conn.execute_batch(V3_DDL)?;
        conn.execute_batch("PRAGMA user_version = 3;")?;
        current_version = 3;
    }
    if current_version < 4 && target_version >= 4 {
        apply_v2_v4_columns(
            conn,
            "chats",
            &[
                ("last_turn_ms", "INTEGER NOT NULL DEFAULT 0"),
                (
                    "pinned",
                    "INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1))",
                ),
                (
                    "user_note",
                    "TEXT NOT NULL DEFAULT '' CHECK(length(user_note) <= 240)",
                ),
                (
                    "audit_verdict",
                    "TEXT NOT NULL DEFAULT '' CHECK(audit_verdict IN \
                     ('','active','needs_input','ready','superseded','done','stale'))",
                ),
                (
                    "audit_summary",
                    "TEXT NOT NULL DEFAULT '' CHECK(length(audit_summary) <= 240)",
                ),
                ("audit_at_ms", "INTEGER NOT NULL DEFAULT 0"),
            ],
        )?;
        conn.execute_batch("PRAGMA user_version = 4;")?;
        current_version = 4;
    }
    Ok(current_version)
}

fn run_staged_migrations(
    conn: &Connection,
    current_version: i32,
    target_version: i32,
    ts_ms: i64,
) -> CtlResult<()> {
    let mut ver = run_v1_to_v4_migrations(conn, current_version, target_version, ts_ms)?;
    if ver < 5 && target_version >= 5 {
        apply_v5_waiting_phone(conn)?;
        conn.execute_batch("PRAGMA user_version = 5;")?;
        ver = 5;
    }
    if ver < 6 && target_version >= 6 {
        apply_v2_v4_columns(conn, "leases", &[("game_name", "TEXT NOT NULL DEFAULT ''")])?;
        conn.execute_batch("PRAGMA user_version = 6;")?;
        ver = 6;
    }
    if ver < 7 && target_version >= 7 {
        apply_v2_v4_columns(
            conn,
            "chats",
            &[
                ("wait_after_conv_id", "TEXT NOT NULL DEFAULT ''"),
                ("wait_after_reason", "TEXT NOT NULL DEFAULT ''"),
            ],
        )?;
        conn.execute_batch("PRAGMA user_version = 7;")?;
        ver = 7;
    }
    if ver < 8 && target_version >= 8 {
        apply_v2_v4_columns(
            conn,
            "leases",
            &[
                ("manual_hold_until_ms", "INTEGER NOT NULL DEFAULT 0"),
                ("manual_hold_reason", "TEXT NOT NULL DEFAULT ''"),
            ],
        )?;
        conn.execute_batch("PRAGMA user_version = 8;")?;
        ver = 8;
    }
    if ver < 9 && target_version >= 9 {
        apply_v2_v4_columns(
            conn,
            "leases",
            &[("first_device_use_ms", "INTEGER NOT NULL DEFAULT 0")],
        )?;
        // Backfill live held leases across hot-reload so active runs aren't treated as unstarted.
        conn.execute_batch(
            "UPDATE leases SET first_device_use_ms = COALESCE(granted_at_ms, created_at_ms, 0) \
             WHERE state = 'held' AND first_device_use_ms = 0; \
             PRAGMA user_version = 9;",
        )?;
    }
    Ok(())
}

pub fn open_state_db(state_dir: &Path, target_version: i32) -> CtlResult<Connection> {
    assert!(
        (1..=SCHEMA_VERSION).contains(&target_version),
        "target_version must be in [1, {SCHEMA_VERSION}], got {target_version}"
    );
    fs::create_dir_all(state_dir)?;
    fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;

    let db_path = state_dir.join("state.db");
    let conn = Connection::open(&db_path)?;
    if db_path.exists() {
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))?;
    }
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
    )?;

    let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version > target_version {
        return Err(CtlError::SchemaSkew(format!(
            "state.db user_version={current_version} exceeds supported version={target_version}"
        )));
    }
    let ts_ms = now_ms();
    run_staged_migrations(&conn, current_version, target_version, ts_ms)?;
    seed_defaults(&conn, ts_ms)?;

    let final_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(
        final_version, target_version,
        "post-migration user_version mismatch"
    );
    Ok(conn)
}
