//! Hook, shim, lease arbitration, FIFO queue, yield nudge, and phone pause/resume RPCs.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::coordinator::{
    Coordinator, CoordinatorInner, GracefulPreempt, parse_pid_list, parse_str_list, pid_alive,
    send_signal_to_pid,
};
use crate::ipc::random_hex_bytes;
use crate::model::{
    APK_LABEL_MAX_CHARS, CONTENDED_YIELD_NUDGE_MS, CtlError, CtlResult,
    GRACEFUL_PREEMPT_TIMEOUT_MS, HUMAN_PRESENCE_WINDOW_MS, MANUAL_HOLD_DEFAULT_MIN,
    MANUAL_HOLD_MAX_MIN, MANUAL_HOLD_REASON_MAX_CHARS, PROMPT_RULES_MAX_ACTIVE, PixelSnapshot,
    truncate_chars,
};
use crate::probe::format_untrusted_snapshot;
use crate::schema::validate_game_name;

impl Coordinator {
    pub fn rpc_phone_resume(self: &Arc<Self>) -> CtlResult<Value> {
        let pinned = {
            let inner = self.lock_inner()?;
            let ts = inner.now_ms();
            let (_, pinned_holder, _) = inner.read_pixel_config();
            inner.conn.execute(
                "UPDATE resources SET paused_by_user = 0, updated_at_ms = ?1 \
                 WHERE resource_id = 'pixel'",
                params![ts],
            )?;
            if let Some(ref cid) = pinned_holder {
                inner.conn.execute(
                    "UPDATE leases SET state = 'queued', priority = priority + 10 \
                     WHERE resource_id = 'pixel' AND conv_id = ?1 AND state = 'preempted'",
                    params![cid],
                )?;
            }
            inner.sync_pixel_meta()?;
            inner.audit(
                "phone_resumed",
                pinned_holder.as_deref().unwrap_or(""),
                &json!({ "paused_holder": pinned_holder }),
            )?;
            pinned_holder
        };
        self.probe_pixel_tick();
        Ok(json!({ "paused": false, "paused_holder_conv_id": pinned }))
    }
}

impl CoordinatorInner {
    pub fn rpc_hook_pretool(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let tool_name = params
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_poll_loop = params
            .get("is_poll_loop")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if tool_name == "invoke_subagent" {
            return self.check_subagent_cap(conv_id);
        }
        let (allowed, reason, _) = self.check_or_acquire_pixel(conv_id, is_poll_loop)?;
        if allowed {
            return Ok(json!({ "decision": "allow" }));
        }
        self.record_pixel_denial(conv_id, &reason, is_poll_loop, "")
    }

    fn check_subagent_cap(&mut self, conv_id: &str) -> CtlResult<Value> {
        let chat = self.ensure_chat(conv_id, false)?;
        if chat.mode != "autopilot" {
            return Ok(json!({ "decision": "allow" }));
        }
        let Some((_, daily_sub_cap, _)) = self.get_autopilot_caps(conv_id) else {
            return Ok(json!({ "decision": "allow" }));
        };
        self.reset_daily_counters_if_needed(conv_id)?;
        let used: i64 = self
            .conn
            .query_row(
                "SELECT daily_auto_subagents FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if used >= daily_sub_cap {
            self.park_needs_human(
                conv_id,
                &format!("Daily Autopilot subagent cap reached ({used}/{daily_sub_cap})."),
                "daily_subagent_cap",
            )?;
            return Ok(json!({
                "decision": "deny",
                "reason": format!("session-ctl: daily Autopilot subagent cap ({daily_sub_cap}) reached.")
            }));
        }
        self.conn.execute(
            "UPDATE chats SET daily_auto_subagents = daily_auto_subagents + 1 WHERE conv_id = ?1",
            params![conv_id],
        )?;
        Ok(json!({ "decision": "allow" }))
    }

    fn handle_preinv_terminate(
        &self,
        conv_id: &str,
        inv_num: i64,
        hit_cap: bool,
        per_turn_cap: Option<i64>,
    ) -> CtlResult<Value> {
        self.conn.execute(
            "UPDATE chats SET terminate_turn = 0, turn_denial_count = 0, \
             last_denied_epoch = -1 WHERE conv_id = ?1",
            params![conv_id],
        )?;
        let msg = if let Some(cap) = per_turn_cap.filter(|_| hit_cap) {
            self.park_needs_human(
                conv_id,
                &format!("Autopilot per-turn invocation cap reached ({inv_num}/{cap})."),
                "per_turn_invocation_cap",
            )?;
            format!(
                "session-ctl: turn ended after hitting per-turn cap ({cap}). Parked in Needs Human."
            )
        } else {
            "session-ctl: turn ended to prevent phone-wait context burn. \
             You remain queued on pixel and will be woken automatically."
                .to_owned()
        };
        self.sync_active_hook_sentinel(conv_id);
        Ok(json!({ "inject_text": msg, "terminate": true }))
    }

    pub fn rpc_hook_preinv(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let inv_num = params
            .get("invocation_num")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let steps = params
            .get("initial_num_steps")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let chat = self.ensure_chat(conv_id, false)?;
        self.chat_run_states
            .insert(conv_id.to_owned(), "RUN_STATE_RUNNING".to_owned());
        self.cancel_release_grace_for_root(&chat.root_conv_id);
        let ts = self.now_ms();
        self.conn.execute(
            "UPDATE chats SET invocation_epoch = invocation_epoch + 1, last_activity_ms = ?1 \
             WHERE conv_id = ?2",
            params![ts, conv_id],
        )?;
        let per_turn_cap = self.get_autopilot_caps(conv_id).map(|c| c.2);
        let hit_cap = chat.mode == "autopilot" && per_turn_cap.is_some_and(|cap| inv_num >= cap);
        if chat.terminate_turn == 1 || hit_cap {
            return self.handle_preinv_terminate(conv_id, inv_num, hit_cap, per_turn_cap);
        }

        if inv_num == 0 {
            self.conn.execute(
                "UPDATE chats SET turn_denial_count = 0, last_denied_epoch = -1 WHERE conv_id = ?1",
                params![conv_id],
            )?;
            if chat.root_conv_id == conv_id
                && (chat.mode == "supervised" || chat.mode == "autopilot")
            {
                let prev_hash = if steps < chat.last_seen_step_count {
                    ""
                } else {
                    chat.last_prompt_rules_hash.as_str()
                };
                let (text, digest) = self.build_prompt_rules_injection(conv_id)?;
                self.conn.execute(
                    "UPDATE chats SET last_seen_step_count = ?1, last_prompt_rules_hash = ?2 \
                     WHERE conv_id = ?3",
                    params![steps, digest, conv_id],
                )?;
                if !text.is_empty() && digest != prev_hash {
                    let extra = self.take_preinv_notices(conv_id, &chat.root_conv_id, ts)?;
                    let combined = if extra.is_empty() {
                        text
                    } else {
                        format!("{text}\n\n{extra}")
                    };
                    return Ok(json!({ "inject_text": combined, "terminate": false }));
                }
            }
        }
        let extra = self.take_preinv_notices(conv_id, &chat.root_conv_id, ts)?;
        self.sync_active_hook_sentinel(conv_id);
        if extra.is_empty() {
            Ok(json!({ "terminate": false }))
        } else {
            Ok(json!({ "inject_text": extra, "terminate": false }))
        }
    }

    fn format_preempt_notice(&self, conv_id: &str, root_id: &str, ts: i64) -> Option<String> {
        let gp = self
            .graceful_preempts
            .values()
            .find(|g| g.holder_conv_id == conv_id || g.holder_conv_id == root_id)?;
        let rem_s = gp.deadline_ms.saturating_sub(ts).max(0) / 1_000;
        Some(format!(
            "[session-ctl] PRIORITY HANDOFF: User promoted '{}' to the front of the Pixel queue. \
             Finish your current atomic step, pull any needed logs, restore temporary device state, \
             stop Winlator, and call ctl_release_lease(resource_id='pixel') NOW \
             (auto-handoff in {rem_s}s; you will be re-queued right behind it if timed out).",
            gp.promoted_title
        ))
    }

    fn take_preinv_notices(&mut self, conv_id: &str, root_id: &str, ts: i64) -> CtlResult<String> {
        let mut parts = Vec::new();
        if let Some(msg) = self.format_preempt_notice(conv_id, root_id, ts) {
            parts.push(msg);
        }
        if let Some(msg) = self
            .unstarted_release_notice
            .remove(conv_id)
            .or_else(|| self.unstarted_release_notice.remove(root_id))
        {
            parts.push(msg);
        }
        let nudge = self.contended_yield_nudge(conv_id, ts)?;
        if !nudge.is_empty() {
            parts.push(nudge);
        }
        Ok(parts.join("\n\n"))
    }

