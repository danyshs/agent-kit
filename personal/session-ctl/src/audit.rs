//! Zero-token deterministic chat auditor and single-turn disposable Flash deep auditor.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::adapter::{ConversationBackend, parse_rfc3339_ms, run_command_bounded};
use crate::model::{
    AUDIT_SUMMARY_MAX_CHARS, AuditVerdict, CtlError, CtlResult, DEEP_AUDIT_POLL_INTERVAL_MS,
    DEEP_AUDIT_TITLE, MAX_AUDIT_CHATS, truncate_chars,
};

const TRANSCRIPT_TAIL_BYTES: u64 = 262_144;
const FULL_TRANSCRIPT_TAIL_BYTES: u64 = 131_072;
const MAX_REPOS_PER_CHAT: usize = 3;
const MAX_COMMIT_CHECKS_PER_CHAT: usize = 4;
const MAX_PROMPT_BYTES: usize = 28_000;
const GIT_TIMEOUT_MS: u64 = 2_000;
const MODEL_TAIL_WINDOW_CHARS: usize = 420;
const BG_TASK_MAX_AGE_MS: i64 = 4 * 3_600_000;
const BG_TASK_LAUNCH_PREFIX: &str = "Tool is running as a background task with task id:";

static MD_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[([^\]]+)\]\((?:file|conversation|https?)://[^)]+\)")
        .expect("invariant: static md link regex compiles")
});
static REPO_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/Users/[^/\s"'`,)\]]+/dev/[a-zA-Z0-9._/-]+"#)
        .expect("invariant: static repo path regex compiles")
});
static SHA_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:commit|merged|landed|sha|as|at|in|push(?:ed)?|release[^\n]{0,30}|head)\s*[:#`(\s]+([0-9a-f]{7,12})\b|\(([0-9a-f]{7,12})\)",
    )
    .expect("invariant: static sha context regex compiles")
});
static WAITING_PHONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(mac-only\s+(?:queue|work|checks?|pass|done)|non-phone\s+(?:verification|work|checks?|queue)|zero\s+phone\s+touches|waiting\s+(?:on|for)\s+(?:the\s+)?(?:phone|pixel|device|adb)|blocked\s+on\s+(?:the\s+)?(?:pixel|phone)|queued\s+(?:on|for)\s+(?:the\s+)?pixel|parked\s+waiting\s+for\s+pixel|untouched\s+because\s+.*(?:owns|holding|live\s+adb))",
    )
    .expect("invariant: static waiting phone regex compiles")
});
static ASK_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(want me to|should i|which option|which of\b|do you want|ready for me to|let me know\b|please confirm|confirm (?:before|if|whether)|approve (?:this|the|before)|proceed\?|reply with|what next\?|do you have\b|say the word|or pause here\?)",
    )
    .expect("invariant: static ask tail regex compiles")
});
static BLOCKED_HUMAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(blocked on\s+(?:visible\s+)?(?:recaptcha|hcaptcha|captcha|login|payment|2fa|user|human)|human sign-off|needs your (?:input|approval|go-ahead))",
    )
    .expect("invariant: static blocked human regex compiles")
});
static INCOMPLETE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(half-done|not done|two blockers|\bblockers stop|lesson 1\b|take your time|waiting for (?:them|its|the [^.\n]{1,40}) to finish|waiting on `?(?:task-|subagent)|still broken|\bin progress\b)",
    )
    .expect("invariant: static incomplete regex compiles")
});
static STRONG_SHIPPED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|\b)(committed and pushed|committed, pushed|pushed to origin/|released\b[^\n]{0,40}v\d|redeployed|built and live|fixed and live|phase \d+ is done|cleanly landed|ready to close|written to [^\n]{0,30}handoff\.md)",
    )
    .expect("invariant: static strong shipped regex compiles")
});
static DONE_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|\b)(committed and pushed|committed, pushed|pushed to origin/|released\b[^\n]{0,40}v\d|redeployed|done,?\s+(?:and\s+)?verified|fully verified|all \d+ tests pass|\d+/\d+ pass|ci green|gate:\s*pass|built and live|fixed and live|phase \d+ is done|task complete|completed all|cleanly landed|ready to close|written to [^\n]{0,30}handoff\.md)|^verified\b",
    )
    .expect("invariant: static done regex compiles")
});
static SUPERSEDED_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(superseded|already ingested|already merged|already landed|replaced by)\b")
        .expect("invariant: static superseded regex compiles")
});
static FENCED_JSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)```(?:json)?\s*(\{.*\})\s*```")
        .expect("invariant: static fenced json regex compiles")
});

#[derive(Debug, Clone)]
pub struct ChatAuditInput {
    pub conv_id: String,
    pub title: String,
    pub mode: String,
    pub bucket: String,
    pub last_turn_ms: i64,
    pub last_activity_ms: i64,
    pub has_active_lease: bool,
    pub has_queued_lease: bool,
    pub running_subagents: usize,
    pub running_bg_tasks: usize,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "holds independent transcript-extracted boolean classification flags"
)]
#[derive(Debug, Clone, Default)]
pub struct TranscriptDigest {
    pub last_user: String,
    pub last_model: String,
    pub last_model_tail: String,
    pub last_model_full: String,
    pub last_step_ms: i64,
    pub user_turn_count: usize,
    pub had_file_writes: bool,
    pub pending_ask_question: bool,
    pub ask_question_text: String,
    pub called_request_human: bool,
    pub last_focus: String,
    pub focus_after_user: bool,
    pub steps_total: usize,
    pub steps_done: usize,
    pub steps_next_title: String,
    pub steps_after_user: bool,
    pub open_bg_task_timestamps: Vec<i64>,
    pub repo_paths: Vec<String>,
    pub mentioned_shas: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditResult {
    pub verdict: AuditVerdict,
    pub summary: String,
}

fn clean_snippet(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let trimmed = truncate_chars(&flat, max_chars.saturating_sub(3));
    format!("{}...", trimmed.trim_end())
}

fn strip_user_wrappers(text: &str) -> &str {
    let after_open = text
        .find("<USER_REQUEST>")
        .map_or(text, |idx| text.get(idx + 14..).unwrap_or(text));
    let before_close = after_open
        .find("</USER_REQUEST>")
        .map_or(after_open, |idx| {
            after_open.get(..idx).unwrap_or(after_open)
        });
    before_close
        .find("<ADDITIONAL_METADATA>")
        .map_or(before_close, |idx| {
            before_close.get(..idx).unwrap_or(before_close)
        })
        .trim()
}

fn strip_markdown_noise(text: &str) -> String {
    let no_links = MD_LINK_RE.replace_all(text, "$1");
    let mut cleaned_lines = Vec::new();
    for raw_line in no_links.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.chars().all(|c| c == '-' || c == '=') {
            continue;
        }
        let no_heading = trimmed.trim_start_matches('#').trim_start();
        let no_marks = no_heading
            .replace("**", "")
            .replace("__", "")
            .replace('`', "");
        if !no_marks.is_empty() {
            cleaned_lines.push(no_marks);
        }
    }
    cleaned_lines
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let skip = total.saturating_sub(max_chars);
    text.chars().skip(skip).collect()
}

