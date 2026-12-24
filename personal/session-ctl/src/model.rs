//! Exhaustive domain types, bounded constants, and typed errors for session-ctl.

use std::fmt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 1;
pub const SCHEMA_VERSION: i32 = 9;

pub const SOCKET_MAX_BYTES: usize = 262_144;
pub const AUDIT_LOG_MAX_ROWS: i64 = 5_000;
pub const QUEUE_MAX_PER_CHAT: i64 = 20;
pub const PROMPT_RULES_MAX_ACTIVE: usize = 12;
pub const PROMPT_RULE_MAX_CHARS: usize = 400;
pub const QUEUE_PAYLOAD_MAX_CHARS: usize = 2_000;
pub const RECEIPT_SUMMARY_MAX_CHARS: usize = 240;
pub const USER_NOTE_MAX_CHARS: usize = 240;
pub const AUDIT_SUMMARY_MAX_CHARS: usize = 240;
pub const GAME_NAME_MAX_CHARS: usize = 80;
pub const APK_LABEL_MAX_CHARS: usize = 48;
pub const DEFER_REASON_MAX_CHARS: usize = 200;
pub const MANUAL_HOLD_REASON_MAX_CHARS: usize = 160;
pub const MANUAL_HOLD_DEFAULT_MIN: i64 = 15;
pub const MANUAL_HOLD_MAX_MIN: i64 = 60;
pub const HUMAN_PRESENCE_WINDOW_MS: i64 = 1_800_000;
pub const INCIDENT_SUMMARY_MAX_CHARS: usize = 600;
pub const MAX_AUDIT_CHATS: usize = 60;
pub const MAX_DEFER_HOPS: usize = 16;

pub const WAKE_ACK_TIMEOUT_MS: i64 = 90_000;
pub const WAKE_RETRY_BACKOFF_MS: i64 = 30_000;
pub const WAKE_MAX_RETRIES: i64 = 2;
pub const CONTENDED_YIELD_NUDGE_MS: i64 = 60_000;
pub const CONTENDED_IDLE_ADB_RECLAIM_MS: i64 = 180_000;
pub const RUN_STATE_IDLE_FALLBACK_MIN_MS: i64 = 120_000;
pub const DEFAULT_IDLE_GRACE_MS: i64 = 45_000;
pub const GRACEFUL_PREEMPT_TIMEOUT_MS: i64 = 90_000;
pub const DEFAULT_START_USE_TIMEOUT_MS: i64 = 120_000;
pub const DEFAULT_STUCK_TIMEOUT_MS: i64 = 600_000;
pub const DEFAULT_MAX_LEASE_MS: i64 = 3_600_000;
pub const DEFAULT_GRANT_BELOW_C: f64 = 33.0;
pub const DEFAULT_WARN_ABOVE_C: f64 = 40.0;
pub const DEFAULT_ALERT_DEBOUNCE_MS: i64 = 60_000;
pub const DEFAULT_ALERT_SNOOZE_MIN: i64 = 30;
pub const IDLE_EVICT_MS: i64 = 12 * 3_600 * 1_000;
pub const ORPHAN_ALERT_TTL_MS: i64 = 7 * 86_400 * 1_000;
pub const RELOAD_DEFER_MAX_MS: i64 = 60_000;
pub const MAX_ALERT_FILES_PER_TICK: usize = 20;
pub const DEEP_AUDIT_TIMEOUT_S: u64 = 120;
pub const DEEP_AUDIT_POLL_INTERVAL_MS: u64 = 1_000;
pub const DEEP_AUDIT_TITLE: &str = "[session-ctl] Chat Audit (temp)";

pub const HOOK_TIMEOUT_MS: u64 = 200;
pub const UI_TIMEOUT_MS: u64 = 2_000;
pub const CLIENT_READ_TIMEOUT_MS: u64 = 1_000;

pub const AUTOPILOT_WAKE_BODY: &str = "User switched this chat to Autopilot in Session Control. \
Continue autonomously with the next step that obeys active rules. \
Finish all edits, compiles, Gradle/arch-box builds, and prep BEFORE calling ctl_acquire_phone(game_name='<Game>'); \
call it only when your very next step is adb/device work (unstarted leases auto-release after 120s). \
If you hit a product scope, visual check, or split decision, call ctl_request_human and stop.";