    fn format_yield_nudge(
        &self,
        head_cid: &str,
        queued_len: usize,
        idle_s: i64,
    ) -> CtlResult<String> {
        let title = self
            .conn
            .query_row(
                "SELECT title FROM chats WHERE conv_id = ?1",
                params![head_cid],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_default();
        let next_label = if title.trim().is_empty() {
            head_cid.get(..8).unwrap_or(head_cid).to_owned()
        } else {
            title.trim().to_owned()
        };
        Ok(format!(
            "[session-ctl] {queued_len} session(s) queued for Pixel (next: {next_label}). \
             No ADB activity for {idle_s}s. If you are done with the phone for now \
             (editing, compiling, or arch-box work), call ctl_release_lease(resource_id='pixel') \
             immediately so the next session can run."
        ))
    }

    fn cancel_release_grace_for_root(&mut self, root_id: &str) {
        let lids: Vec<String> = self
            .conn
            .prepare(
                "SELECT lease_id FROM leases \
                 WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                   AND state IN ('held', 'reserved')",
            )
            .ok()
            .and_then(|mut stmt| {
                stmt.query_map(params![root_id], |r| r.get::<_, String>(0))
                    .ok()
                    .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default();
        for lid in lids {
            self.release_grace_deadlines.remove(&lid);
        }
    }

    fn contended_yield_nudge(&mut self, conv_id: &str, ts: i64) -> CtlResult<String> {
        if self.last_snapshot.winlator_running {
            return Ok(String::new());
        }
        let root_id = self
            .conn
            .query_row(
                "SELECT root_conv_id FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| conv_id.to_owned());
        let held = self
            .conn
            .query_row(
                "SELECT lease_id, tracked_pids_json, heartbeat_at_ms, granted_at_ms, \
                 manual_hold_until_ms FROM leases \
                 WHERE resource_id = 'pixel' AND root_conv_id = ?1 AND state = 'held' \
                 LIMIT 1",
                params![root_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((lease_id, pids_json, hb_ms, grant_ms, hold_until)) = held else {
            return Ok(String::new());
        };
        if hold_until > ts || !parse_pid_list(&pids_json).is_empty() {
            return Ok(String::new());
        }
        let last_adb = hb_ms.or(grant_ms).unwrap_or(0);
        if last_adb <= 0 || ts.saturating_sub(last_adb) < CONTENDED_YIELD_NUDGE_MS {
            return Ok(String::new());
        }
        let queued: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT conv_id FROM leases \
                 WHERE resource_id = 'pixel' AND state = 'queued' AND root_conv_id != ?1 \
                 ORDER BY priority DESC, created_at_ms ASC",
            )?;
            let mapped = stmt.query_map(params![root_id], |r| r.get::<_, String>(0))?;
            mapped.filter_map(Result::ok).collect()
        };
        let Some(head_cid) = queued.first() else {
            return Ok(String::new());
        };
        let key = (lease_id, head_cid.clone());
        if self.yield_nudge_sent.contains(&key) {
            return Ok(String::new());
        }
        if self.yield_nudge_sent.len() >= 64 {
            self.yield_nudge_sent.clear();
        }
        self.yield_nudge_sent.insert(key);
        self.format_yield_nudge(head_cid, queued.len(), ts.saturating_sub(last_adb) / 1_000)
    }

    fn build_prompt_rules_injection(&self, conv_id: &str) -> CtlResult<(String, String)> {
        let mut stmt = self.conn.prepare(
            "SELECT name, prompt_text, locked FROM rules \
             WHERE enforcement = 'prompt' AND enabled = 1 \
               AND (scope = 'global' OR scope = ?1) \
             ORDER BY locked DESC, CASE WHEN scope = ?1 THEN 0 ELSE 1 END, rule_id ASC \
             LIMIT ?2",
        )?;
        let limit_i64 = i64::try_from(PROMPT_RULES_MAX_ACTIVE).unwrap_or(12);
        let rows: Vec<(String, String, i64)> = stmt
            .query_map(params![conv_id, limit_i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .filter_map(Result::ok)
            .collect();
        if rows.is_empty() {
            return Ok((String::new(), String::new()));
        }
        let mut lines = Vec::with_capacity(rows.len().saturating_add(1));
        lines.push("[session-ctl active rules]".to_owned());
        for (name, text, locked) in rows {
            let tag = if locked == 1 { "LOCKED" } else { "rule" };
            lines.push(format!("- ({tag}) {name}: {text}"));
        }
        let body = lines.join("\n");
        let full_hex = hex::encode(Sha256::digest(body.as_bytes()));
        let digest = full_hex.get(..16).unwrap_or(&full_hex).to_owned();
        Ok((body, digest))
    }

    pub fn rpc_hook_stop(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let reason = params
            .get("termination_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cont_active = params
            .get("continuation_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fully_idle = params
            .get("fully_idle")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let chat = self.ensure_chat(conv_id, false)?;
        self.chat_run_states
            .insert(conv_id.to_owned(), "RUN_STATE_RUNNING".to_owned());
        self.cancel_release_grace_for_root(&chat.root_conv_id);
        let ts = self.now_ms();
        if chat.root_conv_id != conv_id {
            self.conn.execute(
                "UPDATE chats SET terminate_turn = 0, turn_denial_count = 0 WHERE conv_id = ?1",
                params![conv_id],
            )?;
            self.sync_active_hook_sentinel(conv_id);
            return Ok(json!({ "ok": true }));
        }

        self.prune_dead_pids()?;
        let in_manual_hold =
            self.handle_held_pixel_on_stop(conv_id, cont_active, fully_idle, ts)?;

        if chat.mode == "supervised" || chat.mode == "autopilot" {
            self.handle_enrolled_stop(&chat, reason, cont_active, fully_idle, in_manual_hold, ts)?;
        }
        if fully_idle {
            self.chat_run_states
                .insert(conv_id.to_owned(), "RUN_STATE_IDLE".to_owned());
            self.chat_bg_activity.remove(conv_id);
            self.resolve_deferred_waiters()?;
        }
        self.sync_active_hook_sentinel(conv_id);
        Ok(json!({ "ok": true }))
    }

    fn handle_held_pixel_on_stop(
        &mut self,
        conv_id: &str,
        cont_active: bool,
        fully_idle: bool,
        ts: i64,
    ) -> CtlResult<bool> {
        let held_pixel = self
            .conn
            .query_row(
                "SELECT lease_id, tracked_pids_json, manual_hold_until_ms FROM leases \
                 WHERE resource_id = 'pixel' AND conv_id = ?1 AND state = 'held' LIMIT 1",
                params![conv_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((lid, pids_json, hold_until)) = held_pixel else {
            return Ok(false);
        };
        let idle_no_pids = fully_idle && !cont_active && parse_pid_list(&pids_json).is_empty();
        if self.graceful_preempts.contains_key(&lid) && idle_no_pids {
            self.complete_graceful_preempt_on_stop(&lid, conv_id)?;
            return Ok(false);
        }
        if hold_until > ts {
            self.release_grace_deadlines.remove(&lid);
            return Ok(true);
        }
        if idle_no_pids {
            let grace = self.get_idle_kill_grace_ms(conv_id);
            self.release_grace_deadlines
                .insert(lid, ts.saturating_add(grace));
        }
        Ok(false)
    }

    fn handle_enrolled_stop(
        &mut self,
        chat: &crate::coordinator::ChatRow,
        reason: &str,
        cont_active: bool,
        fully_idle: bool,
        in_manual_hold: bool,
        ts: i64,
    ) -> CtlResult<()> {
        if matches!(
            reason,
            "ERROR" | "MAX_INVOCATIONS" | "MAX_TOKEN_BUDGET_EXCEEDED"
        ) {
            self.park_needs_human(
                &chat.conv_id,
                &format!("Turn ended with {reason}."),
                &format!("stop_{}", reason.to_ascii_lowercase()),
            )?;
        } else if in_manual_hold {
            // Keep chat active and silent while human manually tests on Pixel.
            self.conn.execute(
                "UPDATE chats SET last_activity_ms = ?1 WHERE conv_id = ?2",
                params![ts, chat.conv_id],
            )?;
            return Ok(());
        } else if chat.bucket != "needs_human" {
            if chat.mode == "supervised" && self.has_pending_queue_or_lease(&chat.conv_id) {
                self.park_needs_human(
                    &chat.conv_id,
                    "Supervised chat paused with held lease or pending queue.",
                    "supervised_stop",
                )?;
            } else {
                self.conn.execute(
                    "UPDATE chats SET bucket = 'idle', last_activity_ms = ?1 WHERE conv_id = ?2",
                    params![ts, chat.conv_id],
                )?;
            }
        }
        if reason == "NO_TOOL_CALL" && !cont_active && fully_idle && chat.mode == "autopilot" {
            self.maybe_dispatch_prearmed_queue(&chat.conv_id)?;
        }
        Ok(())
    }

    fn dispatch_egm_stage(&self, conv_id: &str, item_id: &str, payload: &str) -> CtlResult<()> {
        let Some(egm_params) = self.get_hook_rule_params("prearmed_egm_advance", Some(conv_id))
        else {
            return Ok(());
        };
        let allowed_json =
            serde_json::to_string(egm_params.get("allowed_stages").unwrap_or(&json!([])))?;
        let allowed = parse_str_list(&allowed_json);
        let cmd = payload
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('/');
        if !allowed.iter().any(|s| s == cmd) {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE chat_queue SET state = 'dispatched', dispatched_at_ms = ?1 WHERE item_id = ?2",
            params![self.now_ms(), item_id],
        )?;
        self.audit(
            "egm_stage_ready_for_human",
            conv_id,
            &json!({ "item_id": item_id, "cmd": payload }),
        )?;
        self.park_needs_human(
            conv_id,
            &format!("Pre-armed EGM command ready (run in chat): {payload}"),
            &format!("egm_ready:{item_id}"),
        )
    }

    fn maybe_dispatch_prearmed_queue(&self, conv_id: &str) -> CtlResult<()> {
        self.reset_daily_counters_if_needed(conv_id)?;
        let daily_cap = self.get_autopilot_caps(conv_id).map(|c| c.0);
        let used: i64 = self
            .conn
            .query_row(
                "SELECT daily_auto_turns FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let item = self
            .conn
            .query_row(
                "SELECT item_id, kind, payload_text FROM chat_queue \
                 WHERE conv_id = ?1 AND state = 'pending' AND prearmed = 1 \
                 ORDER BY seq ASC LIMIT 1",
                params![conv_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((item_id, kind, payload)) = item else {
            return Ok(());
        };
        if let Some(cap) = daily_cap
            && used >= cap
        {
            return self.park_needs_human(
                conv_id,
                &format!("Daily Autopilot auto-turn cap reached ({used}/{cap})."),
                "daily_turn_cap",
            );
        }
        let (ok, why) = self.can_wake_chat(conv_id);
        if !ok {
            self.audit("queue_dispatch_refused", conv_id, &json!({ "reason": why }))?;
            return Ok(());
        }
        if kind == "egm_stage" {
            return self.dispatch_egm_stage(conv_id, &item_id, &payload);
        }
        if !self.safe_wake_system(conv_id, "Queued Continuation", &payload) {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE chat_queue SET state = 'dispatched', dispatched_at_ms = ?1 WHERE item_id = ?2",
            params![self.now_ms(), item_id],
        )?;
        self.conn.execute(
            "UPDATE chats SET daily_auto_turns = daily_auto_turns + 1 WHERE conv_id = ?1",
            params![conv_id],
        )?;
        Ok(())
    }

    pub fn rpc_shim_check_device(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let (allowed, reason, lease_id) = self.check_or_acquire_pixel(conv_id, false)?;
        if allowed {
            let (_, _, cfg) = self.read_pixel_config();
            let serial = cfg
                .get("pixel_serial")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| self.last_snapshot.serial.clone());
            return Ok(json!({
                "allowed": true,
                "lease_id": lease_id,
                "pixel_serial": serial
            }));
        }
        let denied = self.record_pixel_denial(conv_id, &reason, false, "")?;
        let msg = denied
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or(&reason);
        Ok(json!({ "allowed": false, "reason": msg }))
    }

    pub fn rpc_shim_pid_add(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let lease_id = params
            .get("lease_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let pid = params
            .get("pid")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        if lease_id.is_empty() || pid == 0 {
            return Err(CtlError::Validation(
                "valid lease_id and positive pid required".to_owned(),
            ));
        }
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, tracked_pids_json FROM leases \
                 WHERE lease_id = ?1 AND state IN ('held', 'reserved')",
                params![lease_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((cid, raw_pids)) = row else {
            return Ok(json!({ "ok": true }));
        };
        let mut pids = parse_pid_list(&raw_pids);
        if !pids.contains(&pid) && pids.len() < 64 {
            pids.push(pid);
        }
        self.conn.execute(
            "UPDATE leases SET tracked_pids_json = ?1 WHERE lease_id = ?2",
            params![serde_json::to_string(&pids)?, lease_id],
        )?;
        let ts = self.now_ms();
        self.mark_pixel_device_used(lease_id, ts)?;
        let _exp = self.extend_lease_heartbeat(lease_id, &cid)?;
        self.release_grace_deadlines.remove(lease_id);
        self.chat_run_states
            .insert(cid, "RUN_STATE_RUNNING".to_owned());
        self.sync_pixel_meta()?;
        Ok(json!({ "ok": true }))
    }

    pub fn rpc_shim_pid_remove(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let lease_id = params
            .get("lease_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let pid = params
            .get("pid")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        if lease_id.is_empty() || pid == 0 {
            return Err(CtlError::Validation(
                "valid lease_id and positive pid required".to_owned(),
            ));
        }
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, tracked_pids_json FROM leases WHERE lease_id = ?1",
                params![lease_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((cid, raw_pids)) = row else {
            return Ok(json!({ "ok": true }));
        };
        let pids: Vec<u32> = parse_pid_list(&raw_pids)
            .into_iter()
            .filter(|&p| p != pid)
            .collect();
        self.conn.execute(
            "UPDATE leases SET tracked_pids_json = ?1 WHERE lease_id = ?2",
            params![serde_json::to_string(&pids)?, lease_id],
        )?;
        let _exp = self.extend_lease_heartbeat(lease_id, &cid)?;
        self.sync_pixel_meta()?;
        Ok(json!({ "ok": true }))
    }

    pub fn record_pixel_denial(
        &mut self,
        conv_id: &str,
        reason: &str,
        force_terminate: bool,
        game_name: &str,
    ) -> CtlResult<Value> {
        let chat = self.ensure_chat(conv_id, true)?;
        let mut count = chat.turn_denial_count;
        let mut last_epoch = chat.last_denied_epoch;
        let mut terminate = chat.terminate_turn;
        if last_epoch != chat.invocation_epoch {
            count = count.saturating_add(1);
            last_epoch = chat.invocation_epoch;
        }
        if force_terminate || count >= 2 {
            terminate = 1;
        }
        if chat.mode == "supervised" || chat.mode == "autopilot" {
            self.enqueue_pixel_if_needed(conv_id, &chat.root_conv_id, game_name)?;
        }
        self.conn.execute(
            "UPDATE chats SET turn_denial_count = ?1, last_denied_epoch = ?2, \
             terminate_turn = ?3, last_activity_ms = ?4, \
             bucket = CASE WHEN mode IN ('supervised','autopilot') THEN 'auto_queued' ELSE bucket END \
             WHERE conv_id = ?5",
            params![count, last_epoch, terminate, self.now_ms(), conv_id],
        )?;
        self.sync_active_hook_sentinel(conv_id);
        self.audit(
            "pixel_denied",
            conv_id,
            &json!({
                "reason": reason,
                "count": count,
                "epoch": chat.invocation_epoch,
                "terminate": terminate == 1
            }),
        )?;
        let hint = if chat.mode == "unmanaged" || chat.mode == "exempt" {
            "Enroll this chat in Session Control for automatic queueing/wakeup, \
             or switch to Mac/arch-box work without polling."
        } else {
            "You are queued on pixel and will be woken automatically. \
             Switch to Mac/arch-box work or end your turn without polling."
        };
        Ok(json!({
            "decision": "deny",
            "reason": format!("{reason} {hint}"),
            "turn_denial_count": count
        }))
    }

    pub fn enqueue_pixel_if_needed(
        &self,
        conv_id: &str,
        root_conv_id: &str,
        game_name: &str,
    ) -> CtlResult<()> {
        let existing = self
            .conn
            .query_row(
                "SELECT lease_id FROM leases \
                 WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                   AND state IN ('queued', 'reserved', 'held') LIMIT 1",
                params![root_conv_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if let Some(lid) = existing {
            if !game_name.is_empty() {
                self.conn.execute(
                    "UPDATE leases SET game_name = ?1 WHERE lease_id = ?2",
                    params![game_name, lid],
                )?;
            }
            return Ok(());
        }
        let (cool_enabled, _, _) = self.get_thermal_bounds(Some(conv_id));
        let lid = format!("lease-{}", random_hex_bytes(6));
        self.conn.execute(
            "INSERT INTO leases ( \
               lease_id, resource_id, conv_id, root_conv_id, state, \
               needs_cooled_temp, priority, created_at_ms, game_name \
             ) VALUES (?1, 'pixel', ?2, ?3, 'queued', ?4, 0, ?5, ?6)",
            params![
                lid,
                conv_id,
                root_conv_id,
                i64::from(cool_enabled),
                self.now_ms(),
                game_name
            ],
        )?;
        Ok(())
    }

    pub fn extend_lease_heartbeat(&self, lease_id: &str, conv_id: &str) -> CtlResult<i64> {
        let row = self
            .conn
            .query_row(
                "SELECT granted_at_ms, manual_hold_until_ms FROM leases \
                 WHERE lease_id = ?1 AND state IN ('held', 'reserved')",
                params![lease_id],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((granted_opt, hold_until)) = row else {
            return Ok(0);
        };
        let ts = self.now_ms();
        let (idle_ms, max_ms) = self.get_stuck_timeouts_ms(Some(conv_id));
        let granted_ts = granted_opt.unwrap_or(ts);
        let new_exp = ts
            .saturating_add(idle_ms)
            .min(granted_ts.saturating_add(max_ms))
            .max(hold_until);
        self.conn.execute(
            "UPDATE leases SET heartbeat_at_ms = ?1, expires_at_ms = ?2 WHERE lease_id = ?3",
            params![ts, new_exp, lease_id],
        )?;
        Ok(new_exp)
    }

    pub fn pixel_queue_blocks_caller(&self, root_id: &str) -> CtlResult<Option<String>> {
        let head = self
            .conn
            .query_row(
                "SELECT l.root_conv_id FROM leases l \
                 LEFT JOIN chats c ON c.conv_id = l.conv_id \
                 WHERE l.resource_id = 'pixel' AND l.state = 'queued' \
                   AND COALESCE(c.wait_after_conv_id, '') = '' \
                 ORDER BY l.priority DESC, l.created_at_ms ASC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if let Some(head_root) = head
            && head_root != root_id
        {
            return Ok(Some(format!(
                "Pixel queue head is {head_root} (FIFO order; waiting behind earlier queued chat)."
            )));
        }
        Ok(None)
    }

    pub fn mark_pixel_device_used(&self, lease_id: &str, ts: i64) -> CtlResult<()> {
        self.conn.execute(
            "UPDATE leases SET first_device_use_ms = ?1 \
             WHERE lease_id = ?2 AND resource_id = 'pixel' AND first_device_use_ms = 0",
            params![ts, lease_id],
        )?;
        Ok(())
    }

    fn grant_new_pixel_lease(
        &mut self,
        conv_id: &str,
        root_id: &str,
        ts: i64,
    ) -> CtlResult<String> {
        let (idle_ms, _) = self.get_stuck_timeouts_ms(Some(conv_id));
        let lease_id = format!("lease-{}", random_hex_bytes(6));
        let (cool_enabled, _, _) = self.get_thermal_bounds(Some(conv_id));
        self.conn.execute(
            "UPDATE leases SET state = 'released' \
             WHERE resource_id = 'pixel' AND root_conv_id = ?1 AND state = 'queued'",
            params![root_id],
        )?;
        self.conn.execute(
            "INSERT INTO leases ( \
               lease_id, resource_id, conv_id, root_conv_id, state, \
               needs_cooled_temp, priority, created_at_ms, granted_at_ms, \
               heartbeat_at_ms, expires_at_ms, first_device_use_ms \
             ) VALUES (?1, 'pixel', ?2, ?3, 'held', ?4, 0, ?5, ?5, ?5, ?6, ?5)",
            params![
                lease_id,
                conv_id,
                root_id,
                i64::from(cool_enabled),
                ts,
                ts.saturating_add(idle_ms)
            ],
        )?;
        self.conn.execute(
            "UPDATE chats SET bucket = 'active', wait_after_conv_id = '', wait_after_reason = '', \
             last_activity_ms = ?1 WHERE conv_id IN (?2, ?3)",
            params![ts, conv_id, root_id],
        )?;
        self.sync_active_hook_sentinel(conv_id);
        self.chat_run_states
            .insert(conv_id.to_owned(), "RUN_STATE_RUNNING".to_owned());
        self.sync_pixel_meta()?;
        self.audit(
            "pixel_acquired",
            conv_id,
            &json!({ "lease_id": lease_id, "root_conv_id": root_id }),
        )?;
        Ok(lease_id)
    }

    fn claim_existing_pixel_if_same_root(
        &mut self,
        conv_id: &str,
        root_conv_id: &str,
        ts: i64,
    ) -> CtlResult<Option<(bool, String, Option<String>)>> {
        let active = self
            .conn
            .query_row(
                "SELECT lease_id, conv_id, root_conv_id, state FROM leases \
                 WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') \
                 ORDER BY granted_at_ms DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((lid, active_cid, active_root, state)) = active else {
            return Ok(None);
        };
        if active_root != root_conv_id {
            return Ok(Some((
                false,
                format!("Pixel is currently {state} by conversation {active_root}."),
                None,
            )));
        }
        if state == "reserved" {
            self.conn.execute(
                "UPDATE leases SET state = 'held', wake_acked_at_ms = ?1 WHERE lease_id = ?2",
                params![ts, lid],
            )?;
            self.conn.execute(
                "UPDATE chats SET bucket = 'active', wait_after_conv_id = '', wait_after_reason = '', \
                 last_activity_ms = ?1 WHERE conv_id IN (?2, ?3)",
                params![ts, active_cid, active_root],
            )?;
        }
        self.mark_pixel_device_used(&lid, ts)?;
        let _exp = self.extend_lease_heartbeat(&lid, conv_id)?;
        self.release_grace_deadlines.remove(&lid);
        self.chat_run_states
            .insert(conv_id.to_owned(), "RUN_STATE_RUNNING".to_owned());
        self.sync_pixel_meta()?;
        Ok(Some((true, String::new(), Some(lid))))
    }

    fn check_or_acquire_pixel(
        &mut self,
        conv_id: &str,
        force_terminate: bool,
    ) -> CtlResult<(bool, String, Option<String>)> {
        let chat = self.ensure_chat(conv_id, true)?;
        let (paused, pinned, _) = self.read_pixel_config();
        if paused {
            return Ok((
                false,
                "Pixel phone work is paused by user (USER_PAUSED).".to_owned(),
                None,
            ));
        }
        let ts = self.now_ms();
        if let Some(res) =
            self.claim_existing_pixel_if_same_root(conv_id, &chat.root_conv_id, ts)?
        {
            return Ok(res);
        }
        if let Some(pin_id) =
            pinned.filter(|p| !p.is_empty() && p != conv_id && p != &chat.root_conv_id)
        {
            return Ok((
                false,
                format!("Pixel is reserved for resuming paused holder {pin_id}."),
                None,
            ));
        }
        if let Some(block_msg) = self.pixel_queue_blocks_caller(&chat.root_conv_id)? {
            return Ok((false, block_msg, None));
        }
        if force_terminate {
            return Ok((
                false,
                "Phone-wait polling pattern blocked.".to_owned(),
                None,
            ));
        }
        let lid = self.grant_new_pixel_lease(conv_id, &chat.root_conv_id, ts)?;
        Ok((true, String::new(), Some(lid)))
    }

    pub fn rpc_lease_acquire(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let resource_id = params
            .get("resource_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if resource_id.is_empty() {
            return Err(CtlError::Validation("resource_id required".to_owned()));
        }
        let mut forwarded = params.clone();
        forwarded.insert("resources".to_owned(), json!([resource_id]));
        self.rpc_lease_acquire_all(&forwarded)
    }

    fn check_resource_available_tx(
        &self,
        res_id: &str,
        conv_id: &str,
        root_id: &str,
    ) -> CtlResult<(bool, String)> {
        let (slots, paused, pinned) = self.ensure_resource_row(res_id)?;
        if res_id == "pixel" && paused == 1 {
            return Ok((false, "USER_PAUSED".to_owned()));
        }
        if res_id == "pixel"
            && let Some(pin) = pinned.filter(|p| !p.is_empty() && p != conv_id && p != root_id)
        {
            return Ok((false, format!("reserved for resuming {pin}")));
        }
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT root_conv_id FROM leases \
             WHERE resource_id = ?1 AND state IN ('held', 'reserved')",
        )?;
        let holder_roots: Vec<String> = stmt
            .query_map(params![res_id], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        let slots_usize = usize::try_from(slots.max(1)).unwrap_or(1);
        if !holder_roots.iter().any(|h| h == root_id) && holder_roots.len() >= slots_usize {
            return Ok((false, format!("{res_id} slots ({slots}) occupied")));
        }
        if res_id == "pixel"
            && holder_roots.is_empty()
            && let Some(msg) = self.pixel_queue_blocks_caller(root_id)?
        {
            return Ok((false, msg));
        }
        Ok((true, String::new()))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors single atomic transaction claim inputs"
    )]
    fn claim_resource_tx(
        &self,
        res_id: &str,
        conv_id: &str,
        root_id: &str,
        needs_cool: bool,
        apk_pkg: Option<&str>,
        ts: i64,
        idle_ms: i64,
        game_name: &str,
        game_name_set: bool,
    ) -> CtlResult<String> {
        let existing = self
            .conn
            .query_row(
                "SELECT lease_id, state FROM leases \
                 WHERE resource_id = ?1 AND root_conv_id = ?2 AND state IN ('held', 'reserved') \
                 LIMIT 1",
                params![res_id, root_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let lid = if let Some((existing_id, state)) = existing {
            if state == "reserved" {
                self.conn.execute(
                    "UPDATE leases SET state = 'held', wake_acked_at_ms = ?1 WHERE lease_id = ?2",
                    params![ts, existing_id],
                )?;
            }
            if res_id == "pixel" && game_name_set {
                self.conn.execute(
                    "UPDATE leases SET game_name = ?1 WHERE lease_id = ?2",
                    params![game_name, existing_id],
                )?;
            }
            let _exp = self.extend_lease_heartbeat(&existing_id, conv_id)?;
            existing_id
        } else {
            let new_id = format!("lease-{}", random_hex_bytes(6));
            self.conn.execute(
                "UPDATE leases SET state = 'released' \
                 WHERE resource_id = ?1 AND root_conv_id = ?2 AND state = 'queued'",
                params![res_id, root_id],
            )?;
            let gname = if res_id == "pixel" { game_name } else { "" };
            self.conn.execute(
                "INSERT INTO leases ( \
                   lease_id, resource_id, conv_id, root_conv_id, state, \
                   needs_cooled_temp, priority, created_at_ms, granted_at_ms, \
                   heartbeat_at_ms, expires_at_ms, game_name \
                 ) VALUES (?1, ?2, ?3, ?4, 'held', ?5, 0, ?6, ?6, ?6, ?7, ?8)",
                params![
                    new_id,
                    res_id,
                    conv_id,
                    root_id,
                    i64::from(needs_cool),
                    ts,
                    ts.saturating_add(idle_ms),
                    gname
                ],
            )?;
            new_id
        };
        if res_id == "pixel"
            && let Some(pkg) = apk_pkg.filter(|p| !p.is_empty())
        {
            self.set_pixel_config_key("apk_package", json!(pkg))?;
        }
        Ok(lid)
    }

    fn lease_holder_info(&self, res_id: &str) -> (String, String) {
        self.conn
            .query_row(
                "SELECT l.conv_id, COALESCE(c.title, '') FROM leases l \
                 LEFT JOIN chats c ON c.conv_id = l.conv_id \
                 WHERE l.resource_id = ?1 AND l.state IN ('held', 'reserved') LIMIT 1",
                params![res_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn mark_lease_active(&self, conv_id: &str, root_id: &str, ts: i64) -> CtlResult<()> {
        if conv_id == "cli-local" {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE chats SET \
               bucket = CASE WHEN bucket != 'needs_human' THEN 'active' ELSE bucket END, \
               wait_after_conv_id = '', wait_after_reason = '', \
               last_activity_ms = ?1 \
             WHERE conv_id IN (?2, ?3)",
            params![ts, conv_id, root_id],
        )?;
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "groups atomic multi-resource lease claim transaction inputs"
    )]
    fn run_acquire_all_tx(
        &self,
        ordered: &[String],
        conv_id: &str,
        root_id: &str,
        needs_cool: bool,
        apk_pkg: Option<&str>,
        ts: i64,
        idle_ms: i64,
        game_name: &str,
        game_name_set: bool,
    ) -> CtlResult<Result<Vec<String>, (String, String)>> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let tx_res = (|| -> CtlResult<Result<Vec<String>, (String, String)>> {
            for res_id in ordered {
                let (avail, reason) = self.check_resource_available_tx(res_id, conv_id, root_id)?;
                if !avail {
                    return Ok(Err((res_id.clone(), reason)));
                }
            }
            let mut acquired_ids = Vec::with_capacity(ordered.len());
            for res_id in ordered {
                let lid = self.claim_resource_tx(
                    res_id,
                    conv_id,
                    root_id,
                    needs_cool,
                    apk_pkg,
                    ts,
                    idle_ms,
                    game_name,
                    game_name_set,
                )?;
                acquired_ids.push(lid);
            }
            Ok(Ok(acquired_ids))
        })();
        match tx_res {
            Ok(Ok(ids)) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(Ok(ids))
            }
            Ok(Err(blocked)) => {
                drop(self.conn.execute_batch("ROLLBACK"));
                Ok(Err(blocked))
            }
            Err(err) => {
                drop(self.conn.execute_batch("ROLLBACK"));
                Err(err)
            }
        }
    }

    pub fn rpc_lease_acquire_all(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("cli-local")
            .to_owned();
        let ordered = parse_ordered_resources(params)?;
        let chat = self.ensure_chat(&conv_id, conv_id != "cli-local")?;
        let apk_pkg = parse_opt_str_field(params, "apk_package")?;
        let apk_label = parse_apk_label(params.get("apk_label"))?;
        let game_name_set = params.contains_key("game_name");
        let game_name = if game_name_set {
            validate_game_name(params.get("game_name"))?
        } else {
            String::new()
        };
        let (cool_default, _, _) = self.get_thermal_bounds(Some(&conv_id));
        let needs_cool = params
            .get("needs_cooled_temp")
            .and_then(Value::as_bool)
            .unwrap_or(cool_default);

        let ts = self.now_ms();
        let (idle_ms, _) = self.get_stuck_timeouts_ms(Some(&conv_id));
        let acquired_ids = match self.run_acquire_all_tx(
            &ordered,
            &conv_id,
            &chat.root_conv_id,
            needs_cool,
            apk_pkg.as_deref(),
            ts,
            idle_ms,
            &game_name,
            game_name_set,
        )? {
            Ok(ids) => ids,
            Err((res_id, reason)) => {
                if res_id == "pixel" && conv_id != "cli-local" {
                    let _denied = self.record_pixel_denial(&conv_id, &reason, false, &game_name)?;
                }
                let (h_id, h_title) = self.lease_holder_info(&res_id);
                return Ok(json!({
                    "acquired": false,
                    "queued_on": res_id,
                    "reason": reason,
                    "game_name": game_name,
                    "holder_conv_id": h_id,
                    "holder_title": h_title
                }));
            }
        };

        self.mark_lease_active(&conv_id, &chat.root_conv_id, ts)?;
        if conv_id != "cli-local" {
            self.chat_run_states
                .insert(conv_id.clone(), "RUN_STATE_RUNNING".to_owned());
            self.cancel_release_grace_for_root(&chat.root_conv_id);
        }
        self.sync_active_hook_sentinel(&conv_id);
        if ordered.iter().any(|r| r == "pixel") {
            if !apk_label.is_empty()
                && let Some(sha) = self.last_snapshot.base_apk_sha256.clone()
            {
                self.record_apk_label(&sha, &apk_label)?;
            }
            self.sync_pixel_meta()?;
        }
        Ok(json!({ "acquired": true, "leases": acquired_ids, "game_name": game_name }))
    }

    pub fn rpc_lease_heartbeat(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let lease_id = params
            .get("lease_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if lease_id.is_empty() {
            return Err(CtlError::Validation("lease_id required".to_owned()));
        }
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, resource_id FROM leases \
                 WHERE lease_id = ?1 AND state IN ('held', 'reserved')",
                params![lease_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((cid, res_id)) = row else {
            return Err(CtlError::NotFound(format!(
                "active lease not found: {lease_id}"
            )));
        };
        let exp = self.extend_lease_heartbeat(lease_id, &cid)?;
        if res_id == "pixel" {
            self.sync_pixel_meta()?;
        }
        Ok(json!({ "ok": true, "expires_at_ms": exp }))
    }

    fn collect_releasable_leases(
        &self,
        root_id: &str,
        res_filter: &str,
    ) -> CtlResult<Vec<(String, String)>> {
        if res_filter.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT lease_id, resource_id FROM leases \
                 WHERE root_conv_id = ?1 AND state IN ('held', 'reserved')",
            )?;
            let mapped = stmt.query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            return Ok(mapped.filter_map(Result::ok).collect());
        }
        let mut stmt = self.conn.prepare(
            "SELECT lease_id, resource_id FROM leases \
             WHERE root_conv_id = ?1 AND resource_id = ?2 \
               AND state IN ('held', 'reserved', 'queued')",
        )?;
        let mapped =
            stmt.query_map(params![root_id, res_filter], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(mapped.filter_map(Result::ok).collect())
    }

    pub fn rpc_lease_release(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let res_filter = params
            .get("resource_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let chat = self.ensure_chat(conv_id, false)?;
        let rows = self.collect_releasable_leases(&chat.root_conv_id, res_filter)?;

        let mut released = Vec::new();
        let mut pixel_released = false;
        let ts = self.now_ms();
        for (lid, res_id) in rows {
            self.conn.execute(
                "UPDATE leases SET state = 'released', heartbeat_at_ms = ?1, \
                 manual_hold_until_ms = 0, manual_hold_reason = '' WHERE lease_id = ?2",
                params![ts, lid],
            )?;
            self.release_grace_deadlines.remove(&lid);
            self.graceful_preempts.remove(&lid);
            pixel_released = pixel_released || res_id == "pixel";
            released.push(lid);
        }

        if !released.is_empty() && conv_id != "cli-local" {
            let still_held = self
                .conn
                .query_row(
                    "SELECT 1 FROM leases WHERE root_conv_id = ?1 \
                     AND state IN ('held', 'reserved') LIMIT 1",
                    params![&chat.root_conv_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            let running = self
                .chat_run_states
                .get(conv_id)
                .is_some_and(|s| s == "RUN_STATE_RUNNING");
            if !still_held && !running {
                self.conn.execute(
                    "UPDATE chats SET bucket = 'idle' WHERE conv_id = ?1 AND bucket = 'active'",
                    params![conv_id],
                )?;
            }
        }
        self.sync_active_hook_sentinel(conv_id);
        if pixel_released {
            let _stopped = self.cleanup_winlator_if_enabled(false)?;
            let snap = self.last_snapshot.clone();
            self.reconcile_pixel_brightness(false, &snap)?;
            self.sync_pixel_meta()?;
            self.resolve_deferred_waiters()?;
            self.schedule_next_pixel_holder()?;
        }
        Ok(json!({ "released": released }))
    }

    fn verify_human_presence(&self, conv_id: &str, root_id: &str, ts: i64) -> CtlResult<()> {
        let last_self = self.adapter.last_user_input_ms(conv_id);
        let last_root = if root_id == conv_id {
            0
        } else {
            self.adapter.last_user_input_ms(root_id)
        };
        let last_user = last_self.max(last_root);
        let window_min = HUMAN_PRESENCE_WINDOW_MS / 60_000;
        if last_user <= 0 || ts.saturating_sub(last_user) > HUMAN_PRESENCE_WINDOW_MS {
            return Err(CtlError::Validation(format!(
                "human presence required: no recent user message in the last {window_min} min"
            )));
        }
        Ok(())
    }

    fn resolve_pixel_lease_for_hold(
        &self,
        lease_id_opt: Option<&str>,
        root_id_opt: Option<&str>,
        is_admin: bool,
    ) -> CtlResult<(String, String, String)> {
        let row = if let Some(lid) = lease_id_opt {
            self.conn
                .query_row(
                    "SELECT lease_id, conv_id, root_conv_id, resource_id, state FROM leases \
                     WHERE lease_id = ?1",
                    params![lid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    },
                )
                .optional()?
                .filter(|(_, _, _, res, st)| {
                    res == "pixel" && matches!(st.as_str(), "held" | "reserved")
                })
                .map(|(l, c, r, _, _)| (l, c, r))
        } else if let Some(rid) = root_id_opt {
            self.conn
                .query_row(
                    "SELECT lease_id, conv_id, root_conv_id FROM leases \
                     WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                       AND state IN ('held', 'reserved') ORDER BY granted_at_ms DESC LIMIT 1",
                    params![rid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
        } else if is_admin {
            self.conn
                .query_row(
                    "SELECT lease_id, conv_id, root_conv_id FROM leases \
                     WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') \
                     ORDER BY granted_at_ms DESC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
        } else {
            None
        };
        row.ok_or_else(|| {
            CtlError::NotFound(
                "no active Pixel lease found for caller; acquire Pixel first".to_owned(),
            )
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "groups resolved lease hold transition fields"
    )]
    fn apply_manual_hold_update(
        &mut self,
        lid: &str,
        owner_cid: &str,
        owner_root: &str,
        duration_min: i64,
        reason: &str,
        is_admin: bool,
        ts: i64,
    ) -> CtlResult<Value> {
        if duration_min == 0 {
            self.conn.execute(
                "UPDATE leases SET manual_hold_until_ms = 0, manual_hold_reason = '' \
                 WHERE lease_id = ?1",
                params![lid],
            )?;
            let snap = self.last_snapshot.clone();
            self.reconcile_pixel_brightness(false, &snap)?;
            self.sync_pixel_meta()?;
            self.audit(
                "pixel_manual_hold_cleared",
                owner_cid,
                &json!({ "lease_id": lid, "admin": is_admin }),
            )?;
            return Ok(json!({
                "ok": true,
                "lease_id": lid,
                "manual_hold_until_ms": 0,
                "manual_hold_remaining_s": 0,
                "reason": ""
            }));
        }

        let until_ms = ts.saturating_add(duration_min.saturating_mul(60_000));
        let (idle_ms, _) = self.get_stuck_timeouts_ms(Some(owner_cid));
        let min_exp = until_ms.saturating_add(idle_ms);
        self.conn.execute(
            "UPDATE leases SET state = 'held', \
               wake_acked_at_ms = COALESCE(wake_acked_at_ms, ?1), \
               heartbeat_at_ms = ?1, \
               expires_at_ms = MAX(COALESCE(expires_at_ms, 0), ?2), \
               manual_hold_until_ms = ?3, manual_hold_reason = ?4 \
             WHERE lease_id = ?5",
            params![ts, min_exp, until_ms, reason, lid],
        )?;
        self.release_grace_deadlines.remove(lid);
        self.mark_lease_active(owner_cid, owner_root, ts)?;
        let snap = self.last_snapshot.clone();
        self.reconcile_pixel_brightness(false, &snap)?;
        self.sync_pixel_meta()?;
        self.audit(
            "pixel_manual_hold_set",
            owner_cid,
            &json!({
                "lease_id": lid,
                "duration_min": duration_min,
                "until_ms": until_ms,
                "reason": reason,
                "admin": is_admin
            }),
        )?;
        Ok(json!({
            "ok": true,
            "lease_id": lid,
            "manual_hold_until_ms": until_ms,
            "manual_hold_remaining_s": duration_min.saturating_mul(60),
            "reason": reason
        }))
    }

    pub fn rpc_lease_hold_for_human(
        &mut self,
        params: &Map<String, Value>,
        is_admin: bool,
    ) -> CtlResult<Value> {
        let (duration_min, reason, confirmed) = parse_manual_hold_args(params, is_admin)?;
        let ts = self.now_ms();
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let lease_id_opt = params
            .get("lease_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let root_id_opt = if !is_admin {
            if conv_id.is_empty() || conv_id == "cli-local" {
                return Err(CtlError::Validation(
                    "conv_id required for non-admin manual hold".to_owned(),
                ));
            }
            let chat = self.ensure_chat(conv_id, false)?;
            if duration_min > 0 {
                if !confirmed {
                    return Err(CtlError::Validation(
                        "human_confirmed=true required to book manual test hold".to_owned(),
                    ));
                }
                self.verify_human_presence(conv_id, &chat.root_conv_id, ts)?;
            }
            Some(chat.root_conv_id)
        } else if !conv_id.is_empty() && conv_id != "cli-local" {
            Some(self.ensure_chat(conv_id, false)?.root_conv_id)
        } else {
            None
        };

        let (lid, owner_cid, owner_root) =
            self.resolve_pixel_lease_for_hold(lease_id_opt, root_id_opt.as_deref(), is_admin)?;
        self.apply_manual_hold_update(
            &lid,
            &owner_cid,
            &owner_root,
            duration_min,
            &reason,
            is_admin,
            ts,
        )
    }

    pub fn complete_graceful_preempt_on_stop(
        &mut self,
        lease_id: &str,
        conv_id: &str,
    ) -> CtlResult<()> {
        let Some(gp) = self.graceful_preempts.remove(lease_id) else {
            return Ok(());
        };
        let requeue_prio = gp.promoted_priority.saturating_sub(5).max(1);
        self.conn.execute(
            "UPDATE leases SET state = 'queued', priority = MAX(priority, ?1), \
             manual_hold_until_ms = 0, manual_hold_reason = '', \
             first_device_use_ms = 0, wake_sent_at_ms = NULL, wake_acked_at_ms = NULL \
             WHERE lease_id = ?2",
            params![requeue_prio, lease_id],
        )?;
        self.release_grace_deadlines.remove(lease_id);
        self.sync_active_hook_sentinel(conv_id);
        let _stopped = self.cleanup_winlator_if_enabled(false)?;
        let snap = self.last_snapshot.clone();
        self.reconcile_pixel_brightness(false, &snap)?;
        self.sync_pixel_meta()?;
        self.audit(
            "pixel_graceful_preempt_completed",
            conv_id,
            &json!({
                "lease_id": lease_id,
                "reason": "holder_turn_ended",
                "promoted_conv_id": gp.promoted_conv_id
            }),
        )?;
        self.schedule_next_pixel_holder()
    }

    pub fn terminate_lease_pids(&self, lease_id: &str) -> CtlResult<Vec<u32>> {
        let raw_pids = self
            .conn
            .query_row(
                "SELECT tracked_pids_json FROM leases WHERE lease_id = ?1",
                params![lease_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_default();
        let mut killed_pids = Vec::new();
        for pid in parse_pid_list(&raw_pids) {
            if pid_alive(pid) && send_signal_to_pid(pid, "TERM") {
                killed_pids.push(pid);
            }
        }
        self.conn.execute(
            "UPDATE leases SET tracked_pids_json = '[]' WHERE lease_id = ?1",
            params![lease_id],
        )?;
        if !killed_pids.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(3);
            for _ in 0..60 {
                if Instant::now() >= deadline || !killed_pids.iter().any(|&p| pid_alive(p)) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            for &pid in &killed_pids {
                if pid_alive(pid) {
                    let _sent = send_signal_to_pid(pid, "KILL");
                }
            }
        }
        Ok(killed_pids)
    }

    fn resolve_promote_target(
        &self,
        params: &Map<String, Value>,
    ) -> CtlResult<(String, String, String, String)> {
        let lid = params
            .get("lease_id")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let cid_arg = params
            .get("conv_id")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let row = if !lid.is_empty() {
            self.conn
                .query_row(
                    "SELECT lease_id, conv_id, resource_id, state FROM leases WHERE lease_id = ?1",
                    params![lid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?
        } else if !cid_arg.is_empty() {
            self.conn
                .query_row(
                    "SELECT lease_id, conv_id, resource_id, state FROM leases \
                     WHERE resource_id = 'pixel' AND (conv_id = ?1 OR root_conv_id = ?1) \
                       AND state IN ('queued', 'preempted', 'held', 'reserved') \
                     ORDER BY created_at_ms DESC LIMIT 1",
                    params![cid_arg],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?
        } else {
            None
        };
        let Some((target_lease_id, target_conv_id, res_id, state)) = row else {
            return Err(CtlError::NotFound(
                "queued Pixel lease not found to promote".to_owned(),
            ));
        };
        if res_id != "pixel" {
            return Err(CtlError::Validation(
                "promote is only supported for pixel leases".to_owned(),
            ));
        }
        Ok((target_lease_id, target_conv_id, res_id, state))
    }

    fn bump_promoted_pixel_lease(&self, lease_id: &str, conv_id: &str) -> CtlResult<(i64, String)> {
        let max_prio: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(priority), 0) FROM leases \
                 WHERE resource_id = 'pixel' AND state IN ('queued', 'preempted')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let new_prio = max_prio.saturating_add(10);
        self.conn.execute(
            "UPDATE leases SET state = 'queued', priority = ?1 WHERE lease_id = ?2",
            params![new_prio, lease_id],
        )?;
        self.conn.execute(
            "UPDATE chats SET wait_after_conv_id = '', wait_after_reason = '' WHERE conv_id = ?1",
            params![conv_id],
        )?;
        let title = self
            .conn
            .query_row(
                "SELECT title FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| conv_id.get(..8).unwrap_or(conv_id).to_owned());
        Ok((new_prio, title))
    }

    fn initiate_graceful_preempt(
        &mut self,
        active_lease_id: &str,
        active_conv_id: &str,
        holder_state: &str,
        promoted_conv_id: &str,
        promoted_title: &str,
        new_prio: i64,
    ) -> CtlResult<bool> {
        let ts = self.now_ms();
        if holder_state == "reserved" {
            let requeue_prio = new_prio.saturating_sub(5).max(1);
            self.conn.execute(
                "UPDATE leases SET state = 'queued', priority = MAX(priority, ?1), \
                 wake_sent_at_ms = NULL, wake_acked_at_ms = NULL, first_device_use_ms = 0 \
                 WHERE lease_id = ?2",
                params![requeue_prio, active_lease_id],
            )?;
            self.graceful_preempts.remove(active_lease_id);
            self.schedule_next_pixel_holder()?;
            return Ok(false);
        }
        self.conn.execute(
            "UPDATE leases SET manual_hold_until_ms = 0, manual_hold_reason = '' \
             WHERE lease_id = ?1",
            params![active_lease_id],
        )?;
        let deadline_ms = self
            .graceful_preempts
            .get(active_lease_id)
            .map_or(ts.saturating_add(GRACEFUL_PREEMPT_TIMEOUT_MS), |g| {
                g.deadline_ms
            });
        self.graceful_preempts.insert(
            active_lease_id.to_owned(),
            GracefulPreempt {
                holder_conv_id: active_conv_id.to_owned(),
                promoted_conv_id: promoted_conv_id.to_owned(),
                promoted_title: promoted_title.to_owned(),
                promoted_priority: new_prio,
                deadline_ms,
            },
        );
        if self.chat_run_states.get(active_conv_id).map(String::as_str) == Some("RUN_STATE_IDLE") {
            let rem_s = deadline_ms.saturating_sub(ts).max(0) / 1_000;
            let body = format!(
                "User promoted '{promoted_title}' to the front of the Pixel queue. \
                 Clean up device state, stop Winlator, and call ctl_release_lease(resource_id='pixel') \
                 within {rem_s}s (auto-handoff + requeue after deadline)."
            );
            let _waked = self.safe_wake_system(active_conv_id, "Pixel Priority Handoff", &body);
        }
        Ok(true)
    }

    pub fn rpc_lease_promote(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let (lid, promoted_cid, _, state) = self.resolve_promote_target(params)?;
        if state == "held" || state == "reserved" {
            return Ok(json!({ "ok": true, "lease_id": lid, "already_active": true }));
        }
        if state != "queued" && state != "preempted" {
            return Err(CtlError::Validation(format!(
                "cannot promote lease in state {state:?}"
            )));
        }
        let (new_prio, title) = self.bump_promoted_pixel_lease(&lid, &promoted_cid)?;
        let holder = self
            .conn
            .query_row(
                "SELECT lease_id, conv_id, state FROM leases \
                 WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') \
                 ORDER BY granted_at_ms DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let mut preempting_lid = String::new();
        if let Some((cur_lease_id, cur_conv_id, holder_state)) = holder {
            if self.initiate_graceful_preempt(
                &cur_lease_id,
                &cur_conv_id,
                &holder_state,
                &promoted_cid,
                &title,
                new_prio,
            )? {
                preempting_lid = cur_lease_id;
            }
        } else {
            self.schedule_next_pixel_holder()?;
        }
        self.sync_pixel_meta()?;
        self.audit(
            "pixel_lease_promoted",
            &promoted_cid,
            &json!({
                "lease_id": lid,
                "priority": new_prio,
                "preempting_lease_id": preempting_lid
            }),
        )?;
        Ok(json!({
            "ok": true,
            "lease_id": lid,
            "priority": new_prio,
            "preempting_lease_id": preempting_lid,
            "grace_s": GRACEFUL_PREEMPT_TIMEOUT_MS / 1_000
        }))
    }

    pub fn rpc_lease_action(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let lease_id = params
            .get("lease_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if action == "promote" {
            return self.rpc_lease_promote(params);
        }
        if action == "hold_human" || action == "end_hold" {
            let mut hold_params = params.clone();
            if action == "end_hold" {
                hold_params.insert("duration_min".to_owned(), json!(0));
            } else if !hold_params.contains_key("duration_min") {
                hold_params.insert("duration_min".to_owned(), json!(MANUAL_HOLD_DEFAULT_MIN));
            }
            return self.rpc_lease_hold_for_human(&hold_params, true);
        }
        let new_state = match action {
            "requeue" => "queued",
            "revoke" => "released",
            _ => {
                return Err(CtlError::Validation(
                    "action must be 'requeue', 'revoke', 'promote', 'hold_human', or 'end_hold'"
                        .to_owned(),
                ));
            }
        };
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, resource_id FROM leases WHERE lease_id = ?1",
                params![lease_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((cid, res_id)) = row else {
            return Err(CtlError::NotFound(format!("lease not found: {lease_id}")));
        };
        self.conn.execute(
            "UPDATE leases SET state = ?1, heartbeat_at_ms = ?2, \
             manual_hold_until_ms = 0, manual_hold_reason = '', \
             first_device_use_ms = 0 WHERE lease_id = ?3",
            params![new_state, self.now_ms(), lease_id],
        )?;
        self.release_grace_deadlines.remove(lease_id);
        self.graceful_preempts.remove(lease_id);
        self.sync_active_hook_sentinel(&cid);
        if res_id == "pixel" {
            let snap = self.last_snapshot.clone();
            self.reconcile_pixel_brightness(false, &snap)?;
            self.sync_pixel_meta()?;
            self.schedule_next_pixel_holder()?;
        }
        Ok(json!({ "ok": true, "lease_id": lease_id, "state": new_state }))
    }

    pub fn rpc_phone_pause(&mut self) -> CtlResult<Value> {
        let ts = self.now_ms();
        let active = self
            .conn
            .query_row(
                "SELECT lease_id, conv_id FROM leases \
                 WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') \
                 ORDER BY granted_at_ms DESC LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let mut pinned_conv = None;
        if let Some((lid, cid)) = active {
            self.conn.execute(
                "UPDATE leases SET state = 'preempted', \
                 manual_hold_until_ms = 0, manual_hold_reason = '', \
                 first_device_use_ms = 0 WHERE lease_id = ?1",
                params![lid],
            )?;
            self.release_grace_deadlines.remove(&lid);
            self.graceful_preempts.remove(&lid);
            pinned_conv = Some(cid);
        }
        self.conn.execute(
            "UPDATE resources SET paused_by_user = 1, \
             paused_holder_conv_id = COALESCE(?1, paused_holder_conv_id), \
             updated_at_ms = ?2 WHERE resource_id = 'pixel'",
            params![pinned_conv, ts],
        )?;
        self.resolve_incidents_by_kind("pixel_unavailable")?;
        let snap = self.last_snapshot.clone();
        self.reconcile_pixel_brightness(true, &snap)?;
        self.sync_pixel_meta()?;
        self.audit(
            "phone_paused",
            pinned_conv.as_deref().unwrap_or(""),
            &json!({ "paused_holder": pinned_conv }),
        )?;
        Ok(json!({ "paused": true, "paused_holder_conv_id": pinned_conv }))
    }

    pub fn rpc_phone_force_stop(&self) -> CtlResult<Value> {
        let mut stmt = self.conn.prepare(
            "SELECT lease_id, tracked_pids_json FROM leases \
             WHERE resource_id = 'pixel' AND state IN ('held', 'reserved', 'preempted')",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(Result::ok)
            .collect();
        let mut killed_pids = Vec::new();
        for (lid, raw_pids) in rows {
            for pid in parse_pid_list(&raw_pids) {
                if pid_alive(pid) && send_signal_to_pid(pid, "TERM") {
                    killed_pids.push(pid);
                }
            }
            self.conn.execute(
                "UPDATE leases SET tracked_pids_json = '[]' WHERE lease_id = ?1",
                params![lid],
            )?;
        }
        if !killed_pids.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(3);
            for _ in 0..60 {
                if Instant::now() >= deadline || !killed_pids.iter().any(|&p| pid_alive(p)) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            for &pid in &killed_pids {
                if pid_alive(pid) {
                    let _sent = send_signal_to_pid(pid, "KILL");
                }
            }
        }
        let stopped_pkgs = self.cleanup_winlator_if_enabled(true)?;
        let snap = self.last_snapshot.clone();
        self.reconcile_pixel_brightness(true, &snap)?;
        self.sync_pixel_meta()?;
        self.audit(
            "phone_force_stop",
            "",
            &json!({ "killed_pids": killed_pids, "stopped_pkgs": stopped_pkgs }),
        )?;
        Ok(json!({ "killed_pids": killed_pids, "stopped_packages": stopped_pkgs }))
    }

    fn pick_queued_pixel_candidate(
        &self,
        pinned: Option<&str>,
    ) -> CtlResult<Option<(String, String, String, i64)>> {
        if let Some(pin) = pinned.filter(|s| !s.is_empty()) {
            let cand = self
                .conn
                .query_row(
                    "SELECT l.lease_id, l.conv_id, l.root_conv_id, l.needs_cooled_temp \
                     FROM leases l LEFT JOIN chats c ON c.conv_id = l.conv_id \
                     WHERE l.resource_id = 'pixel' AND l.conv_id = ?1 AND l.state = 'queued' \
                       AND COALESCE(c.wait_after_conv_id, '') = '' \
                     ORDER BY l.priority DESC, l.created_at_ms ASC LIMIT 1",
                    params![pin],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            if cand.is_some() {
                return Ok(cand);
            }
            self.conn.execute(
                "UPDATE resources SET paused_holder_conv_id = NULL WHERE resource_id = 'pixel'",
                [],
            )?;
        }
        let cand = self
            .conn
            .query_row(
                "SELECT l.lease_id, l.conv_id, l.root_conv_id, l.needs_cooled_temp \
                 FROM leases l LEFT JOIN chats c ON c.conv_id = l.conv_id \
                 WHERE l.resource_id = 'pixel' AND l.state = 'queued' \
                   AND COALESCE(c.wait_after_conv_id, '') = '' \
                 ORDER BY l.priority DESC, l.created_at_ms ASC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(cand)
    }

    fn reserve_and_wake_pixel(
        &self,
        lease_id: &str,
        conv_id: &str,
        root_id: &str,
        pinned: Option<&str>,
        cfg: &Map<String, Value>,
    ) -> CtlResult<()> {
        let apk_pkg = cfg.get("apk_package").and_then(Value::as_str);
        let mut snap: PixelSnapshot = self.last_snapshot.clone();
        if let (Some(pkg), Some(serial)) = (apk_pkg, self.last_snapshot.serial.as_deref()) {
            let (_, sha, _) = self.prober.probe_apk_meta(serial, Some(pkg));
            if sha.is_some() {
                snap.base_apk_sha256 = sha;
            }
        }
        let ts = self.now_ms();
        let (idle_ms, _) = self.get_stuck_timeouts_ms(Some(conv_id));
        self.conn.execute(
            "UPDATE leases SET state = 'reserved', granted_at_ms = ?1, heartbeat_at_ms = ?1, \
             expires_at_ms = ?2, wake_sent_at_ms = ?1, wake_acked_at_ms = NULL, \
             first_device_use_ms = 0 WHERE lease_id = ?3",
            params![ts, ts.saturating_add(idle_ms), lease_id],
        )?;
        if pinned == Some(conv_id) {
            self.conn.execute(
                "UPDATE resources SET paused_holder_conv_id = NULL WHERE resource_id = 'pixel'",
                [],
            )?;
        }
        self.mark_lease_active(conv_id, root_id, ts)?;
        self.sync_active_hook_sentinel(conv_id);
        self.sync_pixel_meta()?;
        let body = format!(
            "Pixel lease reserved for you. Compare base_apk_sha256 and flash only on mismatch.\n\n{}",
            format_untrusted_snapshot(&snap, lease_id)
        );
        let _waked = self.safe_wake_system(conv_id, "Pixel Lease Granted", &body);
        Ok(())
    }

    pub fn schedule_next_pixel_holder(&self) -> CtlResult<()> {
        let (paused, pinned, cfg) = self.read_pixel_config();
        if paused {
            return Ok(());
        }
        let active = self
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE resource_id = 'pixel' \
                 AND state IN ('held', 'reserved') LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()?;
        if active.is_some() {
            return Ok(());
        }
        if self.last_snapshot.adb_state != "device" || !self.last_snapshot.unlocked {
            return Ok(());
        }
        let Some((lease_id, conv_id, root_id, needs_cool)) =
            self.pick_queued_pixel_candidate(pinned.as_deref())?
        else {
            return Ok(());
        };
        let (cool_enabled, grant_c, trigger_c) = self.get_thermal_bounds(Some(&conv_id));
        if needs_cool == 1 && cool_enabled {
            let Some(temp) = self.last_snapshot.skin_temp_c else {
                self.park_needs_human(
                    &conv_id,
                    "Pixel thermal sensor unavailable.",
                    "thermal_sensor_missing",
                )?;
                return Ok(());
            };
            if self.needs_thermal_recovery(Some(temp), grant_c, trigger_c) {
                return Ok(());
            }
        }
        self.reserve_and_wake_pixel(&lease_id, &conv_id, &root_id, pinned.as_deref(), &cfg)
    }
}

fn parse_ordered_resources(params: &Map<String, Value>) -> CtlResult<Vec<String>> {
    let Some(raw) = params.get("resources").and_then(Value::as_array) else {
        return Err(CtlError::Validation(
            "resources must be a non-empty list (max 16)".to_owned(),
        ));
    };
    if raw.is_empty() || raw.len() > 16 {
        return Err(CtlError::Validation(
            "resources must be a non-empty list (max 16)".to_owned(),
        ));
    }
    let ordered: BTreeSet<String> = raw
        .iter()
        .filter_map(|v| v.as_str().map(str::trim))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if ordered.is_empty() {
        return Err(CtlError::Validation(
            "resources must contain valid resource IDs".to_owned(),
        ));
    }
    Ok(ordered.into_iter().collect())
}

fn parse_opt_str_field(params: &Map<String, Value>, key: &str) -> CtlResult<Option<String>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(CtlError::Validation(format!(
            "{key} must be a string or null"
        ))),
    }
}

fn parse_manual_hold_args(
    params: &Map<String, Value>,
    is_admin: bool,
) -> CtlResult<(i64, String, bool)> {
    let duration_min = match params.get("duration_min") {
        None | Some(Value::Null) => MANUAL_HOLD_DEFAULT_MIN,
        Some(v) if !v.is_boolean() => v.as_i64().ok_or_else(|| {
            CtlError::Validation(format!(
                "duration_min must be an integer in 0..={MANUAL_HOLD_MAX_MIN}"
            ))
        })?,
        Some(_) => {
            return Err(CtlError::Validation(format!(
                "duration_min must be an integer in 0..={MANUAL_HOLD_MAX_MIN}"
            )));
        }
    };
    if !(0..=MANUAL_HOLD_MAX_MIN).contains(&duration_min) {
        return Err(CtlError::Validation(format!(
            "duration_min must be in 0..={MANUAL_HOLD_MAX_MIN}, got {duration_min}"
        )));
    }
    let raw_reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let reason = if raw_reason.is_empty() && duration_min > 0 {
        "Manual human test".to_owned()
    } else {
        truncate_chars(raw_reason, MANUAL_HOLD_REASON_MAX_CHARS)
    };
    let confirmed = params
        .get("human_confirmed")
        .and_then(Value::as_bool)
        .unwrap_or(is_admin);
    Ok((duration_min, reason, confirmed))
}

fn parse_apk_label(raw: Option<&Value>) -> CtlResult<String> {
    match raw {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => {
            let cleaned = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if cleaned.chars().count() > APK_LABEL_MAX_CHARS {
                return Err(CtlError::Validation(format!(
                    "apk_label exceeds max length {APK_LABEL_MAX_CHARS}"
                )));
            }
            Ok(cleaned)
        }
        Some(_) => Err(CtlError::Validation(
            "apk_label must be a string or null".to_owned(),
        )),
    }
}
