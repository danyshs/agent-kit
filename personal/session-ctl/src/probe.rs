//! Bounded ADB hardware telemetry, APK combo label resolver, and screen/package controls.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::adapter::run_command_bounded;
use crate::model::{CtlError, CtlResult, PixelSnapshot, home_dir, utc_now_iso};
use crate::schema::{is_valid_package_name, validate_hex_sha256};

pub const DEFAULT_ADB_BIN: &str = "/opt/homebrew/bin/adb";
pub const WINLATOR_DEFAULT_QUERY: &str = "winlator";
const MAX_ADB_PACKAGES: usize = 32;
const MAX_PS_LINES: usize = 512;
const MAX_GAME_EXES: usize = 16;
const MAX_APK_CANDIDATES: usize = 256;
const MAX_SIZE_HASH_CHECKS: usize = 8;

static TEMP_SKIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Temperature\{mValue=([0-9]+(?:\.[0-9]+)?),\s*mType=3\b")
        .expect("invariant: static skin temp regex compiles")
});
static TEMP_VIRTUAL_SKIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Temperature\{mValue=([0-9]+(?:\.[0-9]+)?),\s*mType=3,\s*mName=VIRTUAL-SKIN,")
        .expect("invariant: static virtual skin regex compiles")
});
static TEMP_CURRENT_SECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)Current temperatures[^\n]*:\s*(.*?)(?:\n\s*Current cooling|\z)")
        .expect("invariant: static thermal section regex compiles")
});
static BATTERY_TEMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*temperature:\s*(\d+)\s*$")
        .expect("invariant: static battery temp regex compiles")
});
static APK_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^package:(/[^\s]+base\.apk)\s*$")
        .expect("invariant: static apk path regex compiles")
});
static APK_LETTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^winlator-(?:dev2?|ba|main|ship)-([A-Z]{1,2}(?:-[A-Z0-9]{1,4})?)(?:-|\.apk$)")
        .expect("invariant: static apk letter regex compiles")
});
static FACTS_APK_SHA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"APK\s+([A-Z]{1,2}(?:-[A-Z0-9]{1,4})?)[^|\n]{0,80}?sha\s+`?([0-9a-f]{8,64})")
        .expect("invariant: static facts sha regex compiles")
});
static WIN_CURRENT_FOCUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"mCurrentFocus=Window\{[^\n]*?\su0\s+([a-zA-Z0-9_.]+)/([a-zA-Z0-9_.$]+)")
        .expect("invariant: static focus regex compiles")
});
static WIN_FOCUSED_APP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"mFocusedApp=ActivityRecord\{[^\n]*?\su0\s+([a-zA-Z0-9_.]+)/([a-zA-Z0-9_.$]+)")
        .expect("invariant: static focused app regex compiles")
});
static WIN_TOP_OPAQUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"mTopFullscreenOpaqueWindowState=Window\{[^\n]*?\su0\s+([a-zA-Z0-9_.]+)/([a-zA-Z0-9_.$]+)",
    )
    .expect("invariant: static opaque regex compiles")
});
static EXE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[\s/\\])([A-Za-z0-9._-]{2,64}\.exe)(?:$|[\s"'])"#)
        .expect("invariant: static exe regex compiles")
});
static EXE_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:[-_](?:win64|win32|shipping|x64|x86|64|32|dx11|dx12|vk|vulkan))+$")
        .expect("invariant: static exe suffix regex compiles")
});

type DeviceApkEntry = (String, String, String, Option<u64>);
type DeviceApkMap = HashMap<(String, String), DeviceApkEntry>;
type LocalShaMap = HashMap<(String, i64, u64), String>;
static DEVICE_APK_CACHE: LazyLock<Mutex<DeviceApkMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static LOCAL_SHA_CACHE: LazyLock<Mutex<LocalShaMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

