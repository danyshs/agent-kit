//! Thin CLI client over daemon.sock for land.sh scripts and human terminal controls.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use clap::Subcommand;
use serde_json::{Map, Value, json};

use crate::ipc::{ipc_call, read_admin_token};
use crate::model::{CtlError, UI_TIMEOUT_MS};

const EXIT_OK: i32 = 0;
const EXIT_BUSY: i32 = 2;
const EXIT_UNAVAILABLE: i32 = 3;
const MAX_WAIT_S: u64 = 1_800;

#[derive(Debug, Subcommand)]
pub enum CliAction {
    /// Print full live JSON snapshot from daemon.
    Status,
    /// Pause Pixel phone work (human terminal only).
    PausePhone,
    /// Resume Pixel phone work (human terminal only).
    ResumePhone,
    /// Defer this session behind another session, or pass --clear to unblock.
    Defer {
        #[arg(default_value = "")]
        target: String,
        #[arg(long)]
        clear: bool,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long)]
        queue_pixel: bool,
    },
    /// Manage resource leases.
    Lease {
        #[command(subcommand)]
        action: LeaseAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum LeaseAction {
    Acquire {
        resource: String,
        #[arg(long)]
        no_cooldown: bool,
        #[arg(long)]
        apk_package: Option<String>,
        #[arg(long)]
        apk_label: Option<String>,
        #[arg(long)]
        game: Option<String>,
        #[arg(long, default_value_t = 0)]
        wait_s: u64,
    },
    AcquireAll {
        #[arg(required = true)]
        resources: Vec<String>,
        #[arg(long)]
        no_cooldown: bool,
        #[arg(long)]
        apk_package: Option<String>,
        #[arg(long)]
        apk_label: Option<String>,
        #[arg(long)]
        game: Option<String>,
        #[arg(long, default_value_t = 0)]
        wait_s: u64,
    },
    Heartbeat {
        lease_id: String,
    },
    HoldHuman {
        #[arg(long, default_value_t = 15)]
        minutes: i64,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        lease_id: Option<String>,
    },
    /// Promote a queued Pixel lease/chat to head of queue with graceful handoff (human terminal only).
    Promote {
        target: String,
    },
    Release {
        #[arg(default_value = "")]
        resource: String,
    },
}

fn conv_id() -> String {
    let raw = std::env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "cli-local".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn emit_json(value: &Value) {
    let formatted = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());
    println!("{formatted}");
}

fn handle_ipc_error(err: &CtlError) -> i32 {
    match err {
        CtlError::IpcUnavailable(msg) => {
            emit_json(&json!({ "error": msg }));
            EXIT_UNAVAILABLE
        }
        CtlError::IpcRpc { code, message } => {
            emit_json(&json!({ "error": format!("{code}: {message}") }));
            EXIT_BUSY
        }
        CtlError::SchemaSkew(_)
        | CtlError::Validation(_)
        | CtlError::LockedRule(_)
        | CtlError::NotFound(_)
        | CtlError::Adapter(_)
        | CtlError::MultipleDevices(_)
        | CtlError::Db(_)
        | CtlError::Io(_)
        | CtlError::Json(_) => {
            emit_json(&json!({ "error": err.to_string() }));
            EXIT_BUSY
        }
    }
}

fn acquire_with_wait(
    sock: &Path,
    resources: &[String],
    wait_s: u64,
    no_cooldown: bool,
    apk_package: Option<&str>,
    game_name: Option<&str>,
    apk_label: Option<&str>,
) -> i32 {
    let bounded_wait = wait_s.min(MAX_WAIT_S);
    let deadline = Instant::now() + Duration::from_secs(bounded_wait);
    let mut params = Map::new();
    params.insert("conv_id".to_owned(), json!(conv_id()));
    params.insert("resources".to_owned(), json!(resources));
    if no_cooldown {
        params.insert("needs_cooled_temp".to_owned(), json!(false));
    }
    if let Some(pkg) = apk_package {
        params.insert("apk_package".to_owned(), json!(pkg));
    }
    if let Some(game) = game_name {
        params.insert("game_name".to_owned(), json!(game));
    }
    if let Some(lbl) = apk_label {
        params.insert("apk_label".to_owned(), json!(lbl));
    }

    for _ in 0..=MAX_WAIT_S {
        match ipc_call(
            sock,
            "lease.acquire_all",
            Value::Object(params.clone()),
            UI_TIMEOUT_MS,
            None,
        ) {
            Ok(res) => {
                let acquired = res.get("acquired").and_then(Value::as_bool) == Some(true);
                if acquired || Instant::now() >= deadline {
                    emit_json(&Value::Object(res));
                    return if acquired { EXIT_OK } else { EXIT_BUSY };
                }
                thread::sleep(Duration::from_secs(1));
            }
            Err(err) => return handle_ipc_error(&err),
        }
    }
    EXIT_BUSY
}

fn run_hold_human(
    state_dir: &Path,
    sock: &Path,
    minutes: i64,
    reason: &str,
    clear: bool,
    lease_id: Option<&str>,
) -> i32 {
    let cid = conv_id();
    let token = if cid == "cli-local" {
        read_admin_token(state_dir)
    } else {
        None
    };
    let mut params = Map::new();
    params.insert("conv_id".to_owned(), json!(cid));
    params.insert(
        "duration_min".to_owned(),
        json!(if clear { 0 } else { minutes }),
    );
    params.insert("reason".to_owned(), json!(reason));
    params.insert("human_confirmed".to_owned(), json!(true));
    if let Some(lid) = lease_id {
        params.insert("lease_id".to_owned(), json!(lid));
    }
    match ipc_call(
        sock,
        "lease.hold_for_human",
        Value::Object(params),
        UI_TIMEOUT_MS,
        token.as_deref(),
    ) {
        Ok(res) => {
            emit_json(&Value::Object(res));
            EXIT_OK
        }
        Err(err) => handle_ipc_error(&err),
    }
}

fn run_lease_heartbeat(sock: &Path, lease_id: &str) -> i32 {
    match ipc_call(
        sock,
        "lease.heartbeat",
        json!({ "lease_id": lease_id }),
        UI_TIMEOUT_MS,
        None,
    ) {
        Ok(res) => {
            emit_json(&Value::Object(res));
            EXIT_OK
        }
        Err(err) => handle_ipc_error(&err),
    }
}

fn run_lease_promote(state_dir: &Path, sock: &Path, target: &str) -> i32 {
    if !std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        emit_json(&json!({
            "error": "lease promote requires human terminal (not agent shell)"
        }));
        return EXIT_BUSY;
    }
    let Some(token) = read_admin_token(state_dir) else {
        emit_json(&json!({ "error": "admin.token missing or unreadable" }));
        return EXIT_UNAVAILABLE;
    };
    let mut params = Map::new();
    params.insert("action".to_owned(), json!("promote"));
    if target.trim().starts_with("lease-") {
        params.insert("lease_id".to_owned(), json!(target.trim()));
    } else {
        params.insert("conv_id".to_owned(), json!(target.trim()));
    }
    match ipc_call(
        sock,
        "lease.action",
        Value::Object(params),
        UI_TIMEOUT_MS,
        Some(&token),
    ) {
        Ok(res) => {
            emit_json(&Value::Object(res));
            EXIT_OK
        }
        Err(err) => handle_ipc_error(&err),
    }
}

