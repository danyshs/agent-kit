//! Periodic coordinator ticks (ADB probe, leases, brightness, alerts, maintenance) and daemon loop.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::adapter::{LiveAdapter, parse_rfc3339_ms};
use crate::audit::count_open_background_tasks;
use crate::coordinator::{
    ChatBgActivity, Coordinator, CoordinatorInner, hash_watched_binary, parse_pid_list,
    scan_binary_mtimes,
};
use crate::ipc::IpcServer;
use crate::model::{
    CONTENDED_IDLE_ADB_RECLAIM_MS, CtlError, CtlResult, DEEP_AUDIT_TITLE,
    DEFAULT_ALERT_DEBOUNCE_MS, DEFAULT_ALERT_SNOOZE_MIN, IDLE_EVICT_MS, MAX_ALERT_FILES_PER_TICK,
    ORPHAN_ALERT_TTL_MS, PixelSnapshot, RELOAD_DEFER_MAX_MS, RUN_STATE_IDLE_FALLBACK_MIN_MS,
    WAKE_ACK_TIMEOUT_MS, WAKE_MAX_RETRIES, WAKE_RETRY_BACKOFF_MS, today_utc,
};
use crate::probe::{DEFAULT_ADB_BIN, LiveProber};

impl Coordinator {
    pub fn probe_pixel_tick(&self) {
        let (paused, conf_serial, cfg) = {
            let Ok(inner) = self.lock_inner() else {
                return;
            };
            let (p, _, c) = inner.read_pixel_config();
            let serial = c
                .get("pixel_serial")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            (p, serial, c)
        };

        let probe_outcome = self.prober.probe_pixel(conf_serial.as_deref());
        let mut snap = match probe_outcome {
            Ok(s) => s,
            Err(CtlError::MultipleDevices(msg)) => {
                if let Ok(inner) = self.lock_inner() {
                    drop(inner.raise_incident(
                        "multiple_adb_devices",
                        "pixel_unavailable",
                        &msg,
                        &[],
                    ));
                }
                return;
            }
            Err(_) => return,
        };
        self.attach_apk_telemetry(&mut snap, &cfg);

        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        inner.last_snapshot = snap.clone();
        if let Ok(encoded) = serde_json::to_string(&snap) {
            drop(inner.conn.execute(
                "UPDATE resources SET active_snapshot_json = ?1, updated_at_ms = ?2 \
                 WHERE resource_id = 'pixel'",
                params![encoded, inner.now_ms()],
            ));
        }
        drop(inner.update_thermal_latch(snap.skin_temp_c));
        drop(inner.tick_leases_and_timers(paused));
        drop(inner.resolve_deferred_waiters());
        drop(inner.tick_pixel_alerts(paused, &snap));
        drop(inner.sync_pixel_meta());
        if !paused {
            drop(inner.schedule_next_pixel_holder());
        }
        drop(inner.reconcile_pixel_brightness(paused, &snap));
    }