/// Typed error hierarchy for all operating errors (never panic on external input).
#[derive(Debug, Error)]
pub enum CtlError {
    #[error("schema skew: {0}")]
    SchemaSkew(String),
    #[error("invalid params: {0}")]
    Validation(String),
    #[error("locked rule: {0}")]
    LockedRule(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("ipc unavailable: {0}")]
    IpcUnavailable(String),
    #[error("ipc rpc error ({code}): {message}")]
    IpcRpc { code: String, message: String },
    #[error("adapter error: {0}")]
    Adapter(String),
    #[error("multiple online ADB devices without pixel_serial: {0}")]
    MultipleDevices(String),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type CtlResult<T> = Result<T, CtlError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatMode {
    Unmanaged,
    Exempt,
    Supervised,
    Autopilot,
}

impl ChatMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unmanaged => "unmanaged",
            Self::Exempt => "exempt",
            Self::Supervised => "supervised",
            Self::Autopilot => "autopilot",
        }
    }

    pub fn parse(raw: &str) -> CtlResult<Self> {
        match raw.trim() {
            "unmanaged" => Ok(Self::Unmanaged),
            "exempt" => Ok(Self::Exempt),
            "supervised" => Ok(Self::Supervised),
            "autopilot" => Ok(Self::Autopilot),
            other => Err(CtlError::Validation(format!(
                "invalid chat mode: {other:?}"
            ))),
        }
    }

    #[must_use]
    pub const fn is_enrolled(self) -> bool {
        match self {
            Self::Supervised | Self::Autopilot => true,
            Self::Unmanaged | Self::Exempt => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditVerdict {
    Empty,
    Active,
    WaitingPhone,
    NeedsInput,
    Ready,
    Superseded,
    Done,
    Stale,
}

impl AuditVerdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::Active => "active",
            Self::WaitingPhone => "waiting_phone",
            Self::NeedsInput => "needs_input",
            Self::Ready => "ready",
            Self::Superseded => "superseded",
            Self::Done => "done",
            Self::Stale => "stale",
        }
    }

    #[must_use]
    pub fn parse_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" => Some(Self::Empty),
            "active" => Some(Self::Active),
            "waiting_phone" => Some(Self::WaitingPhone),
            "needs_input" => Some(Self::NeedsInput),
            "ready" => Some(Self::Ready),
            "superseded" => Some(Self::Superseded),
            "done" => Some(Self::Done),
            "stale" => Some(Self::Stale),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleEnforcement {
    Hook,
    Prompt,
}