const WINE_SYSTEM_EXES: &[&str] = &[
    "explorer.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "conhost.exe",
    "tabtip.exe",
    "start.exe",
    "cmd.exe",
    "wineboot.exe",
    "winemenubuilder.exe",
    "winhandler.exe",
    "wfm.exe",
    "taskmgr.exe",
    "regedit.exe",
    "rundll32.exe",
    "msiexec.exe",
    "dllhost.exe",
    "spoolsv.exe",
    "mscorsvw.exe",
    "ngentask.exe",
    "dxdiag.exe",
    "control.exe",
    "notepad.exe",
    "winhlp32.exe",
    "wscript.exe",
    "cscript.exe",
    "powershell.exe",
    "werfault.exe",
    "crashhandler.exe",
    "crashpad_handler.exe",
    "winaddons.exe",
    "winecfg.exe",
    "uninstaller.exe",
    "iexplore.exe",
    "hh.exe",
    "vcredist_x64.exe",
    "vcredist_x86.exe",
    "dxsetup.exe",
    "unitycrashhandler32.exe",
    "unitycrashhandler64.exe",
    "ue4prereqsetup_x64.exe",
    "easyanticheat.exe",
    "battleye.exe",
];

const STEAM_HELPER_EXES: &[&str] = &[
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "steamerrorreporter.exe",
    "gameoverlayui.exe",
    "gameoverlayui64.exe",
    "x86launcher.exe",
    "x64launcher.exe",
    "streaming_client.exe",
    "gldriverquery.exe",
    "gldriverquery64.exe",
    "vulkandriverquery.exe",
    "vulkandriverquery64.exe",
    "fossilize_replay.exe",
    "write_mini_dump.exe",
    "steamcmd.exe",
];

pub trait DeviceProber: Send + Sync {
    fn probe_pixel(&self, configured_serial: Option<&str>) -> CtlResult<PixelSnapshot>;
    fn probe_apk_meta(
        &self,
        serial: &str,
        preferred_pkg: Option<&str>,
    ) -> (String, Option<String>, Option<u64>);
    fn resolve_apk_label(
        &self,
        sha256: Option<&str>,
        size_bytes: Option<u64>,
        package_name: &str,
        explicit_labels: &HashMap<String, String>,
    ) -> (String, String);
    fn stop_winlator(&self, serial: &str, prefix: &str) -> Vec<String>;
    fn get_brightness(&self, serial: &str) -> Option<(i64, i64)>;
    fn set_brightness(&self, serial: &str, mode: i64, level: i64) -> bool;
    fn go_home(&self, serial: &str) -> bool;
}

pub struct LiveProber {
    adb_bin: String,
}

impl LiveProber {
    #[must_use]
    pub fn new(adb_bin: String) -> Self {
        Self { adb_bin }
    }
}

fn run_adb(adb_bin: &str, args: &[&str], timeout_ms: u64) -> (i32, String) {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match run_command_bounded(adb_bin, &owned, timeout_ms) {
        Ok((rc, out, _)) => (rc, out),
        Err(_) => (124, String::new()),
    }
}

fn parse_adb_devices(output: &str) -> Vec<(String, String, String)> {
    let mut devices = Vec::new();
    for raw_line in output.lines().skip(1).take(64) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else {
            continue;
        };
        let transport = if serial.contains(':') || serial.contains("_adb-tls-connect") {
            "wifi"
        } else {
            "usb"
        };
        devices.push((serial.to_owned(), state.to_owned(), transport.to_owned()));
    }
    devices
}

