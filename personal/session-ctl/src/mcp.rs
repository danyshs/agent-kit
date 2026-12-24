//! Stateless JSON-RPC 2.0 MCP App stdio server for Session Control.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::ipc::{ipc_call, read_admin_token};
use crate::model::{CtlResult, SOCKET_MAX_BYTES, UI_TIMEOUT_MS, expand_tilde};

pub const DASHBOARD_URI: &str = "ui://session-ctl/dashboard.html";
pub const MCP_MIME_TYPE: &str = "text/html;profile=mcp-app";

#[derive(Debug, Clone, Copy)]
struct ToolSpec {
    name: &'static str,
    description: &'static str,
    rpc_method: &'static str,
    needs_admin: bool,
    visibility: ToolVisibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolVisibility {
    Dashboard,
    AppOnly,
    ModelOnly,
}

const TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec {
        name: "open_dashboard",
        description: "Open Session Control dashboard.",
        rpc_method: "snapshot.get",
        needs_admin: false,
        visibility: ToolVisibility::Dashboard,
    },
    ToolSpec {
        name: "ctl_snapshot",
        description: "Fetch live Session Control snapshot (pass refresh=true to sync chats immediately).",
        rpc_method: "snapshot.get",
        needs_admin: false,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_set_chat_mode",
        description: "Set chat enrollment mode.",
        rpc_method: "chat.set_mode",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_set_chat_meta",
        description: "Pin/unpin a chat or save its user note.",
        rpc_method: "chat.set_meta",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_set_chat_defer",
        description: "Defer a chat behind another session or pass empty after_conv_id to unblock it.",
        rpc_method: "chat.defer",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_bulk_demote_stale",
        description: "Demote non-pinned enrolled chats older than X hours to unmanaged.",
        rpc_method: "chat.bulk_demote_stale",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_audit_chats",
        description: "Run deterministic or opt-in deep Flash staleness/overlap audit on chats.",
        rpc_method: "audit.run",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_pause_phone",
        description: "Pause all Pixel phone work (USER_PAUSED).",
        rpc_method: "phone.pause",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_resume_phone",
        description: "Resume Pixel phone work.",
        rpc_method: "phone.resume",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_force_stop_phone",
        description: "Force-stop active phone PIDs and Winlator.",
        rpc_method: "phone.force_stop",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_lease_action",
        description: "Requeue, revoke, promote, or toggle manual human hold on a lease.",
        rpc_method: "lease.action",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_rule_upsert",
        description: "Create or update a Rules Table row.",
        rpc_method: "rule.upsert",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_rule_toggle",
        description: "Enable or disable a mutable rule.",
        rpc_method: "rule.toggle",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_rule_delete",
        description: "Delete a mutable rule.",
        rpc_method: "rule.delete",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_load_preset",
        description: "Load a named preset pack into Rules Table.",
        rpc_method: "preset.load",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_queue_add",
        description: "Enqueue a continuation or pre-armed EGM item.",
        rpc_method: "queue.add",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_veto_receipt",
        description: "Veto an Auto-AP decision receipt.",
        rpc_method: "receipt.veto",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_dismiss_incident",
        description: "Dismiss an open incident.",
        rpc_method: "incident.dismiss",
        needs_admin: true,
        visibility: ToolVisibility::AppOnly,
    },
    ToolSpec {
        name: "ctl_acquire_phone",
        description: "Acquire or queue for the Pixel phone lease ONLY after all edits, compiles, Gradle/arch-box builds, and prep are finished and your very next step is an adb/android/frida/scrcpy command (unstarted leases auto-release after 120s). Reports game_name to Session Control.",
        rpc_method: "lease.acquire",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
    ToolSpec {
        name: "ctl_hold_phone_for_human",
        description: "Book bounded idle hold (1-60 min, or 0 to clear) on your active Pixel lease during a live manual human test so session-ctl does not reap Winlator or dim the screen while the user tests. Requires recent user presence and human_confirmed=true.",
        rpc_method: "lease.hold_for_human",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
    ToolSpec {
        name: "ctl_release_lease",
        description: "Cooperatively release held device/resource lease.",
        rpc_method: "lease.release",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
    ToolSpec {
        name: "ctl_record_receipt",
        description: "Record a 2-line Auto-AP trade-off receipt.",
        rpc_method: "receipt.record",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
    ToolSpec {
        name: "ctl_defer_after",
        description: "Defer this session behind another session (by conv_id, 8-char prefix, or unique title substring) until that session finishes its run.",
        rpc_method: "chat.defer",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
    ToolSpec {
        name: "ctl_request_human",
        description: "Park this chat in Needs Human with a concise reason.",
        rpc_method: "chat.request_human",
        needs_admin: false,
        visibility: ToolVisibility::ModelOnly,
    },
];

fn tool_schema_admin(name: &str) -> Option<Value> {
    let schema = match name {
        "ctl_snapshot" => json!({"type": "object", "properties": {"refresh": {"type": "boolean"}}}),
        "ctl_set_chat_mode" => json!({
            "type": "object",
            "properties": {"conv_id": {"type": "string"}, "mode": {"type": "string"}},
            "required": ["conv_id", "mode"]
        }),
        "ctl_set_chat_meta" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "pinned": {"type": "boolean"},
                "user_note": {"type": "string"}
            },
            "required": ["conv_id"]
        }),
        "ctl_set_chat_defer" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "after_conv_id": {"type": "string"},
                "reason": {"type": "string"},
                "also_queue_pixel": {"type": "boolean"}
            },
            "required": ["conv_id"]
        }),
        "ctl_bulk_demote_stale" => json!({
            "type": "object",
            "properties": {"older_than_hours": {"type": "number"}},
            "required": ["older_than_hours"]
        }),
        "ctl_audit_chats" => json!({
            "type": "object",
            "properties": {
                "scope": {"type": "string"},
                "stale_hours": {"type": "number"},
                "deep": {"type": "boolean"}
            }
        }),
        "ctl_lease_action" => json!({
            "type": "object",
            "properties": {"lease_id": {"type": "string"}, "action": {"type": "string"}},
            "required": ["lease_id", "action"]
        }),
        "ctl_rule_upsert" => json!({
            "type": "object",
            "properties": {"rule": {"type": "object"}},
            "required": ["rule"]
        }),
        "ctl_rule_toggle" => json!({
            "type": "object",
            "properties": {"rule_id": {"type": "string"}, "enabled": {"type": "boolean"}},
            "required": ["rule_id", "enabled"]
        }),
        "ctl_rule_delete" => json!({
            "type": "object",
            "properties": {"rule_id": {"type": "string"}},
            "required": ["rule_id"]
        }),
        _ => return None,
    };
    Some(schema)
}