impl RuleEnforcement {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::Prompt => "prompt",
        }
    }

    pub fn parse(raw: &str) -> CtlResult<Self> {
        match raw.trim() {
            "hook" => Ok(Self::Hook),
            "prompt" => Ok(Self::Prompt),
            other => Err(CtlError::Validation(format!(
                "invalid enforcement: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookTemplate {
    ResourceLease,
    PixelIdleKill,
    PixelStartUseTimeout,
    PixelScreenDim,
    PixelThermalCooldown,
    PixelUnplannedAutoresume,
    StuckRunTimeout,
    AutopilotTurnCap,
    PrearmedEgmAdvance,
    AlertDebounce,
}

impl HookTemplate {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResourceLease => "resource_lease",
            Self::PixelIdleKill => "pixel_idle_kill",
            Self::PixelStartUseTimeout => "pixel_start_use_timeout",
            Self::PixelScreenDim => "pixel_screen_dim",
            Self::PixelThermalCooldown => "pixel_thermal_cooldown",
            Self::PixelUnplannedAutoresume => "pixel_unplanned_autoresume",
            Self::StuckRunTimeout => "stuck_run_timeout",
            Self::AutopilotTurnCap => "autopilot_turn_cap",
            Self::PrearmedEgmAdvance => "prearmed_egm_advance",
            Self::AlertDebounce => "alert_debounce",
        }
    }

    pub fn parse(raw: &str) -> CtlResult<Self> {
        match raw.trim() {
            "resource_lease" => Ok(Self::ResourceLease),
            "pixel_idle_kill" => Ok(Self::PixelIdleKill),
            "pixel_start_use_timeout" => Ok(Self::PixelStartUseTimeout),
            "pixel_screen_dim" => Ok(Self::PixelScreenDim),
            "pixel_thermal_cooldown" => Ok(Self::PixelThermalCooldown),
            "pixel_unplanned_autoresume" => Ok(Self::PixelUnplannedAutoresume),
            "stuck_run_timeout" => Ok(Self::StuckRunTimeout),
            "autopilot_turn_cap" => Ok(Self::AutopilotTurnCap),
            "prearmed_egm_advance" => Ok(Self::PrearmedEgmAdvance),
            "alert_debounce" => Ok(Self::AlertDebounce),
            other => Err(CtlError::Validation(format!(
                "unsupported hook template_type: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleRecord {
    pub rule_id: String,
    pub name: String,
    pub enforcement: String,
    pub category: String,
    pub scope: String,
    pub template_type: String,
    pub params_json: String,
    pub prompt_text: String,
    pub enabled: i64,
    pub locked: i64,
    pub preset_pack: String,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors wire JSON schema of PixelSnapshot telemetry fields"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PixelSnapshot {
    pub serial: Option<String>,
    pub transport: String,
    pub adb_state: String,
    pub unlocked: bool,
    pub stayon: bool,
    pub skin_temp_c: Option<f64>,
    pub winlator_running: bool,
    pub base_apk_sha256: Option<String>,
    pub probed_at_utc: String,
    #[serde(default)]
    pub winlator_packages: Vec<String>,
    #[serde(default)]
    pub foreground_package: String,
    #[serde(default)]
    pub foreground_activity: String,
    #[serde(default)]
    pub on_home_screen: bool,
    #[serde(default)]
    pub screen_brightness_mode: Option<i64>,
    #[serde(default)]
    pub screen_brightness: Option<i64>,
    #[serde(default)]
    pub running_game_exes: Vec<String>,
    #[serde(default)]
    pub steam_running: bool,
    #[serde(default)]
    pub apk_package: String,
    #[serde(default)]
    pub apk_label: String,
    #[serde(default)]
    pub apk_detail: String,
    #[serde(default)]
    pub apk_size_bytes: Option<u64>,
}

impl PixelSnapshot {
    #[must_use]
    pub fn offline(
        serial: Option<String>,
        transport: &str,
        adb_state: &str,
        probed_at_utc: String,
    ) -> Self {
        Self {
            serial,
            transport: transport.to_owned(),
            adb_state: adb_state.to_owned(),
            unlocked: false,
            stayon: false,
            skin_temp_c: None,
            winlator_running: false,
            base_apk_sha256: None,
            probed_at_utc,
            winlator_packages: Vec::new(),
            foreground_package: String::new(),
            foreground_activity: String::new(),
            on_home_screen: false,
            screen_brightness_mode: None,
            screen_brightness: None,
            running_game_exes: Vec::new(),
            steam_running: false,
            apk_package: String::new(),
            apk_label: String::new(),
            apk_detail: String::new(),
            apk_size_bytes: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneStateView {
    pub code: &'static str,
    pub label: String,
    pub detail: String,
    pub game_name: String,
}

#[must_use]
pub fn default_state_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("SESSION_CTL_STATE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    home_dir().join(".local").join("state").join("session-ctl")
}

#[must_use]
pub fn default_brain_dir() -> PathBuf {
    home_dir().join(".gemini").join("antigravity").join("brain")
}

#[must_use]
pub fn home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home);
    }
    PathBuf::from("/tmp")
}

#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    if raw == "~" {
        return home_dir();
    }
    PathBuf::from(raw)
}

#[must_use]
pub fn now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

#[must_use]
pub fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

#[must_use]
pub fn utc_now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[must_use]
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

impl fmt::Display for ChatMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
