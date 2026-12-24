//! Antigravity `ConversationService` HTTP/1.1 loopback client and agentapi wakeup adapter.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use chrono::DateTime;
use serde_json::{Value, json};

use crate::model::{CtlError, CtlResult, default_brain_dir, home_dir, truncate_chars};

pub const DEFAULT_LS_TIMEOUT_MS: u64 = 2_000;
pub const GET_CONV_FAST_TIMEOUT_MS: u64 = 100;
pub const AGENTAPI_TIMEOUT_MS: u64 = 15_000;
const MAX_LIST_PAGES: usize = 10;
const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHUNK_ITERATIONS: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub conv_id: String,
    pub root_conv_id: String,
    pub title: String,
    pub project_id: String,
    pub archived: bool,
    pub run_state: String,
    pub update_time: String,
}

#[must_use]
pub fn parse_rfc3339_ms(ts: &str) -> i64 {
    let cleaned = ts.trim();
    if cleaned.is_empty() {
        return 0;
    }
    match DateTime::parse_from_rfc3339(cleaned) {
        Ok(dt) => dt.timestamp_millis().max(0),
        Err(_) => 0,
    }
}

pub trait ConversationBackend: Send + Sync {
    fn brain_dir(&self) -> &Path;
    fn list_conversations(&self, page_size: u32) -> CtlResult<Vec<ConversationSummary>>;
    fn count_running_children(&self, _parent_conv_id: &str, _timeout_ms: u64) -> usize {
        0
    }
    fn get_conversation(
        &self,
        conv_id: &str,
        timeout_ms: u64,
    ) -> CtlResult<Option<ConversationSummary>>;
    fn create_conversation(
        &self,
        title: &str,
        prompt_text: &str,
        model: &str,
        tags: &[String],
        timeout_ms: u64,
    ) -> CtlResult<String>;
    fn delete_conversation(&self, conv_id: &str, timeout_ms: u64) -> CtlResult<()>;
    fn wake_chat_system(&self, conv_id: &str, title: &str, body: &str) -> CtlResult<()>;
    fn transcript_line_count(&self, conv_id: &str) -> usize;
    fn last_user_input_ms(&self, conv_id: &str) -> i64;
}

pub struct LiveAdapter {
    ls_addr: String,
    csrf_token: String,
    agentapi_exe: String,
    brain_dir: PathBuf,
}

impl LiveAdapter {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            ls_addr: std::env::var("ANTIGRAVITY_LS_ADDRESS").unwrap_or_default(),
            csrf_token: std::env::var("ANTIGRAVITY_CSRF_TOKEN").unwrap_or_default(),
            agentapi_exe: std::env::var("ANTIGRAVITY_AGENTAPI_EXE").unwrap_or_default(),
            brain_dir: default_brain_dir(),
        }
    }

    #[must_use]
    pub fn agentapi_argv(&self) -> Option<Vec<String>> {
        if !self.agentapi_exe.is_empty() {
            let path = Path::new(&self.agentapi_exe);
            let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if base == "language_server" || base.starts_with("language_server_") {
                return Some(vec![self.agentapi_exe.clone(), "agentapi".to_owned()]);
            }
            return Some(vec![self.agentapi_exe.clone()]);
        }
        let default_wrapper = home_dir()
            .join(".gemini")
            .join("antigravity")
            .join("bin")
            .join("agentapi");
        if default_wrapper.is_file() {
            return Some(vec![default_wrapper.to_string_lossy().into_owned()]);
        }
        if let Ok(path_env) = std::env::var("PATH") {
            for dir in path_env.split(':').take(64) {
                let cand = Path::new(dir).join("agentapi");
                if cand.is_file() {
                    return Some(vec![cand.to_string_lossy().into_owned()]);
                }
            }
        }
        None
    }
}

