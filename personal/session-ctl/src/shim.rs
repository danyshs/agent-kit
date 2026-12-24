//! Fail-closed PATH hardware shim (adb, scrcpy, frida, android) with child-PID tracking.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{Value, json};

use crate::coordinator::send_signal_to_pid;
use crate::ipc::ipc_call;
use crate::model::{HOOK_TIMEOUT_MS, home_dir, now_ms};
use crate::pixel_meta::{android_uses_pixel, read_pixel_meta};

pub const SUPPORTED_SHIM_TOOLS: &[&str] = &["adb", "scrcpy", "frida", "android"];
const EXIT_DENIED: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

#[must_use]
pub fn resolve_real_binary(tool: &str, shim_dir: Option<&Path>) -> Option<PathBuf> {
    assert!(
        SUPPORTED_SHIM_TOOLS.contains(&tool),
        "unsupported shim tool: {tool}"
    );
    let upper = tool.to_ascii_uppercase();
    let env_key = format!("SESSION_CTL_REAL_{upper}");
    if let Ok(raw) = std::env::var(&env_key) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    let default_shim = home_dir()
        .join(".local")
        .join("share")
        .join("session-ctl")
        .join("shims");
    let excluded_dir = fs::canonicalize(shim_dir.unwrap_or(&default_shim)).ok();
    let self_exe = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());

    let mut search_dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map_or_else(Vec::new, |raw| std::env::split_paths(&raw).collect());
    for fallback in [
        PathBuf::from("/opt/homebrew/bin"),
        home_dir().join(".local").join("bin"),
    ] {
        if !search_dirs.contains(&fallback) {
            search_dirs.push(fallback);
        }
    }

    for dir in search_dirs.into_iter().take(64) {
        if let (Ok(canon), Some(excl)) = (fs::canonicalize(&dir), excluded_dir.as_ref())
            && &canon == excl
        {
            continue;
        }
        let candidate = dir.join(tool);
        if !is_executable_file(&candidate) {
            continue;
        }
        if let (Ok(canon_cand), Some(self_path)) = (fs::canonicalize(&candidate), self_exe.as_ref())
            && &canon_cand == self_path
        {
            continue;
        }
        return Some(candidate);
    }
    None
}

fn check_access(conv_id: &str, tool: &str, state_dir: &Path) -> (bool, String, Option<String>) {
    let sock_path = state_dir.join("daemon.sock");
    if let Ok(res) = ipc_call(
        &sock_path,
        "shim.check_device",
        json!({ "conv_id": conv_id, "tool": tool }),
        HOOK_TIMEOUT_MS,
        None,
    ) {
        let allowed = res.get("allowed").and_then(Value::as_bool).unwrap_or(false);
        let reason = res
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let lease_id = res
            .get("lease_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (allowed, reason, lease_id)
    } else {
        let Some(meta) = read_pixel_meta(state_dir) else {
            return (
                false,
                "session-ctl daemon unavailable and pixel.meta.json unreadable (fail-closed)."
                    .to_owned(),
                None,
            );
        };
        let (allowed, reason) = meta.allows_conv(conv_id, now_ms());
        (allowed, reason, None)
    }
}

fn run_tracked_child(
    real_bin: &Path,
    tool_args: &[String],
    lease_id: Option<&str>,
    state_dir: &Path,
) -> i32 {
    let sock_path = state_dir.join("daemon.sock");
    let Ok(mut child) = Command::new(real_bin).args(tool_args).spawn() else {
        eprintln!("session-ctl shim: failed to spawn {}", real_bin.display());
        return EXIT_NOT_FOUND;
    };
    let child_pid = child.id();
    let shared_pid = Arc::new(AtomicU32::new(child_pid));
    let sig_pid = Arc::clone(&shared_pid);
    drop(ctrlc::set_handler(move || {
        let target = sig_pid.load(Ordering::SeqCst);
        if target > 0 {
            let _sent = send_signal_to_pid(target, "TERM");
        }
    }));

    if let Some(lid) = lease_id {
        drop(ipc_call(
            &sock_path,
            "shim.pid_add",
            json!({ "lease_id": lid, "pid": child_pid }),
            HOOK_TIMEOUT_MS,
            None,
        ));
    }

    let exit_code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    shared_pid.store(0, Ordering::SeqCst);

    if let Some(lid) = lease_id {
        drop(ipc_call(
            &sock_path,
            "shim.pid_remove",
            json!({ "lease_id": lid, "pid": child_pid }),
            HOOK_TIMEOUT_MS,
            None,
        ));
    }
    exit_code
}

pub fn run_shim(tool: &str, tool_args: &[String], state_dir: &Path) -> i32 {
    if !SUPPORTED_SHIM_TOOLS.contains(&tool) {
        eprintln!("Usage: session-ctl shim <adb|scrcpy|frida|android> [args...]");
        return EXIT_DENIED;
    }
    let Some(real_bin) = resolve_real_binary(tool, None) else {
        eprintln!("session-ctl shim: real {tool} binary not found on PATH.");
        return EXIT_NOT_FOUND;
    };
    let conv_id = std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if conv_id.is_empty() || (tool == "android" && !android_uses_pixel(tool_args)) {
        let err = Command::new(&real_bin).args(tool_args).exec();
        eprintln!(
            "session-ctl shim: exec {} failed: {err}",
            real_bin.display()
        );
        return EXIT_NOT_FOUND;
    }

    let (allowed, reason, lease_id) = check_access(&conv_id, tool, state_dir);
    if !allowed {
        eprintln!(
            "[session-ctl] BLOCKED {tool}: {reason}\n\
             Do not retry or sleep-poll; switch to Mac/arch-box work or end your turn."
        );
        return EXIT_DENIED;
    }
    run_tracked_child(&real_bin, tool_args, lease_id.as_deref(), state_dir)
}
