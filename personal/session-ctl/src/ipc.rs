//! Local `AF_UNIX` 1-line JSON-RPC transport and 256-bit admin bearer token helpers.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rand::RngCore;
use serde_json::{Map, Value, json};

use crate::model::{
    CLIENT_READ_TIMEOUT_MS, CtlError, CtlResult, PROTOCOL_VERSION, SOCKET_MAX_BYTES,
};

const MAX_CONSECUTIVE_ACCEPT_ERRORS: u32 = 32;
const CHUNK_READ_BYTES: usize = 8_192;

#[must_use]
pub fn random_hex_bytes(byte_len: usize) -> String {
    assert!(byte_len > 0 && byte_len <= 64, "byte_len out of bounds");
    let mut buf = vec![0_u8; byte_len];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[must_use]
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn write_admin_token(state_dir: &Path) -> CtlResult<String> {
    assert!(
        state_dir.is_dir(),
        "state_dir missing: {}",
        state_dir.display()
    );
    let token = random_hex_bytes(32);
    let token_path = state_dir.join("admin.token");
    let tmp_path = state_dir.join(format!("admin.token.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, &token_path)?;
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))?;
    Ok(token)
}

#[must_use]
pub fn read_admin_token(state_dir: &Path) -> Option<String> {
    let token_path = state_dir.join("admin.token");
    let raw = fs::read_to_string(token_path).ok()?;
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

pub fn recv_line(stream: &mut UnixStream, max_bytes: usize) -> CtlResult<Vec<u8>> {
    assert!(max_bytes > 0, "max_bytes must be positive");
    let mut out = Vec::with_capacity(4_096.min(max_bytes));
    let mut chunk = [0_u8; CHUNK_READ_BYTES];
    let mut iterations: usize = 0;
    let max_iterations = max_bytes.div_ceil(CHUNK_READ_BYTES).saturating_add(4);
    while out.len() <= max_bytes {
        iterations = iterations.saturating_add(1);
        assert!(iterations <= max_iterations, "recv_line exceeded read cap");
        let remaining = max_bytes.saturating_sub(out.len()).saturating_add(1);
        let to_read = remaining.min(CHUNK_READ_BYTES);
        let Some(slice) = chunk.get_mut(..to_read) else {
            break;
        };
        let n = stream.read(slice)?;
        if n == 0 {
            break;
        }
        let Some(received) = slice.get(..n) else {
            break;
        };
        if let Some(nl_pos) = received.iter().position(|&b| b == b'\n') {
            if let Some(prefix) = received.get(..nl_pos) {
                out.extend_from_slice(prefix);
            }
            break;
        }
        out.extend_from_slice(received);
        if out.len() > max_bytes {
            return Err(CtlError::Validation(format!(
                "IPC payload exceeded {max_bytes} bytes"
            )));
        }
    }
    Ok(out)
}

pub fn ipc_call(
    sock_path: &Path,
    method: &str,
    params: Value,
    timeout_ms: u64,
    token: Option<&str>,
) -> CtlResult<Map<String, Value>> {
    assert!(!method.is_empty(), "IPC method must be non-empty");
    assert!(timeout_ms > 0, "timeout_ms must be positive");

    let req_id = random_hex_bytes(8);
    let mut env = Map::new();
    env.insert("protocol_version".to_owned(), json!(PROTOCOL_VERSION));
    env.insert("id".to_owned(), json!(req_id));
    env.insert("method".to_owned(), json!(method));
    env.insert("params".to_owned(), params);
    if let Some(tok) = token {
        env.insert("token".to_owned(), json!(tok));
    }
    let mut wire = serde_json::to_vec(&Value::Object(env))?;
    wire.push(b'\n');
    if wire.len() > SOCKET_MAX_BYTES {
        return Err(CtlError::Validation(format!(
            "request exceeds {SOCKET_MAX_BYTES} bytes ({})",
            wire.len()
        )));
    }

    let timeout = Duration::from_millis(timeout_ms);
    let mut stream = UnixStream::connect(sock_path).map_err(|err| {
        CtlError::IpcUnavailable(format!(
            "daemon socket unavailable ({}): {err}",
            sock_path.display()
        ))
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream
        .write_all(&wire)
        .map_err(|err| CtlError::IpcUnavailable(format!("IPC write failed: {err}")))?;
    let raw = recv_line(&mut stream, SOCKET_MAX_BYTES)
        .map_err(|err| CtlError::IpcUnavailable(format!("IPC read failed: {err}")))?;
    if raw.is_empty() {
        return Err(CtlError::IpcUnavailable(
            "daemon closed socket with empty response".to_owned(),
        ));
    }
    let decoded: Value = serde_json::from_slice(&raw)
        .map_err(|err| CtlError::IpcUnavailable(format!("invalid daemon JSON response: {err}")))?;
    let Some(resp) = decoded.as_object() else {
        return Err(CtlError::IpcUnavailable(
            "daemon response was not a JSON object".to_owned(),
        ));
    };
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(resp
            .get("result")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default());
    }
    if let Some(err_obj) = resp.get("error").and_then(Value::as_object) {
        let code = err_obj
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("INTERNAL")
            .to_owned();
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_owned();
        return Err(CtlError::IpcRpc { code, message });
    }
    Err(CtlError::IpcRpc {
        code: "INTERNAL".to_owned(),
        message: "malformed error response".to_owned(),
    })
}

pub type RpcHandler = Arc<dyn Fn(&Map<String, Value>) -> Value + Send + Sync>;

pub struct IpcServer {
    sock_path: PathBuf,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl IpcServer {
    pub fn start(sock_path: PathBuf, handler: RpcHandler) -> CtlResult<Self> {
        if sock_path.exists() || sock_path.symlink_metadata().is_ok() {
            drop(fs::remove_file(&sock_path));
        }
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop_flag);
        let handle = thread::Builder::new()
            .name("session-ctl-ipc".to_owned())
            .spawn(move || serve_loop(&listener, &thread_stop, &handler))?;

        Ok(Self {
            sock_path,
            stop_flag,
            handle: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        // Unblock blocking accept() cleanly with a dummy local connect.
        drop(UnixStream::connect(&self.sock_path));
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
        if self.sock_path.exists() {
            drop(fs::remove_file(&self.sock_path));
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve_loop(listener: &UnixListener, stop_flag: &AtomicBool, handler: &RpcHandler) {
    let mut consecutive_errors: u32 = 0;
    while !stop_flag.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                consecutive_errors = 0;
                handle_connection(&mut stream, handler);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn handle_connection(stream: &mut UnixStream, handler: &RpcHandler) {
    let timeout = Duration::from_millis(CLIENT_READ_TIMEOUT_MS);
    drop(stream.set_nonblocking(false));
    drop(stream.set_read_timeout(Some(timeout)));
    drop(stream.set_write_timeout(Some(timeout)));

    let raw = match recv_line(stream, SOCKET_MAX_BYTES) {
        Ok(buf) if !buf.is_empty() => buf,
        Ok(_) => return,
        Err(err) => {
            send_error(stream, "", "INVALID_PARAMS", &err.to_string());
            return;
        }
    };
    let decoded: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(err) => {
            send_error(stream, "", "INVALID_PARAMS", &err.to_string());
            return;
        }
    };
    let Some(req) = decoded.as_object() else {
        send_error(
            stream,
            "",
            "INVALID_PARAMS",
            "request must be a JSON object",
        );
        return;
    };
    let req_id = req.get("id").and_then(Value::as_str).unwrap_or("");
    let ver_ok = req
        .get("protocol_version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        == Some(PROTOCOL_VERSION);
    if !ver_ok {
        send_error(
            stream,
            req_id,
            "PROTOCOL_MISMATCH",
            &format!("expected protocol_version={PROTOCOL_VERSION}"),
        );
        return;
    }

    let mut resp = handler(req);
    if let Some(obj) = resp.as_object_mut() {
        obj.entry("protocol_version".to_owned())
            .or_insert_with(|| json!(PROTOCOL_VERSION));
        obj.entry("id".to_owned()).or_insert_with(|| json!(req_id));
    }
    let Ok(mut wire) = serde_json::to_vec(&resp) else {
        send_error(stream, req_id, "INTERNAL", "failed to serialize response");
        return;
    };
    wire.push(b'\n');
    if wire.len() > SOCKET_MAX_BYTES {
        send_error(stream, req_id, "INTERNAL", "response exceeded 256 KiB cap");
        return;
    }
    drop(stream.write_all(&wire));
}

fn send_error(stream: &mut UnixStream, req_id: &str, code: &str, message: &str) {
    let payload = json!({
        "protocol_version": PROTOCOL_VERSION,
        "id": req_id,
        "ok": false,
        "error": { "code": code, "message": message }
    });
    if let Ok(mut wire) = serde_json::to_vec(&payload) {
        wire.push(b'\n');
        drop(stream.write_all(&wire));
    }
}