fn extract_closing_ask_sentence(tail: &str) -> String {
    let mut best = "";
    for raw_seg in tail.split(['.', '\n']) {
        let seg = raw_seg.trim();
        if seg.len() >= 10 && (ASK_TAIL_RE.is_match(seg) || seg.ends_with('?')) {
            best = seg;
        }
    }
    clean_snippet(best, 140)
}

fn join_summary_parts(parts: &[&str]) -> String {
    let joined: Vec<&str> = parts
        .iter()
        .copied()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    clean_snippet(&joined.join(" \u{00b7} "), AUDIT_SUMMARY_MAX_CHARS)
}

fn read_tail_lines(path: &Path, max_bytes: u64) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let size = meta.len();
    if size > max_bytes {
        drop(file.seek(SeekFrom::Start(size.saturating_sub(max_bytes))));
    }
    let mut raw = Vec::new();
    if file.take(max_bytes).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if size > max_bytes && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

fn push_unique_capped(target: &mut Vec<String>, value: &str, cap: usize) {
    if target.len() < cap && !target.iter().any(|existing| existing == value) {
        target.push(value.to_owned());
    }
}

fn is_real_sha(candidate: &str) -> bool {
    let has_digit = candidate.bytes().any(|b| b.is_ascii_digit());
    let has_hex_alpha = candidate
        .bytes()
        .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    has_digit && has_hex_alpha
}

fn find_git_repo_root(raw_path: &str) -> Option<String> {
    let cleaned = raw_path.trim_end_matches(['.', ',', ';', ':', ')']);
    let mut cur = Some(Path::new(cleaned));
    for _ in 0..12 {
        let path = cur?;
        if path.components().count() <= 4 {
            return None;
        }
        if path.join(".git").exists() {
            return Some(path.to_string_lossy().into_owned());
        }
        cur = path.parent();
    }
    None
}

fn collect_repos_from_text(text: &str, repos: &mut Vec<String>) {
    for m in REPO_PATH_RE.find_iter(text) {
        if repos.len() >= MAX_REPOS_PER_CHAT {
            break;
        }
        if let Some(root) = find_git_repo_root(m.as_str()) {
            push_unique_capped(repos, &root, MAX_REPOS_PER_CHAT);
        }
    }
}

fn collect_shas_from_text(text: &str, shas: &mut Vec<String>) {
    for cap in SHA_CONTEXT_RE.captures_iter(text) {
        if shas.len() >= MAX_COMMIT_CHECKS_PER_CHAT {
            break;
        }
        let raw = cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str());
        if let Some(sha) = raw {
            let lower = sha.to_ascii_lowercase();
            if is_real_sha(&lower) {
                push_unique_capped(shas, &lower, MAX_COMMIT_CHECKS_PER_CHAT);
            }
        }
    }
}

fn parse_update_steps_arg(raw_steps: &str, digest: &mut TranscriptDigest) {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_steps) else {
        return;
    };
    if items.is_empty() {
        return;
    }
    let mut done_cnt: usize = 0;
    let mut in_prog = String::new();
    let mut first_pending = String::new();
    for item in items.iter().take(24) {
        let st = item.get("status").and_then(Value::as_str).unwrap_or("");
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if st == "done" {
            done_cnt = done_cnt.saturating_add(1);
        } else if st == "in_progress" && in_prog.is_empty() {
            title.clone_into(&mut in_prog);
        } else if st == "pending" && first_pending.is_empty() {
            title.clone_into(&mut first_pending);
        }
    }
    digest.steps_total = items.len();
    digest.steps_done = done_cnt;
    digest.steps_next_title = if in_prog.is_empty() {
        first_pending
    } else {
        in_prog
    };
    digest.steps_after_user = true;
}

