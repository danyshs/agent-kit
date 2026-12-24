//! Antigravity lifecycle hook runner (`PreToolUse`, `PreInvocation`, Stop) with sentinel fast-path.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::ipc::ipc_call;
use crate::model::{CtlResult, HOOK_TIMEOUT_MS, now_ms};
use crate::pixel_meta::{ANDROID_PIXEL_SUBCOMMANDS, android_uses_pixel, read_pixel_meta};

const DEVICE_BINS: &[&str] = &["adb", "scrcpy", "frida"];
const IGNORED_HEADS: &[&str] = &[
    "rg", "grep", "egrep", "fgrep", "git", "echo", "printf", "cat", "sed", "awk", "pytest",
    "unittest",
];
const WRAPPER_SHELLS: &[&str] = &["sh", "bash", "zsh"];
const POLL_HEADS: &[&str] = &["sleep", "while", "until", "watch"];
const SHELL_KEYWORDS: &[&str] = &["do", "then", "else", "elif", "!"];
const MAX_SHELL_SEGMENTS: usize = 32;
const MAX_WRAPPER_DEPTH: usize = 3;

static SEG_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:&&|\|\||[;|\n])").expect("invariant: static shell segment regex compiles")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    Pretool,
    Preinv,
    Stop,
}

fn strip_env_prefix(tokens: &[String]) -> &[String] {
    let mut idx = 0;
    while idx < tokens.len() {
        let Some(tok) = tokens.get(idx) else { break };
        if SHELL_KEYWORDS.contains(&tok.as_str()) {
            idx = idx.saturating_add(1);
            continue;
        }
        if tok == "env" {
            idx = idx.saturating_add(1);
            while let Some(arg) = tokens.get(idx) {
                if arg.starts_with('-') || arg.contains('=') {
                    idx = idx.saturating_add(1);
                } else {
                    break;
                }
            }
            continue;
        }
        if tok == "timeout" {
            idx = idx.saturating_add(1);
            while let Some(arg) = tokens.get(idx) {
                if arg.starts_with('-') {
                    idx = idx.saturating_add(1);
                } else {
                    break;
                }
            }
            if idx < tokens.len() {
                idx = idx.saturating_add(1);
            }
            continue;
        }
        if tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('-') {
            idx = idx.saturating_add(1);
            continue;
        }
        break;
    }
    tokens.get(idx..).unwrap_or(&[])
}

fn basename(token: &str) -> &str {
    Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
}

#[must_use]
pub fn inspect_command_text(cmd: &str, depth: usize) -> (bool, bool) {
    if cmd.is_empty() || depth > MAX_WRAPPER_DEPTH {
        return (false, false);
    }
    let mut uses_pixel = false;
    let mut has_poll = false;
    for seg in SEG_SPLIT_RE.split(cmd).take(MAX_SHELL_SEGMENTS) {
        let stripped = seg.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let raw_tokens = shlex::split(stripped)
            .unwrap_or_else(|| stripped.split_whitespace().map(ToOwned::to_owned).collect());
        let tokens = strip_env_prefix(&raw_tokens);
        let Some(first) = tokens.first() else {
            continue;
        };
        let rest = tokens.get(1..).unwrap_or(&[]);
        let head = basename(first);

        if POLL_HEADS.contains(&head) {
            has_poll = true;
            let (sub_px, _) = inspect_command_text(&rest.join(" "), depth.saturating_add(1));
            uses_pixel = uses_pixel || sub_px;
            continue;
        }
        if IGNORED_HEADS.contains(&head) {
            continue;
        }
        if DEVICE_BINS.contains(&head) || (head == "android" && android_uses_pixel(rest)) {
            uses_pixel = true;
            continue;
        }
        if WRAPPER_SHELLS.contains(&head)
            && let Some(c_pos) = rest.iter().take(3).position(|t| t == "-c")
            && let Some(sub_cmd) = rest.get(c_pos.saturating_add(1))
        {
            let (sub_px, sub_poll) = inspect_command_text(sub_cmd, depth.saturating_add(1));
            uses_pixel = uses_pixel || sub_px;
            has_poll = has_poll || sub_poll;
            continue;
        }
        if (head == "python" || head == "python3")
            && let Some(c_pos) = rest.iter().take(3).position(|t| t == "-c")
            && let Some(code) = rest.get(c_pos.saturating_add(1))
        {
            let touches_dev = ["\"adb\"", "'adb'", "adb ", "scrcpy", "frida"]
                .iter()
                .any(|pat| code.contains(pat))
                || ANDROID_PIXEL_SUBCOMMANDS
                    .iter()
                    .any(|sub| code.contains(&format!("android {sub}")));
            if touches_dev {
                uses_pixel = true;
                if code.contains("sleep(") || code.contains("while ") {
                    has_poll = true;
                }
            }
        }
    }
    (uses_pixel, uses_pixel && has_poll)
}