    fn attach_apk_telemetry(&self, snap: &mut PixelSnapshot, cfg: &Map<String, Value>) {
        if snap.adb_state != "device" {
            return;
        }
        let Some(serial) = snap.serial.clone() else {
            return;
        };
        let apk_pkg_cfg = cfg.get("apk_package").and_then(Value::as_str);
        if snap.apk_package.is_empty()
            && let Some(cfg_pkg) = apk_pkg_cfg
        {
            cfg_pkg.clone_into(&mut snap.apk_package);
        }
        if snap.base_apk_sha256.is_none() {
            let (pkg, sha, size) = self.prober.probe_apk_meta(&serial, apk_pkg_cfg);
            if !pkg.is_empty() {
                snap.apk_package = pkg;
            }
            snap.base_apk_sha256 = sha;
            snap.apk_size_bytes = size;
        }
        if snap.base_apk_sha256.is_none() && snap.apk_label.is_empty() {
            return;
        }
        let exp_labels: HashMap<String, String> = cfg
            .get("apk_labels")
            .and_then(Value::as_object)
            .map_or_else(HashMap::new, |m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            });
        if snap.apk_label.is_empty() {
            let (label, detail) = self.prober.resolve_apk_label(
                snap.base_apk_sha256.as_deref(),
                snap.apk_size_bytes,
                &snap.apk_package,
                &exp_labels,
            );
            snap.apk_label = label;
            snap.apk_detail = detail;
        }
    }

    pub fn poll_alert_actions_tick(&self) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let actions_dir = inner.state_dir.join("alerts").join("actions");
        let ts = inner.now_ms();
        let mut files: Vec<PathBuf> = fs::read_dir(&actions_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();
        for path in files.into_iter().take(MAX_ALERT_FILES_PER_TICK) {
            let Ok(text) = fs::read_to_string(&path) else {
                unlink_if_old(&path, ts);
                continue;
            };
            let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text) else {
                unlink_if_old(&path, ts);
                continue;
            };
            if data.get("schemaVersion").and_then(Value::as_i64) != Some(1) {
                drop(fs::remove_file(&path));
                continue;
            }
            drop(inner.apply_alert_action(&data));
            drop(fs::remove_file(&path));
        }
        for sub in ["events", "actions"] {
            let dir = inner.state_dir.join("alerts").join(sub);
            let mut orphans: Vec<PathBuf> = fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                .collect();
            orphans.sort();
            for orphan in orphans.into_iter().take(64) {
                unlink_if_old(&orphan, ts);
            }
        }
    }

    pub fn maintenance_tick(&self) {
        self.refresh_conversations();
        if let Ok(mut inner) = self.lock_inner() {
            drop(inner.enqueue_waiting_autopilot_chats());
            drop(inner.resolve_deferred_waiters());
            inner.check_code_reload();
        }
    }

    fn probe_background_activity(
        &self,
        summaries: &[crate::adapter::ConversationSummary],
        now_ms_val: i64,
        priority_ids: &HashSet<String>,
    ) -> HashMap<String, ChatBgActivity> {
        let mut out = HashMap::new();
        let cutoff_ms = now_ms_val.saturating_sub(24 * 3_600_000);
        let mut checked: usize = 0;
        for item in summaries {
            if checked >= 24 {
                break;
            }
            if item.title.starts_with(DEEP_AUDIT_TITLE) {
                continue;
            }
            let turn_ms = parse_rfc3339_ms(&item.update_time);
            let recent = turn_ms == 0 || turn_ms >= cutoff_ms;
            if !recent && !priority_ids.contains(&item.conv_id) {
                continue;
            }
            checked = checked.saturating_add(1);
            let running_subagents = self.adapter.count_running_children(&item.conv_id, 500);
            let running_bg_tasks =
                count_open_background_tasks(&item.conv_id, self.adapter.brain_dir(), now_ms_val);
            if running_subagents > 0 || running_bg_tasks > 0 {
                out.insert(
                    item.conv_id.clone(),
                    ChatBgActivity {
                        running_subagents,
                        running_bg_tasks,
                    },
                );
            }
        }
        out
    }

    pub fn refresh_conversations(&self) {
        let Ok(summaries) = self.adapter.list_conversations(100) else {
            return;
        };
        let (now_ms_val, priority_ids) = {
            let Ok(inner) = self.lock_inner() else {
                return;
            };
            (inner.now_ms(), inner.collect_priority_chat_ids())
        };
        let bg_activity = self.probe_background_activity(&summaries, now_ms_val, &priority_ids);
        let (stale_candidates, orphan_audit_ids) = {
            let Ok(mut inner) = self.lock_inner() else {
                return;
            };
            inner.ingest_conversation_summaries(summaries, bg_activity)
        };
        for orphan in orphan_audit_ids.into_iter().take(4) {
            drop(self.adapter.delete_conversation(&orphan, 2_000));
        }
        let mut to_prune = Vec::new();
        for scid in stale_candidates.into_iter().take(12) {
            match self.adapter.get_conversation(&scid, 300) {
                Ok(Some(remote)) if !remote.archived => {}
                Ok(_) => to_prune.push(scid),
                Err(_) => {}
            }
        }
        if !to_prune.is_empty()
            && let Ok(inner) = self.lock_inner()
        {
            inner.prune_chats_list(&to_prune);
        }
    }
}

struct HeldLeaseRow {
    lease_id: String,
    resource_id: String,
    conv_id: String,
    root_conv_id: String,
    tracked_pids_json: String,
    heartbeat_at_ms: Option<i64>,
    granted_at_ms: Option<i64>,
    wake_acked_at_ms: Option<i64>,
    expires_at_ms: Option<i64>,
    manual_hold_until_ms: i64,
    first_device_use_ms: i64,
}