fn parse_tool_calls_into_digest(calls: &[Value], digest: &mut TranscriptDigest) {
    for tc in calls {
        let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
        let args = tc.get("args").and_then(Value::as_object);
        match name {
            "edit_file" | "write_file" => {
                digest.had_file_writes = true;
                if let Some(path_str) = args.and_then(|a| a.get("Path")).and_then(Value::as_str) {
                    collect_repos_from_text(path_str, &mut digest.repo_paths);
                }
            }
            "ask_question" => {
                digest.pending_ask_question = true;
                if let Some(raw_q) = args
                    .and_then(|a| a.get("questions"))
                    .and_then(Value::as_str)
                    && let Ok(Value::Array(qs)) = serde_json::from_str::<Value>(raw_q)
                    && let Some(q_text) = qs
                        .first()
                        .and_then(|q| q.get("question"))
                        .and_then(Value::as_str)
                {
                    digest.ask_question_text = clean_snippet(q_text, 180);
                }
            }
            "call_mcp_tool" => {
                if let Some(tool_arg) = args.and_then(|a| a.get("ToolName")).and_then(Value::as_str)
                    && tool_arg.contains("ctl_request_human")
                {
                    digest.called_request_human = true;
                }
            }
            "update_focus" => {
                if let Some(raw_f) = args.and_then(|a| a.get("focus")).and_then(Value::as_str) {
                    let unquoted = raw_f.trim().trim_matches('"').trim();
                    if !unquoted.is_empty() {
                        digest.last_focus = clean_snippet(unquoted, 120);
                        digest.focus_after_user = true;
                    }
                }
            }
            "update_steps" => {
                if let Some(raw_s) = args.and_then(|a| a.get("steps")).and_then(Value::as_str) {
                    parse_update_steps_arg(raw_s, digest);
                }
            }
            _ => {}
        }
    }
}

fn hydrate_truncated_planner(conv_id: &str, brain_dir: &Path, step_idx: i64) -> Option<String> {
    if step_idx < 0 {
        return None;
    }
    let full = brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");
    if !full.is_file() {
        return None;
    }
    for line in read_tail_lines(&full, FULL_TRANSCRIPT_TAIL_BYTES) {
        let Ok(obj) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if obj.get("step_index").and_then(Value::as_i64) == Some(step_idx)
            && let Some(txt) = obj.get("content").and_then(Value::as_str)
            && !txt.trim().is_empty()
        {
            return Some(txt.to_owned());
        }
    }
    None
}

fn record_daemon_tool_prefixes(calls: &[Value], daemon_prefixes: &mut Vec<String>) {
    for tc in calls {
        let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
        if name != "run_command" && name != "schedule" {
            continue;
        }
        let Some(args) = tc.get("args").and_then(Value::as_object) else {
            continue;
        };
        let is_daemon = match args.get("IsDaemon") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
            _ => false,
        };
        if !is_daemon {
            continue;
        }
        let desc = args
            .get("CommandLine")
            .or_else(|| args.get("Prompt"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let prefix = truncate_chars(desc, 48);
        if !prefix.is_empty() && daemon_prefixes.len() < 16 {
            daemon_prefixes.push(prefix);
        }
    }
}

fn update_open_bg_tasks(
    conv_id: &str,
    obj: &Value,
    open: &mut HashMap<String, i64>,
    daemon_prefixes: &mut Vec<String>,
) {
    let step_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if step_type == "PLANNER_RESPONSE" {
        if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
            record_daemon_tool_prefixes(calls, daemon_prefixes);
        }
        return;
    }
    let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
    let task_prefix = format!("{conv_id}/task-");
    if step_type == "GENERIC" {
        if obj.get("status").and_then(Value::as_str) == Some("RUNNING")
            && content.contains(BG_TASK_LAUNCH_PREFIX)
        {
            let is_daemon = daemon_prefixes.iter().any(|p| content.contains(p.as_str()));
            if is_daemon {
                return;
            }
            for line in content.lines().take(8) {
                if let Some(rest) = line.trim().strip_prefix(BG_TASK_LAUNCH_PREFIX) {
                    let tid = rest.split_whitespace().next().unwrap_or("");
                    if tid.starts_with(&task_prefix) && open.len() < 32 {
                        let created = obj
                            .get("created_at")
                            .and_then(Value::as_str)
                            .map_or(0, parse_rfc3339_ms);
                        open.insert(tid.to_owned(), created);
                    }
                    break;
                }
            }
        } else if content.contains(&task_prefix) {
            let lower = content.to_ascii_lowercase();
            if ["killed", "cancelled", "canceled", "terminated", "stopped"]
                .iter()
                .any(|kw| lower.contains(kw))
            {
                open.retain(|tid, _| !content.contains(tid.as_str()));
            }
        }
    } else if step_type == "SYSTEM_MESSAGE" && content.contains(&task_prefix) {
        let lower = content.to_ascii_lowercase();
        if !lower.contains("still running")
            && [
                "finished with result",
                "cancelled",
                "canceled",
                "killed",
                "expired",
                "fired",
            ]
            .iter()
            .any(|kw| lower.contains(kw))
        {
            open.retain(|tid, _| !content.contains(tid.as_str()));
        }
    }
}