fn parse_conversation(raw: &Value) -> Option<ConversationSummary> {
    let obj = raw.as_object()?;
    let conv_id = obj.get("id").and_then(Value::as_str)?.trim().to_owned();
    if conv_id.is_empty() {
        return None;
    }
    let meta = obj.get("metadata").and_then(Value::as_object);
    let ann = obj.get("annotations").and_then(Value::as_object);
    let state = obj.get("state").and_then(Value::as_object);

    let root_id = meta
        .and_then(|m| m.get("rootConversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| conv_id.clone(), ToOwned::to_owned);
    let title_raw = ann
        .and_then(|a| a.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            state
                .and_then(|s| s.get("summary"))
                .and_then(Value::as_str)
                .map(str::trim)
        })
        .unwrap_or("");
    let project_id = meta
        .and_then(|m| m.get("projectId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let archived = ann
        .and_then(|a| a.get("archived"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let run_state = state
        .and_then(|s| s.get("runState"))
        .and_then(Value::as_str)
        .unwrap_or("RUN_STATE_IDLE")
        .trim()
        .to_owned();
    let update_time = state
        .and_then(|s| s.get("updateTime"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();

    Some(ConversationSummary {
        conv_id,
        root_conv_id: root_id,
        title: truncate_chars(title_raw, 160),
        project_id,
        archived,
        run_state,
        update_time,
    })
}

fn decode_chunked_body(raw: &[u8]) -> CtlResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut cursor = 0;
    let mut chunks_seen: usize = 0;
    while cursor < raw.len() {
        chunks_seen = chunks_seen.saturating_add(1);
        if chunks_seen > MAX_CHUNK_ITERATIONS {
            return Err(CtlError::Adapter(
                "chunked response exceeded chunk limit".to_owned(),
            ));
        }
        let Some(slice) = raw.get(cursor..) else {
            break;
        };
        let Some(crlf) = slice.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(slice.get(..crlf).unwrap_or_default())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(chunk_len) = usize::from_str_radix(size_str, 16) else {
            return Err(CtlError::Adapter(format!(
                "bad HTTP chunk size: {size_str:?}"
            )));
        };
        cursor = cursor.saturating_add(crlf).saturating_add(2);
        if chunk_len == 0 {
            break;
        }
        let end = cursor.saturating_add(chunk_len);
        let Some(data) = raw.get(cursor..end) else {
            return Err(CtlError::Adapter("truncated HTTP chunk".to_owned()));
        };
        if out.len().saturating_add(data.len()) > MAX_HTTP_RESPONSE_BYTES {
            return Err(CtlError::Adapter("HTTP response exceeded 2 MiB".to_owned()));
        }
        out.extend_from_slice(data);
        cursor = end.saturating_add(2);
    }
    Ok(out)
}

fn post_connect_json(
    ls_addr: &str,
    csrf_token: &str,
    method: &str,
    body: &Value,
    timeout_ms: u64,
) -> CtlResult<(u16, Value)> {
    assert!(!ls_addr.is_empty(), "ls_addr must be non-empty");
    assert!(timeout_ms > 0, "timeout_ms must be positive");

    let payload = serde_json::to_vec(body)?;
    let timeout = Duration::from_millis(timeout_ms);
    let mut stream = TcpStream::connect(ls_addr)
        .map_err(|err| CtlError::Adapter(format!("ConversationService/{method} connect: {err}")))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let req_head = format!(
        "POST /product.v1.ConversationService/{method} HTTP/1.1\r\n\
         Host: {ls_addr}\r\n\
         Content-Type: application/json\r\n\
         Connect-Protocol-Version: 1\r\n\
         x-antigravity-csrf-token: {csrf_token}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        payload.len()
    );
    stream
        .write_all(req_head.as_bytes())
        .and_then(|()| stream.write_all(&payload))
        .map_err(|err| CtlError::Adapter(format!("ConversationService/{method} write: {err}")))?;

    let mut raw = Vec::with_capacity(4_096);
    let max_u64 = u64::try_from(MAX_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX);
    stream
        .take(max_u64)
        .read_to_end(&mut raw)
        .map_err(|err| CtlError::Adapter(format!("ConversationService/{method} read: {err}")))?;

    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(CtlError::Adapter(format!(
            "ConversationService/{method}: malformed HTTP response"
        )));
    };
    let head_str = std::str::from_utf8(raw.get(..split).unwrap_or_default()).unwrap_or("");
    let status: u16 = head_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(500);
    let body_slice = raw.get(split.saturating_add(4)..).unwrap_or_default();
    let is_chunked = head_str.lines().any(|line| {
        line.to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
    });
    let body_bytes = if is_chunked {
        decode_chunked_body(body_slice)?
    } else {
        body_slice.to_vec()
    };
    if status == 404 {
        return Ok((404, Value::Null));
    }
    if !(200..300).contains(&status) {
        return Err(CtlError::Adapter(format!(
            "ConversationService/{method} returned HTTP {status}"
        )));
    }
    let decoded: Value = serde_json::from_slice(&body_bytes)
        .map_err(|err| CtlError::Adapter(format!("invalid ConversationService JSON: {err}")))?;
    Ok((status, decoded))
}

pub fn run_command_bounded(
    program: &str,
    args: &[String],
    timeout_ms: u64,
) -> CtlResult<(i32, String, String)> {
    assert!(!program.is_empty(), "program must be non-empty");
    assert!(timeout_ms > 0, "timeout_ms must be positive");
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            drop(pipe.take(1_048_576).read_to_end(&mut buf));
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            drop(pipe.take(262_144).read_to_end(&mut buf));
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut polls: u32 = 0;
    let max_polls = u32::try_from(timeout_ms / 10)
        .unwrap_or(6_000)
        .saturating_add(50);
    let exit_code = loop {
        polls = polls.saturating_add(1);
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(1);
        }
        if Instant::now() >= deadline || polls >= max_polls {
            drop(child.kill());
            drop(child.wait());
            break 124;
        }
        thread::sleep(Duration::from_millis(10));
    };

    let stdout_text = out_handle.join().unwrap_or_default();
    let stderr_text = err_handle.join().unwrap_or_default();
    Ok((exit_code, stdout_text, stderr_text))
}

impl ConversationBackend for LiveAdapter {
    fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    fn list_conversations(&self, page_size: u32) -> CtlResult<Vec<ConversationSummary>> {
        if self.ls_addr.is_empty() {
            return Ok(Vec::new());
        }
        let bounded = page_size.clamp(1, 100);
        let mut results = Vec::new();
        let mut page_token = String::new();
        for _ in 0..MAX_LIST_PAGES {
            let mut body = json!({ "pageSize": bounded, "includeArchived": false });
            if !page_token.is_empty()
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("pageToken".to_owned(), json!(page_token));
            }
            let (_, data) = post_connect_json(
                &self.ls_addr,
                &self.csrf_token,
                "ListConversations",
                &body,
                DEFAULT_LS_TIMEOUT_MS,
            )?;
            if let Some(arr) = data.get("conversations").and_then(Value::as_array) {
                for item in arr {
                    if let Some(parsed) = parse_conversation(item) {
                        results.push(parsed);
                    }
                }
            }
            let next = data
                .get("nextPageToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if next.is_empty() {
                break;
            }
            next.clone_into(&mut page_token);
        }
        Ok(results)
    }

    fn count_running_children(&self, parent_conv_id: &str, timeout_ms: u64) -> usize {
        if self.ls_addr.is_empty() || parent_conv_id.is_empty() {
            return 0;
        }
        let body = json!({
            "parentConversationId": parent_conv_id,
            "pageSize": 20,
            "includeArchived": false
        });
        let Ok((_, data)) = post_connect_json(
            &self.ls_addr,
            &self.csrf_token,
            "ListConversations",
            &body,
            timeout_ms,
        ) else {
            return 0;
        };
        data.get("conversations")
            .and_then(Value::as_array)
            .map_or(0, |arr| {
                arr.iter()
                    .filter_map(parse_conversation)
                    .filter(|c| c.run_state == "RUN_STATE_RUNNING")
                    .count()
            })
    }

    fn get_conversation(
        &self,
        conv_id: &str,
        timeout_ms: u64,
    ) -> CtlResult<Option<ConversationSummary>> {
        if self.ls_addr.is_empty() || conv_id.is_empty() {
            return Ok(None);
        }
        let (status, data) = post_connect_json(
            &self.ls_addr,
            &self.csrf_token,
            "GetConversation",
            &json!({ "conversationId": conv_id }),
            timeout_ms,
        )?;
        if status == 404 {
            return Ok(None);
        }
        if let Some(conv) = data.get("conversation") {
            return Ok(parse_conversation(conv));
        }
        Ok(parse_conversation(&data))
    }

    fn create_conversation(
        &self,
        title: &str,
        prompt_text: &str,
        model: &str,
        tags: &[String],
        timeout_ms: u64,
    ) -> CtlResult<String> {
        if self.ls_addr.is_empty() {
            return Err(CtlError::Adapter(
                "ANTIGRAVITY_LS_ADDRESS is unset".to_owned(),
            ));
        }
        assert!(!prompt_text.trim().is_empty(), "prompt_text required");
        let body = json!({
            "title": truncate_chars(title, 120),
            "model": model,
            "tags": tags,
            "prompt": [{ "text": prompt_text }],
        });
        let (_, data) = post_connect_json(
            &self.ls_addr,
            &self.csrf_token,
            "CreateConversation",
            &body,
            timeout_ms,
        )?;
        let cid = data
            .get("conversation")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .or_else(|| data.get("id").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        if cid.is_empty() {
            return Err(CtlError::Adapter(
                "CreateConversation returned empty conversation id".to_owned(),
            ));
        }
        Ok(cid)
    }

    fn delete_conversation(&self, conv_id: &str, timeout_ms: u64) -> CtlResult<()> {
        if self.ls_addr.is_empty() || conv_id.is_empty() {
            return Ok(());
        }
        let _ = post_connect_json(
            &self.ls_addr,
            &self.csrf_token,
            "DeleteConversation",
            &json!({ "conversationId": conv_id }),
            timeout_ms,
        )?;
        Ok(())
    }

    fn wake_chat_system(&self, conv_id: &str, title: &str, body: &str) -> CtlResult<()> {
        assert!(!conv_id.is_empty(), "conv_id required for wakeup");
        let Some(mut argv) = self.agentapi_argv() else {
            return Err(CtlError::Adapter(
                "agentapi executable not found on PATH or ANTIGRAVITY_AGENTAPI_EXE".to_owned(),
            ));
        };
        let program = argv.remove(0);
        argv.extend([
            "send-message".to_owned(),
            conv_id.to_owned(),
            "--title".to_owned(),
            title.to_owned(),
            "--".to_owned(),
            body.to_owned(),
        ]);
        let (rc, _, stderr) = run_command_bounded(&program, &argv, AGENTAPI_TIMEOUT_MS)?;
        if rc != 0 {
            return Err(CtlError::Adapter(format!(
                "agentapi send-message exited {rc}: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn transcript_line_count(&self, conv_id: &str) -> usize {
        if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
            return 0;
        }
        let path = self
            .brain_dir
            .join(conv_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(file) = File::open(path) else {
            return 0;
        };
        let reader = BufReader::new(file);
        let mut count = 0;
        for line in reader.lines().take(5) {
            if line.is_ok() {
                count += 1;
            }
        }
        count
    }

    fn last_user_input_ms(&self, conv_id: &str) -> i64 {
        if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
            return 0;
        }
        let path = self
            .brain_dir
            .join(conv_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(mut file) = File::open(path) else {
            return 0;
        };
        let max_bytes: u64 = 262_144;
        let size = file.metadata().map_or(0, |m| m.len());
        if size > max_bytes {
            drop(file.seek(SeekFrom::Start(size.saturating_sub(max_bytes))));
        }
        let mut raw = Vec::new();
        if file.take(max_bytes).read_to_end(&mut raw).is_err() {
            return 0;
        }
        let text = String::from_utf8_lossy(&raw);
        let mut latest_ms: i64 = 0;
        for line in text.lines().take(4_000) {
            if !line.contains("USER_INPUT") {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("USER_INPUT")
                && let Some(created) = obj.get("created_at").and_then(Value::as_str)
            {
                let parsed = parse_rfc3339_ms(created);
                if parsed > latest_ms {
                    latest_ms = parsed;
                }
            }
        }
        latest_ms
    }
}