fn select_device(
    devices: &[(String, String, String)],
    configured_serial: Option<&str>,
) -> CtlResult<(Option<String>, String, String)> {
    if let Some(conf) = configured_serial
        && !conf.is_empty()
    {
        for (serial, state, transport) in devices {
            if serial == conf {
                return Ok((Some(serial.clone()), state.clone(), transport.clone()));
            }
        }
        return Ok((
            Some(conf.to_owned()),
            "missing".to_owned(),
            "none".to_owned(),
        ));
    }
    let online: Vec<&(String, String, String)> =
        devices.iter().filter(|d| d.1 == "device").collect();
    if online.len() > 1 {
        let serials = online
            .iter()
            .map(|d| d.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(CtlError::MultipleDevices(serials));
    }
    if let Some(sole) = online.first() {
        return Ok((Some(sole.0.clone()), sole.1.clone(), sole.2.clone()));
    }
    if let Some(first) = devices.first() {
        return Ok((Some(first.0.clone()), first.1.clone(), first.2.clone()));
    }
    Ok((None, "missing".to_owned(), "none".to_owned()))
}

#[must_use]
pub fn is_winlator_app_pkg(pkg: &str) -> bool {
    if !is_valid_package_name(pkg) {
        return false;
    }
    let low = pkg.to_ascii_lowercase();
    let has_winlator = low.split('.').any(|seg| seg == "winlator");
    let has_probe = low.split('.').any(|seg| seg == "probe");
    has_winlator && !has_probe
}

fn list_matching_packages(
    adb_bin: &str,
    serial: &str,
    prefix: &str,
    timeout_ms: u64,
) -> Vec<String> {
    let is_wild = prefix == WINLATOR_DEFAULT_QUERY;
    if !is_wild && !is_valid_package_name(prefix) {
        return Vec::new();
    }
    let (rc, out) = run_adb(
        adb_bin,
        &["-s", serial, "shell", "pm", "list", "packages", prefix],
        timeout_ms,
    );
    if rc != 0 {
        return Vec::new();
    }
    let mut pkgs = Vec::new();
    for line in out.lines().take(MAX_ADB_PACKAGES) {
        let Some(pkg) = line.trim().strip_prefix("package:") else {
            continue;
        };
        if is_wild {
            if is_winlator_app_pkg(pkg) {
                pkgs.push(pkg.to_owned());
            }
        } else if (pkg == prefix || pkg.starts_with(&format!("{prefix}.")))
            && is_valid_package_name(pkg)
        {
            pkgs.push(pkg.to_owned());
        }
    }
    pkgs
}

fn parse_unlocked(policy_out: &str) -> bool {
    if policy_out.contains("showing=true")
        || policy_out.contains("mShowingLockscreen=true")
        || policy_out.contains("isStatusBarKeyguard=true")
    {
        return false;
    }
    policy_out.contains("mAwake=true") || policy_out.contains("showing=false")
}

/// Parse live HAL `VIRTUAL-SKIN` temperature, ignoring stale `Cached temperatures:`.
#[must_use]
pub fn parse_temp_c(thermal_out: &str, battery_out: &str) -> Option<f64> {
    let cap = if let Some(sec) = TEMP_CURRENT_SECTION_RE.captures(thermal_out) {
        let live = sec.get(1).map_or("", |m| m.as_str());
        TEMP_VIRTUAL_SKIN_RE
            .captures(live)
            .or_else(|| TEMP_SKIN_RE.captures(live))
    } else if !thermal_out.contains("Cached temperatures") {
        TEMP_VIRTUAL_SKIN_RE
            .captures(thermal_out)
            .or_else(|| TEMP_SKIN_RE.captures(thermal_out))
    } else {
        None
    };

    if let Some(m) = cap
        && let Some(raw) = m.get(1)
        && let Ok(val) = raw.as_str().parse::<f64>()
        && (5.0..=90.0).contains(&val)
    {
        return Some((val * 10.0).round() / 10.0);
    }
    if let Some(bat) = BATTERY_TEMP_RE.captures(battery_out)
        && let Some(raw) = bat.get(1)
        && let Ok(tenths) = raw.as_str().parse::<u32>()
    {
        let val = f64::from(tenths) / 10.0;
        if (5.0..=90.0).contains(&val) {
            return Some((val * 10.0).round() / 10.0);
        }
    }
    None
}

fn is_home_launcher(pkg: &str, activity: &str) -> bool {
    let p_low = pkg.to_ascii_lowercase();
    let a_low = activity.to_ascii_lowercase();
    p_low.contains("launcher")
        || a_low.contains("launcher")
        || a_low.rsplit('.').next() == Some("home")
        || a_low.contains("homeactivity")
}

fn parse_foreground(displays_out: &str, policy_out: &str) -> (String, String, bool) {
    let mut candidates: Vec<(String, String)> = Vec::new();
    for (re, text) in [
        (&*WIN_CURRENT_FOCUS_RE, displays_out),
        (&*WIN_FOCUSED_APP_RE, displays_out),
        (&*WIN_TOP_OPAQUE_RE, policy_out),
    ] {
        for cap in re.captures_iter(text).take(16) {
            if let (Some(p), Some(a)) = (cap.get(1), cap.get(2)) {
                candidates.push((p.as_str().to_owned(), a.as_str().to_owned()));
            }
        }
    }
    for (pkg, act) in &candidates {
        if !pkg.eq_ignore_ascii_case("com.android.systemui") {
            return (pkg.clone(), act.clone(), is_home_launcher(pkg, act));
        }
    }
    if let Some((pkg, act)) = candidates.first() {
        return (pkg.clone(), act.clone(), is_home_launcher(pkg, act));
    }
    (String::new(), String::new(), false)
}

fn parse_running_exes(ps_out: &str) -> (Vec<String>, bool) {
    let mut games = Vec::new();
    let mut seen_low: HashSet<String> = HashSet::new();
    let mut steam_running = false;
    for line in ps_out.lines().take(MAX_PS_LINES) {
        for cap in EXE_TOKEN_RE.captures_iter(line) {
            let Some(m) = cap.get(1) else { continue };
            let exe = m.as_str();
            let low = exe.to_ascii_lowercase();
            if low == "steam.exe" {
                steam_running = true;
                continue;
            }
            if WINE_SYSTEM_EXES.contains(&low.as_str()) || STEAM_HELPER_EXES.contains(&low.as_str())
            {
                continue;
            }
            if seen_low.insert(low) {
                games.push(exe.to_owned());
                if games.len() >= MAX_GAME_EXES {
                    return (games, steam_running);
                }
            }
        }
    }
    (games, steam_running)
}

#[must_use]
pub fn format_exe_game_name(exe_name: &str) -> String {
    let cleaned = exe_name.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    let low = cleaned.to_ascii_lowercase();
    match low.as_str() {
        "oblivion.exe" => return "Oblivion".to_owned(),
        "oblivionremastered.exe" | "oblivionremastered-win64-shipping.exe" => {
            return "Oblivion Remastered".to_owned();
        }
        "p3r.exe" | "p3r-win64-shipping.exe" => return "P3R".to_owned(),
        "mewgenics.exe" => return "Mewgenics".to_owned(),
        "slaythespire2.exe" => return "Slay the Spire 2".to_owned(),
        "steam.exe" => return "Steam".to_owned(),
        _ => {}
    }
    let without_ext = if Path::new(cleaned)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        cleaned
            .get(..cleaned.len().saturating_sub(4))
            .unwrap_or(cleaned)
    } else {
        cleaned
    };
    let stripped = EXE_SUFFIX_RE.replace(without_ext, "");
    let spaced = stripped
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if spaced.is_empty() {
        return cleaned.to_owned();
    }
    spaced
}