fn rea_uses_pixel(tool_args: &Map<String, Value>) -> bool {
    let server = tool_args
        .get("ServerName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let tool = tool_args
        .get("ToolName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    server.contains("rea") && (tool.contains("adb") || tool.contains("frida"))
}

fn has_active_sentinel(state_dir: &Path, conv_id: &str) -> bool {
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
        return false;
    }
    state_dir.join("active_hooks").join(conv_id).exists()
}

fn pretool_needs_gate(tool_name: &str, tool_args: &Map<String, Value>) -> Option<bool> {
    match tool_name {
        "run_command" => {
            let cmd = tool_args
                .get("CommandLine")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (uses_pixel, poll) = inspect_command_text(cmd, 0);
            uses_pixel.then_some(poll)
        }
        "call_mcp_tool" => rea_uses_pixel(tool_args).then_some(false),
        "invoke_subagent" => Some(false),
        _ => None,
    }
}

#[must_use]
pub fn handle_pretool(payload: &Map<String, Value>, state_dir: &Path) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if conv_id.is_empty() {
        return json!({});
    }
    let tool_call = payload
        .get("toolCall")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let tool_name = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let tool_args = tool_call
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(is_poll_loop) = pretool_needs_gate(tool_name, &tool_args) else {
        return json!({});
    };

    let rpc_params = json!({
        "conv_id": conv_id,
        "tool_name": tool_name,
        "tool_args": tool_args,
        "step_idx": payload.get("stepIdx").and_then(Value::as_i64).unwrap_or(-1),
        "tool_call_id": tool_call.get("id").and_then(Value::as_str).unwrap_or(""),
        "is_poll_loop": is_poll_loop
    });
    if let Ok(res) = ipc_call(
        &state_dir.join("daemon.sock"),
        "hook.pretool",
        rpc_params,
        HOOK_TIMEOUT_MS,
        None,
    ) {
        if res.get("decision").and_then(Value::as_str) == Some("deny") {
            let reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Blocked by session-ctl.");
            return json!({ "decision": "deny", "reason": reason });
        }
        json!({})
    } else {
        if tool_name == "invoke_subagent" {
            return json!({});
        }
        let Some(meta) = read_pixel_meta(state_dir) else {
            return json!({});
        };
        let (allowed, reason) = meta.allows_conv(conv_id, now_ms());
        if allowed {
            json!({})
        } else {
            json!({ "decision": "deny", "reason": reason })
        }
    }
}

#[must_use]
pub fn handle_preinv(payload: &Map<String, Value>, state_dir: &Path) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if conv_id.is_empty() || !has_active_sentinel(state_dir, conv_id) {
        return json!({});
    }
    let inv_num = payload
        .get("invocationNum")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let steps = payload
        .get("initialNumSteps")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let Ok(res) = ipc_call(
        &state_dir.join("daemon.sock"),
        "hook.preinv",
        json!({ "conv_id": conv_id, "invocation_num": inv_num, "initial_num_steps": steps }),
        HOOK_TIMEOUT_MS,
        None,
    ) else {
        return json!({});
    };
    let mut out = Map::new();
    if let Some(txt) = res.get("inject_text").and_then(Value::as_str)
        && !txt.is_empty()
    {
        out.insert(
            "injectSteps".to_owned(),
            json!([{ "systemMessage": { "systemMessage": txt } }]),
        );
    }
    if res.get("terminate").and_then(Value::as_bool) == Some(true) {
        out.insert("terminationBehavior".to_owned(), json!("terminate"));
    }
    Value::Object(out)
}

#[must_use]
pub fn handle_stop(payload: &Map<String, Value>, state_dir: &Path) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if conv_id.is_empty() || !has_active_sentinel(state_dir, conv_id) {
        return json!({});
    }
    let reason = payload
        .get("terminationReason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cont_active = payload
        .get("continuationActive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fully_idle = payload
        .get("fullyIdle")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    drop(ipc_call(
        &state_dir.join("daemon.sock"),
        "hook.stop",
        json!({
            "conv_id": conv_id,
            "termination_reason": reason,
            "continuation_active": cont_active,
            "fully_idle": fully_idle
        }),
        HOOK_TIMEOUT_MS,
        None,
    ));
    json!({})
}

pub fn run_hook(event: HookEvent, state_dir: &Path) -> CtlResult<i32> {
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    let payload = serde_json::from_str::<Value>(raw.trim())
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let result = match event {
        HookEvent::Pretool => handle_pretool(&payload, state_dir),
        HookEvent::Preinv => handle_preinv(&payload, state_dir),
        HookEvent::Stop => handle_stop(&payload, state_dir),
    };
    let mut out = io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(&result)?)?;
    Ok(0)
}