impl CoordinatorInner {
    fn collect_priority_chat_ids(&self) -> HashSet<String> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT conv_id FROM chats \
             WHERE pinned = 1 OR mode IN ('supervised', 'autopilot') OR bucket = 'active' LIMIT 64",
        ) else {
            return HashSet::new();
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect()
    }

    fn ingest_conversation_summaries(
        &mut self,
        summaries: Vec<crate::adapter::ConversationSummary>,
        bg_activity: HashMap<String, ChatBgActivity>,
    ) -> (Vec<String>, Vec<String>) {
        let ts = self.now_ms();
        let active_audit = self.audit_state.active_conv_id.clone();
        self.chat_bg_activity = bg_activity;
        let mut live_ids = HashSet::new();
        let mut orphan_audits = Vec::new();
        for item in summaries {
            if active_audit.as_deref() == Some(item.conv_id.as_str()) {
                continue;
            }
            if item.title.starts_with(DEEP_AUDIT_TITLE) {
                if item.run_state == "RUN_STATE_IDLE" {
                    orphan_audits.push(item.conv_id);
                }
                continue;
            }
            live_ids.insert(item.conv_id.clone());
            if self.chat_run_states.len() < 200 || self.chat_run_states.contains_key(&item.conv_id)
            {
                self.chat_run_states
                    .insert(item.conv_id.clone(), item.run_state.clone());
            }
            let bg = self
                .chat_bg_activity
                .get(&item.conv_id)
                .copied()
                .unwrap_or_default();
            let eff_active = item.run_state == "RUN_STATE_RUNNING" || bg.is_active();
            let turn_ms = parse_rfc3339_ms(&item.update_time);
            let init_bucket = if eff_active { "active" } else { "idle" };
            drop(self.conn.execute(
                "INSERT INTO chats ( \
                   conv_id, root_conv_id, title, project_id, mode, bucket, \
                   last_activity_ms, last_turn_ms, daily_reset_day \
                 ) VALUES (?1, ?2, ?3, ?4, 'unmanaged', ?5, ?6, ?7, ?8) \
                 ON CONFLICT(conv_id) DO UPDATE SET \
                   root_conv_id = excluded.root_conv_id, \
                   title = CASE WHEN excluded.title != '' THEN excluded.title ELSE chats.title END, \
                   project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE chats.project_id END, \
                   last_turn_ms = CASE WHEN excluded.last_turn_ms > 0 THEN excluded.last_turn_ms ELSE chats.last_turn_ms END",
                params![
                    item.conv_id,
                    item.root_conv_id,
                    item.title,
                    item.project_id,
                    init_bucket,
                    ts,
                    turn_ms,
                    today_utc()
                ],
            ));
            drop(self.sync_chat_run_state(&item.conv_id, &item.run_state, eff_active, ts));
        }
        let candidates = if live_ids.is_empty() {
            Vec::new()
        } else {
            self.collect_stale_chat_candidates(&live_ids)
        };
        (candidates, orphan_audits)
    }

    fn check_manual_hold_expiry(
        &mut self,
        row: &HeldLeaseRow,
        ts: i64,
        run_state: Option<&str>,
    ) -> CtlResult<bool> {
        if row.manual_hold_until_ms > ts {
            self.release_grace_deadlines.remove(&row.lease_id);
            if row.expires_at_ms.unwrap_or(0) < row.manual_hold_until_ms {
                self.conn.execute(
                    "UPDATE leases SET expires_at_ms = ?1 WHERE lease_id = ?2",
                    params![row.manual_hold_until_ms, row.lease_id],
                )?;
            }
            return Ok(true);
        }
        if row.manual_hold_until_ms <= 0 {
            return Ok(false);
        }
        if run_state == Some("RUN_STATE_RUNNING") {
            self.conn.execute(
                "UPDATE leases SET manual_hold_until_ms = 0, manual_hold_reason = '' \
                 WHERE lease_id = ?1",
                params![row.lease_id],
            )?;
            return Ok(false);
        }
        if let Some(due) = self.release_grace_deadlines.get(&row.lease_id).copied() {
            if ts >= due {
                self.release_held_pixel(&row.lease_id, &row.conv_id, "manual_hold_expired")?;
            }
            return Ok(true);
        }
        let grace = self.get_idle_kill_grace_ms(&row.conv_id);
        self.release_grace_deadlines
            .insert(row.lease_id.clone(), ts.saturating_add(grace));
        Ok(true)
    }

    fn check_unstarted_pixel_timeout(&mut self, row: &HeldLeaseRow, ts: i64) -> CtlResult<bool> {
        if row.resource_id != "pixel"
            || row.first_device_use_ms > 0
            || row.manual_hold_until_ms > ts
            || !parse_pid_list(&row.tracked_pids_json).is_empty()
        {
            return Ok(false);
        }
        if self.last_snapshot.winlator_running {
            self.mark_pixel_device_used(&row.lease_id, ts)?;
            return Ok(false);
        }
        let Some(timeout_ms) = self.get_start_use_timeout_ms(Some(&row.conv_id)) else {
            return Ok(false);
        };
        let start_ref = row.wake_acked_at_ms.or(row.granted_at_ms).unwrap_or(0);
        if start_ref <= 0 || ts.saturating_sub(start_ref) < timeout_ms {
            return Ok(false);
        }
        let elapsed_s = ts.saturating_sub(start_ref) / 1_000;
        let limit_s = timeout_ms / 1_000;
        self.conn.execute(
            "UPDATE leases SET state = 'released', manual_hold_until_ms = 0, \
             manual_hold_reason = '' WHERE lease_id = ?1",
            params![row.lease_id],
        )?;
        self.release_grace_deadlines.remove(&row.lease_id);
        self.sync_active_hook_sentinel(&row.conv_id);
        self.audit(
            "pixel_auto_released",
            &row.conv_id,
            &json!({
                "lease_id": row.lease_id,
                "reason": "unused_lease_timeout",
                "elapsed_s": elapsed_s
            }),
        )?;
        if self.unstarted_release_notice.len() >= 64 {
            self.unstarted_release_notice.clear();
        }
        self.unstarted_release_notice.insert(
            row.conv_id.clone(),
            format!(
                "[session-ctl] Released unused Pixel lease ({}) after {limit_s}s with no \
                 adb/device command. Finish edits, compiles, and prep first; Pixel will \
                 re-acquire automatically when you run adb or call ctl_acquire_phone right before adb.",
                row.lease_id
            ),
        );
        Ok(true)
    }

    fn check_graceful_preempt(&mut self, row: &HeldLeaseRow, ts: i64) -> CtlResult<bool> {
        let Some(gp) = self.graceful_preempts.get(&row.lease_id).cloned() else {
            return Ok(false);
        };
        if ts < gp.deadline_ms {
            return Ok(true);
        }
        self.graceful_preempts.remove(&row.lease_id);
        self.release_grace_deadlines.remove(&row.lease_id);
        let killed = self.terminate_lease_pids(&row.lease_id)?;
        let _stopped = self.cleanup_winlator_if_enabled(false)?;
        let requeue_prio = gp.promoted_priority.saturating_sub(5).max(1);
        self.conn.execute(
            "UPDATE leases SET state = 'queued', priority = MAX(priority, ?1), \
             manual_hold_until_ms = 0, manual_hold_reason = '', \
             first_device_use_ms = 0, wake_sent_at_ms = NULL, wake_acked_at_ms = NULL \
             WHERE lease_id = ?2",
            params![requeue_prio, row.lease_id],
        )?;
        self.conn.execute(
            "UPDATE chats SET bucket = 'auto_queued' \
             WHERE conv_id = ?1 AND mode IN ('supervised', 'autopilot') AND bucket != 'needs_human'",
            params![row.conv_id],
        )?;
        self.sync_active_hook_sentinel(&row.conv_id);
        if self.unstarted_release_notice.len() >= 64 {
            self.unstarted_release_notice.clear();
        }
        self.unstarted_release_notice.insert(
            row.conv_id.clone(),
            format!(
                "[session-ctl] Pixel lease ({}) was gracefully handed off to promoted session '{}' \
                 after the 90s window and re-queued right behind it (priority {requeue_prio}). \
                 You will be woken automatically when Pixel is free.",
                row.lease_id, gp.promoted_title
            ),
        );
        self.audit(
            "pixel_graceful_preempt_completed",
            &row.conv_id,
            &json!({
                "lease_id": row.lease_id,
                "reason": "deadline_expired",
                "killed_pids": killed,
                "promoted_conv_id": gp.promoted_conv_id
            }),
        )?;
        Ok(true)
    }

    fn evaluate_held_lease(&mut self, row: &HeldLeaseRow, ts: i64, paused: bool) -> CtlResult<()> {
        if self.check_graceful_preempt(row, ts)? {
            return Ok(());
        }
        let run_state = self.chat_run_states.get(&row.conv_id).cloned();
        if self.check_manual_hold_expiry(row, ts, run_state.as_deref())? {
            return Ok(());
        }
        if self.check_unstarted_pixel_timeout(row, ts)? {
            return Ok(());
        }
        if !parse_pid_list(&row.tracked_pids_json).is_empty() {
            let _exp = self.extend_lease_heartbeat(&row.lease_id, &row.conv_id)?;
            self.release_grace_deadlines.remove(&row.lease_id);
            return Ok(());
        }
        let run_state = run_state.as_deref();
        if run_state == Some("RUN_STATE_RUNNING") {
            self.release_grace_deadlines.remove(&row.lease_id);
        }
        let last_adb = row.heartbeat_at_ms.or(row.granted_at_ms).unwrap_or(0);
        let winlator_active = self.last_snapshot.winlator_running;
        let grace_due = self.release_grace_deadlines.get(&row.lease_id).copied();
        if grace_due.is_none()
            && run_state == Some("RUN_STATE_IDLE")
            && !winlator_active
            && last_adb > 0
            && ts.saturating_sub(last_adb) >= RUN_STATE_IDLE_FALLBACK_MIN_MS
        {
            let grace = self.get_idle_kill_grace_ms(&row.conv_id);
            self.release_grace_deadlines
                .insert(row.lease_id.clone(), ts.saturating_add(grace));
            return Ok(());
        }
        if let Some(due) = grace_due
            && ts >= due
        {
            return self.release_held_pixel(&row.lease_id, &row.conv_id, "idle_grace");
        }
        if !paused
            && !winlator_active
            && row.resource_id == "pixel"
            && last_adb > 0
            && ts.saturating_sub(last_adb) >= CONTENDED_IDLE_ADB_RECLAIM_MS
            && self.has_other_queued_pixel(&row.root_conv_id)
        {
            return self.release_held_pixel(&row.lease_id, &row.conv_id, "contended_idle_adb");
        }
        if let Some(exp) = row.expires_at_ms
            && exp > 0
            && ts > exp
        {
            self.conn.execute(
                "UPDATE leases SET state = 'expired' WHERE lease_id = ?1",
                params![row.lease_id],
            )?;
            self.sync_active_hook_sentinel(&row.conv_id);
            let _stopped = self.cleanup_winlator_if_enabled(false)?;
            self.park_needs_human(
                &row.conv_id,
                "Pixel lease timed out (stuck_run_timeout).",
                "stuck_run",
            )?;
        }
        Ok(())
    }

    pub fn tick_leases_and_timers(&mut self, paused: bool) -> CtlResult<()> {
        let ts = self.now_ms();
        self.prune_dead_pids()?;
        let held_rows: Vec<HeldLeaseRow> = {
            let mut stmt = self.conn.prepare(
                "SELECT lease_id, resource_id, conv_id, root_conv_id, tracked_pids_json, \
                 heartbeat_at_ms, granted_at_ms, wake_acked_at_ms, expires_at_ms, \
                 manual_hold_until_ms, first_device_use_ms \
                 FROM leases WHERE state = 'held'",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok(HeldLeaseRow {
                    lease_id: r.get(0)?,
                    resource_id: r.get(1)?,
                    conv_id: r.get(2)?,
                    root_conv_id: r.get(3)?,
                    tracked_pids_json: r.get(4)?,
                    heartbeat_at_ms: r.get(5)?,
                    granted_at_ms: r.get(6)?,
                    wake_acked_at_ms: r.get(7)?,
                    expires_at_ms: r.get(8)?,
                    manual_hold_until_ms: r.get(9)?,
                    first_device_use_ms: r.get(10)?,
                })
            })?;
            mapped.filter_map(Result::ok).collect()
        };
        for row in &held_rows {
            self.evaluate_held_lease(row, ts, paused)?;
        }
        if !paused {
            self.tick_reserved_leases(ts)?;
        }
        Ok(())
    }

    fn has_other_queued_pixel(&self, root_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM leases WHERE resource_id = 'pixel' AND state = 'queued' \
                 AND root_conv_id != ?1 LIMIT 1",
                params![root_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    fn release_held_pixel(&mut self, lease_id: &str, conv_id: &str, reason: &str) -> CtlResult<()> {
        self.conn.execute(
            "UPDATE leases SET state = 'released', manual_hold_until_ms = 0, \
             manual_hold_reason = '' WHERE lease_id = ?1",
            params![lease_id],
        )?;
        self.release_grace_deadlines.remove(lease_id);
        self.graceful_preempts.remove(lease_id);
        self.sync_active_hook_sentinel(conv_id);
        let _stopped = self.cleanup_winlator_if_enabled(false)?;
        self.audit(
            "pixel_auto_released",
            conv_id,
            &json!({ "lease_id": lease_id, "reason": reason }),
        )
    }

    fn tick_reserved_leases(&self, ts: i64) -> CtlResult<()> {
        let mut stmt = self.conn.prepare(
            "SELECT lease_id, conv_id, wake_sent_at_ms, wake_retries \
             FROM leases WHERE state = 'reserved'",
        )?;
        let rows: Vec<(String, String, Option<i64>, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .filter_map(Result::ok)
            .collect();
        for (lid, cid, sent_opt, retries) in rows {
            let sent_at = sent_opt.unwrap_or(0);
            if sent_at > 0 && ts.saturating_sub(sent_at) >= WAKE_ACK_TIMEOUT_MS {
                if retries < WAKE_MAX_RETRIES {
                    self.conn.execute(
                        "UPDATE leases SET wake_retries = ?1, wake_sent_at_ms = ?2 \
                         WHERE lease_id = ?3",
                        params![
                            retries.saturating_add(1),
                            ts.saturating_add(WAKE_RETRY_BACKOFF_MS),
                            lid
                        ],
                    )?;
                    let _waked = self.safe_wake_system(
                        &cid,
                        "Pixel Lease Reminder",
                        &format!("Reminder: pixel lease {lid} is reserved for you."),
                    );
                } else {
                    self.conn.execute(
                        "UPDATE leases SET state = 'expired' WHERE lease_id = ?1",
                        params![lid],
                    )?;
                    self.sync_active_hook_sentinel(&cid);
                    self.park_needs_human(
                        &cid,
                        &format!(
                            "Reserved pixel lease {lid} went unacked after {WAKE_MAX_RETRIES} retries."
                        ),
                        "wake_unacked",
                    )?;
                }
            }
        }
        Ok(())
    }

    pub fn tick_pixel_alerts(&mut self, paused: bool, snap: &PixelSnapshot) -> CtlResult<()> {
        if paused {
            self.pixel_blocked_since_ms = None;
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "SELECT conv_id FROM leases WHERE resource_id = 'pixel' AND state = 'queued'",
        )?;
        let queued: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        let healthy = snap.adb_state == "device" && snap.unlocked;
        if queued.is_empty() || healthy {
            self.pixel_blocked_since_ms = None;
            self.resolve_incidents_by_kind("pixel_unavailable")?;
            return Ok(());
        }
        let ts = self.now_ms();
        let Some(since) = self.pixel_blocked_since_ms else {
            self.pixel_blocked_since_ms = Some(ts);
            return Ok(());
        };
        let debounce_ms = self
            .get_hook_rule_params("alert_debounce", None)
            .and_then(|p| p.get("blocked_seconds").and_then(Value::as_i64))
            .map_or(DEFAULT_ALERT_DEBOUNCE_MS, |s| s.saturating_mul(1_000));
        if ts.saturating_sub(since) >= debounce_ms {
            let reason = format!(
                "Pixel unavailable (adb_state={}, unlocked={}); {} chat(s) waiting.",
                snap.adb_state,
                snap.unlocked,
                queued.len()
            );
            let _id =
                self.raise_incident("pixel_unavailable", "pixel_unavailable", &reason, &queued)?;
        }
        Ok(())
    }

    fn apply_brightness_transition(
        &self,
        serial: &str,
        active_conv: &str,
        should_dim: bool,
        target: i64,
        cfg: &mut Map<String, Value>,
    ) -> CtlResult<()> {
        let saved = cfg
            .get("saved_brightness")
            .and_then(Value::as_object)
            .cloned();
        if should_dim && saved.is_none() {
            let Some((cur_mode, cur_lvl)) = self.prober.get_brightness(serial) else {
                return Ok(());
            };
            cfg.insert(
                "saved_brightness".to_owned(),
                json!({ "mode": cur_mode, "level": cur_lvl }),
            );
            self.conn.execute(
                "UPDATE resources SET config_json = ?1, updated_at_ms = ?2 WHERE resource_id = 'pixel'",
                params![serde_json::to_string(&Value::Object(cfg.clone()))?, self.now_ms()],
            )?;
            if self.prober.set_brightness(serial, 0, target) {
                self.audit(
                    "pixel_brightness_dimmed",
                    active_conv,
                    &json!({ "saved_mode": cur_mode, "saved_level": cur_lvl, "target": target }),
                )?;
            }
        } else if !should_dim && let Some(saved_map) = saved {
            let mode = saved_map.get("mode").and_then(Value::as_i64).unwrap_or(1);
            let level = saved_map
                .get("level")
                .and_then(Value::as_i64)
                .unwrap_or(128);
            if self.prober.set_brightness(serial, mode, level) {
                cfg.remove("saved_brightness");
                self.conn.execute(
                    "UPDATE resources SET config_json = ?1, updated_at_ms = ?2 \
                     WHERE resource_id = 'pixel'",
                    params![
                        serde_json::to_string(&Value::Object(cfg.clone()))?,
                        self.now_ms()
                    ],
                )?;
                self.audit(
                    "pixel_brightness_restored",
                    "",
                    &json!({ "mode": mode, "level": level }),
                )?;
            }
        }
        Ok(())
    }

    pub fn reconcile_pixel_brightness(&self, paused: bool, snap: &PixelSnapshot) -> CtlResult<()> {
        let Some(serial) = snap
            .serial
            .as_deref()
            .filter(|_| snap.adb_state == "device")
        else {
            return Ok(());
        };
        let (db_paused, _, mut cfg) = self.read_pixel_config();
        let eff_paused = paused || db_paused;
        let (active_conv, hold_until, first_use) = self
            .conn
            .query_row(
                "SELECT conv_id, manual_hold_until_ms, first_device_use_ms FROM leases \
                 WHERE resource_id = 'pixel' AND state IN ('held', 'reserved') LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or_default();
        let in_manual_hold = hold_until > self.now_ms();
        let active_started = !active_conv.is_empty() && (first_use > 0 || snap.winlator_running);
        let (cooling_queue, _) = self.has_cooling_pixel_queue(snap);
        let dim_params = if active_started || cooling_queue {
            let cid_opt = (!active_conv.is_empty()).then_some(active_conv.as_str());
            self.get_hook_rule_params("pixel_screen_dim", cid_opt)
        } else {
            None
        };
        let should_dim = (active_started || cooling_queue)
            && !eff_paused
            && !in_manual_hold
            && dim_params.is_some();
        if cooling_queue && !eff_paused && !snap.on_home_screen && !snap.winlator_running {
            let _ok = self.prober.go_home(serial);
        }
        let target = dim_params
            .as_ref()
            .and_then(|p| p.get("brightness").and_then(Value::as_i64))
            .unwrap_or(1);
        self.apply_brightness_transition(serial, &active_conv, should_dim, target, &mut cfg)
    }

    fn apply_alert_action(&mut self, data: &Map<String, Value>) -> CtlResult<()> {
        let action = data.get("action").and_then(Value::as_str).unwrap_or("");
        let inc_id = data
            .get("incidentId")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64);
        match action {
            "pause" => {
                let _res = self.rpc_phone_pause()?;
            }
            "resume" => {
                let ts = self.now_ms();
                let (_, pinned, _) = self.read_pixel_config();
                self.conn.execute(
                    "UPDATE resources SET paused_by_user = 0, updated_at_ms = ?1 \
                     WHERE resource_id = 'pixel'",
                    params![ts],
                )?;
                if let Some(ref cid) = pinned {
                    self.conn.execute(
                        "UPDATE leases SET state = 'queued', priority = priority + 10 \
                         WHERE resource_id = 'pixel' AND conv_id = ?1 AND state = 'preempted'",
                        params![cid],
                    )?;
                }
                self.sync_pixel_meta()?;
                self.schedule_next_pixel_holder()?;
            }
            "dismiss" => {
                if let Some(id) = inc_id {
                    self.conn.execute(
                        "UPDATE incidents SET state = 'dismissed', updated_at_ms = ?1 \
                         WHERE incident_id = ?2",
                        params![self.now_ms(), id],
                    )?;
                }
            }
            "snooze" => {
                if let Some(id) = inc_id {
                    let snooze_m = self
                        .get_hook_rule_params("alert_debounce", None)
                        .and_then(|p| p.get("snooze_minutes").and_then(Value::as_i64))
                        .unwrap_or(DEFAULT_ALERT_SNOOZE_MIN);
                    let until_ms = self
                        .now_ms()
                        .saturating_add(snooze_m.saturating_mul(60_000));
                    self.conn.execute(
                        "UPDATE incidents SET state = 'snoozed', snooze_until_ms = ?1, \
                         updated_at_ms = ?2 WHERE incident_id = ?3",
                        params![until_ms, self.now_ms(), id],
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn reconcile_idle_bucket(&self, conv_id: &str, bucket: &str) -> CtlResult<()> {
        let has_lease = self
            .conn
            .query_row(
                "SELECT 1 FROM leases WHERE (conv_id = ?1 OR root_conv_id = ?1) \
                 AND state IN ('held', 'reserved') LIMIT 1",
                params![conv_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let has_queued_px = !has_lease
            && self
                .conn
                .query_row(
                    "SELECT 1 FROM leases WHERE resource_id = 'pixel' \
                     AND (conv_id = ?1 OR root_conv_id = ?1) \
                     AND state IN ('queued', 'preempted') LIMIT 1",
                    params![conv_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
        if has_lease && (bucket == "idle" || bucket == "auto_queued") {
            self.conn.execute(
                "UPDATE chats SET bucket = 'active' WHERE conv_id = ?1",
                params![conv_id],
            )?;
        } else if has_queued_px && (bucket == "idle" || bucket == "active") {
            self.conn.execute(
                "UPDATE chats SET bucket = 'auto_queued' WHERE conv_id = ?1",
                params![conv_id],
            )?;
        } else if bucket == "active" && !has_lease {
            self.conn.execute(
                "UPDATE chats SET bucket = 'idle' WHERE conv_id = ?1",
                params![conv_id],
            )?;
        }
        Ok(())
    }

    fn sync_chat_run_state(
        &self,
        conv_id: &str,
        run_state: &str,
        eff_active: bool,
        ts: i64,
    ) -> CtlResult<()> {
        if eff_active {
            self.conn.execute(
                "UPDATE chats SET bucket = 'active' \
                 WHERE conv_id = ?1 AND bucket IN ('idle', 'auto_queued')",
                params![conv_id],
            )?;
            return Ok(());
        }
        if run_state != "RUN_STATE_IDLE" {
            return Ok(());
        }
        let row = self
            .conn
            .query_row(
                "SELECT mode, bucket, pinned, last_activity_ms, last_turn_ms \
                 FROM chats WHERE conv_id = ?1",
                params![conv_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((mode, bucket, pinned, last_act, last_turn)) = row else {
            return Ok(());
        };
        self.reconcile_idle_bucket(conv_id, &bucket)?;
        if pinned == 0 {
            let last_active = last_act.max(last_turn);
            if (mode == "supervised" || mode == "autopilot")
                && ts.saturating_sub(last_active) >= IDLE_EVICT_MS
                && !self.has_pending_queue_or_lease(conv_id)
            {
                self.conn.execute(
                    "UPDATE chats SET mode = 'unmanaged', bucket = 'idle' WHERE conv_id = ?1",
                    params![conv_id],
                )?;
                self.sync_active_hook_sentinel(conv_id);
            }
        }
        Ok(())
    }

    fn collect_stale_chat_candidates(&self, live_ids: &HashSet<String>) -> Vec<String> {
        let Ok(mut stmt) = self.conn.prepare("SELECT conv_id FROM chats") else {
            return Vec::new();
        };
        let all: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect();
        all.into_iter()
            .filter(|cid| !live_ids.contains(cid) && !self.has_pending_queue_or_lease(cid))
            .take(12)
            .collect()
    }

    fn prune_chats_list(&self, stale_ids: &[String]) {
        let ts = self.now_ms();
        for scid in stale_ids {
            drop(
                self.conn
                    .execute("DELETE FROM chat_queue WHERE conv_id = ?1", params![scid]),
            );
            drop(
                self.conn
                    .execute("DELETE FROM chats WHERE conv_id = ?1", params![scid]),
            );
            drop(self.conn.execute(
                "UPDATE incidents SET state = 'resolved', updated_at_ms = ?1 \
                 WHERE state IN ('open', 'snoozed') AND affected_conv_ids_json LIKE ?2",
                params![ts, format!("%\"{scid}\"%")],
            ));
            self.sync_active_hook_sentinel(scid);
        }
    }

    fn check_code_reload(&mut self) {
        let current = scan_binary_mtimes(&self.plugin_root);
        if current == self.watch_mtimes {
            return;
        }
        let current_sha = hash_watched_binary(&self.plugin_root);
        if !current_sha.is_empty() && current_sha == self.watch_binary_sha256 {
            // Identical binary copied to a new inode (e.g. sync-antigravity.py for another plugin).
            self.watch_mtimes = current;
            self.reload_detected_at_ms = None;
            return;
        }
        let ts = self.now_ms();
        let detected = *self.reload_detected_at_ms.get_or_insert(ts);
        let active_pids = self
            .conn
            .query_row(
                "SELECT tracked_pids_json FROM leases \
                 WHERE resource_id = 'pixel' AND state = 'held' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .is_some_and(|raw| !parse_pid_list(&raw).is_empty());
        let busy = active_pids || self.audit_state.running;
        if !busy || ts.saturating_sub(detected) >= RELOAD_DEFER_MAX_MS {
            drop(self.audit(
                "daemon_reload_exit",
                "",
                &json!({ "deferred_ms": ts.saturating_sub(detected), "in_place": true }),
            ));
            self.reload_requested = true;
        }
    }
}

fn unlink_if_old(path: &Path, now_ms_val: i64) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let Ok(modified) = meta.modified() else {
        return;
    };
    let mtime_ms = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(now_ms_val);
    if now_ms_val.saturating_sub(mtime_ms) > ORPHAN_ALERT_TTL_MS {
        drop(fs::remove_file(path));
    }
}

pub fn run_daemon(state_dir: &Path, plugin_root: PathBuf) -> CtlResult<i32> {
    let exec_bin = plugin_root.join("bin").join("session-ctl");
    let adapter = Arc::new(LiveAdapter::from_env());
    let prober = Arc::new(LiveProber::new(DEFAULT_ADB_BIN.to_owned()));
    let coord = Coordinator::open(state_dir.to_path_buf(), plugin_root, adapter, prober, None)?;

    let rpc_coord = Arc::clone(&coord);
    let handler = Arc::new(move |req: &Map<String, Value>| rpc_coord.handle_rpc(req));
    let mut server = IpcServer::start(state_dir.join("daemon.sock"), handler)?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let sig_flag = Arc::clone(&stop_flag);
    drop(ctrlc::set_handler(move || {
        sig_flag.store(true, Ordering::SeqCst);
    }));

    let mut last_probe: Option<Instant> = None;
    let mut last_actions: Option<Instant> = None;
    let mut last_maint: Option<Instant> = None;
    while !stop_flag.load(Ordering::SeqCst) && !coord.reload_requested() {
        let now = Instant::now();
        let probe_interval = if coord.has_pixel_activity() {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(30)
        };
        if last_probe.is_none_or(|t| now.duration_since(t) >= probe_interval) {
            coord.probe_pixel_tick();
            last_probe = Some(Instant::now());
        }
        if last_actions.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5)) {
            coord.poll_alert_actions_tick();
            last_actions = Some(Instant::now());
        }
        if last_maint.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10)) {
            coord.maintenance_tick();
            last_maint = Some(Instant::now());
        }
        thread::sleep(Duration::from_millis(250));
    }
    let wants_reload = coord.reload_requested() && !stop_flag.load(Ordering::SeqCst);
    server.stop();
    drop(server);
    drop(coord);
    if wants_reload && exec_bin.is_file() {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let err = Command::new(&exec_bin).args(args).exec();
        eprintln!(
            "session-ctl in-place reload exec failed ({}): {err}",
            exec_bin.display()
        );
    }
    Ok(0)
}
