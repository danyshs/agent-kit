//! flock-synchronized pixel.meta.json reader/writer for fail-closed fallback checks.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::model::CtlResult;

pub const ANDROID_PIXEL_SUBCOMMANDS: &[&str] = &[
    "device", "input", "install", "layout", "profiler", "run", "screen",
];
const MAX_ANDROID_PREFIX_ARGS: usize = 16;

#[must_use]
pub fn android_uses_pixel(args: &[String]) -> bool {
    let mut idx = 0;
    let limit = args.len().min(MAX_ANDROID_PREFIX_ARGS);
    while idx < limit {
        let Some(tok) = args.get(idx) else {
            break;
        };
        if tok == "--sdk" {
            idx = idx.saturating_add(2);
            continue;
        }
        if tok.starts_with('-') {
            idx = idx.saturating_add(1);
            continue;
        }
        let lowered = tok.to_ascii_lowercase();
        return ANDROID_PIXEL_SUBCOMMANDS.contains(&lowered.as_str());
    }
    // Fail closed if prefix flags exceed scan bound.
    idx < args.len()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelMeta {
    pub holder_root_conv_id: Option<String>,
    pub holder_conv_ids: Vec<String>,
    pub state: String,
    pub paused_by_user: bool,
    pub pixel_serial: Option<String>,
    pub tracked_pids: Vec<u32>,
    pub expires_at_ms: i64,
    pub updated_at_ms: i64,
}

impl PixelMeta {
    #[must_use]
    pub fn allows_conv(&self, conv_id: &str, now_ms_val: i64) -> (bool, String) {
        if self.paused_by_user {
            return (
                false,
                "Pixel phone work is paused by user (USER_PAUSED).".to_owned(),
            );
        }
        if self.state == "free" {
            return (true, String::new());
        }
        if self.state == "held" || self.state == "reserved" {
            if self.expires_at_ms > 0 && now_ms_val > self.expires_at_ms {
                return (
                    false,
                    "Pixel lease metadata expired while daemon was offline.".to_owned(),
                );
            }
            let matches_holder = !conv_id.is_empty()
                && (self.holder_root_conv_id.as_deref() == Some(conv_id)
                    || self.holder_conv_ids.iter().any(|id| id == conv_id));
            if matches_holder {
                return (true, String::new());
            }
            let holder = self.holder_root_conv_id.as_deref().unwrap_or("unknown");
            return (
                false,
                format!(
                    "Pixel is currently {} by another conversation ({holder}).",
                    self.state
                ),
            );
        }
        (false, format!("Pixel unavailable (state={}).", self.state))
    }
}

pub fn write_pixel_meta(state_dir: &Path, meta: &PixelMeta) -> CtlResult<()> {
    fs::create_dir_all(state_dir)?;
    let lock_path = state_dir.join("pixel.lock");
    let meta_path = state_dir.join("pixel.meta.json");
    let tmp_path = state_dir.join(format!("pixel.meta.{}.tmp", std::process::id()));

    let mut encoded = serde_json::to_string(meta)?;
    encoded.push('\n');

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    lock_file.lock_exclusive()?;

    let write_res = (|| -> CtlResult<()> {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        tmp_file.write_all(encoded.as_bytes())?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        fs::rename(&tmp_path, &meta_path)?;
        fs::set_permissions(&meta_path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();

    drop(lock_file.unlock());
    write_res
}

#[must_use]
pub fn read_pixel_meta(state_dir: &Path) -> Option<PixelMeta> {
    let lock_path = state_dir.join("pixel.lock");
    let meta_path = state_dir.join("pixel.meta.json");
    if !meta_path.is_file() {
        return None;
    }
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .ok()?;
    if lock_file.lock_shared().is_err() {
        return None;
    }
    let raw = fs::read_to_string(&meta_path).ok();
    drop(lock_file.unlock());
    let text = raw?;
    serde_json::from_str::<PixelMeta>(&text).ok()
}