#[must_use]
pub fn count_open_background_tasks(conv_id: &str, brain_dir: &Path, now_ms_val: i64) -> usize {
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
        return 0;
    }
    let path = brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if !path.is_file() {
        return 0;
    }
    let mut open: HashMap<String, i64> = HashMap::new();
    let mut daemon_prefixes: Vec<String> = Vec::new();
    for line in read_tail_lines(&path, TRANSCRIPT_TAIL_BYTES) {
        if !line.contains("task-") && !line.contains("IsDaemon") {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        update_open_bg_tasks(conv_id, &obj, &mut open, &mut daemon_prefixes);
    }
    open.values()
        .filter(|&&created| {
            created == 0 || now_ms_val.saturating_sub(created) <= BG_TASK_MAX_AGE_MS
        })
        .count()
}

#[must_use]
pub fn extract_transcript_digest(conv_id: &str, brain_dir: &Path) -> TranscriptDigest {
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
        return TranscriptDigest::default();
    }
    let path = brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let mut digest = TranscriptDigest::default();
    let mut last_model_raw = String::new();
    let mut last_model_idx: i64 = -1;
    let mut last_model_trunc = false;
    let mut open_tasks: HashMap<String, i64> = HashMap::new();
    let mut daemon_prefixes: Vec<String> = Vec::new();

    for line in read_tail_lines(&path, TRANSCRIPT_TAIL_BYTES) {
        let Ok(obj) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        update_open_bg_tasks(conv_id, &obj, &mut open_tasks, &mut daemon_prefixes);
        let step_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
        if let Some(created) = obj.get("created_at").and_then(Value::as_str) {
            let parsed = parse_rfc3339_ms(created);
            if parsed > digest.last_step_ms {
                digest.last_step_ms = parsed;
            }
        }
        if step_type == "USER_INPUT" && !content.trim().is_empty() {
            digest.user_turn_count = digest.user_turn_count.saturating_add(1);
            digest.last_user = clean_snippet(strip_user_wrappers(content), 200);
            digest.pending_ask_question = false;
            digest.ask_question_text.clear();
            digest.called_request_human = false;
            digest.steps_after_user = false;
            digest.focus_after_user = false;
        } else if step_type == "PLANNER_RESPONSE" {
            if !content.trim().is_empty() {
                content.clone_into(&mut last_model_raw);
                last_model_idx = obj.get("step_index").and_then(Value::as_i64).unwrap_or(-1);
                last_model_trunc = obj
                    .get("truncated_fields")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("content")));
                collect_repos_from_text(content, &mut digest.repo_paths);
            }
            if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                parse_tool_calls_into_digest(calls, &mut digest);
            }
        }
    }
    digest.open_bg_task_timestamps = open_tasks.into_values().collect();

    if last_model_trunc
        && let Some(full_txt) = hydrate_truncated_planner(conv_id, brain_dir, last_model_idx)
    {
        last_model_raw = full_txt;
    }
    if !last_model_raw.is_empty() {
        let mut final_repos = Vec::new();
        collect_repos_from_text(&last_model_raw, &mut final_repos);
        for existing in &digest.repo_paths {
            push_unique_capped(&mut final_repos, existing, MAX_REPOS_PER_CHAT);
        }
        digest.repo_paths = final_repos;
        collect_shas_from_text(&last_model_raw, &mut digest.mentioned_shas);

        let cleaned = strip_markdown_noise(&last_model_raw);
        digest.last_model = clean_snippet(&cleaned, 220);
        digest.last_model_tail = tail_chars(&cleaned, MODEL_TAIL_WINDOW_CHARS);
        digest.last_model_full = truncate_chars(&cleaned, 2_400);
    }
    digest
}

fn git_is_ancestor(repo: &str, sha: &str) -> bool {
    if !Path::new(repo).join(".git").exists() {
        return false;
    }
    let args = [
        "-C".to_owned(),
        repo.to_owned(),
        "merge-base".to_owned(),
        "--is-ancestor".to_owned(),
        sha.to_owned(),
        "HEAD".to_owned(),
    ];
    matches!(
        run_command_bounded("git", &args, GIT_TIMEOUT_MS),
        Ok((0, _, _))
    )
}