fn tool_schema_model(name: &str) -> Option<Value> {
    let schema = match name {
        "ctl_acquire_phone" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "game_name": {"type": "string"},
                "apk_package": {"type": "string"},
                "apk_label": {"type": "string"},
                "needs_cooled_temp": {"type": "boolean"}
            }
        }),
        "ctl_hold_phone_for_human" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "duration_min": {"type": "integer", "minimum": 0, "maximum": 60},
                "reason": {"type": "string"},
                "human_confirmed": {"type": "boolean"}
            }
        }),
        "ctl_release_lease" => json!({
            "type": "object",
            "properties": {"conv_id": {"type": "string"}, "resource_id": {"type": "string"}}
        }),
        "ctl_record_receipt" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "decision_summary": {"type": "string"},
                "tradeoff_summary": {"type": "string"},
                "target_ref": {"type": "string"}
            },
            "required": ["decision_summary", "tradeoff_summary"]
        }),
        "ctl_defer_after" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "after_conv_id": {"type": "string"},
                "reason": {"type": "string"},
                "also_queue_pixel": {"type": "boolean"}
            },
            "required": ["after_conv_id"]
        }),
        "ctl_request_human" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "reason": {"type": "string"},
                "dedup_key": {"type": "string"}
            },
            "required": ["reason"]
        }),
        _ => return None,
    };
    Some(schema)
}

fn tool_schema(name: &str) -> Value {
    if let Some(admin) = tool_schema_admin(name) {
        return admin;
    }
    if let Some(model) = tool_schema_model(name) {
        return model;
    }
    match name {
        "ctl_load_preset" => json!({
            "type": "object",
            "properties": {"preset_name": {"type": "string"}},
            "required": ["preset_name"]
        }),
        "ctl_queue_add" => json!({
            "type": "object",
            "properties": {
                "conv_id": {"type": "string"},
                "kind": {"type": "string"},
                "payload_text": {"type": "string"},
                "prearmed": {"type": "boolean"}
            },
            "required": ["conv_id", "kind", "payload_text"]
        }),
        "ctl_veto_receipt" => json!({
            "type": "object",
            "properties": {"receipt_id": {"type": "string"}},
            "required": ["receipt_id"]
        }),
        "ctl_dismiss_incident" => json!({
            "type": "object",
            "properties": {"incident_id": {"type": "integer"}},
            "required": ["incident_id"]
        }),
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn tool_meta(visibility: ToolVisibility) -> Value {
    match visibility {
        ToolVisibility::Dashboard => json!({
            "ui": { "resourceUri": DASHBOARD_URI },
            "com.google.antigravity/ui": {
                "entrypoints": [
                    { "type": "global", "title": "Session Control" },
                    { "type": "aux_pane", "title": "Session Control" }
                ]
            }
        }),
        ToolVisibility::AppOnly => json!({ "ui": { "visibility": ["app"] } }),
        ToolVisibility::ModelOnly => json!({ "ui": { "visibility": ["model"] } }),
    }
}

fn dashboard_html(plugin_root: &Path) -> String {
    if let Ok(raw) = std::env::var("SESSION_CTL_DASHBOARD_HTML")
        && !raw.trim().is_empty()
    {
        let path = expand_tilde(raw.trim());
        if let Ok(html) = fs::read_to_string(path) {
            return html;
        }
    }
    let path = plugin_root.join("assets").join("dashboard.html");
    if let Ok(html) = fs::read_to_string(path) {
        return html;
    }
    "<!doctype html><html><body><p>Session Control dashboard not built.</p></body></html>"
        .to_owned()
}

fn tool_list_payload() -> Vec<Value> {
    TOOL_SPECS
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": tool_schema(spec.name),
                "_meta": tool_meta(spec.visibility)
            })
        })
        .collect()
}

