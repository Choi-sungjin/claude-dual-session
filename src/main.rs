mod inotify_sys;
mod json;

use inotify_sys::DirWatcher;

#[cfg(target_os = "macos")]
const WATCH_BACKEND: &str = "kqueue";
#[cfg(not(target_os = "macos"))]
const WATCH_BACKEND: &str = "inotify";
use json::Value;

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const FIVE_HOURS_SEC: f64 = 5.0 * 3600.0;
const AGY_GEMINI_KEY: &str = "agy-gemini";
const AGY_GEMINI_ALT_KEY: &str = "agy-gemini-alt";
const AGY_GEMINI_NAME: &str = "Antigravity Gemini";
const AGY_GEMINI_ALT_NAME: &str = "Antigravity Gemini (alt)";
const AGY_PING_TIMEOUT_SEC: u64 = 45;

const SHARED_ITEMS: &[&str] = &[
    "projects",
    "skills",
    "plans",
    "plugins",
    "file-history",
    "session-env",
    "CLAUDE.md",
    "settings.json",
    "settings.local.json",
    "keybindings.json",
];

const LIMIT_NEEDLES: &[&str] = &[
    "you've hit your 5-hour limit",
    "you've hit your weekly limit",
    "you've reached your usage limit",
    "hit your usage limit",
];

static WARMUP_BUSY: AtomicBool = AtomicBool::new(false);
static AGY_SELF_PING: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