fn git_recent_log(repo: &str, limit: usize) -> Vec<String> {
    if !Path::new(repo).join(".git").exists() {
        return Vec::new();
    }
    let args = [
        "-C".to_owned(),
        repo.to_owned(),
        "log".to_owned(),
        format!("-n{limit}"),
        "--format=%h %cs %s".to_owned(),
    ];
    match run_command_bounded("git", &args, GIT_TIMEOUT_MS) {
        Ok((0, out, _)) => out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(limit)
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn find_ancestor_commit(
    digest: &TranscriptDigest,
    ancestor_fn: &dyn Fn(&str, &str) -> bool,
) -> Option<(String, String)> {
    for repo in digest.repo_paths.iter().take(MAX_REPOS_PER_CHAT) {
        for sha in digest
            .mentioned_shas
            .iter()
            .take(MAX_COMMIT_CHECKS_PER_CHAT)
        {
            if ancestor_fn(repo, sha) {
                let name = Path::new(repo)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(repo)
                    .to_owned();
                return Some((name, sha.clone()));
            }
        }
    }
    None
}

fn effective_age_hours(chat: &ChatAuditInput, digest: &TranscriptDigest, now_ms_val: i64) -> f64 {
    let eff_ms = if chat.last_turn_ms > 0 {
        chat.last_turn_ms
    } else if digest.last_step_ms > 0 {
        digest.last_step_ms
    } else {
        chat.last_activity_ms
    };
    if eff_ms > 0 && now_ms_val > eff_ms {
        let diff_u32 = u32::try_from((now_ms_val - eff_ms) / 1_000).unwrap_or(u32::MAX);
        f64::from(diff_u32) / 3600.0
    } else {
        0.0
    }
}

fn format_step_tag(digest: &TranscriptDigest) -> String {
    if digest.steps_after_user && digest.steps_total > 0 {
        format!("{}/{} steps", digest.steps_done, digest.steps_total)
    } else {
        String::new()
    }
}

fn format_focus_tag(digest: &TranscriptDigest) -> String {
    if digest.focus_after_user && !digest.last_focus.is_empty() {
        format!("Focus: {}", digest.last_focus)
    } else {
        String::new()
    }
}

fn format_bg_activity_tag(running_subagents: usize, bg_tasks: usize) -> String {
    let mut parts = Vec::new();
    if running_subagents > 0 {
        let noun = if running_subagents == 1 {
            "subagent"
        } else {
            "subagents"
        };
        parts.push(format!("{running_subagents} {noun} running"));
    }
    if bg_tasks > 0 {
        let noun = if bg_tasks == 1 { "bg task" } else { "bg tasks" };
        parts.push(format!("{bg_tasks} {noun} running"));
    }
    parts.join(", ")
}

fn classify_one(
    chat: &ChatAuditInput,
    digest: &TranscriptDigest,
    now_ms_val: i64,
    stale_hours: f64,
    ancestor_fn: &dyn Fn(&str, &str) -> bool,
) -> AuditResult {
    let age_h = effective_age_hours(chat, digest, now_ms_val);
    let age_tag = format!("{age_h:.1}h");
    let step_tag = format_step_tag(digest);
    let focus_tag = format_focus_tag(digest);
    let head = if digest.last_model.is_empty() {
        chat.title.as_str()
    } else {
        digest.last_model.as_str()
    };

    let digest_bg = digest
        .open_bg_task_timestamps
        .iter()
        .filter(|&&t| t == 0 || now_ms_val.saturating_sub(t) <= BG_TASK_MAX_AGE_MS)
        .count();
    let bg_tasks = chat.running_bg_tasks.max(digest_bg);
    if chat.has_active_lease
        || chat.bucket == "active"
        || chat.running_subagents > 0
        || bg_tasks > 0
    {
        let bg_tag = format_bg_activity_tag(chat.running_subagents, bg_tasks);
        let detail = if focus_tag.is_empty() {
            head
        } else {
            focus_tag.as_str()
        };
        return AuditResult {
            verdict: AuditVerdict::Active,
            summary: join_summary_parts(&[&bg_tag, &step_tag, detail]),
        };
    }
    let model_scan = if digest.last_model_full.is_empty() {
        digest.last_model.as_str()
    } else {
        digest.last_model_full.as_str()
    };
    if chat.has_queued_lease
        || chat.bucket == "auto_queued"
        || (chat.mode != "exempt" && WAITING_PHONE_RE.is_match(model_scan))
    {
        return AuditResult {
            verdict: AuditVerdict::WaitingPhone,
            summary: join_summary_parts(&["Waiting on Pixel", &step_tag, head]),
        };
    }
    if digest.pending_ask_question || digest.called_request_human || chat.bucket == "needs_human" {
        let ask = if digest.ask_question_text.is_empty() {
            head
        } else {
            digest.ask_question_text.as_str()
        };
        return AuditResult {
            verdict: AuditVerdict::NeedsInput,
            summary: join_summary_parts(&[&format!("Needs input ({age_tag})"), ask]),
        };
    }
    if SUPERSEDED_TEXT_RE.is_match(&digest.last_model) {
        return AuditResult {
            verdict: AuditVerdict::Superseded,
            summary: join_summary_parts(&[&format!("Superseded ({age_tag})"), &digest.last_model]),
        };
    }
    classify_idle_or_done(chat, digest, age_h, stale_hours, &age_tag, ancestor_fn)
}

fn format_done_result(
    chat: &ChatAuditInput,
    head: &str,
    step_tag: &str,
    all_steps_done: bool,
    landed: Option<&(String, String)>,
) -> AuditResult {
    let done_steps = if all_steps_done { step_tag } else { "" };
    let git_part = landed.map_or_else(String::new, |(repo, sha)| format!("{sha} in {repo} HEAD"));
    let fallback = if head.is_empty() {
        chat.title.as_str()
    } else {
        head
    };
    AuditResult {
        verdict: AuditVerdict::Done,
        summary: join_summary_parts(&[done_steps, &git_part, fallback]),
    }
}

fn classify_idle_or_done(
    chat: &ChatAuditInput,
    digest: &TranscriptDigest,
    age_h: f64,
    stale_hours: f64,
    age_tag: &str,
    ancestor_fn: &dyn Fn(&str, &str) -> bool,
) -> AuditResult {
    let head = digest.last_model.as_str();
    let tail = digest.last_model_tail.as_str();
    let step_tag = format_step_tag(digest);
    let all_steps_done = digest.steps_after_user
        && digest.steps_total > 0
        && digest.steps_done == digest.steps_total;
    let is_incomplete = INCOMPLETE_RE.is_match(head) || INCOMPLETE_RE.is_match(tail);
    let has_closing_ask = ASK_TAIL_RE.is_match(tail);
    let has_human_block = BLOCKED_HUMAN_RE.is_match(head) || BLOCKED_HUMAN_RE.is_match(tail);
    let has_strong_ship = STRONG_SHIPPED_RE.is_match(head) || STRONG_SHIPPED_RE.is_match(tail);
    let has_done_text =
        has_strong_ship || DONE_TEXT_RE.is_match(head) || DONE_TEXT_RE.is_match(tail);

    if age_h < stale_hours && (has_closing_ask || has_human_block) {
        let ask_line = extract_closing_ask_sentence(tail);
        let (lead, rest) = if !ask_line.is_empty() && !head.contains(&ask_line) {
            (ask_line.as_str(), head)
        } else {
            (head, "")
        };
        return AuditResult {
            verdict: AuditVerdict::NeedsInput,
            summary: join_summary_parts(&[&format!("Needs input ({age_tag})"), lead, rest]),
        };
    }

    let is_qa_done = age_h >= stale_hours
        && digest.user_turn_count <= 2
        && !digest.had_file_writes
        && digest.steps_total == 0
        && !has_closing_ask
        && !head.is_empty();
    let is_work_done = (age_h >= stale_hours && has_strong_ship)
        || (!has_closing_ask && (all_steps_done || has_done_text));
    let landed = if is_work_done || age_h >= stale_hours {
        find_ancestor_commit(digest, ancestor_fn)
    } else {
        None
    };

    if !is_incomplete && (is_work_done || is_qa_done) {
        return format_done_result(chat, head, &step_tag, all_steps_done, landed.as_ref());
    }
    if age_h >= stale_hours
        && !is_incomplete
        && let Some((repo, sha)) = landed
    {
        return AuditResult {
            verdict: AuditVerdict::Superseded,
            summary: join_summary_parts(&[
                &format!("{sha} already in {repo} HEAD ({age_tag})"),
                head,
            ]),
        };
    }
    classify_stale_or_ready(chat, digest, age_h, stale_hours, age_tag, &step_tag)
}

fn classify_stale_or_ready(
    chat: &ChatAuditInput,
    digest: &TranscriptDigest,
    age_h: f64,
    stale_hours: f64,
    age_tag: &str,
    step_tag: &str,
) -> AuditResult {
    let fallback = if !digest.last_model.is_empty() {
        digest.last_model.as_str()
    } else if !digest.last_user.is_empty() {
        digest.last_user.as_str()
    } else {
        chat.title.as_str()
    };
    if age_h >= stale_hours {
        let next_part = if digest.steps_after_user && !digest.steps_next_title.is_empty() {
            format!("next: {}", digest.steps_next_title)
        } else {
            String::new()
        };
        return AuditResult {
            verdict: AuditVerdict::Stale,
            summary: join_summary_parts(&[
                &format!("{age_tag} idle"),
                step_tag,
                &next_part,
                fallback,
            ]),
        };
    }
    let focus_tag = format_focus_tag(digest);
    AuditResult {
        verdict: AuditVerdict::Ready,
        summary: join_summary_parts(&[step_tag, &focus_tag, fallback]),
    }
}

#[must_use]
pub fn run_deterministic_audit(
    chats: &[ChatAuditInput],
    brain_dir: &Path,
    now_ms_val: i64,
    stale_hours: f64,
) -> (
    HashMap<String, AuditResult>,
    HashMap<String, TranscriptDigest>,
) {
    assert!(stale_hours > 0.0, "stale_hours must be positive");
    let mut results = HashMap::with_capacity(chats.len().min(MAX_AUDIT_CHATS));
    let mut digests = HashMap::with_capacity(chats.len().min(MAX_AUDIT_CHATS));
    for chat in chats.iter().take(MAX_AUDIT_CHATS) {
        let digest = extract_transcript_digest(&chat.conv_id, brain_dir);
        let verdict = classify_one(chat, &digest, now_ms_val, stale_hours, &git_is_ancestor);
        results.insert(chat.conv_id.clone(), verdict);
        digests.insert(chat.conv_id.clone(), digest);
    }
    (results, digests)
}

fn collect_repo_logs(digests: &HashMap<String, TranscriptDigest>) -> Vec<(String, Vec<String>)> {
    let mut repo_logs: Vec<(String, Vec<String>)> = Vec::new();
    for dig in digests.values() {
        for repo in &dig.repo_paths {
            if repo_logs.len() >= 4 {
                return repo_logs;
            }
            if !repo_logs.iter().any(|(r, _)| r == repo) {
                let entries = git_recent_log(repo, 15);
                if !entries.is_empty() {
                    repo_logs.push((repo.clone(), entries));
                }
            }
        }
    }
    repo_logs
}

fn format_prompt_chat_line(
    chat: &ChatAuditInput,
    dig: Option<&TranscriptDigest>,
    det: &str,
    now_ms_val: i64,
) -> String {
    let eff_ms = if chat.last_turn_ms > 0 {
        chat.last_turn_ms
    } else {
        chat.last_activity_ms
    };
    let age_h = if eff_ms > 0 && now_ms_val > eff_ms {
        let secs = u32::try_from((now_ms_val - eff_ms) / 1_000).unwrap_or(u32::MAX);
        f64::from(secs) / 3600.0
    } else {
        0.0
    };
    let q_flag = if chat.has_queued_lease {
        " | queued_pixel=yes"
    } else {
        ""
    };
    let steps_flag = dig
        .filter(|d| d.steps_after_user && d.steps_total > 0)
        .map_or_else(String::new, |d| {
            format!(" | steps={}/{}", d.steps_done, d.steps_total)
        });
    let focus_flag = dig
        .filter(|d| d.focus_after_user && !d.last_focus.is_empty())
        .map_or_else(String::new, |d| format!(" | focus={:?}", d.last_focus));
    let u_snip = dig.map_or("", |d| d.last_user.as_str());
    let m_snip = dig.map_or("", |d| d.last_model.as_str());
    format!(
        "- id={} | title={:?} | mode={}{q_flag}{steps_flag}{focus_flag} | age_h={age_h:.1} | det={det} | user={u_snip:?} | model={m_snip:?}",
        chat.conv_id, chat.title, chat.mode
    )
}

#[must_use]
pub fn build_deep_audit_prompt(
    chats: &[ChatAuditInput],
    digests: &HashMap<String, TranscriptDigest>,
    det_results: &HashMap<String, AuditResult>,
    now_ms_val: i64,
    stale_hours: f64,
) -> String {
    let repo_logs = collect_repo_logs(digests);
    let mut lines: Vec<String> = vec![
        "You are auditing Antigravity chats for Session Control.".to_owned(),
        "HARD CONSTRAINT: DO NOT call ANY tools (no run_command, no read_file, no search, \
         no MCP tools, no skills, no subagents). Everything you need is already embedded below. \
         Respond immediately in ONE single turn with STRICT JSON ONLY."
            .to_owned(),
        format!("Stale threshold: {stale_hours}h. Classify EVERY listed conv_id into one verdict:"),
        "active | waiting_phone | needs_input | ready | superseded | done | stale.".to_owned(),
        "CRITICAL: Use 'waiting_phone' (NEVER 'done' or 'ready') if queued_pixel=yes, \
         or if Mac-only/non-phone work finished while waiting for the Pixel/phone."
            .to_owned(),
        "Return STRICT JSON ONLY with no markdown prose outside JSON:".to_owned(),
        r#"{"verdicts":[{"conv_id":"<id>","verdict":"<v>","summary":"<=180 chars with evidence"}]}"#
            .to_owned(),
        String::new(),
    ];
    if !repo_logs.is_empty() {
        lines.push("RECENT GIT HEAD COMMITS:".to_owned());
        for (repo, entries) in &repo_logs {
            let name = Path::new(repo)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(repo);
            lines.push(format!("Repo {name}:"));
            for e in entries.iter().take(15) {
                lines.push(format!("  {e}"));
            }
        }
        lines.push(String::new());
    }
    lines.push("CHATS:".to_owned());
    let mut byte_len: usize = lines.iter().map(|s| s.len().saturating_add(1)).sum();
    for chat in chats.iter().take(MAX_AUDIT_CHATS) {
        let det = det_results
            .get(&chat.conv_id)
            .map_or("stale", |r| r.verdict.as_str());
        let entry = format_prompt_chat_line(chat, digests.get(&chat.conv_id), det, now_ms_val);
        if byte_len.saturating_add(entry.len()).saturating_add(1) > MAX_PROMPT_BYTES {
            break;
        }
        byte_len = byte_len.saturating_add(entry.len()).saturating_add(1);
        lines.push(entry);
    }
    lines.join("\n")
}

#[must_use]
pub fn parse_deep_audit_response(
    raw_text: &str,
    valid_ids: &std::collections::HashSet<String>,
) -> HashMap<String, AuditResult> {
    let trimmed = raw_text.trim();
    let json_slice = if let Some(cap) = FENCED_JSON_RE.captures(trimmed)
        && let Some(m) = cap.get(1)
    {
        m.as_str().trim()
    } else if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && end > start
    {
        trimmed.get(start..=end).unwrap_or("")
    } else {
        trimmed
    };
    let Ok(decoded) = serde_json::from_str::<Value>(json_slice) else {
        return HashMap::new();
    };
    let Some(items) = decoded.get("verdicts").and_then(Value::as_array) else {
        return HashMap::new();
    };
    let mut parsed = HashMap::new();
    for item in items.iter().take(MAX_AUDIT_CHATS) {
        let cid = item
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let verdict_raw = item.get("verdict").and_then(Value::as_str).unwrap_or("");
        let summary_raw = item.get("summary").and_then(Value::as_str).unwrap_or("");
        if let Some(verdict) = AuditVerdict::parse_opt(verdict_raw)
            && verdict != AuditVerdict::Empty
            && valid_ids.contains(cid)
        {
            parsed.insert(
                cid.to_owned(),
                AuditResult {
                    verdict,
                    summary: clean_snippet(summary_raw, AUDIT_SUMMARY_MAX_CHARS),
                },
            );
        }
    }
    parsed
}

fn read_final_planner_text(conv_id: &str, brain_dir: &Path) -> String {
    let logs = brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs");
    let compact = logs.join("transcript.jsonl");
    let full = logs.join("transcript_full.jsonl");
    let mut last_text = String::new();
    let mut last_idx: i64 = -1;
    let mut truncated = false;
    for line in read_tail_lines(&compact, 65_536) {
        let Ok(obj) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
            && let Some(txt) = obj.get("content").and_then(Value::as_str)
            && !txt.trim().is_empty()
        {
            txt.trim().clone_into(&mut last_text);
            last_idx = obj.get("step_index").and_then(Value::as_i64).unwrap_or(-1);
            truncated = obj
                .get("truncated_fields")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("content")));
        }
    }
    if truncated && last_idx >= 0 && full.is_file() {
        for line in read_tail_lines(&full, FULL_TRANSCRIPT_TAIL_BYTES) {
            let Ok(obj) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if obj.get("step_index").and_then(Value::as_i64) == Some(last_idx)
                && let Some(txt) = obj.get("content").and_then(Value::as_str)
                && !txt.trim().is_empty()
            {
                return txt.trim().to_owned();
            }
        }
    }
    last_text
}