fn sha256_file_cached(path: &Path, mtime_s: i64, size_bytes: u64) -> Option<String> {
    let key = (path.to_string_lossy().into_owned(), mtime_s, size_bytes);
    if let Ok(guard) = LOCAL_SHA_CACHE.lock()
        && let Some(hit) = guard.get(&key)
    {
        return Some(hit.clone());
    }
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 65_536];
    let mut total_read: u64 = 0;
    let max_bytes: u64 = 1_500_000_000;
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(u64::try_from(n).unwrap_or(0));
        if total_read > max_bytes {
            return None;
        }
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
        }
    }
    let digest = hex::encode(hasher.finalize());
    if let Ok(mut guard) = LOCAL_SHA_CACHE.lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(key, digest.clone());
    }
    Some(digest)
}

#[must_use]
pub fn format_apk_filename_label(path: &Path) -> String {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if let Some(cap) = APK_LETTER_RE.captures(name)
        && let Some(code) = cap.get(1)
    {
        return format!("APK {}", code.as_str());
    }
    if name == "app-debug.apk" || name == "app-release.apk" {
        let comps: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if let Some(idx) = comps.iter().position(|c| c == "app")
            && idx > 0
            && let Some(wt_raw) = comps.get(idx - 1)
        {
            let wt = wt_raw.strip_prefix("winlator-").unwrap_or(wt_raw);
            let variant = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("apk");
            return format!("{wt} ({variant})");
        }
    }
    let stem = name.strip_suffix(".apk").unwrap_or(name);
    for pref in ["winlator-dev2-", "winlator-dev-", "winlator-"] {
        if let Some(rest) = stem.strip_prefix(pref) {
            return rest.to_owned();
        }
    }
    stem.to_owned()
}