fn handle_resource_read(id_val: &Value, params: &Map<String, Value>, plugin_root: &Path) -> Value {
    let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
    if uri != DASHBOARD_URI {
        return json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32602, "message": format!("unknown uri: {uri}") }
        });
    }
    json!({
        "jsonrpc": "2.0",
        "id": id_val,
        "result": {
            "contents": [{
                "uri": DASHBOARD_URI,
                "mimeType": MCP_MIME_TYPE,
                "text": dashboard_html(plugin_root)
            }]
        }
    })
}

#[must_use]
pub fn handle_mcp_request(
    req: &Map<String, Value>,
    state_dir: &Path,
    plugin_root: &Path,
) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let req_id = req.get("id");
    if req_id.is_none() && method.starts_with("notifications/") {
        return None;
    }
    let id_val = req_id.cloned().unwrap_or(Value::Null);
    let params = req
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match method {
        "initialize" => {
            let proto = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("2025-03-26");
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "protocolVersion": proto,
                    "serverInfo": { "name": "session-ctl", "version": "0.2.0" },
                    "capabilities": { "tools": {}, "resources": {} }
                }
            }))
        }
        "resources/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "resources": [{
                    "uri": DASHBOARD_URI,
                    "name": "Session Control Dashboard",
                    "mimeType": MCP_MIME_TYPE,
                    "_meta": { "ui": { "prefersBorder": false } }
                }]
            }
        })),
        "resources/read" => Some(handle_resource_read(&id_val, &params, plugin_root)),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": { "tools": tool_list_payload() }
        })),
        "tools/call" => Some(handle_tool_call(&id_val, &params, state_dir)),
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32601, "message": format!("method not found: {method}") }
        })),
    }
}

fn format_tool_result(req_id: &Value, data: Map<String, Value>) -> Value {
    let mut payload = Value::Object(data);
    let mut text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
    if text.len() > SOCKET_MAX_BYTES {
        let device = payload.get("device").cloned().unwrap_or_else(|| json!({}));
        payload = json!({ "error": "snapshot exceeded 256 KiB cap", "device": device });
        text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
    }
    json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "structuredContent": payload
        }
    })
}

fn handle_tool_call(req_id: &Value, params: &Map<String, Value>, state_dir: &Path) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let mut args = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(spec) = TOOL_SPECS.iter().find(|s| s.name == name) else {
        return json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32602, "message": format!("unknown tool: {name}") }
        });
    };
    if spec.visibility == ToolVisibility::ModelOnly
        && !args.contains_key("conv_id")
        && let Ok(env_cid) = std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        && !env_cid.trim().is_empty()
    {
        args.insert("conv_id".to_owned(), json!(env_cid.trim()));
    }
    if name == "ctl_acquire_phone" {
        args.insert("resource_id".to_owned(), json!("pixel"));
    }

    let token = if spec.needs_admin {
        read_admin_token(state_dir)
    } else {
        None
    };
    let is_refresh =
        name == "ctl_snapshot" && args.get("refresh").and_then(Value::as_bool) == Some(true);
    let timeout_ms = if is_refresh || name == "ctl_set_chat_mode" {
        5_000
    } else {
        UI_TIMEOUT_MS
    };
    match ipc_call(
        &state_dir.join("daemon.sock"),
        spec.rpc_method,
        Value::Object(args),
        timeout_ms,
        token.as_deref(),
    ) {
        Ok(data) => format_tool_result(req_id, data),
        Err(err) => {
            let msg = err.to_string();
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": true,
                    "content": [{ "type": "text", "text": msg }],
                    "structuredContent": { "error": msg }
                }
            })
        }
    }
}

pub fn run_mcp(state_dir: &Path, plugin_root: &Path) -> CtlResult<i32> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        let Ok(Value::Object(req)) = serde_json::from_str::<Value>(stripped) else {
            continue;
        };
        if let Some(resp) = handle_mcp_request(&req, state_dir, plugin_root) {
            let encoded = serde_json::to_string(&resp)?;
            writeln!(out, "{encoded}")?;
            out.flush()?;
        }
    }
    Ok(0)
}