fn transcript_step_count(conv_id: &str, brain_dir: &Path) -> usize {
    let path = brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let reader = BufReader::new(file);
    reader.lines().take(200).count()
}

struct ScratchCleanup<'a> {
    backend: &'a dyn ConversationBackend,
    scratch_id: String,
}

impl Drop for ScratchCleanup<'_> {
    fn drop(&mut self) {
        drop(self.backend.delete_conversation(&self.scratch_id, 5_000));
    }
}

pub struct DeepAuditRequest<'a> {
    pub chats: &'a [ChatAuditInput],
    pub digests: &'a HashMap<String, TranscriptDigest>,
    pub det_results: &'a HashMap<String, AuditResult>,
    pub now_ms_val: i64,
    pub stale_hours: f64,
    pub timeout_s: u64,
}

pub fn run_deep_flash_audit(
    backend: &dyn ConversationBackend,
    req: &DeepAuditRequest<'_>,
    on_created: &dyn Fn(&str),
    on_progress: &dyn Fn(&str, usize),
) -> CtlResult<HashMap<String, AuditResult>> {
    assert!(req.timeout_s > 0, "timeout_s must be positive");
    if req.chats.is_empty() {
        return Ok(HashMap::new());
    }
    on_progress("building_prompt", 0);
    let prompt = build_deep_audit_prompt(
        req.chats,
        req.digests,
        req.det_results,
        req.now_ms_val,
        req.stale_hours,
    );
    on_progress("creating_chat", 0);
    let tags = vec!["session-ctl-audit".to_owned()];
    let scratch_id =
        backend.create_conversation(DEEP_AUDIT_TITLE, &prompt, "flash", &tags, 10_000)?;
    on_created(&scratch_id);
    let _cleanup = ScratchCleanup {
        backend,
        scratch_id: scratch_id.clone(),
    };

    let deadline = Instant::now() + Duration::from_secs(req.timeout_s);
    let max_polls = req.timeout_s.saturating_add(15);
    let mut raw_reply = String::new();
    let mut steps = 0;
    for _ in 0..max_polls {
        if Instant::now() >= deadline {
            break;
        }
        let summary = backend.get_conversation(&scratch_id, 2_000).ok().flatten();
        steps = transcript_step_count(&scratch_id, backend.brain_dir());
        on_progress("waiting_flash", steps);
        raw_reply = read_final_planner_text(&scratch_id, backend.brain_dir());
        let is_idle = summary
            .as_ref()
            .is_none_or(|s| s.run_state == "RUN_STATE_IDLE");
        if !raw_reply.is_empty() && is_idle {
            break;
        }
        thread::sleep(Duration::from_millis(DEEP_AUDIT_POLL_INTERVAL_MS));
    }
    if raw_reply.is_empty() {
        return Err(CtlError::Adapter(format!(
            "disposable flash audit timed out after {}s",
            req.timeout_s
        )));
    }
    on_progress("parsing", steps);
    let valid_ids: std::collections::HashSet<String> = req
        .chats
        .iter()
        .take(MAX_AUDIT_CHATS)
        .map(|c| c.conv_id.clone())
        .collect();
    let parsed = parse_deep_audit_response(&raw_reply, &valid_ids);
    if parsed.is_empty() {
        return Err(CtlError::Adapter(
            "disposable flash audit returned unparseable JSON verdicts".to_owned(),
        ));
    }
    Ok(parsed)
}