fn run_lease_release(sock: &Path, resource: &str) -> i32 {
    let mut params = Map::new();
    params.insert("conv_id".to_owned(), json!(conv_id()));
    if !resource.is_empty() {
        params.insert("resource_id".to_owned(), json!(resource));
    }
    match ipc_call(
        sock,
        "lease.release",
        Value::Object(params),
        UI_TIMEOUT_MS,
        None,
    ) {
        Ok(res) => {
            emit_json(&Value::Object(res));
            EXIT_OK
        }
        Err(err) => handle_ipc_error(&err),
    }
}

fn run_lease_action(state_dir: &Path, sock: &Path, action: &LeaseAction) -> i32 {
    match action {
        LeaseAction::Acquire {
            resource,
            no_cooldown,
            apk_package,
            apk_label,
            game,
            wait_s,
        } => acquire_with_wait(
            sock,
            std::slice::from_ref(resource),
            *wait_s,
            *no_cooldown,
            apk_package.as_deref(),
            game.as_deref(),
            apk_label.as_deref(),
        ),
        LeaseAction::AcquireAll {
            resources,
            no_cooldown,
            apk_package,
            apk_label,
            game,
            wait_s,
        } => acquire_with_wait(
            sock,
            resources,
            *wait_s,
            *no_cooldown,
            apk_package.as_deref(),
            game.as_deref(),
            apk_label.as_deref(),
        ),
        LeaseAction::Heartbeat { lease_id } => run_lease_heartbeat(sock, lease_id),
        LeaseAction::HoldHuman {
            minutes,
            reason,
            clear,
            lease_id,
        } => run_hold_human(
            state_dir,
            sock,
            *minutes,
            reason,
            *clear,
            lease_id.as_deref(),
        ),
        LeaseAction::Promote { target } => run_lease_promote(state_dir, sock, target),
        LeaseAction::Release { resource } => run_lease_release(sock, resource),
    }
}

pub fn run_cli(action: &CliAction, state_dir: &Path) -> i32 {
    let sock = state_dir.join("daemon.sock");
    match action {
        CliAction::Status => {
            match ipc_call(&sock, "snapshot.get", json!({}), UI_TIMEOUT_MS, None) {
                Ok(res) => {
                    emit_json(&Value::Object(res));
                    EXIT_OK
                }
                Err(err) => handle_ipc_error(&err),
            }
        }
        CliAction::Defer {
            target,
            clear,
            reason,
            queue_pixel,
        } => {
            let after = if *clear { "" } else { target.trim() };
            match ipc_call(
                &sock,
                "chat.defer",
                json!({
                    "conv_id": conv_id(),
                    "after_conv_id": after,
                    "reason": reason,
                    "also_queue_pixel": queue_pixel
                }),
                UI_TIMEOUT_MS,
                None,
            ) {
                Ok(res) => {
                    emit_json(&Value::Object(res));
                    EXIT_OK
                }
                Err(err) => handle_ipc_error(&err),
            }
        }
        CliAction::PausePhone | CliAction::ResumePhone => {
            if !std::env::var("ANTIGRAVITY_CONVERSATION_ID")
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                emit_json(&json!({
                    "error": "pause-phone/resume-phone require human terminal (not agent shell)"
                }));
                return EXIT_BUSY;
            }
            let Some(token) = read_admin_token(state_dir) else {
                emit_json(&json!({ "error": "admin.token missing or unreadable" }));
                return EXIT_UNAVAILABLE;
            };
            let method = match action {
                CliAction::PausePhone => "phone.pause",
                CliAction::ResumePhone => "phone.resume",
                CliAction::Status | CliAction::Defer { .. } | CliAction::Lease { .. } => {
                    unreachable!("outer match already narrowed to PausePhone/ResumePhone")
                }
            };
            match ipc_call(&sock, method, json!({}), UI_TIMEOUT_MS, Some(&token)) {
                Ok(res) => {
                    emit_json(&Value::Object(res));
                    EXIT_OK
                }
                Err(err) => handle_ipc_error(&err),
            }
        }
        CliAction::Lease { action: lease_act } => run_lease_action(state_dir, &sock, lease_act),
    }
}
