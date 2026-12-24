//! Chat lifecycle, deferrals, audit, rules, presets, queues, receipts, incidents, and snapshots.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::thread;

use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::audit::{
    AuditResult, ChatAuditInput, DeepAuditRequest, TranscriptDigest, run_deep_flash_audit,
    run_deterministic_audit,
};
use crate::coordinator::{Coordinator, CoordinatorInner};
use crate::ipc::random_hex_bytes;
use crate::model::{
    AUDIT_SUMMARY_MAX_CHARS, AUTOPILOT_WAKE_BODY, AuditVerdict, ChatMode, CtlError, CtlResult,
    DEEP_AUDIT_TIMEOUT_S, DEFER_REASON_MAX_CHARS, MAX_AUDIT_CHATS, MAX_DEFER_HOPS, PhoneStateView,
    PixelSnapshot, QUEUE_MAX_PER_CHAT, QUEUE_PAYLOAD_MAX_CHARS, RECEIPT_SUMMARY_MAX_CHARS,
    USER_NOTE_MAX_CHARS, truncate_chars,
};
use crate::probe::format_exe_game_name;
use crate::schema::validate_rule_payload;

const ALLOWED_EGM_STAGES: &[&str] = &["egm-draft", "egm-review", "egm-resolve"];

struct LeaseSnapshotRow {
    lease_id: String,
    resource_id: String,
    conv_id: String,
    root_conv_id: String,
    state: String,
    needs_cool: i64,
    priority: i64,
    pids: String,
    exp: Option<i64>,
    game: String,
    hold_until: i64,
    hold_reason: String,
    first_use: i64,
    granted: Option<i64>,
    wake_acked: Option<i64>,
}

impl Coordinator {
    fn maybe_spawn_deep_audit(
        self: &Arc<Self>,
        inputs: Vec<ChatAuditInput>,
        digests: HashMap<String, TranscriptDigest>,
        det_results: HashMap<String, AuditResult>,
        ts: i64,
        stale_hours: f64,
    ) {
        let coord = Arc::clone(self);
        drop(
            thread::Builder::new()
                .name("session-ctl-deep-audit".to_owned())
                .spawn(move || {
                    run_deep_audit_worker(&coord, &inputs, &digests, &det_results, ts, stale_hours);
                }),
        );
    }

    pub fn rpc_audit_run(self: &Arc<Self>, params: &Map<String, Value>) -> CtlResult<Value> {
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all");
        if scope != "all" && scope != "enrolled" {
            return Err(CtlError::Validation(
                "scope must be 'all' or 'enrolled'".to_owned(),
            ));
        }
        let stale_hours = parse_hours_range(params.get("stale_hours").unwrap_or(&json!(24)))?;
        let deep = params.get("deep").and_then(Value::as_bool).unwrap_or(false);

        let (ts, inputs) = {
            let inner = self.lock_inner()?;
            (inner.now_ms(), inner.collect_audit_inputs(scope)?)
        };
        let (det_results, digests) =
            run_deterministic_audit(&inputs, self.adapter.brain_dir(), ts, stale_hours);

        let (deep_started, deep_running) = {
            let mut inner = self.lock_inner()?;
            inner.persist_audit_results(&det_results, ts)?;
            inner.audit_state.last_at_ms = ts;
            inner.audit_state.last_error.clear();
            inner.audit(
                "audit_deterministic",
                "",
                &json!({ "scope": scope, "count": det_results.len() }),
            )?;
            let mut started = false;
            if deep && !inner.audit_state.running && !inputs.is_empty() {
                inner.audit_state.running = true;
                "building_prompt".clone_into(&mut inner.audit_state.phase);
                inner.audit_state.started_at_ms = ts;
                inner.audit_state.step_count = 0;
                started = true;
            }
            (started, inner.audit_state.running)
        };

        let verdicts_map: Map<String, Value> = det_results
            .iter()
            .map(|(cid, r)| {
                (
                    cid.clone(),
                    json!({ "verdict": r.verdict.as_str(), "summary": r.summary }),
                )
            })
            .collect();
        let audited = det_results.len();
        if deep_started {
            self.maybe_spawn_deep_audit(inputs, digests, det_results, ts, stale_hours);
        }
        Ok(json!({
            "audited": audited,
            "deep_started": deep_started,
            "deep_running": deep_running,
            "verdicts": Value::Object(verdicts_map)
        }))
    }

    pub fn rpc_snapshot_get(self: &Arc<Self>, params: &Map<String, Value>) -> CtlResult<Value> {
        if params.get("refresh").and_then(Value::as_bool) == Some(true) {
            self.refresh_conversations();
            let coord = Arc::clone(self);
            drop(
                thread::Builder::new()
                    .name("session-ctl-manual-probe".to_owned())
                    .spawn(move || coord.probe_pixel_tick()),
            );
        }
        let inner = self.lock_inner()?;
        inner.build_snapshot_payload()
    }
}

fn run_deep_audit_worker(
    coord: &Arc<Coordinator>,
    inputs: &[ChatAuditInput],
    digests: &HashMap<String, TranscriptDigest>,
    det_results: &HashMap<String, AuditResult>,
    started_ms: i64,
    stale_hours: f64,
) {
    let on_created = |cid: &str| {
        if let Ok(mut inner) = coord.lock_inner() {
            inner.audit_state.active_conv_id = Some(cid.to_owned());
        }
    };
    let on_progress = |phase: &str, steps: usize| {
        if let Ok(mut inner) = coord.lock_inner() {
            phase.clone_into(&mut inner.audit_state.phase);
            inner.audit_state.step_count = steps;
        }
    };
    let req = DeepAuditRequest {
        chats: inputs,
        digests,
        det_results,
        now_ms_val: started_ms,
        stale_hours,
        timeout_s: DEEP_AUDIT_TIMEOUT_S,
    };
    let outcome = run_deep_flash_audit(coord.adapter.as_ref(), &req, &on_created, &on_progress);
    if let Ok(mut inner) = coord.lock_inner() {
        let done_ts = inner.now_ms();
        match outcome {
            Ok(deep_results) => {
                drop(inner.persist_audit_results(&deep_results, done_ts));
                "done".clone_into(&mut inner.audit_state.phase);
                inner.audit_state.last_updated_count = deep_results.len();
                inner.audit_state.last_at_ms = done_ts;
                inner.audit_state.last_error.clear();
                drop(inner.audit(
                    "audit_deep_completed",
                    "",
                    &json!({ "updated": deep_results.len() }),
                ));
            }
            Err(err) => {
                let msg = truncate_chars(&err.to_string(), 200);
                "error".clone_into(&mut inner.audit_state.phase);
                inner.audit_state.last_at_ms = done_ts;
                inner.audit_state.last_error.clone_from(&msg);
                drop(inner.audit("audit_deep_failed", "", &json!({ "error": msg })));
            }
        }
        inner.audit_state.running = false;
        inner.audit_state.started_at_ms = 0;
        inner.audit_state.active_conv_id = None;
    }
}

fn parse_hours_range(raw: &Value) -> CtlResult<f64> {
    if raw.is_boolean() {
        return Err(CtlError::Validation(
            "hours must be a number in [1, 720]".to_owned(),
        ));
    }
    let Some(hours) = raw.as_f64() else {
        return Err(CtlError::Validation(
            "hours must be a number in [1, 720]".to_owned(),
        ));
    };
    if !hours.is_finite() || !(1.0..=720.0).contains(&hours) {
        return Err(CtlError::Validation(format!(
            "hours must be in [1, 720], got {hours}"
        )));
    }
    Ok(hours)
}