extern "C" {
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    fn mktime(tm: *mut Tm) -> i64;
    fn setsid() -> i32;
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn fmt_local(ts: f64) -> String {
    let t = ts as i64;
    let mut tm = Tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: -1,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    unsafe {
        if !localtime_r(&t, &mut tm).is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    format!("{}", t)
}

fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn which_bin(name: &str) -> Option<PathBuf> {
    let local = home_dir().join(".local/bin").join(name);
    if local.is_file() {
        return Some(local);
    }
    let path_var = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    for dir in path_var.split(':') {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn claude_bin_opt() -> Option<PathBuf> {
    which_bin("claude")
}

fn agy_bin_opt() -> Option<PathBuf> {
    which_bin("agy")
}

fn default_dir() -> PathBuf {
    home_dir().join(".claude")
}

fn alt_dir() -> PathBuf {
    home_dir().join(".claude-profiles/alt")
}

fn claude_projects_dir() -> PathBuf {
    default_dir().join("projects")
}

fn agy_brain_dir() -> PathBuf {
    home_dir().join(".gemini/antigravity/brain")
}

fn agy_profiles_root() -> PathBuf {
    home_dir().join(".agy-profiles")
}

fn agy_alt_home() -> PathBuf {
    agy_profiles_root().join("alt")
}

fn agy_alt_keychain() -> PathBuf {
    agy_alt_home().join("Library/Keychains/agy-alt.keychain-db")
}

fn agy_slot_key(slot: &str) -> &'static str {
    if slot == "agy-alt" {
        AGY_GEMINI_ALT_KEY
    } else {
        AGY_GEMINI_KEY
    }
}

fn agy_slot_name(slot: &str) -> &'static str {
    if slot == "agy-alt" {
        AGY_GEMINI_ALT_NAME
    } else {
        AGY_GEMINI_NAME
    }
}

fn login_keychain_path() -> PathBuf {
    home_dir().join("Library/Keychains/login.keychain-db")
}

/// macOS에서 Antigravity 2계정 분리를 위한 alt 전용 keychain 준비.
/// 주의: 여기서는 사용자 keychain 검색 목록을 바꾸지 않는다.
fn ensure_agy_alt_profile() {
    if agy_bin_opt().is_none() {
        return;
    }
    let alt = agy_alt_home();
    let _ = fs::create_dir_all(alt.join("Library/Keychains"));
    let _ = fs::set_permissions(&alt, fs::Permissions::from_mode(0o700));
    if !cfg!(target_os = "macos") {
        return;
    }
    let kc = agy_alt_keychain();
    if !kc.exists() {
        let _ = Command::new("security")
            .args(["create-keychain", "-p", "", &kc.to_string_lossy()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("security")
            .args(["set-keychain-settings", "-t", "21600", &kc.to_string_lossy()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = Command::new("security")
        .args(["unlock-keychain", "-p", "", &kc.to_string_lossy()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn configure_agy_cmd(cmd: &mut Command, _slot: &str) {
    let cur_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let local_bin = home_dir().join(".local/bin");
    cmd.env("PATH", format!("{}:{}", local_bin.display(), cur_path));
    // HOME 은 바꾸지 않는다. agy go-keyring 은 사용자 keychain 검색 목록을 본다.
    // agy-alt 는 with_agy_slot_keychains() 로 검색 목록을 alt 전용 keychain 만으로 잠시 전환한다.
}

fn user_keychain_list() -> Vec<String> {
    let out = Command::new("security")
        .args(["list-keychains", "-d", "user"])
        .output();
    let Ok(o) = out else {
        return vec![login_keychain_path().to_string_lossy().into_owned()];
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let mut list = Vec::new();
    for line in text.lines() {
        let s = line.trim().trim_matches('"');
        if !s.is_empty() {
            list.push(s.to_string());
        }
    }
    if list.is_empty() {
        list.push(login_keychain_path().to_string_lossy().into_owned());
    }
    list
}

fn set_user_keychain_list(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let mut cmd = Command::new("security");
    cmd.args(["list-keychains", "-d", "user", "-s"]);
    for p in paths {
        cmd.arg(p);
    }
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// agy-alt 호출 동안만 검색 목록을 alt keychain 단독으로 바꿔 login 계정과 격리한다.
fn with_agy_slot_keychains<T>(slot: &str, f: impl FnOnce() -> T) -> T {
    if slot != "agy-alt" || !cfg!(target_os = "macos") {
        return f();
    }
    ensure_agy_alt_profile();
    let prev = user_keychain_list();
    let alt_kc = agy_alt_keychain().to_string_lossy().into_owned();
    let _ = Command::new("security")
        .args(["unlock-keychain", "-p", "", &alt_kc])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    set_user_keychain_list(&[alt_kc]);
    let result = f();
    set_user_keychain_list(&prev);
    result
}

fn run_with_timeout(mut cmd: Command, timeout_sec: u64) -> Result<std::process::Output, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(e.to_string()),
    };
    let started = SystemTime::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child.wait_with_output().map_err(|e| e.to_string());
            }
            Ok(None) => {
                let elapsed = started.elapsed().map(|d| d.as_secs()).unwrap_or(0);
                if elapsed >= timeout_sec {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timeout after {}s (keychain/auth hang 가능성)", timeout_sec));
                }
                thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn is_forbidden_keychain_service(svc: &str) -> bool {
    // Electron/IDE Safe Storage triggers interactive macOS password popups.
    // Automated warmup must never touch these.
    matches!(
        svc,
        "Antigravity IDE Safe Storage" | "Gemini Safe Storage" | "Claude Safe Storage"
    )
}

fn security_find_password(svc: &str, acct: &str, keychain: Option<&Path>, timeout_sec: u64) -> Option<String> {
    if is_forbidden_keychain_service(svc) {
        return None;
    }
    // Only Claude Code-credentials* and gemini/antigravity are allowed callers.
    let mut cmd = Command::new("security");
    // -w MUST precede the keychain path; otherwise security(1) treats -w as a
    // keychain name and prints an attribute dump with exit 0.
    cmd.args(["find-generic-password", "-s", svc, "-a", acct, "-w"]);
    if let Some(kc) = keychain {
        cmd.arg(kc);
    }
    match run_with_timeout(cmd, timeout_sec) {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() || s.starts_with("keychain:") {
                None
            } else {
                Some(s)
            }
        }
        _ => None,
    }
}

fn agy_email_from_keychain_blob(raw: &str) -> String {
    let payload = if let Some(rest) = raw.strip_prefix("go-keyring-base64:") {
        match base64_decode(rest) {
            Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            None => return String::new(),
        }
    } else {
        raw.to_string()
    };
    if let Ok(v) = json::parse(&payload) {
        if let Some(email) = v.get("id_token_email").and_then(|x| x.as_str()) {
            return email.to_string();
        }
    }
    String::new()
}

/// 아주 작은 base64 디코더 (외부 crate 없이 go-keyring blob용).
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let (a, b, c, d) = (bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]);
        i += 4;
        if a == b'=' {
            break;
        }
        let av = val(a)?;
        let bv = val(b)?;
        out.push((av << 2) | (bv >> 4));
        if c != b'=' {
            let cv = val(c)?;
            out.push(((bv & 0xf) << 4) | (cv >> 2));
            if d != b'=' {
                let dv = val(d)?;
                out.push(((cv & 0x3) << 6) | dv);
            }
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Default)]
struct AgyAuthInfo {
    installed: bool,
    logged_in: bool,
    email: String,
}

fn agy_mirror_path(slot: &str) -> PathBuf {
    if slot == "agy-alt" {
        state_dir().join("agy-alt.oauth")
    } else {
        state_dir().join("agy-default.oauth")
    }
}

fn read_agy_auth_fast(slot: &str) -> AgyAuthInfo {
    let mut info = AgyAuthInfo {
        installed: agy_bin_opt().is_some(),
        ..AgyAuthInfo::default()
    };
    if !info.installed {
        return info;
    }
    // 1) file mirror first — no security(1) → no popup risk for status/warmup gates
    let mirror = agy_mirror_path(slot);
    if let Ok(blob) = fs::read_to_string(&mirror) {
        let raw = blob.trim();
        if !raw.starts_with("keychain:") {
            let email = agy_email_from_keychain_blob(raw);
            if !email.is_empty() {
                info.email = email;
                info.logged_in = true;
                return info;
            }
            if raw.starts_with("go-keyring-base64:") || raw.starts_with('{') {
                info.logged_in = true;
                return info;
            }
        }
    }
    // 2) daily-warmup 메타
    let meta_path = state_dir().join("agy-accounts.json");
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(acc) = v.get("accounts").and_then(|m| m.get(slot)) {
                if let Some(email) = acc.get("email").and_then(|x| x.as_str()) {
                    if !email.is_empty() {
                        info.email = email.to_string();
                        info.logged_in = true;
                        return info;
                    }
                }
            }
        }
    }
    // 3) Allowed keychain only: gemini/antigravity (+ agy-alt.keychain-db). Never Safe Storage.
    if cfg!(target_os = "macos") {
        let kc = if slot == "agy-alt" {
            ensure_agy_alt_profile();
            Some(agy_alt_keychain())
        } else {
            None
        };
        if let Some(raw) = security_find_password("gemini", "antigravity", kc.as_deref(), 5) {
            let email = agy_email_from_keychain_blob(&raw);
            // Persist mirror so subsequent checks skip security.
            let _ = fs::write(&mirror, &raw);
            let _ = fs::set_permissions(&mirror, fs::Permissions::from_mode(0o600));
            info.email = email;
            info.logged_in = true;
            return info;
        }
    }
    info
}

fn state_dir() -> PathBuf {
    home_dir().join(".local/state/claude-failover")
}

fn state_file() -> PathBuf {
    state_dir().join("state.json")
}

fn log_file() -> PathBuf {
    state_dir().join("failover.log")
}

fn log(msg: &str) {
    let _ = fs::create_dir_all(state_dir());
    let line = format!("[{}] {}", fmt_local(now_ts()), msg);
    println!("{}", line);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_file()) {
        let _ = writeln!(f, "{}", line);
    }
}

fn applescript_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn notify(title: &str, body: &str, critical: bool) {
    if which_bin("notify-send").is_some() {
        let mut cmd = Command::new("notify-send");
        cmd.arg("-a").arg("Claude Auto-Failover");
        if critical {
            cmd.arg("-u").arg("critical");
        }
        cmd.arg(title).arg(body);
        let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
        return;
    }
    if which_bin("osascript").is_some() {
        let script = format!(
            "display notification {} with title {}",
            applescript_quote(body),
            applescript_quote(title)
        );
        let _ = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn shell_quote(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn configure_slot_cmd(cmd: &mut Command, slot: &str) {
    let cur_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let local_bin = home_dir().join(".local/bin");
    cmd.env("PATH", format!("{}:{}", local_bin.display(), cur_path));
    if slot == "alt" {
        cmd.env("CLAUDE_CONFIG_DIR", alt_dir());
    } else {
        cmd.env_remove("CLAUDE_CONFIG_DIR");
    }
}

fn ensure_alt_profile() {
    if !default_dir().exists() && claude_bin_opt().is_none() {
        return;
    }
    let ad = alt_dir();
    let _ = fs::create_dir_all(&ad);
    let _ = fs::set_permissions(&ad, fs::Permissions::from_mode(0o700));
    let dd = default_dir();
    for name in SHARED_ITEMS {
        let src = dd.join(name);
        let dst = ad.join(name);
        if dst.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            continue;
        }
        if dst.exists() {
            if dst.is_dir() && fs::read_dir(&dst).map(|mut d| d.next().is_none()).unwrap_or(false) {
                let _ = fs::remove_dir(&dst);
            } else {
                continue;
            }
        }
        if src.exists() {
            let _ = symlink(&src, &dst);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct AuthInfo {
    installed: bool,
    logged_in: bool,
    email: String,
    org_id: String,
    org_name: String,
    sub_type: String,
}

/// 로컬 메타파일만 직접 읽어 0 서브프로세스로 인증 상태 판별.
/// Claude 미설치이거나 해당 슬롯 미로그인 시 에러 없이 `logged_in = false` 반환.
fn read_auth_fast(slot: &str) -> AuthInfo {
    let mut info = AuthInfo {
        installed: claude_bin_opt().is_some(),
        ..AuthInfo::default()
    };
    if !info.installed {
        return info;
    }
    ensure_alt_profile();
    let (slot_cfg, cred_path) = if slot == "alt" {
        (alt_dir().join(".claude.json"), alt_dir().join(".credentials.json"))
    } else {
        (default_dir().join(".claude.json"), default_dir().join(".credentials.json"))
    };

    if let Ok(raw) = fs::read_to_string(&cred_path) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(co) = v.get("claudeAiOauth") {
                let has_tok = co
                    .get("accessToken")
                    .and_then(|x| x.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if has_tok {
                    info.logged_in = true;
                }
                if let Some(s) = co.get("subscriptionType").and_then(|x| x.as_str()) {
                    info.sub_type = s.to_string();
                }
                if let Some(s) = co.get("organizationUuid").and_then(|x| x.as_str()) {
                    info.org_id = s.to_string();
                }
            }
        }
    }

    // 조직 이름은 자격 증명의 organizationUuid와 같은 파일에서만 가져온다.
    // ~/.claude.json 은 예전에 로그인했던 팀 조직 이름이 남아 있을 수 있다.
    fill_profile_for_org(&mut info, &slot_cfg);

    if info.org_name.is_empty() {
        info.org_name = if !info.sub_type.is_empty() {
            format!("{}({})", slot, info.sub_type)
        } else {
            slot.to_string()
        };
    }
    info
}

fn oauth_profile(path: &Path) -> Option<(String, String, String, String)> {
    let raw = fs::read_to_string(path).ok()?;
    let v = json::parse(&raw).ok()?;
    let oa = v.get("oauthAccount")?;
    let org_id = oa.get("organizationUuid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let name = oa.get("organizationName").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let email = oa.get("emailAddress").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let org_type = oa.get("organizationType").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if org_id.is_empty() && name.is_empty() && email.is_empty() {
        return None;
    }
    Some((org_id, name, email, org_type))
}

fn fill_profile_for_org(info: &mut AuthInfo, slot_cfg: &Path) {
    let mut files = vec![
        slot_cfg.to_path_buf(),
        default_dir().join(".claude.json"),
        home_dir().join(".claude.json"),
        alt_dir().join(".claude.json"),
    ];
    files.dedup();
    for path in files {
        let Some((org_id, name, email, org_type)) = oauth_profile(&path) else {
            continue;
        };
        if info.org_id.is_empty() {
            if path == slot_cfg && !org_id.is_empty() {
                info.org_id = org_id;
            } else {
                continue;
            }
        } else if org_id != info.org_id {
            continue;
        }
        if info.email.is_empty() && !email.is_empty() {
            info.email = email;
        }
        if info.org_name.is_empty() && !name.is_empty() {
            info.org_name = name;
        }
        if info.sub_type.is_empty() && !org_type.is_empty() {
            info.sub_type = org_type.trim_start_matches("claude_").to_string();
        }
    }
}

fn same_account_org() -> Option<String> {
    let def = read_auth_fast("default");
    let alt = read_auth_fast("alt");
    if def.logged_in && alt.logged_in && !def.org_id.is_empty() && def.org_id == alt.org_id {
        let name = if !def.org_name.is_empty() && !def.org_name.starts_with("default(") {
            def.org_name
        } else {
            alt.org_name
        };
        Some(name)
    } else {
        None
    }
}

fn load_state() -> Value {
    let _ = fs::create_dir_all(state_dir());
    if let Ok(raw) = fs::read_to_string(state_file()) {
        if let Ok(mut v) = json::parse(&raw) {
            if let Some(obj) = v.as_obj_mut() {
                obj.entry("offsets".into()).or_insert_with(|| Value::Obj(BTreeMap::new()));
                obj.entry("handled_events".into()).or_insert_with(|| Value::Arr(Vec::new()));
                obj.entry("org_cooldowns".into()).or_insert_with(|| Value::Obj(BTreeMap::new()));
                obj.entry("window_sync".into()).or_insert_with(|| Value::Obj(BTreeMap::new()));
                return v;
            }
        }
    }
    let mut m = BTreeMap::new();
    m.insert("offsets".into(), Value::Obj(BTreeMap::new()));
    m.insert("handled_events".into(), Value::Arr(Vec::new()));
    m.insert("org_cooldowns".into(), Value::Obj(BTreeMap::new()));
    m.insert("window_sync".into(), Value::Obj(BTreeMap::new()));
    Value::Obj(m)
}

fn save_state_locked(st: &mut Value) {
    let _ = fs::create_dir_all(state_dir());
    if let Some(arr) = st.as_obj_mut().and_then(|o| o.get_mut("handled_events")).and_then(|v| v.as_arr_mut()) {
        if arr.len() > 200 {
            let drain_n = arr.len() - 200;
            arr.drain(0..drain_n);
        }
    }
    let tmp = state_file().with_extension("tmp");
    if fs::write(&tmp, st.to_json_pretty()).is_ok() {
        let _ = fs::rename(&tmp, state_file());
    }
}

fn parse_cooldown_until(text: &str) -> f64 {
    let now = now_ts();
    let lower = text.to_ascii_lowercase();
    if let Some(idx) = lower.find("resets ") {
        let rest = lower[idx + 7..].trim_start();
        let mut digits = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() || c == ':' {
                digits.push(c);
                chars.next();
            } else {
                break;
            }
        }
        let rem: String = chars.collect();
        let rem_trim = rem.trim_start();
        let is_pm = rem_trim.starts_with("pm");
        let is_am = rem_trim.starts_with("am");
        if is_pm || is_am {
            let mut parts = digits.split(':');
            if let Ok(mut hour) = parts.next().unwrap_or("").parse::<i32>() {
                let minute = parts.next().and_then(|m| m.parse::<i32>().ok()).unwrap_or(0);
                if is_pm && hour != 12 {
                    hour += 12;
                } else if is_am && hour == 12 {
                    hour = 0;
                }
                let t = now as i64;
                let mut tm = Tm {
                    tm_sec: 0,
                    tm_min: 0,
                    tm_hour: 0,
                    tm_mday: 0,
                    tm_mon: 0,
                    tm_year: 0,
                    tm_wday: 0,
                    tm_yday: 0,
                    tm_isdst: -1,
                    tm_gmtoff: 0,
                    tm_zone: std::ptr::null(),
                };
                unsafe {
                    if !localtime_r(&t, &mut tm).is_null() {
                        tm.tm_hour = hour;
                        tm.tm_min = minute;
                        tm.tm_sec = 5;
                        tm.tm_isdst = -1;
                        let mut target = mktime(&mut tm) as f64;
                        if target <= now {
                            target += 86400.0;
                        }
                        if (target - now) <= 6.0 * 3600.0 {
                            return target;
                        }
                    }
                }
            }
        }
    }
    now + 20.0 * 60.0
}

fn mark_window_active(st: &mut Value, org_id: &str, org_name: &str, source: &str) {
    if org_id.is_empty() {
        return;
    }
    let now = now_ts();
    if let Some(ws) = st.as_obj_mut().and_then(|o| o.get_mut("window_sync")).and_then(|v| v.as_obj_mut()) {
        if let Some(cur) = ws.get_mut(org_id).and_then(|v| v.as_obj_mut()) {
            let cur_exp = cur.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0);
            if cur_exp > now {
                // 이미 가동 중인 창에서 실제 대화가 일어난 경우 source 표기만 실제 활동으로 승격
                if source.starts_with("active_session") {
                    cur.insert("source".into(), Value::Str(source.into()));
                    save_state_locked(st);
                }
                return;
            }
        }
        let exp = now + FIVE_HOURS_SEC;
        let mut entry = BTreeMap::new();
        entry.insert("orgName".into(), Value::Str(org_name.into()));
        entry.insert("started_at".into(), Value::Num(now));
        entry.insert("started_str".into(), Value::Str(fmt_local(now)));
        entry.insert("expires_at".into(), Value::Num(exp));
        entry.insert("expires_str".into(), Value::Str(fmt_local(exp)));
        entry.insert("source".into(), Value::Str(source.into()));
        ws.insert(org_id.into(), Value::Obj(entry));
    }
    save_state_locked(st);
}

fn contains_limit_pattern(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    LIMIT_NEEDLES.iter().any(|n| lower.contains(n))
}

fn ping_haiku_low(slot: &str) -> (bool, String) {
    let Some(bin) = claude_bin_opt() else {
        return (false, "claude CLI not installed".into());
    };
    let mut cmd = Command::new(bin);
    configure_slot_cmd(&mut cmd, slot);
    cmd.args([
        "-p",
        "--model",
        "haiku",
        "--effort",
        "low",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--system-prompt",
        "Reply with 1 char: .",
        "--no-session-persistence",
        ".",
    ]);
    match cmd.output() {
        Ok(out) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .trim()
            .to_string();
            if contains_limit_pattern(&combined) {
                return (false, combined);
            }
            (out.status.success(), combined)
        }
        Err(e) => (false, e.to_string()),
    }
}

fn ping_agy_gemini_low(slot: &str) -> (bool, String) {
    let Some(bin) = agy_bin_opt() else {
        return (false, "agy CLI not installed".into());
    };

    with_agy_slot_keychains(slot, || {
        AGY_SELF_PING.store(true, Ordering::SeqCst);
        let mut cmd = Command::new(&bin);
        configure_agy_cmd(&mut cmd, slot);
        cmd.args([
            "-p",
            "Reply with 1 char: .",
            "--model",
            "gemini-4-hydrogen-low",
            "--effort",
            "low",
            "--disable-slash-commands",
            "--output-format",
            "json",
            "--print-timeout",
            "30s",
        ]);

        let res = match run_with_timeout(cmd, AGY_PING_TIMEOUT_SEC) {
            Ok(out) => {
                let stdout_s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr_s = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let combined = format!("{}\n{}", stdout_s, stderr_s).trim().to_string();

                let mut conv_id: Option<String> = None;
                let mut status_ok = out.status.success();
                if let Some(v) = json::parse_first_json(&stdout_s) {
                    if let Some(cid) = v.get("conversation_id").and_then(|x| x.as_str()) {
                        if !cid.is_empty() {
                            conv_id = Some(cid.to_string());
                        }
                    }
                    if let Some(st) = v.get("status").and_then(|x| x.as_str()) {
                        status_ok = status_ok && st.eq_ignore_ascii_case("SUCCESS");
                    }
                }

                if let Some(cid) = conv_id {
                    let mut clean = Command::new(&bin);
                    configure_agy_cmd(&mut clean, slot);
                    clean.args(["conversations", "clean", "-y", &cid]);
                    let _ = run_with_timeout(clean, 15);
                }

                (status_ok, combined)
            }
            Err(e) => (false, e),
        };
        AGY_SELF_PING.store(false, Ordering::SeqCst);
        res
    })
}

fn warmup_claude_slot(
    slot: &str,
    shared_state: &Arc<Mutex<Value>>,
    source_prefix: &str,
    send_toast: bool,
    force_even_if_active: bool,
) -> bool {
    let auth = read_auth_fast(slot);
    // Claude가 미설치이거나 해당 슬롯이 비어 있으면(단일 계정 환경 등) 팝업이나 오류 없이 조용히 생략
    if !auth.installed || !auth.logged_in || auth.org_id.is_empty() {
        return false;
    }
    let now = now_ts();
    let skip = if let Ok(st) = shared_state.lock() {
        let ws_ok = st
            .get("window_sync")
            .and_then(|m| m.get(&auth.org_id))
            .and_then(|e| e.get("expires_at"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        let cd_ok = st
            .get("org_cooldowns")
            .and_then(|m| m.get(&auth.org_id))
            .and_then(|e| e.get("until"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        // 일일 루틴은 이미 열린 윈도우여도 개인/조직 각각 1토큰을 보낸다.
        // API 한도 쿨다운만은 그대로 존중한다.
        if force_even_if_active {
            cd_ok
        } else {
            ws_ok || cd_ok
        }
    } else {
        true
    };
    if skip {
        return false;
    }

    log(&format!(
        "[타이머 동기화] Claude 계정('{}', {})에 Haiku-Low 1글자 호출 전송...",
        auth.org_name, slot
    ));
    let (ok, out) = ping_haiku_low(slot);
    if ok {
        let mut exp_hhmm = String::new();
        if let Ok(mut st) = shared_state.lock() {
            mark_window_active(
                &mut st,
                &auth.org_id,
                &auth.org_name,
                &format!("{}({})", source_prefix, slot),
            );
            if let Some(s) = st
                .get("window_sync")
                .and_then(|m| m.get(&auth.org_id))
                .and_then(|e| e.get("expires_str"))
                .and_then(|x| x.as_str())
            {
                if s.len() >= 16 {
                    exp_hhmm = s[11..16].to_string();
                }
            }
        }
        log(&format!(
            "[타이머 동기화] 성공! '{}' 5시간 한도 타이머 시작됨 (초기화 예정 ~ {})",
            auth.org_name, exp_hhmm
        ));
        if send_toast {
            notify(
                "Claude 5시간 타이머 동기화 완료",
                &format!(
                    "예비 계정({})에 Haiku-Low 호출 1회를 보내 5시간 타이머를 함께 시작했습니다 (~{} 초기화).",
                    auth.org_name, exp_hhmm
                ),
                false,
            );
        }
        true
    } else if contains_limit_pattern(&out) {
        let until_ts = parse_cooldown_until(&out);
        let until_str = fmt_local(until_ts);
        if let Ok(mut st) = shared_state.lock() {
            if let Some(cds) = st.as_obj_mut().and_then(|o| o.get_mut("org_cooldowns")).and_then(|v| v.as_obj_mut()) {
                let mut e = BTreeMap::new();
                e.insert("orgName".into(), Value::Str(auth.org_name.clone()));
                e.insert("until".into(), Value::Num(until_ts));
                e.insert("until_str".into(), Value::Str(until_str.clone()));
                e.insert("reason".into(), Value::Str(out.chars().take(160).collect()));
                cds.insert(auth.org_id.clone(), Value::Obj(e));
            }
            save_state_locked(&mut st);
        }
        log(&format!(
            "[타이머 동기화] '{}' 계정이 이전 한도 쿨다운 중입니다 ({} 해제 후 자동 시작 예정)",
            auth.org_name, until_str
        ));
        false
    } else {
        log(&format!(
            "[타이머 동기화] Claude Haiku-Low 호출 실패 ({}): {}",
            slot,
            out.chars().take(160).collect::<String>()
        ));
        false
    }
}

fn warmup_agy_gemini(
    slot: &str,
    shared_state: &Arc<Mutex<Value>>,
    source_label: &str,
    send_toast: bool,
    force_even_if_active: bool,
) -> bool {
    if agy_bin_opt().is_none() {
        return false;
    }
    let auth = read_agy_auth_fast(slot);
    if !auth.logged_in {
        return false;
    }
    let key = agy_slot_key(slot);
    let name = agy_slot_name(slot);
    let now = now_ts();
    let skip = if let Ok(st) = shared_state.lock() {
        let ws_ok = st
            .get("window_sync")
            .and_then(|m| m.get(key))
            .and_then(|e| e.get("expires_at"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        let cd_ok = st
            .get("org_cooldowns")
            .and_then(|m| m.get(key))
            .and_then(|e| e.get("until"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        // 일일 루틴은 이미 열린 윈도우여도 1토큰을 보낸다. API 한도 쿨다운만 존중.
        if force_even_if_active {
            cd_ok
        } else {
            ws_ok || cd_ok
        }
    } else {
        true
    };
    if skip {
        return false;
    }

    let email_bit = if auth.email.is_empty() {
        String::new()
    } else {
        format!("/{}", auth.email)
    };
    log(&format!(
        "[타이머 동기화] {}{}(gemini-4-hydrogen-low)에 1글자 워밍업 호출 전송...",
        name, email_bit
    ));
    let (ok, out) = ping_agy_gemini_low(slot);
    if ok {
        let mut exp_hhmm = String::new();
        if let Ok(mut st) = shared_state.lock() {
            mark_window_active(&mut st, key, name, source_label);
            if let Some(s) = st
                .get("window_sync")
                .and_then(|m| m.get(key))
                .and_then(|e| e.get("expires_str"))
                .and_then(|x| x.as_str())
            {
                if s.len() >= 16 {
                    exp_hhmm = s[11..16].to_string();
                }
            }
        }
        log(&format!(
            "[타이머 동기화] 성공! '{}' 5시간 한도 타이머 시작됨 (초기화 예정 ~ {}, 임시 대화 정리 완료)",
            name, exp_hhmm
        ));
        if send_toast {
            notify(
                "Antigravity Gemini 5시간 타이머 동기화",
                &format!(
                    "{} Gemini(Hydrogen-Low) 1글자 호출로 5시간 타이머를 함께 시작했습니다 (~{} 초기화).",
                    name, exp_hhmm
                ),
                false,
            );
        }
        true
    } else {
        // 미로그인/한도 초과 시 무한 재시도 방지를 위해 백오프 기록
        let lower = out.to_ascii_lowercase();
        let backoff_sec = if lower.contains("auth")
            || lower.contains("login")
            || lower.contains("sign in")
            || lower.contains("keychain")
            || lower.contains("timeout")
        {
            6.0 * 3600.0
        } else {
            20.0 * 60.0
        };
        let until_ts = now_ts() + backoff_sec;
        let until_str = fmt_local(until_ts);
        if let Ok(mut st) = shared_state.lock() {
            if let Some(cds) = st.as_obj_mut().and_then(|o| o.get_mut("org_cooldowns")).and_then(|v| v.as_obj_mut()) {
                let mut e = BTreeMap::new();
                e.insert("orgName".into(), Value::Str(name.into()));
                e.insert("until".into(), Value::Num(until_ts));
                e.insert("until_str".into(), Value::Str(until_str.clone()));
                e.insert("reason".into(), Value::Str(out.chars().take(160).collect()));
                cds.insert(key.into(), Value::Obj(e));
            }
            save_state_locked(&mut st);
        }
        log(&format!(
            "[타이머 동기화] {} 워밍업 보류 (~{} 까지 대기): {}",
            name,
            until_str,
            out.chars().take(120).collect::<String>()
        ));
        false
    }
}

fn warmup_all_agy(
    shared_state: &Arc<Mutex<Value>>,
    source_label: &str,
    send_toast: bool,
    force_even_if_active: bool,
) -> Vec<String> {
    let mut sent = Vec::new();
    for slot in ["agy", "agy-alt"] {
        if warmup_agy_gemini(
            slot,
            shared_state,
            &format!("{}({})", source_label, slot),
            send_toast,
            force_even_if_active,
        ) {
            let auth = read_agy_auth_fast(slot);
            if auth.email.is_empty() {
                sent.push(agy_slot_name(slot).to_string());
            } else {
                sent.push(format!("{}({})", agy_slot_name(slot), auth.email));
            }
        }
    }
    sent
}

/// 활성 소스에 맞춰 나머지 설치·로그인된 모든 대상(Claude 슬롯들 + Antigravity)을 워밍업.
/// 없는 도구나 로그인되지 않은 슬롯은 팝업 없이 조용히 건너뜀.
fn sync_all_companions(origin: String, shared_state: Arc<Mutex<Value>>) {
    match origin.as_str() {
        "default" | "alt" => {
            let src_auth = read_auth_fast(&origin);
            if src_auth.installed && src_auth.logged_in && !src_auth.org_id.is_empty() {
                if let Ok(mut st) = shared_state.lock() {
                    mark_window_active(
                        &mut st,
                        &src_auth.org_id,
                        &src_auth.org_name,
                        &format!("active_session({})", origin),
                    );
                }
            }
            let other = if origin == "default" { "alt" } else { "default" };
            let other_auth = read_auth_fast(other);
            // 반대 슬롯이 실제로 다른 조직으로 로그인되어 있을 때만 호출 (1계정만 쓰는 경우 조용히 생략)
            if other_auth.logged_in && !other_auth.org_id.is_empty() && other_auth.org_id != src_auth.org_id {
                warmup_claude_slot(other, &shared_state, "haiku_low_warmup", true, false);
            }
            let _ = warmup_all_agy(&shared_state, "session_sync(gemini-hydrogen-low)", true, false);
        }
        "agy" | "agy-alt" => {
            let key = agy_slot_key(&origin);
            let name = agy_slot_name(&origin);
            if agy_bin_opt().is_some() {
                if let Ok(mut st) = shared_state.lock() {
                    mark_window_active(&mut st, key, name, &format!("active_session({})", origin));
                }
            }
            // 로그인된 Claude 슬롯들(0개, 1개, 2개 모두 대응) 워밍업; 동일 조직 중복 방지
            let mut seen_orgs = HashSet::new();
            for slot in ["default", "alt"] {
                let auth = read_auth_fast(slot);
                if auth.logged_in && !auth.org_id.is_empty() && seen_orgs.insert(auth.org_id.clone()) {
                    warmup_claude_slot(slot, &shared_state, "haiku_low_warmup", true, false);
                }
            }
            // 반대 agy 슬롯도 함께
            let other = if origin == "agy-alt" { "agy" } else { "agy-alt" };
            let _ = warmup_agy_gemini(other, &shared_state, "session_sync(gemini-hydrogen-low)", true, false);
        }
        _ => {
            // "all" (수동 warmup 등): 설치·로그인된 모든 대상 점검
            let mut seen_orgs = HashSet::new();
            for slot in ["default", "alt"] {
                let auth = read_auth_fast(slot);
                if auth.logged_in && !auth.org_id.is_empty() && seen_orgs.insert(auth.org_id.clone()) {
                    warmup_claude_slot(slot, &shared_state, "haiku_low_warmup", true, false);
                }
            }
            let _ = warmup_all_agy(&shared_state, "manual_warmup(gemini-hydrogen-low)", true, false);
        }
    }
    WARMUP_BUSY.store(false, Ordering::SeqCst);
}

fn trigger_sync_async(origin: &str, shared_state: &Arc<Mutex<Value>>) {
    if WARMUP_BUSY.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let o = origin.to_string();
    let st = Arc::clone(shared_state);
    thread::spawn(move || sync_all_companions(o, st));
}

fn trigger_boot_warmup_all(shared_state: &Arc<Mutex<Value>>) {
    let st = Arc::clone(shared_state);
    thread::spawn(move || {
        thread::sleep(std::time::Duration::from_secs(3));
        let mut started = Vec::new();
        let mut seen_orgs = HashSet::new();
        for slot in ["default", "alt"] {
            let auth = read_auth_fast(slot);
            if auth.installed && auth.logged_in && !auth.org_id.is_empty() && seen_orgs.insert(auth.org_id.clone()) {
                if warmup_claude_slot(slot, &st, "boot_haiku_warmup", false, false) {
                    started.push(auth.org_name);
                }
            }
        }
        for label in warmup_all_agy(&st, "boot_warmup(gemini-hydrogen-low)", false, false) {
            started.push(label);
        }
        if !started.is_empty() {
            notify(
                "부팅 5시간 타이머 자동 시작",
                &format!("{} 타이머를 바로 출발시켰습니다.", started.join(", ")),
                false,
            );
        }
    });
}

fn run_login_browser(slot: &str) {
    let Some(bin) = claude_bin_opt() else {
        eprintln!("이 PC에 claude CLI가 설치되어 있지 않습니다.");
        return;
    };
    let mut cmd = Command::new(bin);
    configure_slot_cmd(&mut cmd, slot);
    cmd.args(["auth", "login", "--claudeai"]);
    let _ = cmd.status();
}

#[derive(Debug)]
struct SessionMeta {
    session_id: String,
    cwd: String,
    model: String,
    title: String,
    org_id: Option<String>,
}

fn inspect_session_file(jsonl_path: &Path) -> SessionMeta {
    let session_id = jsonl_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let default_cwd = {
        let f = home_dir().join("factory");
        if f.is_dir() { f } else { home_dir() }
    };
    let mut meta = SessionMeta {
        title: session_id.chars().take(8).collect(),
        session_id,
        cwd: default_cwd.to_string_lossy().into_owned(),
        model: "claude-opus-5-5".into(),
        org_id: None,
    };

    let Ok(mut f) = File::open(jsonl_path) else {
        return meta;
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if size > 262_144 {
        let _ = f.seek(SeekFrom::Start(size - 262_144));
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return meta;
    }
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines() {
        if !line.trim_start().starts_with('{') {
            continue;
        }
        let Ok(d) = json::parse(line) else {
            continue;
        };
        if let Some(s) = d.get("cwd").and_then(|x| x.as_str()) {
            meta.cwd = s.to_string();
        }
        if let Some(s) = d.get("relocatedCwd").and_then(|x| x.as_str()) {
            meta.cwd = s.to_string();
        }
        if let Some(s) = d.get("customTitle").and_then(|x| x.as_str()) {
            meta.title = s.to_string();
        } else if let Some(s) = d.get("aiTitle").and_then(|x| x.as_str()) {
            meta.title = s.to_string();
        } else if let Some(s) = d.get("agentName").and_then(|x| x.as_str()) {
            meta.title = s.to_string();
        }
        if matches!(d.get("type").and_then(|x| x.as_str()), Some("bridge-session") | Some("session-owner")) {
            if let Some(s) = d
                .get("ownerOrganizationUuid")
                .or_else(|| d.get("organizationUuid"))
                .and_then(|x| x.as_str())
            {
                if !s.is_empty() {
                    meta.org_id = Some(s.to_string());
                }
            }
        }
        if let Some(s) = d.get("message").and_then(|m| m.get("model")).and_then(|x| x.as_str()) {
            meta.model = s.to_string();
        }
        if let Some(s) = d.get("params").and_then(|m| m.get("model")).and_then(|x| x.as_str()) {
            meta.model = s.to_string();
        }
    }
    meta
}

fn list_agents(slot: &str) -> Vec<Value> {
    let Some(bin) = claude_bin_opt() else {
        return Vec::new();
    };
    let mut cmd = Command::new(bin);
    configure_slot_cmd(&mut cmd, slot);
    cmd.args(["agents", "--json", "--all"]);
    if let Ok(out) = cmd.output() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if let Some(Value::Arr(arr)) = json::parse_first_json(&combined) {
            return arr;
        }
    }
    Vec::new()
}

fn detect_slot_fast(org_id: Option<&str>) -> &'static str {
    let def = read_auth_fast("default");
    let alt = read_auth_fast("alt");
    if let Some(oid) = org_id {
        if alt.logged_in && alt.org_id == oid && (!def.logged_in || def.org_id != oid) {
            return "alt";
        }
        if def.logged_in && def.org_id == oid {
            return "default";
        }
    }
    if !def.logged_in && alt.logged_in {
        return "alt";
    }
    "default"
}

fn attach_shell_cmd(slot: &str, bg_id: &str, org_name: &str, cwd: &str) -> Option<String> {
    let cbin = claude_bin_opt()?;
    let env_prefix = if slot == "alt" {
        format!("CLAUDE_CONFIG_DIR={} ", shell_quote(&alt_dir().to_string_lossy()))
    } else {
        String::new()
    };
    Some(format!(
        "cd {} 2>/dev/null || true; printf '\\033[1;32m[자동 연결됨]\\033[0m 계정: %s | 세션: %s\\n\\n' {} {}; {}{} attach {}; exec $SHELL",
        shell_quote(cwd),
        shell_quote(org_name),
        shell_quote(bg_id),
        env_prefix,
        shell_quote(&cbin.to_string_lossy()),
        shell_quote(bg_id),
    ))
}

fn spawn_detached(cmd: &mut Command) -> Result<(), String> {
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

fn open_attached_terminal(slot: &str, bg_id: &str, org_name: &str, title: &str, cwd: &str) -> bool {
    let Some(inner_cmd) = attach_shell_cmd(slot, bg_id, org_name, cwd) else {
        return false;
    };
    let win_title = format!("[Claude · {}] {} ({})", org_name, title, bg_id);

    if which_bin("osascript").is_some() && cfg!(target_os = "macos") {
        let script = format!(
            "tell application \"Terminal\" to do script {}",
            applescript_quote(&format!("bash -lc {}", shell_quote(&inner_cmd)))
        );
        let mut cmd = Command::new("osascript");
        cmd.arg("-e").arg(&script);
        match spawn_detached(&mut cmd) {
            Ok(()) => {
                log(&format!("터미널 창 자동 오픈 완료: {}", win_title));
                return true;
            }
            Err(e) => log(&format!("macOS Terminal 오픈 실패: {}", e)),
        }
    }

    if which_bin("gnome-terminal").is_some() {
        let mut cmd = Command::new("gnome-terminal");
        cmd.arg(format!("--title={}", win_title))
            .arg("--")
            .arg("bash")
            .arg("-lc")
            .arg(&inner_cmd);
        match spawn_detached(&mut cmd) {
            Ok(()) => {
                log(&format!("데스크톱 터미널 창 자동 오픈 완료: {}", win_title));
                return true;
            }
            Err(e) => log(&format!("gnome-terminal 오픈 실패: {}", e)),
        }
    }

    log("터미널 창을 열 프로그램을 찾지 못했습니다 (macOS Terminal 또는 gnome-terminal).");
    false
}

fn extract_bg_id(text: &str) -> Option<String> {
    let needle = "backgrounded · ";
    if let Some(idx) = text.find(needle) {
        let rest = &text[idx + needle.len()..];
        let id: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if id.len() >= 6 {
            return Some(id);
        }
    }
    None
}

fn perform_failover(jsonl_path: &Path, limit_text: &str, shared_state: &Arc<Mutex<Value>>) {
    let Some(cbin) = claude_bin_opt() else {
        return;
    };
    let meta = inspect_session_file(jsonl_path);
    let src_slot = detect_slot_fast(meta.org_id.as_deref());
    let src_auth = read_auth_fast(src_slot);
    let src_org = meta
        .org_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if src_auth.org_id.is_empty() { src_slot.to_string() } else { src_auth.org_id.clone() });
    let src_org_name = src_auth.org_name.clone();

    let until_ts = parse_cooldown_until(limit_text);
    let until_str = fmt_local(until_ts);
    if let Ok(mut st) = shared_state.lock() {
        if let Some(cds) = st.as_obj_mut().and_then(|o| o.get_mut("org_cooldowns")).and_then(|v| v.as_obj_mut()) {
            let mut e = BTreeMap::new();
            e.insert("orgName".into(), Value::Str(src_org_name.clone()));
            e.insert("until".into(), Value::Num(until_ts));
            e.insert("until_str".into(), Value::Str(until_str.clone()));
            e.insert("reason".into(), Value::Str(limit_text.chars().take(160).collect()));
            cds.insert(src_org.clone(), Value::Obj(e));
        }
        if let Some(ws) = st.as_obj_mut().and_then(|o| o.get_mut("window_sync")).and_then(|v| v.as_obj_mut()) {
            if let Some(cur) = ws.get_mut(&src_org).and_then(|v| v.as_obj_mut()) {
                cur.insert("expires_at".into(), Value::Num(until_ts));
            }
        }
        save_state_locked(&mut st);
    }

    log(&format!(
        "한도 도달 감지! session={} src_slot={} org={} ({})",
        meta.session_id, src_slot, src_org_name, limit_text
    ));

    let dst_slot = if src_slot == "default" { "alt" } else { "default" };
    let dst_auth = read_auth_fast(dst_slot);

    // 예비 슬롯이 비어 있거나 같은 조직이면 전환하지 않는다.
    // 세션 파일의 예전 조직 ID와 슬롯 자격 증명이 달라도, 두 슬롯 자격 증명이 같으면 같은 계정이다.
    let same_slot_org = !src_auth.org_id.is_empty() && src_auth.org_id == dst_auth.org_id;
    if !dst_auth.logged_in || same_slot_org || (!src_org.is_empty() && dst_auth.org_id == src_org) {
        let has_agy = agy_bin_opt().is_some();
        let hint = if same_slot_org {
            "두 슬롯이 같은 Claude 조직이라 자동 전환을 생략했습니다. 다른 계정은 'claude-failover login-alt'."
        } else if has_agy {
            "등록된 예비 Claude 계정이 없어 자동 전환을 생략했습니다 (Antigravity 사용 가능, 예비 Claude 추가는 'claude-failover login-alt')."
        } else {
            "등록된 예비 Claude 계정이 없습니다 (예비 계정 추가 시 'claude-failover login-alt')."
        };
        log(&format!("단일 Claude 계정 환경 — 전환 생략: {}", hint));
        notify("Claude 사용량 한도 도달", hint, true);
        return;
    }

    for ag in list_agents(src_slot) {
        let same = ag.get("sessionId").and_then(|x| x.as_str()) == Some(meta.session_id.as_str());
        let is_bg = ag.get("kind").and_then(|x| x.as_str()) == Some("background");
        if same && is_bg {
            if let Some(id) = ag.get("id").and_then(|x| x.as_str()) {
                log(&format!("기존 백그라운드 세션 정지: {} ({})", id, src_slot));
                let mut cmd = Command::new(&cbin);
                configure_slot_cmd(&mut cmd, src_slot);
                let _ = cmd.args(["stop", id]).output();
            }
        }
    }

    let dst_org = if dst_auth.org_id.is_empty() { dst_slot.to_string() } else { dst_auth.org_id.clone() };
    let dst_org_name = dst_auth.org_name.clone();

    if let Ok(st) = shared_state.lock() {
        if let Some(cd) = st.get("org_cooldowns").and_then(|m| m.get(&dst_org)) {
            if cd.get("until").and_then(|x| x.as_f64()).unwrap_or(0.0) > now_ts() {
                let ustr = cd.get("until_str").and_then(|x| x.as_str()).unwrap_or("");
                let msg = format!(
                    "두 계정({}, {}) 모두 한도 쿨다운 중입니다 (해제: {}).",
                    src_org_name, dst_org_name, ustr
                );
                log(&msg);
                notify("Claude 두 계정 모두 한도 도달", &msg, true);
                return;
            }
        }
    }

    let prompt = format!(
        "이전 계정({})이 사용량 한도에 도달해 예비 계정({})으로 자동 전환했습니다. 방금 멈췄던 지점부터 그대로 이어서 작업을 진행해 주세요.",
        src_org_name, dst_org_name
    );
    let cwd = if Path::new(&meta.cwd).is_dir() {
        meta.cwd.clone()
    } else {
        home_dir().to_string_lossy().into_owned()
    };

    log(&format!(
        "슬롯 '{}'({})로 세션 자동 재개 실행: cwd={} model={}",
        dst_slot, dst_org_name, cwd, meta.model
    ));
    let mut cmd = Command::new(&cbin);
    configure_slot_cmd(&mut cmd, dst_slot);
    cmd.current_dir(&cwd).args([
        "--bg",
        "--resume",
        &meta.session_id,
        "--model",
        &meta.model,
        "--effort",
        "xhigh",
        "--permission-mode",
        "bypassPermissions",
        &prompt,
    ]);
    let combined = match cmd.output() {
        Ok(o) => format!(
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(e) => {
            log(&format!("세션 재개 명령 실행 실패: {}", e));
            return;
        }
    };

    let Some(new_bg_id) = extract_bg_id(&combined) else {
        log(&format!("세션 재개 출력에서 백그라운드 ID 미발견: {}", combined.trim()));
        notify("Claude 자동 재개 실패", &combined.trim().chars().take(200).collect::<String>(), true);
        return;
    };

    if let Ok(mut st) = shared_state.lock() {
        mark_window_active(&mut st, &dst_org, &dst_org_name, &format!("failover_resume({})", dst_slot));
    }
    log(&format!(
        "자동 전환 및 백그라운드 재개 성공: {} -> {} ({})",
        &meta.session_id.chars().take(8).collect::<String>(),
        new_bg_id,
        dst_org_name
    ));
    notify(
        &format!("Claude 계정 자동 전환 완료 → {}", dst_org_name),
        &format!("세션({})을 이어받아 새 터미널 창으로 자동 연결했습니다.", new_bg_id),
        false,
    );
    open_attached_terminal(dst_slot, &new_bg_id, &dst_org_name, &meta.title, &cwd);
}

fn inspect_claude_line(line: &str) -> (bool, Option<String>, Option<String>, Option<String>) {
    if !line.trim_start().starts_with('{') {
        return (false, None, None, None);
    }
    let Ok(d) = json::parse(line) else {
        return (false, None, None, None);
    };
    let t = d.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let org_id = if t == "bridge-session" || t == "session-owner" {
        d.get("ownerOrganizationUuid")
            .or_else(|| d.get("organizationUuid"))
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    } else {
        None
    };
    let is_activity = t == "user" || t == "api-request";
    if t != "assistant" {
        return (is_activity, org_id, None, None);
    }
    let Some(msg) = d.get("message") else {
        return (is_activity, org_id, None, None);
    };
    let msg_id = d
        .get("uuid")
        .or_else(|| msg.get("id"))
        .or_else(|| d.get("timestamp"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let mut texts = Vec::new();
    if let Some(s) = msg.get("content").and_then(|x| x.as_str()) {
        texts.push(s.to_string());
    } else if let Some(arr) = msg.get("content").and_then(|x| x.as_arr()) {
        for item in arr {
            if item.get("type").and_then(|x| x.as_str()) == Some("text") {
                if let Some(s) = item.get("text").and_then(|x| x.as_str()) {
                    texts.push(s.to_string());
                }
            }
        }
    }
    let joined = texts.join("\n").trim().to_string();
    if joined.is_empty() {
        return (is_activity, org_id, None, None);
    }
    if contains_limit_pattern(&joined) {
        let uid = msg_id.unwrap_or_else(|| joined.chars().take(60).collect());
        return (true, org_id, Some(joined), Some(uid));
    }
    (true, org_id, None, None)
}

fn process_claude_jsonl_delta(
    path: &Path,
    shared_state: &Arc<Mutex<Value>>,
    saw_origin: &mut Option<&'static str>,
) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let sz = meta.len();
    let key = path.to_string_lossy().into_owned();

    let prev = if let Ok(st) = shared_state.lock() {
        st.get("offsets").and_then(|o| o.get(&key)).and_then(|x| x.as_u64())
    } else {
        None
    };

    let start = match prev {
        Some(p) if p <= sz => p,
        _ => 0,
    };
    if sz == start {
        return;
    }

    let Ok(mut f) = File::open(path) else {
        return;
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return;
    };
    let mut buf = Vec::with_capacity((sz - start) as usize);
    if f.read_to_end(&mut buf).is_err() {
        return;
    }

    if let Ok(mut st) = shared_state.lock() {
        if let Some(offs) = st.as_obj_mut().and_then(|o| o.get_mut("offsets")).and_then(|v| v.as_obj_mut()) {
            offs.insert(key, Value::Num(sz as f64));
        }
    }

    let session_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut last_org: Option<String> = None;
    let mut has_activity = false;

    let chunk = String::from_utf8_lossy(&buf);
    for raw_line in chunk.lines() {
        let (is_act, org_id, limit_text, event_uid) = inspect_claude_line(raw_line);
        if org_id.is_some() {
            last_org = org_id;
        }
        if is_act {
            has_activity = true;
        }
        if let (Some(lt), Some(uid)) = (limit_text, event_uid) {
            let dedup_key = format!("{}:{}", session_id, uid);
            let already = if let Ok(mut st) = shared_state.lock() {
                let exists = st
                    .get("handled_events")
                    .and_then(|v| v.as_arr())
                    .map(|arr| arr.iter().any(|x| x.as_str() == Some(dedup_key.as_str())))
                    .unwrap_or(false);
                if !exists {
                    if let Some(arr) = st
                        .as_obj_mut()
                        .and_then(|o| o.get_mut("handled_events"))
                        .and_then(|v| v.as_arr_mut())
                    {
                        arr.push(Value::Str(dedup_key));
                    }
                    save_state_locked(&mut st);
                }
                exists
            } else {
                true
            };
            if !already {
                perform_failover(path, &lt, shared_state);
            }
        }
    }

    if has_activity && saw_origin.is_none() {
        let resolved_org = last_org.or_else(|| inspect_session_file(path).org_id);
        *saw_origin = Some(detect_slot_fast(resolved_org.as_deref()));
    }
}

fn process_agy_transcript_delta(
    path: &Path,
    shared_state: &Arc<Mutex<Value>>,
    saw_origin: &mut Option<&'static str>,
) {
    if AGY_SELF_PING.load(Ordering::SeqCst) {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let sz = meta.len();
    let key = path.to_string_lossy().into_owned();

    let prev = if let Ok(st) = shared_state.lock() {
        st.get("offsets").and_then(|o| o.get(&key)).and_then(|x| x.as_u64())
    } else {
        None
    };
    let start = match prev {
        Some(p) if p <= sz => p,
        _ => 0,
    };
    if sz == start {
        return;
    }

    let Ok(mut f) = File::open(path) else {
        return;
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity((sz - start) as usize);
    if f.read_to_end(&mut buf).is_err() {
        return;
    }

    if let Ok(mut st) = shared_state.lock() {
        if let Some(offs) = st.as_obj_mut().and_then(|o| o.get_mut("offsets")).and_then(|v| v.as_obj_mut()) {
            offs.insert(key, Value::Num(sz as f64));
        }
    }

    let chunk = String::from_utf8_lossy(&buf);
    for raw_line in chunk.lines() {
        if raw_line.contains("Reply with 1 char: .") {
            continue;
        }
        if raw_line.contains("\"USER_INPUT\"") || raw_line.contains("\"PLANNER_RESPONSE\"") {
            if saw_origin.is_none() {
                *saw_origin = Some("agy");
            }
            break;
        }
    }
}

fn register_agy_conv_watch(watcher: &mut DirWatcher, conv_dir: &Path, offs: Option<&mut BTreeMap<String, Value>>) {
    let sys_dir = conv_dir.join(".system_generated");
    let logs_dir = sys_dir.join("logs");
    if conv_dir.is_dir() {
        watcher.watch_dir(conv_dir);
    }
    if sys_dir.is_dir() {
        watcher.watch_dir(&sys_dir);
    }
    if logs_dir.is_dir() {
        watcher.watch_dir(&logs_dir);
        let tr = logs_dir.join("transcript.jsonl");
        if let (Some(map), Ok(m)) = (offs, tr.metadata()) {
            map.insert(tr.to_string_lossy().into_owned(), Value::Num(m.len() as f64));
        }
    }
}

fn run_daemon() -> i32 {
    ensure_alt_profile();
    let shared_state = Arc::new(Mutex::new(load_state()));

    let mut watcher = match DirWatcher::new() {
        Ok(w) => w,
        Err(e) => {
            log(&format!("파일 감시 초기화 실패 ({}): {}", WATCH_BACKEND, e));
            return 1;
        }
    };

    let claude_root = claude_projects_dir();
    let agy_root = agy_brain_dir();

    if let Ok(mut st) = shared_state.lock() {
        if let Some(offs) = st.as_obj_mut().and_then(|o| o.get_mut("offsets")).and_then(|v| v.as_obj_mut()) {
            // 1) Claude 프로젝트 폴더 감시 (설치/존재 시에만, 없으면 상위 ~/.claude 생길 때도 대비)
            if claude_bin_opt().is_some() || default_dir().exists() {
                let _ = fs::create_dir_all(&claude_root);
                watcher.watch_dir(&claude_root);
                if let Ok(rd) = fs::read_dir(&claude_root) {
                    for entry in rd.flatten() {
                        let dir = entry.path();
                        if dir.is_dir() {
                            watcher.watch_dir(&dir);
                            if let Ok(sub) = fs::read_dir(&dir) {
                                for f_ent in sub.flatten() {
                                    let p = f_ent.path();
                                    if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                                        if let Ok(m) = p.metadata() {
                                            offs.insert(p.to_string_lossy().into_owned(), Value::Num(m.len() as f64));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 2) Antigravity 대화 폴더 감시 (안티그래비티 단독 환경 포함 양방향 지원)
            if agy_bin_opt().is_some() || agy_root.exists() {
                let _ = fs::create_dir_all(&agy_root);
                watcher.watch_dir(&agy_root);
                if let Ok(rd) = fs::read_dir(&agy_root) {
                    for entry in rd.flatten() {
                        let conv_dir = entry.path();
                        if conv_dir.is_dir() {
                            register_agy_conv_watch(&mut watcher, &conv_dir, Some(offs));
                        }
                    }
                }
            }
        }
        save_state_locked(&mut st);
    }

    log(&format!(
        "claude-auto-failover 데몬 시작 완료 ({}, 설치된 도구 자동 감지 · 양방향 동기화)",
        WATCH_BACKEND
    ));
    if let Some(name) = same_account_org() {
        log(&format!(
            "두 슬롯이 같은 Claude 조직('{}')입니다. 1글자 동기화와 자동 전환은 생략됩니다. 다른 계정은 'claude-failover login-alt'.",
            name
        ));
    }
    trigger_boot_warmup_all(&shared_state);

    let mut last_real_activity_ts: f64 = 0.0;

    loop {
        let events = watcher.wait_events(30_000);
        let mut saw_origin: Option<&'static str> = None;

        if !events.is_empty() {
            let mut claude_files = HashSet::new();
            let mut agy_files = HashSet::new();

            for path in events {
                let p_str = path.to_string_lossy();
                if path.is_dir() {
                    if p_str.starts_with(&*agy_root.to_string_lossy()) {
                        register_agy_conv_watch(&mut watcher, &path, None);
                        watcher.watch_dir(&path);
                    } else {
                        watcher.watch_dir(&path);
                    }
                } else if p_str.ends_with("/transcript.jsonl") && p_str.starts_with(&*agy_root.to_string_lossy()) {
                    agy_files.insert(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && p_str.starts_with(&*claude_root.to_string_lossy())
                {
                    claude_files.insert(path);
                }
            }

            for p in claude_files {
                process_claude_jsonl_delta(&p, &shared_state, &mut saw_origin);
            }
            for p in agy_files {
                process_agy_transcript_delta(&p, &shared_state, &mut saw_origin);
            }
        }

        if let Some(origin) = saw_origin {
            last_real_activity_ts = now_ts();
            trigger_sync_async(origin, &shared_state);
        } else if now_ts() - last_real_activity_ts <= 1800.0 {
            let now = now_ts();
            let active_origin = if let Ok(st) = shared_state.lock() {
                let ws = st.get("window_sync");
                let mut found: Option<&'static str> = None;
                for slot in ["default", "alt"] {
                    let auth = read_auth_fast(slot);
                    if auth.installed && auth.logged_in && !auth.org_id.is_empty() {
                        if let Some(entry) = ws.and_then(|m| m.get(&auth.org_id)) {
                            let exp = entry.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0);
                            let src = entry.get("source").and_then(|x| x.as_str()).unwrap_or("");
                            if exp > now && (src.starts_with("active_session") || src.starts_with("failover_resume")) {
                                found = Some(slot);
                                break;
                            }
                        }
                    }
                }
                if found.is_none() && agy_bin_opt().is_some() {
                    if let Some(entry) = ws.and_then(|m| m.get(AGY_GEMINI_KEY)) {
                        let exp = entry.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0);
                        let src = entry.get("source").and_then(|x| x.as_str()).unwrap_or("");
                        if exp > now && src.starts_with("active_session") {
                            found = Some("agy");
                        }
                    }
                }
                found
            } else {
                None
            };
            if let Some(origin) = active_origin {
                trigger_sync_async(origin, &shared_state);
            }
        }
    }
}

fn fmt_ws_badge(st: &Value, key: &str, now: f64) -> String {
    st.get("window_sync")
        .and_then(|m| m.get(key))
        .filter(|e| e.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
        .map(|e| {
            let s = e.get("started_str").and_then(|x| x.as_str()).unwrap_or("");
            let ex = e.get("expires_str").and_then(|x| x.as_str()).unwrap_or("");
            let src = e.get("source").and_then(|x| x.as_str()).unwrap_or("");
            let s_hm = if s.len() >= 16 { &s[11..16] } else { s };
            let e_hm = if ex.len() >= 16 { &ex[11..16] } else { ex };
            format!("[5h 타이머 가동중: {} ~ {} ({})]", s_hm, e_hm, src)
        })
        .unwrap_or_else(|| "[5h 타이머 대기]".into())
}

fn cmd_status() -> i32 {
    ensure_alt_profile();
    let st = load_state();
    let now = now_ts();
    println!("=== Claude & Antigravity 5시간 윈도우 상태 (Rust Universal) ===");

    if claude_bin_opt().is_none() {
        println!("  • claude  : 미설치 (건너뜀 — Antigravity 단독 모드로 동작)");
    } else {
        for (slot, path) in [("default", default_dir()), ("alt", alt_dir())] {
            let info = read_auth_fast(slot);
            let cd_txt = st
                .get("org_cooldowns")
                .and_then(|m| m.get(&info.org_id))
                .filter(|e| e.get("until").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
                .and_then(|e| e.get("until_str").and_then(|x| x.as_str()))
                .map(|u| format!(" | [쿨다운 ~ {}]", u))
                .unwrap_or_default();

            if info.logged_in {
                let ws_txt = fmt_ws_badge(&st, &info.org_id, now);
                let email = if info.email.is_empty() { "-".to_string() } else { info.email };
                println!(
                    "  • {:7} ({}): 로그인됨 | 계정={} | 조직={} | 유형={} | {}{}",
                    slot,
                    path.display(),
                    email,
                    info.org_name,
                    info.sub_type,
                    ws_txt,
                    cd_txt
                );
            } else {
                println!(
                    "  • {:7} ({}): 미사용 (단일 계정 모드 — 예비 계정 추가 시 'claude-failover login-alt')",
                    slot,
                    path.display()
                );
            }
        }
        if let Some(name) = same_account_org() {
            println!(
                "  • 두 슬롯이 같은 조직('{}')입니다. 1글자 동기화와 자동 전환은 나가지 않습니다. 다른 계정으로 'claude-failover login-alt'",
                name
            );
        }
    }

    match agy_bin_opt() {
        Some(bin) => {
            for slot in ["agy", "agy-alt"] {
                let key = agy_slot_key(slot);
                let auth = read_agy_auth_fast(slot);
                let ws_txt = fmt_ws_badge(&st, key, now);
                let cd_txt = st
                    .get("org_cooldowns")
                    .and_then(|m| m.get(key))
                    .filter(|e| e.get("until").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
                    .and_then(|e| e.get("until_str").and_then(|x| x.as_str()))
                    .map(|u| format!(" | [보류 ~ {}]", u))
                    .unwrap_or_default();
                if auth.logged_in {
                    let email = if auth.email.is_empty() {
                        "-".to_string()
                    } else {
                        auth.email
                    };
                    let where_bit = if slot == "agy-alt" {
                        agy_alt_home().display().to_string()
                    } else {
                        bin.display().to_string()
                    };
                    println!(
                        "  • {:7} ({}): 로그인됨 | 계정={} | 모델=gemini-4-hydrogen-low | {}{}",
                        slot, where_bit, email, ws_txt, cd_txt
                    );
                } else if slot == "agy-alt" {
                    println!(
                        "  • {:7} ({}): 미사용 (2번째 Antigravity — 'claude-failover login-agy-alt')",
                        slot,
                        agy_alt_home().display()
                    );
                } else {
                    println!(
                        "  • {:7} ({}): 설치됨·미로그인 | 모델=gemini-4-hydrogen-low | {}{}",
                        slot,
                        bin.display(),
                        ws_txt,
                        cd_txt
                    );
                }
            }
        }
        None => {
            println!("  • agy     : 미설치 (건너뜀 — Claude 전용 모드로 동작)");
        }
    }
    0
}

fn cmd_doctor() -> i32 {
    println!("claude-failover {} / {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
    println!("감시 방식: {}", WATCH_BACKEND);
    match claude_bin_opt() {
        Some(p) => println!("claude: {}", p.display()),
        None => println!("claude: 없음"),
    }
    match agy_bin_opt() {
        Some(p) => println!("agy: {}", p.display()),
        None => println!("agy: 없음"),
    }
    let code = cmd_status();
    let uid = libc_getuid();
    if cfg!(target_os = "macos") {
        let label = format!("gui/{}/com.claude.failover", uid);
        let out = Command::new("launchctl").args(["print", &label]).output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let state = text
                    .lines()
                    .find(|l| l.contains("state ="))
                    .map(|l| l.trim())
                    .unwrap_or("launchd 등록됨");
                println!("서비스: {}", state);
            }
            _ => println!("서비스: 미등록 (저장소에서 ./install.sh)"),
        }
    } else if which_bin("systemctl").is_some() {
        let out = Command::new("systemctl")
            .args(["--user", "is-active", "claude-auto-failover.service"])
            .output();
        match out {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                println!(
                    "서비스: {}",
                    if s.is_empty() { "알 수 없음".into() } else { s }
                );
            }
            Err(_) => println!("서비스: 확인 실패"),
        }
    }
    code
}

fn libc_getuid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

fn cmd_login_alt() -> i32 {
    if claude_bin_opt().is_none() {
        eprintln!("이 PC에는 claude CLI가 설치되어 있지 않습니다.");
        return 1;
    }
    ensure_alt_profile();
    let def = read_auth_fast("default");
    if def.logged_in {
        println!("현재 기본(default) 슬롯 조직: {} ({})", def.org_name, def.sub_type);
    }
    println!("예비(alt) 슬롯에 계정을 로그인하고 5시간 타이머 동기화를 점검합니다...");
    run_login_browser("alt");
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    sync_all_companions("all".into(), shared);
    cmd_status()
}

fn cmd_sync_from(src: &str) -> i32 {
    ensure_alt_profile();
    ensure_agy_alt_profile();
    let origin = match src {
        "alt" | "pro" => "alt",
        "agy" | "gemini" => "agy",
        "agy-alt" => "agy-alt",
        _ => "default",
    };
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    sync_all_companions(origin.into(), shared);
    0
}

fn cmd_warmup() -> i32 {
    ensure_alt_profile();
    ensure_agy_alt_profile();
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    sync_all_companions("all".into(), shared);
    cmd_status()
}

/// 매일 06:00/11:01/16:02/21:03 루틴: 개인(default) + 조직(alt) + Antigravity×2 각 1토큰.
/// 이미 5h 윈도우가 열려 있어도 보낸다. API 한도 쿨다운만 건너뛴다.
fn cmd_warmup_daily() -> i32 {
    ensure_alt_profile();
    ensure_agy_alt_profile();
    let shared = Arc::new(Mutex::new(load_state()));
    log("[일일 워밍업] 개인·조직·Antigravity(×2)에 1토큰씩 전송 시작");
    let mut seen_orgs = HashSet::new();
    let mut sent = Vec::new();
    for slot in ["default", "alt"] {
        let auth = read_auth_fast(slot);
        if !auth.logged_in || auth.org_id.is_empty() || !seen_orgs.insert(auth.org_id.clone()) {
            continue;
        }
        let label = if auth.sub_type.eq_ignore_ascii_case("team") || auth.org_name.to_lowercase().contains("team") {
            format!("조직({})", auth.org_name)
        } else {
            format!("개인({})", auth.org_name)
        };
        if warmup_claude_slot(slot, &shared, "daily_haiku_warmup", false, true) {
            sent.push(label);
        }
    }
    for label in warmup_all_agy(&shared, "daily_warmup(gemini-hydrogen-low)", false, true) {
        sent.push(label);
    }
    if sent.is_empty() {
        log("[일일 워밍업] 전송된 슬롯 없음 (미설치/미로그인 또는 쿨다운)");
    } else {
        log(&format!("[일일 워밍업] 완료: {}", sent.join(", ")));
        notify(
            "일일 1토큰 워밍업",
            &format!("{}에 1토큰씩 보냈습니다.", sent.join(", ")),
            false,
        );
    }
    cmd_status()
}

fn cmd_login_agy_alt() -> i32 {
    if agy_bin_opt().is_none() {
        eprintln!("이 PC에는 agy CLI가 설치되어 있지 않습니다.");
        return 1;
    }
    ensure_agy_alt_profile();
    let alt_kc = agy_alt_keychain();
    println!("Antigravity 예비(alt) keychain: {}", alt_kc.display());
    println!("기본 계정은 login keychain에 그대로 두고,");
    println!("여기서는 alt keychain에만 두 번째 Google 계정을 저장합니다 (시크릿 창 권장).");
    println!("로그인 완료 후 세션을 종료(Ctrl+C 또는 exit)하면 됩니다.");
    let Some(bin) = agy_bin_opt() else {
        return 1;
    };
    // 검색 목록을 alt 전용으로 잠시 바꿔 go-keyring 이 alt keychain 에 기록하게 함.
    let status = with_agy_slot_keychains("agy-alt", || {
        let mut cmd = Command::new(&bin);
        configure_agy_cmd(&mut cmd, "agy-alt");
        cmd.status()
    });
    // 로그인 직후 keychain → mirror 동기화만 (워밍업은 아래에서)
    let warmup_script = home_dir().join(".local/bin/claude-failover-daily-warmup");
    if warmup_script.is_file() {
        let _ = Command::new(&warmup_script)
            .arg("--sync-only")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", home_dir().join(".local/bin").display()),
            )
            .status();
    }
    match status {
        Ok(s) if s.success() => {
            let shared = Arc::new(Mutex::new(load_state()));
            let _ = warmup_agy_gemini("agy-alt", &shared, "login_agy_alt_warmup", false, true);
            cmd_status()
        }
        Ok(s) => {
            eprintln!(
                "agy alt 로그인 종료 코드: {:?} (자격 증명 저장 여부는 status 참고)",
                s.code()
            );
            let shared = Arc::new(Mutex::new(load_state()));
            let _ = warmup_agy_gemini("agy-alt", &shared, "login_agy_alt_warmup", false, true);
            cmd_status();
            1
        }
        Err(e) => {
            eprintln!("agy alt 실행 실패: {}", e);
            1
        }
    }
}

fn cmd_open(target_id: Option<&str>) -> i32 {
    if claude_bin_opt().is_none() {
        println!("이 PC에는 claude CLI가 설치되어 있지 않습니다.");
        return 1;
    }
    ensure_alt_profile();
    let mut best: Option<(u64, &'static str, Value)> = None;
    for slot in ["default", "alt"] {
        if !read_auth_fast(slot).logged_in {
            continue;
        }
        for ag in list_agents(slot) {
            if ag.get("kind").and_then(|x| x.as_str()) != Some("background") {
                continue;
            }
            let Some(id) = ag.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            let sid = ag.get("sessionId").and_then(|x| x.as_str()).unwrap_or("");
            if let Some(tid) = target_id {
                if id != tid && !sid.starts_with(tid) {
                    continue;
                }
            } else {
                let st = ag.get("state").and_then(|x| x.as_str()).unwrap_or("");
                if st != "working" && st != "idle" {
                    continue;
                }
            }
            let started = ag.get("startedAt").and_then(|x| x.as_u64()).unwrap_or(0);
            if best.as_ref().map(|b| started > b.0).unwrap_or(true) {
                best = Some((started, slot, ag));
            }
        }
    }
    let Some((_, slot, ag)) = best else {
        println!("열 수 있는 실행 중인 백그라운드 세션을 찾지 못했습니다.");
        return 1;
    };
    let info = read_auth_fast(slot);
    let id = ag.get("id").and_then(|x| x.as_str()).unwrap_or("");
    let name = ag.get("name").and_then(|x| x.as_str()).unwrap_or(id);
    let cwd = ag
        .get("cwd")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| home_dir().to_string_lossy().into_owned());
    if open_attached_terminal(slot, id, &info.org_name, name, &cwd) { 0 } else { 1 }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match args.get(1).map(|s| s.as_str()) {
        Some("daemon") => run_daemon(),
        Some("login-alt") => cmd_login_alt(),
        Some("login-agy-alt") => cmd_login_agy_alt(),
        Some("warmup") => cmd_warmup(),
        Some("warmup-daily") => cmd_warmup_daily(),
        Some("sync-from") => cmd_sync_from(args.get(2).map(|s| s.as_str()).unwrap_or("default")),
        Some("open") => cmd_open(args.get(2).map(|s| s.as_str())),
        Some("status") | None => cmd_status(),
        Some("doctor") => cmd_doctor(),
        Some("-h") | Some("--help") => {
            println!("사용법: claude-failover [status|doctor|daemon|login-alt|login-agy-alt|warmup|warmup-daily|sync-from <default|alt|agy|agy-alt>|open [id]]");
            0
        }
        Some(other) => {
            eprintln!("알 수 없는 명령: {}", other);
            1
        }
    };
    std::process::exit(code);
}