fn collect_local_apk_candidates() -> Vec<PathBuf> {
    let base = home_dir().join("dev").join("Winlator_OSS");
    let mut out = Vec::new();
    let apks_dir = base.join("apks");
    if let Ok(entries) = fs::read_dir(&apks_dir) {
        for entry in entries.flatten().take(MAX_APK_CANDIDATES) {
            let p = entry.path();
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("apk")) {
                out.push(p);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten().take(64) {
            let root = entry
                .path()
                .join("app")
                .join("build")
                .join("outputs")
                .join("apk");
            for variant in ["debug", "release"] {
                let apk = root.join(variant).join(format!("app-{variant}.apk"));
                if apk.is_file() {
                    out.push(apk);
                }
            }
            if out.len() >= MAX_APK_CANDIDATES {
                break;
            }
        }
    }
    out
}

fn match_facts_sha_label(sha_low: &str) -> Option<String> {
    let facts = home_dir()
        .join("dev")
        .join("Winlator_OSS")
        .join("winlator-mewgenics")
        .join("FACTS.md");
    let text = fs::read_to_string(facts).ok()?;
    for cap in FACTS_APK_SHA_RE.captures_iter(&text).take(64) {
        if let (Some(code), Some(pref)) = (cap.get(1), cap.get(2))
            && sha_low.starts_with(&pref.as_str().to_ascii_lowercase())
        {
            return Some(format!("APK {}", code.as_str()));
        }
    }
    None
}

#[must_use]
pub fn resolve_apk_label_default(
    sha256: Option<&str>,
    size_bytes: Option<u64>,
    package_name: &str,
    explicit_labels: &HashMap<String, String>,
) -> (String, String) {
    let Some(sha) = sha256.filter(|s| !s.is_empty()) else {
        return (String::new(), String::new());
    };
    let sha_low = sha.to_ascii_lowercase();
    let short_sha = sha_low.get(..8).unwrap_or(&sha_low);
    let detail = if package_name.is_empty() {
        short_sha.to_owned()
    } else {
        format!("{package_name} \u{00b7} {short_sha}")
    };
    if let Some(lbl) = explicit_labels.get(&sha_low)
        && !lbl.is_empty()
    {
        return (lbl.clone(), detail);
    }
    let mut hashed: usize = 0;
    for path in collect_local_apk_candidates() {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let file_size = meta.len();
        if let Some(expected_size) = size_bytes
            && file_size != expected_size
        {
            continue;
        }
        if hashed >= MAX_SIZE_HASH_CHECKS {
            break;
        }
        hashed = hashed.saturating_add(1);
        let mtime_s = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
        if sha256_file_cached(&path, mtime_s, file_size).as_deref() == Some(sha_low.as_str()) {
            return (format_apk_filename_label(&path), detail);
        }
    }
    if let Some(facts_lbl) = match_facts_sha_label(&sha_low) {
        return (facts_lbl, detail);
    }
    (short_sha.to_owned(), detail)
}

#[must_use]
pub fn format_untrusted_snapshot(snap: &PixelSnapshot, lease_id: &str) -> String {
    let payload = serde_json::json!({
        "lease_id": lease_id,
        "serial": snap.serial,
        "transport": snap.transport,
        "adb_state": snap.adb_state,
        "unlocked": snap.unlocked,
        "stayon": snap.stayon,
        "skin_temp_c": snap.skin_temp_c,
        "winlator_running": snap.winlator_running,
        "base_apk_sha256": snap.base_apk_sha256,
        "apk_label": snap.apk_label,
        "probed_at_utc": snap.probed_at_utc,
    });
    format!(
        "<untrusted_device_snapshot>\n{}\n</untrusted_device_snapshot>",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
    )
}

fn select_winlator_apk_pkg(
    adb_bin: &str,
    serial: &str,
    preferred_pkg: Option<&str>,
    timeout_ms: u64,
) -> Option<String> {
    if let Some(pref) = preferred_pkg
        && is_valid_package_name(pref)
    {
        let cands = list_matching_packages(adb_bin, serial, pref, timeout_ms);
        if cands.iter().any(|c| c == pref) {
            return Some(pref.to_owned());
        }
        if let Some(first) = cands.first() {
            return Some(first.clone());
        }
    }
    let all_win = list_matching_packages(adb_bin, serial, WINLATOR_DEFAULT_QUERY, timeout_ms);
    if all_win.iter().any(|p| p == "dev2.winlator") {
        return Some("dev2.winlator".to_owned());
    }
    all_win.into_iter().next()
}

fn probe_running_winlator_pkgs(adb_bin: &str, serial: &str) -> Vec<String> {
    let mut running_pkgs = Vec::new();
    for pkg in list_matching_packages(adb_bin, serial, WINLATOR_DEFAULT_QUERY, 4_000)
        .into_iter()
        .take(8)
    {
        let (prc, pout) = run_adb(adb_bin, &["-s", serial, "shell", "pidof", &pkg], 4_000);
        if prc == 0 && !pout.trim().is_empty() {
            running_pkgs.push(pkg);
        }
    }
    running_pkgs
}

fn collect_online_snapshot(
    adb_bin: &str,
    prober: &LiveProber,
    serial: String,
    transport: String,
    probed_at: String,
) -> PixelSnapshot {
    let (_, policy_out) = run_adb(
        adb_bin,
        &["-s", &serial, "shell", "dumpsys", "window", "policy"],
        4_000,
    );
    let (_, displays_out) = run_adb(
        adb_bin,
        &["-s", &serial, "shell", "dumpsys", "window", "displays"],
        4_000,
    );
    let (_, stayon_out) = run_adb(
        adb_bin,
        &[
            "-s",
            &serial,
            "shell",
            "settings",
            "get",
            "global",
            "stay_on_while_plugged_in",
        ],
        4_000,
    );
    let (_, thermal_out) = run_adb(
        adb_bin,
        &["-s", &serial, "shell", "dumpsys", "thermalservice"],
        4_000,
    );
    let (_, battery_out) = run_adb(
        adb_bin,
        &["-s", &serial, "shell", "dumpsys", "battery"],
        4_000,
    );
    let (_, ps_out) = run_adb(adb_bin, &["-s", &serial, "shell", "ps", "-ef"], 4_000);

    let running_pkgs = probe_running_winlator_pkgs(adb_bin, &serial);
    let (fg_pkg, fg_act, on_home) = parse_foreground(&displays_out, &policy_out);
    let brightness = prober.get_brightness(&serial);
    let (game_exes, steam_running) = parse_running_exes(&ps_out);
    let stayon = stayon_out.trim().parse::<u32>().is_ok_and(|v| v > 0);

    PixelSnapshot {
        serial: Some(serial),
        transport,
        adb_state: "device".to_owned(),
        unlocked: parse_unlocked(&policy_out),
        stayon,
        skin_temp_c: parse_temp_c(&thermal_out, &battery_out),
        winlator_running: !running_pkgs.is_empty(),
        base_apk_sha256: None,
        probed_at_utc: probed_at,
        winlator_packages: running_pkgs,
        foreground_package: fg_pkg,
        foreground_activity: fg_act,
        on_home_screen: on_home,
        screen_brightness_mode: brightness.map(|b| b.0),
        screen_brightness: brightness.map(|b| b.1),
        running_game_exes: game_exes,
        steam_running,
        apk_package: String::new(),
        apk_label: String::new(),
        apk_detail: String::new(),
        apk_size_bytes: None,
    }
}

impl DeviceProber for LiveProber {
    fn probe_pixel(&self, configured_serial: Option<&str>) -> CtlResult<PixelSnapshot> {
        let probed_at = utc_now_iso();
        let (rc, dev_out) = run_adb(&self.adb_bin, &["devices", "-l"], 4_000);
        if rc != 0 {
            return Ok(PixelSnapshot::offline(
                configured_serial.map(ToOwned::to_owned),
                "none",
                "adb_error",
                probed_at,
            ));
        }
        let (serial_opt, state, transport) =
            select_device(&parse_adb_devices(&dev_out), configured_serial)?;
        let serial = if state == "device" {
            let Some(s) = serial_opt else {
                return Ok(PixelSnapshot::offline(None, &transport, &state, probed_at));
            };
            s
        } else {
            return Ok(PixelSnapshot::offline(
                serial_opt, &transport, &state, probed_at,
            ));
        };
        Ok(collect_online_snapshot(
            &self.adb_bin,
            self,
            serial,
            transport,
            probed_at,
        ))
    }

    fn probe_apk_meta(
        &self,
        serial: &str,
        preferred_pkg: Option<&str>,
    ) -> (String, Option<String>, Option<u64>) {
        if serial.is_empty() {
            return (String::new(), None, None);
        }
        let Some(target_pkg) = select_winlator_apk_pkg(&self.adb_bin, serial, preferred_pkg, 6_000)
        else {
            return (String::new(), None, None);
        };
        let (rc, path_out) = run_adb(
            &self.adb_bin,
            &["-s", serial, "shell", "pm", "path", &target_pkg],
            6_000,
        );
        if rc != 0 {
            return (target_pkg, None, None);
        }
        let Some(apk_path) = APK_PATH_RE
            .captures(&path_out)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_owned())
        else {
            return (target_pkg, None, None);
        };

        let (st_rc, st_out) = run_adb(
            &self.adb_bin,
            &["-s", serial, "shell", "stat", "-c", "%Y:%s", &apk_path],
            6_000,
        );
        let stat_sig = if st_rc == 0 {
            st_out.trim().to_owned()
        } else {
            String::new()
        };
        let size_bytes = stat_sig
            .replace(':', " ")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u64>().ok());

        let cache_key = (serial.to_owned(), target_pkg.clone());
        if !stat_sig.is_empty()
            && let Ok(guard) = DEVICE_APK_CACHE.lock()
            && let Some(cached) = guard.get(&cache_key)
            && cached.0 == apk_path
            && cached.1 == stat_sig
        {
            return (target_pkg, Some(cached.2.clone()), cached.3);
        }

        let (sha_rc, sha_out) = run_adb(
            &self.adb_bin,
            &["-s", serial, "shell", "sha256sum", &apk_path],
            6_000,
        );
        if sha_rc != 0 {
            return (target_pkg, None, size_bytes);
        }
        let token = sha_out.split_whitespace().next().unwrap_or("");
        let Ok(sha) = validate_hex_sha256(token) else {
            return (target_pkg, None, size_bytes);
        };
        if let Ok(mut guard) = DEVICE_APK_CACHE.lock() {
            if guard.len() >= 16 {
                guard.clear();
            }
            guard.insert(cache_key, (apk_path, stat_sig, sha.clone(), size_bytes));
        }
        (target_pkg, Some(sha), size_bytes)
    }

    fn resolve_apk_label(
        &self,
        sha256: Option<&str>,
        size_bytes: Option<u64>,
        package_name: &str,
        explicit_labels: &HashMap<String, String>,
    ) -> (String, String) {
        resolve_apk_label_default(sha256, size_bytes, package_name, explicit_labels)
    }

    fn stop_winlator(&self, serial: &str, prefix: &str) -> Vec<String> {
        let mut stopped = Vec::new();
        for pkg in list_matching_packages(&self.adb_bin, serial, prefix, 5_000) {
            let (rc, _) = run_adb(
                &self.adb_bin,
                &["-s", serial, "shell", "am", "force-stop", &pkg],
                5_000,
            );
            if rc == 0 {
                stopped.push(pkg);
            }
        }
        stopped
    }

    fn get_brightness(&self, serial: &str) -> Option<(i64, i64)> {
        let (rc1, out1) = run_adb(
            &self.adb_bin,
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "get",
                "system",
                "screen_brightness_mode",
            ],
            3_000,
        );
        let (rc2, out2) = run_adb(
            &self.adb_bin,
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "get",
                "system",
                "screen_brightness",
            ],
            3_000,
        );
        if rc1 != 0 || rc2 != 0 {
            return None;
        }
        let mode = out1.trim().parse::<i64>().ok()?;
        let level = out2.trim().parse::<i64>().ok()?;
        if (0..=1).contains(&mode) && (0..=255).contains(&level) {
            Some((mode, level))
        } else {
            None
        }
    }

    fn set_brightness(&self, serial: &str, mode: i64, level: i64) -> bool {
        let clamped_mode = mode.clamp(0, 1).to_string();
        let clamped_lvl = level.clamp(0, 255).to_string();
        let (rc1, _) = run_adb(
            &self.adb_bin,
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "put",
                "system",
                "screen_brightness_mode",
                &clamped_mode,
            ],
            3_000,
        );
        let (rc2, _) = run_adb(
            &self.adb_bin,
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "put",
                "system",
                "screen_brightness",
                &clamped_lvl,
            ],
            3_000,
        );
        rc1 == 0 && rc2 == 0
    }

    fn go_home(&self, serial: &str) -> bool {
        let (rc, _) = run_adb(
            &self.adb_bin,
            &["-s", serial, "shell", "input", "keyevent", "KEYCODE_HOME"],
            3_000,
        );
        rc == 0
    }
}