impl CoordinatorInner {
    fn activate_autopilot_chat(&self, conv_id: &str) -> CtlResult<(bool, bool)> {
        let row = self
            .conn
            .query_row(
                "SELECT root_conv_id, bucket, audit_verdict FROM chats WHERE conv_id = ?1",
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
        let Some((root_id, bucket, verdict)) = row else {
            return Ok((false, false));
        };
        let has_lease = self
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE root_conv_id = ?1 AND resource_id = 'pixel' \
                 AND state IN ('held', 'reserved') LIMIT 1",
                params![root_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if has_lease || bucket == "active" {
            return Ok((false, false));
        }
        let (ok, why) = self.can_wake_chat(conv_id);
        if !ok {
            self.audit("wake_refused", conv_id, &json!({ "reason": why }))?;
            return Ok((false, false));
        }
        if let Ok(Some(summary)) = self.adapter.get_conversation(conv_id, 1_000)
            && summary.run_state == "RUN_STATE_RUNNING"
        {
            return Ok((false, false));
        }
        if verdict == "waiting_phone" || bucket == "auto_queued" {
            self.enqueue_pixel_if_needed(conv_id, &root_id, "")?;
            self.conn.execute(
                "UPDATE chats SET bucket = 'auto_queued' WHERE conv_id = ?1",
                params![conv_id],
            )?;
            self.sync_active_hook_sentinel(conv_id);
            self.schedule_next_pixel_holder()?;
            self.audit("autopilot_queued_pixel", conv_id, &json!({}))?;
            return Ok((false, true));
        }
        let waked = self.safe_wake_system(conv_id, "Autopilot Activated", AUTOPILOT_WAKE_BODY);
        if waked {
            self.conn.execute(
                "UPDATE chats SET bucket = 'active', last_activity_ms = ?1 WHERE conv_id = ?2",
                params![self.now_ms(), conv_id],
            )?;
        }
        Ok((waked, false))
    }

    pub fn rpc_chat_set_mode(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mode_str = params
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let mode = ChatMode::parse(mode_str)?;
        let prev = self.ensure_chat(conv_id, true)?;
        let ts = self.now_ms();
        let enrolled_at = if mode.is_enrolled() { Some(ts) } else { None };
        self.conn.execute(
            "UPDATE chats SET mode = ?1, enrolled_at_ms = COALESCE(enrolled_at_ms, ?2), \
             last_activity_ms = ?3 WHERE conv_id = ?4",
            params![mode.as_str(), enrolled_at, ts, conv_id],
        )?;
        if !mode.is_enrolled() {
            self.conn.execute(
                "UPDATE leases SET state = 'released' WHERE conv_id = ?1 AND state = 'queued'",
                params![conv_id],
            )?;
            self.conn.execute(
                "UPDATE resources SET paused_holder_conv_id = NULL \
                 WHERE resource_id = 'pixel' AND paused_holder_conv_id = ?1",
                params![conv_id],
            )?;
        }
        self.sync_active_hook_sentinel(conv_id);
        self.audit(
            "chat_mode_changed",
            conv_id,
            &json!({ "mode": mode.as_str() }),
        )?;

        let explicit_wake = params.get("wake").and_then(Value::as_bool);
        let should_activate = mode == ChatMode::Autopilot
            && (explicit_wake == Some(true)
                || (explicit_wake.is_none() && prev.mode != "autopilot"));
        let (waked, queued_pixel) = if should_activate {
            self.activate_autopilot_chat(conv_id)?
        } else {
            (false, false)
        };
        Ok(json!({
            "conv_id": conv_id,
            "mode": mode.as_str(),
            "waked": waked,
            "queued_pixel": queued_pixel
        }))
    }

    fn resolve_chat_target(&self, query: &str) -> CtlResult<(String, String)> {
        let cleaned = query.trim();
        if cleaned.is_empty() {
            return Err(CtlError::Validation("after_conv_id required".to_owned()));
        }
        if let Some(exact) = self
            .conn
            .query_row(
                "SELECT conv_id, title FROM chats WHERE conv_id = ?1",
                params![cleaned],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            return Ok(exact);
        }
        let low = cleaned.to_ascii_lowercase();
        let mut stmt = self
            .conn
            .prepare("SELECT conv_id, title FROM chats LIMIT 200")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(Result::ok)
            .collect();
        let pref: Vec<&(String, String)> = rows
            .iter()
            .filter(|(cid, _)| cleaned.len() >= 6 && cid.to_ascii_lowercase().starts_with(&low))
            .collect();
        if pref.len() == 1
            && let Some(hit) = pref.first()
        {
            return Ok((hit.0.clone(), hit.1.clone()));
        }
        if pref.len() > 1 {
            return Err(CtlError::Validation(format!(
                "ambiguous after_conv_id prefix: {cleaned:?}"
            )));
        }
        let title_hits: Vec<&(String, String)> = rows
            .iter()
            .filter(|(_, title)| title.to_ascii_lowercase().contains(&low))
            .collect();
        if title_hits.len() == 1
            && let Some(hit) = title_hits.first()
        {
            return Ok((hit.0.clone(), hit.1.clone()));
        }
        if title_hits.len() > 1 {
            let names: Vec<String> = title_hits
                .iter()
                .take(4)
                .map(|(cid, t)| format!("{t} ({})", cid.get(..8).unwrap_or(cid)))
                .collect();
            return Err(CtlError::Validation(format!(
                "ambiguous session target {cleaned:?}; matches: {}",
                names.join(", ")
            )));
        }
        Err(CtlError::NotFound(format!(
            "target session not found: {cleaned:?}"
        )))
    }

    fn has_defer_cycle(&self, conv_id: &str, target_id: &str) -> bool {
        let mut cur = target_id.to_owned();
        for _ in 0..MAX_DEFER_HOPS {
            if cur == conv_id {
                return true;
            }
            let next = self
                .conn
                .query_row(
                    "SELECT wait_after_conv_id FROM chats WHERE conv_id = ?1",
                    params![cur],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default();
            if next.is_empty() {
                return false;
            }
            cur = next;
        }
        true
    }

    fn is_chat_run_active(&self, conv_id: &str) -> bool {
        let row = self
            .conn
            .query_row(
                "SELECT root_conv_id, bucket FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let root_id = row
            .as_ref()
            .map_or_else(|| conv_id.to_owned(), |r| r.0.clone());
        let has_px = self
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                 AND state IN ('held', 'reserved', 'queued') LIMIT 1",
                params![root_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some();
        if has_px {
            return true;
        }
        if self
            .chat_bg_activity
            .get(conv_id)
            .is_some_and(|bg| bg.is_active())
        {
            return true;
        }
        match self.chat_run_states.get(conv_id).map(String::as_str) {
            Some("RUN_STATE_RUNNING") => true,
            Some("RUN_STATE_IDLE") => false,
            _ => row.is_some_and(|(_, bucket)| bucket == "active"),
        }
    }

    fn yield_pixel_for_defer(
        &mut self,
        conv_id: &str,
        root_id: &str,
        mut also_queue: bool,
    ) -> CtlResult<(bool, bool)> {
        let active_px: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT lease_id, game_name FROM leases \
                 WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                   AND state IN ('held', 'reserved')",
            )?;
            let mapped = stmt.query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            mapped.filter_map(Result::ok).collect()
        };
        let mut yielded_game = String::new();
        for (lid, gname) in &active_px {
            if yielded_game.is_empty() && !gname.is_empty() {
                yielded_game.clone_from(gname);
            }
            self.conn.execute(
                "UPDATE leases SET state = 'released' WHERE lease_id = ?1",
                params![lid],
            )?;
            self.release_grace_deadlines.remove(lid);
            also_queue = true;
        }
        if also_queue {
            self.enqueue_pixel_if_needed(conv_id, root_id, &yielded_game)?;
        }
        Ok((also_queue, !active_px.is_empty()))
    }

    fn clear_chat_defer(&self, conv_id: &str) -> CtlResult<Value> {
        self.conn.execute(
            "UPDATE chats SET wait_after_conv_id = '', wait_after_reason = '' WHERE conv_id = ?1",
            params![conv_id],
        )?;
        self.audit("chat_defer_cleared", conv_id, &json!({}))?;
        self.schedule_next_pixel_holder()?;
        Ok(json!({ "conv_id": conv_id, "deferred": false, "cleared": true }))
    }

    fn apply_chat_defer_state(
        &mut self,
        chat: &crate::coordinator::ChatRow,
        target_id: &str,
        reason: &str,
        req_queue: bool,
    ) -> CtlResult<bool> {
        let (also_queue, yielded_any) =
            self.yield_pixel_for_defer(&chat.conv_id, &chat.root_conv_id, req_queue)?;
        let new_bucket = if chat.mode == "supervised" || chat.mode == "autopilot" {
            "auto_queued"
        } else {
            chat.bucket.as_str()
        };
        self.conn.execute(
            "UPDATE chats SET wait_after_conv_id = ?1, wait_after_reason = ?2, \
             bucket = ?3, last_activity_ms = ?4 WHERE conv_id = ?5",
            params![target_id, reason, new_bucket, self.now_ms(), chat.conv_id],
        )?;
        self.sync_active_hook_sentinel(&chat.conv_id);
        if yielded_any {
            let _stopped = self.cleanup_winlator_if_enabled(false)?;
            self.sync_pixel_meta()?;
        }
        self.schedule_next_pixel_holder()?;
        self.audit(
            "chat_deferred",
            &chat.conv_id,
            &json!({ "after_conv_id": target_id, "reason": reason }),
        )?;
        Ok(also_queue)
    }

    pub fn rpc_chat_defer(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let chat = self.ensure_chat(conv_id, false)?;
        let after_raw = params
            .get("after_conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if after_raw.is_empty() {
            return self.clear_chat_defer(conv_id);
        }
        let (target_id, target_title) = self.resolve_chat_target(after_raw)?;
        if self.has_defer_cycle(conv_id, &target_id) {
            return Err(CtlError::Validation(format!(
                "circular defer dependency involving {}",
                target_id.get(..8).unwrap_or(&target_id)
            )));
        }
        let reason = truncate_chars(
            params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim(),
            DEFER_REASON_MAX_CHARS,
        );
        if !self.is_chat_run_active(&target_id) {
            return Ok(json!({
                "conv_id": conv_id,
                "deferred": false,
                "already_complete": true,
                "after_conv_id": target_id,
                "after_title": target_title
            }));
        }
        let req_queue = params
            .get("also_queue_pixel")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let also_queue = self.apply_chat_defer_state(&chat, &target_id, &reason, req_queue)?;
        Ok(json!({
            "conv_id": conv_id,
            "deferred": true,
            "after_conv_id": target_id,
            "after_title": target_title,
            "reason": reason,
            "queued_pixel": also_queue
        }))
    }

    pub fn resolve_deferred_waiters(&self) -> CtlResult<()> {
        let mut stmt = self.conn.prepare(
            "SELECT conv_id, root_conv_id, wait_after_conv_id FROM chats \
             WHERE wait_after_conv_id != '' LIMIT 40",
        )?;
        let waiters: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(Result::ok)
            .collect();
        let mut any_resolved = false;
        for (cid, root_id, target_id) in waiters {
            if self.is_chat_run_active(&target_id) {
                continue;
            }
            self.conn.execute(
                "UPDATE chats SET wait_after_conv_id = '', wait_after_reason = '' \
                 WHERE conv_id = ?1",
                params![cid],
            )?;
            let title = self
                .conn
                .query_row(
                    "SELECT title FROM chats WHERE conv_id = ?1",
                    params![target_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_default();
            let short = target_id.get(..8).unwrap_or(&target_id);
            let label = if title.trim().is_empty() {
                short.to_owned()
            } else {
                title.trim().to_owned()
            };
            self.audit(
                "chat_defer_resolved",
                &cid,
                &json!({ "after_conv_id": target_id }),
            )?;
            any_resolved = true;
            let has_px_q = self
                .conn
                .query_row(
                    "SELECT 1 FROM leases WHERE resource_id = 'pixel' AND root_conv_id = ?1 \
                     AND state = 'queued' LIMIT 1",
                    params![root_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !has_px_q {
                let body = format!(
                    "Deferred dependency '{label}' ({short}) has finished its run. \
                     You are unblocked to continue."
                );
                if self.safe_wake_system(&cid, "Deferred Dependency Finished", &body) {
                    self.conn.execute(
                        "UPDATE chats SET bucket = 'active', last_activity_ms = ?1 \
                         WHERE conv_id = ?2",
                        params![self.now_ms(), cid],
                    )?;
                }
            }
        }
        if any_resolved {
            self.schedule_next_pixel_holder()?;
        }
        Ok(())
    }

    pub fn rpc_chat_set_meta(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() {
            return Err(CtlError::Validation("conv_id required".to_owned()));
        }
        let row = self.ensure_chat(conv_id, true)?;
        let mut pinned_val = row.pinned;
        let mut note_val = row.user_note;
        if let Some(raw_pin) = params.get("pinned") {
            let Some(flag) = raw_pin.as_bool() else {
                return Err(CtlError::Validation("pinned must be a boolean".to_owned()));
            };
            pinned_val = i64::from(flag);
        }
        if let Some(raw_note) = params.get("user_note") {
            let Some(text) = raw_note.as_str() else {
                return Err(CtlError::Validation(
                    "user_note must be a string".to_owned(),
                ));
            };
            let cleaned = text.trim();
            if cleaned.chars().count() > USER_NOTE_MAX_CHARS {
                return Err(CtlError::Validation(format!(
                    "user_note exceeds max length {USER_NOTE_MAX_CHARS}"
                )));
            }
            cleaned.clone_into(&mut note_val);
        }
        self.conn.execute(
            "UPDATE chats SET pinned = ?1, user_note = ?2 WHERE conv_id = ?3",
            params![pinned_val, note_val, conv_id],
        )?;
        self.audit(
            "chat_meta_updated",
            conv_id,
            &json!({ "pinned": pinned_val == 1, "note_len": note_val.len() }),
        )?;
        Ok(json!({
            "conv_id": conv_id,
            "pinned": pinned_val == 1,
            "user_note": note_val
        }))
    }

    fn demote_stale_chat(&self, cid: &str) -> CtlResult<()> {
        self.conn.execute(
            "UPDATE chats SET mode = 'unmanaged', bucket = 'idle' WHERE conv_id = ?1",
            params![cid],
        )?;
        self.conn.execute(
            "UPDATE leases SET state = 'released' WHERE conv_id = ?1 AND state = 'queued'",
            params![cid],
        )?;
        self.conn.execute(
            "UPDATE resources SET paused_holder_conv_id = NULL \
             WHERE resource_id = 'pixel' AND paused_holder_conv_id = ?1",
            params![cid],
        )?;
        self.sync_active_hook_sentinel(cid);
        Ok(())
    }

    pub fn rpc_chat_bulk_demote_stale(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let raw_hours = params
            .get("older_than_hours")
            .ok_or_else(|| CtlError::Validation("older_than_hours required".to_owned()))?;
        let hours = parse_hours_range(raw_hours)?;
        let ts = self.now_ms();
        let hours_ms = format!("{:.0}", hours * 3_600_000.0)
            .parse::<i64>()
            .unwrap_or(86_400_000);
        let cutoff_ms = ts.saturating_sub(hours_ms);

        let mut stmt = self.conn.prepare(
            "SELECT conv_id, pinned, last_turn_ms, last_activity_ms FROM chats \
             WHERE mode IN ('supervised', 'autopilot')",
        )?;
        let rows: Vec<(String, i64, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .filter_map(Result::ok)
            .collect();

        let mut demoted = Vec::new();
        let mut skipped_pinned: usize = 0;
        let mut skipped_active_lease: usize = 0;
        for (cid, pinned, last_turn, last_act) in rows {
            let eff_ms = if last_turn > 0 { last_turn } else { last_act };
            if eff_ms > cutoff_ms {
                continue;
            }
            if pinned == 1 {
                skipped_pinned = skipped_pinned.saturating_add(1);
                continue;
            }
            let has_lease = self
                .conn
                .query_row(
                    "SELECT 1 FROM leases WHERE conv_id = ?1 \
                     AND state IN ('held', 'reserved') LIMIT 1",
                    params![cid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if has_lease {
                skipped_active_lease = skipped_active_lease.saturating_add(1);
                continue;
            }
            self.demote_stale_chat(&cid)?;
            demoted.push(cid);
        }
        self.audit(
            "chat_bulk_demote_stale",
            "",
            &json!({
                "older_than_hours": hours,
                "demoted_count": demoted.len(),
                "skipped_pinned": skipped_pinned,
                "skipped_active_lease": skipped_active_lease
            }),
        )?;
        Ok(json!({
            "demoted": demoted,
            "skipped_pinned": skipped_pinned,
            "skipped_active_lease": skipped_active_lease,
            "older_than_hours": hours
        }))
    }

    pub fn collect_audit_inputs(&self, scope: &str) -> CtlResult<Vec<ChatAuditInput>> {
        let where_clause = if scope == "enrolled" {
            "WHERE mode IN ('supervised', 'autopilot')"
        } else {
            ""
        };
        let sql = format!(
            "SELECT conv_id, title, mode, bucket, last_turn_ms, last_activity_ms \
             FROM chats {where_clause} \
             ORDER BY pinned DESC, \
               CASE WHEN last_turn_ms > 0 THEN last_turn_ms ELSE last_activity_ms END DESC \
             LIMIT ?1"
        );
        let active_holders: HashSet<String> = self
            .conn
            .prepare("SELECT conv_id FROM leases WHERE state IN ('held', 'reserved')")?
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        let queued_holders: HashSet<String> = self
            .conn
            .prepare(
                "SELECT conv_id FROM leases WHERE resource_id = 'pixel' \
                 AND state IN ('queued', 'preempted')",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();

        let limit_i64 = i64::try_from(MAX_AUDIT_CHATS).unwrap_or(60);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit_i64], |r| {
            let cid: String = r.get(0)?;
            let bg = self.chat_bg_activity.get(&cid).copied().unwrap_or_default();
            Ok(ChatAuditInput {
                has_active_lease: active_holders.contains(&cid),
                has_queued_lease: queued_holders.contains(&cid),
                running_subagents: bg.running_subagents,
                running_bg_tasks: bg.running_bg_tasks,
                conv_id: cid,
                title: r.get(1)?,
                mode: r.get(2)?,
                bucket: r.get(3)?,
                last_turn_ms: r.get(4)?,
                last_activity_ms: r.get(5)?,
            })
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn persist_audit_results(
        &self,
        results: &HashMap<String, AuditResult>,
        ts: i64,
    ) -> CtlResult<()> {
        for (cid, res) in results {
            if res.verdict == AuditVerdict::Empty {
                continue;
            }
            let summary = truncate_chars(&res.summary, AUDIT_SUMMARY_MAX_CHARS);
            self.conn.execute(
                "UPDATE chats SET audit_verdict = ?1, audit_summary = ?2, audit_at_ms = ?3 \
                 WHERE conv_id = ?4",
                params![res.verdict.as_str(), summary, ts, cid],
            )?;
        }
        let _q = self.enqueue_waiting_autopilot_chats()?;
        Ok(())
    }

    pub fn enqueue_waiting_autopilot_chats(&self) -> CtlResult<usize> {
        let mut stmt = self.conn.prepare(
            "SELECT conv_id, root_conv_id, audit_at_ms FROM chats \
             WHERE mode = 'autopilot' AND audit_verdict = 'waiting_phone' \
               AND bucket = 'idle' AND COALESCE(needs_human_reason, '') = '' \
               AND audit_at_ms > 0 AND audit_at_ms >= last_turn_ms \
             ORDER BY pinned DESC, last_turn_ms ASC LIMIT 32",
        )?;
        let rows: Vec<(String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(Result::ok)
            .collect();
        let mut queued: usize = 0;
        for (cid, root_id, audit_at) in rows {
            if self
                .chat_run_states
                .get(&cid)
                .is_some_and(|s| s == "RUN_STATE_RUNNING")
                || self
                    .chat_bg_activity
                    .get(&cid)
                    .is_some_and(|bg| bg.is_active())
            {
                continue;
            }
            let open_or_recent = self
                .conn
                .query_row(
                    "SELECT 1 FROM leases WHERE root_conv_id = ?1 AND resource_id = 'pixel' \
                     AND (state IN ('held', 'reserved', 'queued', 'preempted') \
                       OR (state IN ('released', 'expired') \
                           AND COALESCE(heartbeat_at_ms, granted_at_ms, created_at_ms) >= ?2)) \
                     LIMIT 1",
                    params![root_id, audit_at],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if open_or_recent {
                continue;
            }
            let (ok, _) = self.can_wake_chat(&cid);
            if !ok {
                continue;
            }
            self.enqueue_pixel_if_needed(&cid, &root_id, "")?;
            self.conn.execute(
                "UPDATE chats SET bucket = 'auto_queued' WHERE conv_id = ?1",
                params![cid],
            )?;
            self.sync_active_hook_sentinel(&cid);
            self.audit(
                "autopilot_queued_pixel",
                &cid,
                &json!({ "source": "audit" }),
            )?;
            queued = queued.saturating_add(1);
        }
        if queued > 0 {
            self.schedule_next_pixel_holder()?;
        }
        Ok(queued)
    }

    pub fn rpc_chat_request_human(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if conv_id.is_empty() || reason.is_empty() {
            return Err(CtlError::Validation(
                "conv_id and reason required".to_owned(),
            ));
        }
        let default_key = format!("human_{}", conv_id.get(..8).unwrap_or(conv_id));
        let dedup_key = params
            .get("dedup_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_key);
        let _chat = self.ensure_chat(conv_id, false)?;
        self.park_needs_human(conv_id, reason, dedup_key)?;
        Ok(json!({ "ok": true }))
    }

    pub fn rpc_rule_upsert(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let Some(raw_rule) = params.get("rule").and_then(Value::as_object) else {
            return Err(CtlError::Validation("rule object required".to_owned()));
        };
        let record = validate_rule_payload(raw_rule)?;
        let existing_locked = self
            .conn
            .query_row(
                "SELECT locked FROM rules WHERE rule_id = ?1",
                params![&record.rule_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        if existing_locked == Some(1) {
            return Err(CtlError::LockedRule(format!(
                "cannot modify locked safety-floor rule: {}",
                record.rule_id
            )));
        }
        let ts = self.now_ms();
        self.conn.execute(
            "INSERT INTO rules ( \
               rule_id, name, enforcement, category, scope, template_type, \
               params_json, prompt_text, enabled, locked, preset_pack, updated_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11) \
             ON CONFLICT(rule_id) DO UPDATE SET \
               name = excluded.name, enforcement = excluded.enforcement, \
               category = excluded.category, scope = excluded.scope, \
               template_type = excluded.template_type, params_json = excluded.params_json, \
               prompt_text = excluded.prompt_text, enabled = excluded.enabled, \
               preset_pack = excluded.preset_pack, updated_at_ms = excluded.updated_at_ms",
            params![
                record.rule_id,
                record.name,
                record.enforcement,
                record.category,
                record.scope,
                record.template_type,
                record.params_json,
                record.prompt_text,
                record.enabled,
                record.preset_pack,
                ts
            ],
        )?;
        if record.enforcement == "hook" && record.template_type == "resource_lease" {
            self.apply_resource_lease_rule(&record.params_json)?;
        }
        self.audit("rule_upserted", "", &json!({ "rule_id": record.rule_id }))?;
        Ok(json!({ "rule_id": record.rule_id }))
    }

    fn apply_resource_lease_rule(&self, params_json: &str) -> CtlResult<()> {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(params_json) else {
            return Ok(());
        };
        let res_id = map
            .get("resource_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let slots = map.get("slots").and_then(Value::as_i64).unwrap_or(1).max(1);
        if res_id.is_empty() {
            return Ok(());
        }
        let _row = self.ensure_resource_row(res_id)?;
        self.conn.execute(
            "UPDATE resources SET slots = ?1, updated_at_ms = ?2 WHERE resource_id = ?3",
            params![slots, self.now_ms(), res_id],
        )?;
        if res_id == "pixel"
            && let Some(apk_pkg) = map.get("apk_package")
        {
            self.set_pixel_config_key("apk_package", apk_pkg.clone())?;
        }
        Ok(())
    }

    pub fn rpc_rule_toggle(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let rule_id = params
            .get("rule_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let Some(enabled) = params.get("enabled").and_then(Value::as_bool) else {
            return Err(CtlError::Validation(
                "rule_id and boolean enabled required".to_owned(),
            ));
        };
        if rule_id.is_empty() {
            return Err(CtlError::Validation("rule_id required".to_owned()));
        }
        let locked = self
            .conn
            .query_row(
                "SELECT locked FROM rules WHERE rule_id = ?1",
                params![rule_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        match locked {
            None => return Err(CtlError::NotFound(format!("rule not found: {rule_id}"))),
            Some(1) => {
                return Err(CtlError::LockedRule(format!(
                    "cannot toggle locked safety-floor rule: {rule_id}"
                )));
            }
            Some(_) => {}
        }
        self.conn.execute(
            "UPDATE rules SET enabled = ?1, updated_at_ms = ?2 WHERE rule_id = ?3",
            params![i64::from(enabled), self.now_ms(), rule_id],
        )?;
        Ok(json!({ "rule_id": rule_id, "enabled": enabled }))
    }

    pub fn rpc_rule_delete(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let rule_id = params
            .get("rule_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if rule_id.is_empty() {
            return Err(CtlError::Validation("rule_id required".to_owned()));
        }
        let locked = self
            .conn
            .query_row(
                "SELECT locked FROM rules WHERE rule_id = ?1",
                params![rule_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        match locked {
            None => return Err(CtlError::NotFound(format!("rule not found: {rule_id}"))),
            Some(1) => {
                return Err(CtlError::LockedRule(format!(
                    "cannot delete locked safety-floor rule: {rule_id}"
                )));
            }
            Some(_) => {}
        }
        self.conn
            .execute("DELETE FROM rules WHERE rule_id = ?1", params![rule_id])?;
        Ok(json!({ "deleted": rule_id }))
    }

    pub fn rpc_preset_load(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let preset_name = params
            .get("preset_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if preset_name.is_empty() || preset_name.contains('/') || preset_name.contains("..") {
            return Err(CtlError::Validation(format!(
                "invalid preset_name: {preset_name:?}"
            )));
        }
        let path = self
            .plugin_root
            .join("presets")
            .join(format!("{preset_name}.json"));
        if !path.is_file() {
            return Err(CtlError::NotFound(format!(
                "preset not found: {preset_name}"
            )));
        }
        let decoded: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
        let Some(raw_rules) = decoded.get("rules").and_then(Value::as_array) else {
            return Err(CtlError::Validation("preset file malformed".to_owned()));
        };
        if raw_rules.is_empty() {
            return Err(CtlError::Validation("preset file malformed".to_owned()));
        }
        let mut loaded = Vec::new();
        for entry in raw_rules.iter().take(32) {
            let mut rule_map = entry.as_object().cloned().unwrap_or_default();
            rule_map.insert("preset_pack".to_owned(), json!(preset_name));
            let mut wrapper = Map::new();
            wrapper.insert("rule".to_owned(), Value::Object(rule_map));
            let res = self.rpc_rule_upsert(&wrapper)?;
            if let Some(id) = res.get("rule_id").and_then(Value::as_str) {
                loaded.push(id.to_owned());
            }
        }
        Ok(json!({ "preset_name": preset_name, "loaded_rules": loaded }))
    }

    fn validate_queue_payload(conv_id: &str, kind: &str, payload_text: &str) -> CtlResult<()> {
        if conv_id.is_empty() || !matches!(kind, "prompt" | "egm_stage" | "veto_reopen") {
            return Err(CtlError::Validation(
                "valid conv_id and kind required".to_owned(),
            ));
        }
        let p_len = payload_text.chars().count();
        if p_len == 0 || p_len > QUEUE_PAYLOAD_MAX_CHARS {
            return Err(CtlError::Validation(format!(
                "payload_text must be 1..{QUEUE_PAYLOAD_MAX_CHARS} chars"
            )));
        }
        if kind == "egm_stage" {
            let cmd = payload_text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/');
            if !ALLOWED_EGM_STAGES.contains(&cmd) {
                return Err(CtlError::LockedRule(format!(
                    "stage {cmd:?} cannot be pre-armed (safety floor)"
                )));
            }
        }
        Ok(())
    }

    pub fn rpc_queue_add(&mut self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let payload_text = params
            .get("payload_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let prearmed = params
            .get("prearmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Self::validate_queue_payload(conv_id, kind, payload_text)?;
        let _chat = self.ensure_chat(conv_id, false)?;
        let (pending_count, max_seq): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(seq), 0) FROM chat_queue \
             WHERE conv_id = ?1 AND state = 'pending'",
            params![conv_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if pending_count >= QUEUE_MAX_PER_CHAT {
            return Err(CtlError::Validation(format!(
                "queue cap ({QUEUE_MAX_PER_CHAT}) reached for {conv_id}"
            )));
        }
        let next_seq = max_seq.saturating_add(1);
        let item_id = format!("q-{}", random_hex_bytes(6));
        self.conn.execute(
            "INSERT INTO chat_queue ( \
               item_id, conv_id, seq, kind, payload_text, prearmed, state, created_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![
                item_id,
                conv_id,
                next_seq,
                kind,
                payload_text,
                i64::from(prearmed),
                self.now_ms()
            ],
        )?;
        Ok(json!({ "item_id": item_id, "seq": next_seq }))
    }

    pub fn rpc_queue_cancel(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let item_id = params
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if item_id.is_empty() {
            return Err(CtlError::Validation("item_id required".to_owned()));
        }
        let updated = self.conn.execute(
            "UPDATE chat_queue SET state = 'canceled' WHERE item_id = ?1 AND state = 'pending'",
            params![item_id],
        )?;
        if updated == 0 {
            return Err(CtlError::NotFound(format!(
                "pending queue item not found: {item_id}"
            )));
        }
        Ok(json!({ "canceled": item_id }))
    }

    pub fn rpc_receipt_record(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let conv_id = params
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let dec = params
            .get("decision_summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let trade = params
            .get("tradeoff_summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let target_ref = truncate_chars(
            params
                .get("target_ref")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim(),
            240,
        );
        if conv_id.is_empty() || dec.is_empty() || trade.is_empty() {
            return Err(CtlError::Validation(
                "conv_id, decision_summary, and tradeoff_summary required".to_owned(),
            ));
        }
        if dec.chars().count() > RECEIPT_SUMMARY_MAX_CHARS
            || trade.chars().count() > RECEIPT_SUMMARY_MAX_CHARS
        {
            return Err(CtlError::Validation(format!(
                "receipt summaries must be <= {RECEIPT_SUMMARY_MAX_CHARS} chars"
            )));
        }
        let receipt_id = format!("rcpt-{}", random_hex_bytes(6));
        self.conn.execute(
            "INSERT INTO veto_receipts ( \
               receipt_id, conv_id, decision_summary, tradeoff_summary, \
               target_ref, status, created_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'adopted', ?6)",
            params![receipt_id, conv_id, dec, trade, target_ref, self.now_ms()],
        )?;
        Ok(json!({ "receipt_id": receipt_id }))
    }

    pub fn rpc_receipt_veto(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let receipt_id = params
            .get("receipt_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let row = self
            .conn
            .query_row(
                "SELECT conv_id, decision_summary, target_ref FROM veto_receipts \
                 WHERE receipt_id = ?1",
                params![receipt_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((conv_id, decision, target_ref)) = row else {
            return Err(CtlError::NotFound(format!(
                "receipt not found: {receipt_id}"
            )));
        };
        self.conn.execute(
            "UPDATE veto_receipts SET status = 'vetoed' WHERE receipt_id = ?1",
            params![receipt_id],
        )?;
        let body = format!(
            "Human vetoed Auto-AP decision ({receipt_id}): {decision}. \
             Re-open this decision ({target_ref}) and ask the user for direction."
        );
        let _waked = self.safe_wake_system(&conv_id, "Auto-AP Decision Vetoed", &body);
        Ok(json!({ "receipt_id": receipt_id, "status": "vetoed" }))
    }

    pub fn rpc_incident_dismiss(&self, params: &Map<String, Value>) -> CtlResult<Value> {
        let Some(inc_id) = params
            .get("incident_id")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        else {
            return Err(CtlError::Validation(
                "integer incident_id required".to_owned(),
            ));
        };
        let updated = self.conn.execute(
            "UPDATE incidents SET state = 'dismissed', updated_at_ms = ?1 WHERE incident_id = ?2",
            params![self.now_ms(), inc_id],
        )?;
        if updated == 0 {
            return Err(CtlError::NotFound(format!("incident not found: {inc_id}")));
        }
        self.emit_alert_event(inc_id, "resolve", "Dismissed", "")?;
        Ok(json!({ "incident_id": inc_id, "state": "dismissed" }))
    }

    pub fn has_cooling_pixel_queue(&self, snap: &PixelSnapshot) -> (bool, f64) {
        let active = self
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE resource_id = 'pixel' \
                 AND state IN ('held', 'reserved') LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten();
        let (_, default_grant, _) = self.get_thermal_bounds(None);
        if active.is_some() {
            return (false, default_grant);
        }
        let queued = self
            .conn
            .query_row(
                "SELECT conv_id, needs_cooled_temp FROM leases \
                 WHERE resource_id = 'pixel' AND state = 'queued' \
                 ORDER BY priority DESC, created_at_ms ASC LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((cid, needs_cool)) = queued else {
            return (false, default_grant);
        };
        if needs_cool != 1 {
            return (false, default_grant);
        }
        let (cool_enabled, grant_c, trigger_c) = self.get_thermal_bounds(Some(&cid));
        if !cool_enabled || snap.skin_temp_c.is_none() {
            return (false, grant_c);
        }
        (
            self.needs_thermal_recovery(snap.skin_temp_c, grant_c, trigger_c),
            grant_c,
        )
    }

    #[must_use]
    pub fn compute_phone_state(
        &self,
        snap: &PixelSnapshot,
        active_game: &str,
        cooling_for_queue: bool,
        grant_below_c: f64,
    ) -> PhoneStateView {
        if snap.adb_state != "device" {
            return PhoneStateView {
                code: "offline",
                label: "Offline".to_owned(),
                detail: format!("ADB {}", snap.adb_state),
                game_name: String::new(),
            };
        }
        if let Some(active_view) = compute_winlator_phone_state(snap, active_game) {
            return active_view;
        }
        compute_idle_phone_state(
            snap,
            cooling_for_queue,
            self.thermal_warning_active,
            grant_below_c,
        )
    }

    pub fn build_snapshot_payload(&self) -> CtlResult<Value> {
        let chats = self.snapshot_chats()?;
        let leases = self.snapshot_leases()?;
        let rules = self.snapshot_rules()?;
        let receipts = self.snapshot_receipts()?;
        let incidents = self.snapshot_incidents()?;
        let audit = self.snapshot_audit_log()?;
        let device = self.snapshot_device(&leases)?;
        let audit_status = self.snapshot_audit_status();
        Ok(json!({
            "device": device,
            "chats": chats,
            "leases": leases,
            "rules": rules,
            "receipts": receipts,
            "incidents": incidents,
            "audit": audit,
            "audit_status": audit_status
        }))
    }

    fn snapshot_device(&self, leases: &[Value]) -> CtlResult<Value> {
        let (paused, pinned, _) = self.read_pixel_config();
        let active_px = leases.iter().find(|l| {
            l.get("resource_id").and_then(Value::as_str) == Some("pixel")
                && matches!(
                    l.get("state").and_then(Value::as_str),
                    Some("held" | "reserved")
                )
        });
        let active_game = active_px
            .and_then(|l| l.get("game_name").and_then(Value::as_str))
            .map_or("", str::trim);
        let hold_until = active_px
            .and_then(|l| l.get("manual_hold_until_ms").and_then(Value::as_i64))
            .unwrap_or(0);
        let hold_rem_s = active_px
            .and_then(|l| l.get("manual_hold_remaining_s").and_then(Value::as_i64))
            .unwrap_or(0);
        let hold_reason = active_px
            .and_then(|l| l.get("manual_hold_reason").and_then(Value::as_str))
            .unwrap_or("");
        let (cooling_queue, grant_c) = self.has_cooling_pixel_queue(&self.last_snapshot);
        let mut view =
            self.compute_phone_state(&self.last_snapshot, active_game, cooling_queue, grant_c);
        if hold_rem_s > 0 {
            let mins = (hold_rem_s + 59) / 60;
            if view.detail.is_empty() {
                view.detail = format!("Manual test hold ({mins}m left)");
            } else {
                view.detail = format!("{} \u{00b7} Manual test hold ({mins}m left)", view.detail);
            }
        }
        let mut dev = serde_json::to_value(&self.last_snapshot)?;
        if let Some(obj) = dev.as_object_mut() {
            obj.insert("paused_by_user".to_owned(), json!(paused));
            obj.insert("paused_holder_conv_id".to_owned(), json!(pinned));
            obj.insert(
                "thermal_warning".to_owned(),
                json!(self.thermal_warning_active),
            );
            obj.insert("active_lease_game_name".to_owned(), json!(active_game));
            obj.insert("cooling_for_queue".to_owned(), json!(cooling_queue));
            obj.insert("manual_hold_until_ms".to_owned(), json!(hold_until));
            obj.insert("manual_hold_remaining_s".to_owned(), json!(hold_rem_s));
            obj.insert("manual_hold_reason".to_owned(), json!(hold_reason));
            obj.insert("phone_state".to_owned(), json!(view.code));
            obj.insert("phone_state_label".to_owned(), json!(view.label));
            obj.insert("phone_state_detail".to_owned(), json!(view.detail));
            obj.insert("phone_game_name".to_owned(), json!(view.game_name));
        }
        Ok(dev)
    }

    fn snapshot_audit_status(&self) -> Value {
        let st = &self.audit_state;
        let elapsed_s = if st.running && st.started_at_ms > 0 {
            self.now_ms().saturating_sub(st.started_at_ms).max(0) / 1_000
        } else {
            0
        };
        json!({
            "running": st.running,
            "phase": st.phase,
            "started_at_ms": st.started_at_ms,
            "elapsed_s": elapsed_s,
            "timeout_s": DEEP_AUDIT_TIMEOUT_S,
            "step_count": st.step_count,
            "last_updated_count": st.last_updated_count,
            "last_at_ms": st.last_at_ms,
            "last_error": st.last_error
        })
    }

    fn snapshot_chats(&self) -> CtlResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT conv_id, root_conv_id, title, project_id, mode, bucket, \
             needs_human_reason, needs_human_dedup_key, daily_auto_turns, \
             daily_auto_subagents, last_activity_ms, last_turn_ms, pinned, \
             user_note, audit_verdict, audit_summary, audit_at_ms, \
             wait_after_conv_id, wait_after_reason FROM chats \
             ORDER BY pinned DESC, \
               CASE WHEN last_turn_ms > 0 THEN last_turn_ms ELSE last_activity_ms END DESC \
             LIMIT 80",
        )?;
        let rows = stmt.query_map([], |r| {
            let cid: String = r.get(0)?;
            let bg = self.chat_bg_activity.get(&cid).copied().unwrap_or_default();
            Ok(json!({
                "conv_id": cid,
                "root_conv_id": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "project_id": r.get::<_, String>(3)?,
                "mode": r.get::<_, String>(4)?,
                "bucket": r.get::<_, String>(5)?,
                "needs_human_reason": r.get::<_, String>(6)?,
                "needs_human_dedup_key": r.get::<_, String>(7)?,
                "daily_auto_turns": r.get::<_, i64>(8)?,
                "daily_auto_subagents": r.get::<_, i64>(9)?,
                "last_activity_ms": r.get::<_, i64>(10)?,
                "last_turn_ms": r.get::<_, i64>(11)?,
                "pinned": r.get::<_, i64>(12)?,
                "user_note": r.get::<_, String>(13)?,
                "audit_verdict": r.get::<_, String>(14)?,
                "audit_summary": r.get::<_, String>(15)?,
                "audit_at_ms": r.get::<_, i64>(16)?,
                "wait_after_conv_id": r.get::<_, String>(17)?,
                "wait_after_reason": r.get::<_, String>(18)?,
                "running_subagents": bg.running_subagents,
                "running_bg_tasks": bg.running_bg_tasks
            }))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    fn format_lease_snapshot(&self, row: &LeaseSnapshotRow, now_ms: i64) -> Value {
        let rem_s = if row.hold_until > now_ms {
            row.hold_until.saturating_sub(now_ms) / 1_000
        } else {
            0
        };
        let unstarted = row.resource_id == "pixel" && row.state == "held" && row.first_use == 0;
        let start_ref = row.wake_acked.or(row.granted).unwrap_or(0);
        let start_elapsed_s = if unstarted && start_ref > 0 {
            now_ms.saturating_sub(start_ref).max(0) / 1_000
        } else {
            0
        };
        let start_timeout_s = if unstarted {
            self.get_start_use_timeout_ms(Some(&row.conv_id))
                .map_or(0, |ms| ms / 1_000)
        } else {
            0
        };
        let (yield_cid, yield_title, yield_rem_s) = self
            .graceful_preempts
            .get(&row.lease_id)
            .map_or((String::new(), String::new(), 0), |gp| {
                let rem = gp.deadline_ms.saturating_sub(now_ms).max(0) / 1_000;
                (gp.promoted_conv_id.clone(), gp.promoted_title.clone(), rem)
            });
        json!({
            "lease_id": row.lease_id,
            "resource_id": row.resource_id,
            "conv_id": row.conv_id,
            "root_conv_id": row.root_conv_id,
            "state": row.state,
            "needs_cooled_temp": row.needs_cool,
            "priority": row.priority,
            "tracked_pids_json": row.pids,
            "expires_at_ms": row.exp,
            "game_name": row.game,
            "manual_hold_until_ms": row.hold_until,
            "manual_hold_reason": row.hold_reason,
            "manual_hold_remaining_s": rem_s,
            "first_device_use_ms": row.first_use,
            "start_use_elapsed_s": start_elapsed_s,
            "start_use_timeout_s": start_timeout_s,
            "yielding_for_conv_id": yield_cid,
            "yielding_for_title": yield_title,
            "yield_remaining_s": yield_rem_s
        })
    }

    fn snapshot_leases(&self) -> CtlResult<Vec<Value>> {
        let now_ms = self.now_ms();
        let mut stmt = self.conn.prepare(
            "SELECT lease_id, resource_id, conv_id, root_conv_id, state, \
             needs_cooled_temp, priority, tracked_pids_json, expires_at_ms, game_name, \
             manual_hold_until_ms, manual_hold_reason, first_device_use_ms, \
             granted_at_ms, wake_acked_at_ms \
             FROM leases WHERE state IN ('queued','reserved','held','preempted') \
             ORDER BY priority DESC, created_at_ms ASC LIMIT 60",
        )?;
        let rows: Vec<LeaseSnapshotRow> = stmt
            .query_map([], |r| {
                Ok(LeaseSnapshotRow {
                    lease_id: r.get(0)?,
                    resource_id: r.get(1)?,
                    conv_id: r.get(2)?,
                    root_conv_id: r.get(3)?,
                    state: r.get(4)?,
                    needs_cool: r.get(5)?,
                    priority: r.get(6)?,
                    pids: r.get(7)?,
                    exp: r.get(8)?,
                    game: r.get(9)?,
                    hold_until: r.get(10)?,
                    hold_reason: r.get(11)?,
                    first_use: r.get(12)?,
                    granted: r.get(13)?,
                    wake_acked: r.get(14)?,
                })
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows
            .iter()
            .map(|r| self.format_lease_snapshot(r, now_ms))
            .collect())
    }

    fn snapshot_rules(&self) -> CtlResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT rule_id, name, enforcement, category, scope, template_type, \
             params_json, prompt_text, enabled, locked, preset_pack \
             FROM rules ORDER BY locked DESC, category ASC, rule_id ASC LIMIT 120",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "rule_id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "enforcement": r.get::<_, String>(2)?,
                "category": r.get::<_, String>(3)?,
                "scope": r.get::<_, String>(4)?,
                "template_type": r.get::<_, String>(5)?,
                "params_json": r.get::<_, String>(6)?,
                "prompt_text": r.get::<_, String>(7)?,
                "enabled": r.get::<_, i64>(8)?,
                "locked": r.get::<_, i64>(9)?,
                "preset_pack": r.get::<_, String>(10)?
            }))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    fn snapshot_receipts(&self) -> CtlResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT receipt_id, conv_id, decision_summary, tradeoff_summary, \
             target_ref, status, created_at_ms FROM veto_receipts \
             ORDER BY created_at_ms DESC LIMIT 40",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "receipt_id": r.get::<_, String>(0)?,
                "conv_id": r.get::<_, String>(1)?,
                "decision_summary": r.get::<_, String>(2)?,
                "tradeoff_summary": r.get::<_, String>(3)?,
                "target_ref": r.get::<_, String>(4)?,
                "status": r.get::<_, String>(5)?,
                "created_at_ms": r.get::<_, i64>(6)?
            }))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    fn snapshot_incidents(&self) -> CtlResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT incident_id, dedup_key, kind, summary, affected_conv_ids_json, \
             state, snooze_until_ms, updated_at_ms FROM incidents \
             WHERE state IN ('open','snoozed') ORDER BY incident_id DESC LIMIT 40",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "incident_id": r.get::<_, i64>(0)?,
                "dedup_key": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "summary": r.get::<_, String>(3)?,
                "affected_conv_ids_json": r.get::<_, String>(4)?,
                "state": r.get::<_, String>(5)?,
                "snooze_until_ms": r.get::<_, Option<i64>>(6)?,
                "updated_at_ms": r.get::<_, i64>(7)?
            }))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    fn snapshot_audit_log(&self) -> CtlResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts_ms, conv_id, event, detail_json FROM audit_log \
             ORDER BY seq DESC LIMIT 40",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "seq": r.get::<_, i64>(0)?,
                "ts_ms": r.get::<_, i64>(1)?,
                "conv_id": r.get::<_, String>(2)?,
                "event": r.get::<_, String>(3)?,
                "detail_json": r.get::<_, String>(4)?
            }))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }
}

fn compute_winlator_phone_state(snap: &PixelSnapshot, active_game: &str) -> Option<PhoneStateView> {
    let pkg_str = snap.winlator_packages.join(", ");
    if let Some(exe) = snap.running_game_exes.first() {
        let game = if !active_game.is_empty() && !active_game.eq_ignore_ascii_case("steam") {
            active_game.to_owned()
        } else {
            format_exe_game_name(exe)
        };
        let detail = if pkg_str.is_empty() {
            exe.clone()
        } else {
            format!("{exe} ({pkg_str})")
        };
        return Some(PhoneStateView {
            code: "game_on",
            label: format!("{game} ON"),
            detail,
            game_name: game,
        });
    }
    if snap.steam_running {
        let suffix = if active_game.is_empty() {
            String::new()
        } else {
            format!(" \u{00b7} target: {active_game}")
        };
        let base = if pkg_str.is_empty() {
            "steam.exe".to_owned()
        } else {
            format!("steam.exe ({pkg_str})")
        };
        return Some(PhoneStateView {
            code: "game_on",
            label: "Steam ON".to_owned(),
            detail: format!("{base}{suffix}"),
            game_name: "Steam".to_owned(),
        });
    }
    if snap.winlator_running {
        let surface = if snap.foreground_activity.contains("XServerDisplayActivity") {
            "XServer"
        } else {
            "Menu"
        };
        let mut parts = vec![
            if pkg_str.is_empty() {
                "winlator"
            } else {
                &pkg_str
            }
            .to_owned(),
            surface.to_owned(),
        ];
        if !active_game.is_empty() {
            parts.push(format!("target: {active_game}"));
        }
        return Some(PhoneStateView {
            code: "winlator_on",
            label: "Winlator ON".to_owned(),
            detail: parts.join(" \u{00b7} "),
            game_name: active_game.to_owned(),
        });
    }
    None
}

fn compute_idle_phone_state(
    snap: &PixelSnapshot,
    cooling_for_queue: bool,
    thermal_warning: bool,
    grant_below_c: f64,
) -> PhoneStateView {
    if snap.on_home_screen && (cooling_for_queue || thermal_warning) {
        let cool_note = snap.skin_temp_c.map_or_else(String::new, |temp| {
            format!(" \u{00b7} cooling {temp:.1} C -> <{grant_below_c:.0} C")
        });
        let br_note = snap
            .screen_brightness
            .map_or_else(String::new, |level| format!(" \u{00b7} brightness {level}"));
        return PhoneStateView {
            code: "thermal_recovery",
            label: "Thermal Recovery".to_owned(),
            detail: format!("Home{br_note}{cool_note}"),
            game_name: String::new(),
        };
    }
    if !snap.unlocked {
        return PhoneStateView {
            code: "locked",
            label: "Locked".to_owned(),
            detail: "Lockscreen showing".to_owned(),
            game_name: String::new(),
        };
    }
    if snap.on_home_screen {
        let detail = match snap.screen_brightness {
            Some(level) => format!("Home \u{00b7} brightness {level}"),
            None => "Home screen".to_owned(),
        };
        return PhoneStateView {
            code: "idle_home",
            label: "Home (Idle)".to_owned(),
            detail,
            game_name: String::new(),
        };
    }
    if !snap.foreground_package.is_empty() {
        let short = snap
            .foreground_package
            .rsplit('.')
            .next()
            .unwrap_or(&snap.foreground_package);
        let mut chars = short.chars();
        let label = match chars.next() {
            Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
            None => snap.foreground_package.clone(),
        };
        return PhoneStateView {
            code: "app_on",
            label: format!("{label} ON"),
            detail: snap.foreground_package.clone(),
            game_name: String::new(),
        };
    }
    PhoneStateView {
        code: "idle_home",
        label: "Idle".to_owned(),
        detail: "No active app detected".to_owned(),
        game_name: String::new(),
    }
}
