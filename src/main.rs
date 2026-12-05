mod inotify_sys;
mod json;

use inotify_sys::{InotifyWatcher, IN_CREATE, IN_MODIFY, IN_MOVED_TO};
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
const LOGIN_PROMPT_RETRY_SEC: f64 = 6.0 * 3600.0;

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
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/home/pa12".into()))
}

fn claude_bin() -> String {
    home_dir().join(".local/bin/claude").to_string_lossy().into_owned()
}

fn agy_bin() -> PathBuf {
    home_dir().join(".local/bin/agy")
}

const AGY_GEMINI_KEY: &str = "agy-gemini";
const AGY_GEMINI_NAME: &str = "Antigravity Gemini";

fn default_dir() -> PathBuf {
    home_dir().join(".claude")
}

fn alt_dir() -> PathBuf {
    home_dir().join(".claude-profiles/alt")
}

fn projects_dir() -> PathBuf {
    default_dir().join("projects")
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

fn which_bin(name: &str) -> Option<PathBuf> {
    let path_var = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    for dir in path_var.split(':') {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn notify(title: &str, body: &str, critical: bool) {
    if which_bin("notify-send").is_none() {
        return;
    }
    let mut cmd = Command::new("notify-send");
    cmd.arg("-a").arg("Claude Auto-Failover");
    if critical {
        cmd.arg("-u").arg("critical");
    }
    cmd.arg(title).arg(body);
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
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
    logged_in: bool,
    email: String,
    org_id: String,
    org_name: String,
    sub_type: String,
}

/// 로컬 메타파일만 직접 읽어 0 서브프로세스·0 KB 스파이크로 인증 상태 판별.
/// 토큰 원문은 절대 로그/출력하지 않음.
fn read_auth_fast(slot: &str) -> AuthInfo {
    ensure_alt_profile();
    let (cfg_path, cred_path) = if slot == "alt" {
        (alt_dir().join(".claude.json"), alt_dir().join(".credentials.json"))
    } else {
        (home_dir().join(".claude.json"), default_dir().join(".credentials.json"))
    };

    let mut info = AuthInfo::default();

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

    if let Ok(raw) = fs::read_to_string(&cfg_path) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(oa) = v.get("oauthAccount") {
                if let Some(s) = oa.get("emailAddress").and_then(|x| x.as_str()) {
                    info.email = s.to_string();
                }
                let cfg_org_id = oa.get("organizationUuid").and_then(|x| x.as_str()).unwrap_or("");
                if info.org_id.is_empty() && !cfg_org_id.is_empty() {
                    info.org_id = cfg_org_id.to_string();
                }
                if cfg_org_id.is_empty() || cfg_org_id == info.org_id {
                    if let Some(s) = oa.get("organizationName").and_then(|x| x.as_str()) {
                        info.org_name = s.to_string();
                    }
                }
                if info.sub_type.is_empty() {
                    if let Some(s) = oa.get("organizationType").and_then(|x| x.as_str()) {
                        info.sub_type = s.trim_start_matches("claude_").to_string();
                    }
                }
            }
        }
    }

    if info.org_name.is_empty() {
        info.org_name = if !info.sub_type.is_empty() {
            format!("{}({})", slot, info.sub_type)
        } else {
            slot.to_string()
        };
    }
    info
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
                obj.entry("last_login_prompt_ts".into()).or_insert(Value::Num(0.0));
                return v;
            }
        }
    }
    let mut m = BTreeMap::new();
    m.insert("offsets".into(), Value::Obj(BTreeMap::new()));
    m.insert("handled_events".into(), Value::Arr(Vec::new()));
    m.insert("org_cooldowns".into(), Value::Obj(BTreeMap::new()));
    m.insert("window_sync".into(), Value::Obj(BTreeMap::new()));
    m.insert("last_login_prompt_ts".into(), Value::Num(0.0));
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
        if let Some(cur) = ws.get(org_id) {
            if cur.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0) > now {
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
    let mut cmd = Command::new(claude_bin());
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

fn ping_agy_gemini_low() -> (bool, String) {
    let bin = agy_bin();
    if !bin.is_file() {
        return (false, "agy CLI not found".into());
    }
    let cur_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let local_bin = home_dir().join(".local/bin");

    let mut cmd = Command::new(&bin);
    cmd.env("PATH", format!("{}:{}", local_bin.display(), cur_path))
        .args([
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

    match cmd.output() {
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

            // 사이드바에 워밍업용 '.' 임시 대화가 남지 않도록 즉시 삭제
            if let Some(cid) = conv_id {
                let _ = Command::new(&bin)
                    .env("PATH", format!("{}:{}", local_bin.display(), cur_path))
                    .args(["conversations", "clean", "-y", &cid])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }

            (status_ok, combined)
        }
        Err(e) => (false, e.to_string()),
    }
}

fn warmup_agy_gemini(shared_state: &Arc<Mutex<Value>>, source_label: &str, send_toast: bool) -> bool {
    if !agy_bin().is_file() {
        return false;
    }
    let now = now_ts();
    let skip = if let Ok(st) = shared_state.lock() {
        let ws_ok = st
            .get("window_sync")
            .and_then(|m| m.get(AGY_GEMINI_KEY))
            .and_then(|e| e.get("expires_at"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        let cd_ok = st
            .get("org_cooldowns")
            .and_then(|m| m.get(AGY_GEMINI_KEY))
            .and_then(|e| e.get("until"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        ws_ok || cd_ok
    } else {
        true
    };
    if skip {
        return false;
    }

    log("[타이머 동기화] Antigravity Gemini(gemini-4-hydrogen-low)에 1글자 워밍업 호출 전송...");
    let (ok, out) = ping_agy_gemini_low();
    if ok {
        let mut exp_hhmm = String::new();
        if let Ok(mut st) = shared_state.lock() {
            mark_window_active(&mut st, AGY_GEMINI_KEY, AGY_GEMINI_NAME, source_label);
            if let Some(s) = st
                .get("window_sync")
                .and_then(|m| m.get(AGY_GEMINI_KEY))
                .and_then(|e| e.get("expires_str"))
                .and_then(|x| x.as_str())
            {
                if s.len() >= 16 {
                    exp_hhmm = s[11..16].to_string();
                }
            }
        }
        log(&format!(
            "[타이머 동기화] 성공! 'Antigravity Gemini' 5시간 한도 타이머 시작됨 (초기화 예정 ~ {}, 임시 대화 정리 완료)",
            exp_hhmm
        ));
        if send_toast {
            notify(
                "Antigravity Gemini 5시간 타이머 동기화",
                &format!("Gemini(Hydrogen-Low) 1글자 호출로 5시간 타이머를 함께 시작했습니다 (~{} 초기화).", exp_hhmm),
                false,
            );
        }
        true
    } else {
        let lower = out.to_ascii_lowercase();
        if lower.contains("quota") || lower.contains("limit") || lower.contains("exhausted") {
            let until_ts = now_ts() + 20.0 * 60.0;
            let until_str = fmt_local(until_ts);
            if let Ok(mut st) = shared_state.lock() {
                if let Some(cds) = st.as_obj_mut().and_then(|o| o.get_mut("org_cooldowns")).and_then(|v| v.as_obj_mut()) {
                    let mut e = BTreeMap::new();
                    e.insert("orgName".into(), Value::Str(AGY_GEMINI_NAME.into()));
                    e.insert("until".into(), Value::Num(until_ts));
                    e.insert("until_str".into(), Value::Str(until_str.clone()));
                    e.insert("reason".into(), Value::Str(out.chars().take(160).collect()));
                    cds.insert(AGY_GEMINI_KEY.into(), Value::Obj(e));
                }
                save_state_locked(&mut st);
            }
            log(&format!(
                "[타이머 동기화] Antigravity Gemini 한도 쿨다운 대기 (~{})",
                until_str
            ));
        } else {
            log(&format!(
                "[타이머 동기화] Antigravity Gemini 호출 실패: {}",
                out.chars().take(160).collect::<String>()
            ));
        }
        false
    }
}

fn run_login_browser(slot: &str) {
    let mut cmd = Command::new(claude_bin());
    configure_slot_cmd(&mut cmd, slot);
    cmd.args(["auth", "login", "--claudeai"]);
    let _ = cmd.status();
}

fn warmup_worker(src_slot: String, shared_state: Arc<Mutex<Value>>, allow_login_prompt: bool) {
    let src_auth = read_auth_fast(&src_slot);
    if src_auth.logged_in && !src_auth.org_id.is_empty() {
        if let Ok(mut st) = shared_state.lock() {
            mark_window_active(
                &mut st,
                &src_auth.org_id,
                &src_auth.org_name,
                &format!("active_session({})", src_slot),
            );
        }
    }

    let dst_slot = if src_slot == "default" { "alt" } else { "default" };
    let mut dst_auth = read_auth_fast(dst_slot);

    // Antigravity Gemini 5시간 타이머도 비어 있으면 함께 시작
    warmup_agy_gemini(&shared_state, "session_sync(gemini-hydrogen-low)", true);

    let same_org = !src_auth.org_id.is_empty() && dst_auth.org_id == src_auth.org_id;
    if !dst_auth.logged_in || same_org {
        let should_prompt = if allow_login_prompt {
            if let Ok(mut st) = shared_state.lock() {
                let last = st.get("last_login_prompt_ts").and_then(|x| x.as_f64()).unwrap_or(0.0);
                let now = now_ts();
                if now - last >= LOGIN_PROMPT_RETRY_SEC {
                    if let Some(o) = st.as_obj_mut() {
                        o.insert("last_login_prompt_ts".into(), Value::Num(now));
                    }
                    save_state_locked(&mut st);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if !should_prompt {
            WARMUP_BUSY.store(false, Ordering::SeqCst);
            return;
        }
        log(&format!("[타이머 동기화] 예비 슬롯('{}') 최초 1회 로그인 창 오픈", dst_slot));
        notify(
            "Claude 5시간 타이머 동시 시작 — 예비 계정 등록",
            "열린 Chrome 창에서 반대편 계정(개인 Pro 또는 Team)을 1회 로그인해 주시면 앞으로 두 계정의 5시간 한도 타이머가 자동으로 함께 시작됩니다.",
            false,
        );
        run_login_browser(dst_slot);
        dst_auth = read_auth_fast(dst_slot);
        if !dst_auth.logged_in || (!src_auth.org_id.is_empty() && dst_auth.org_id == src_auth.org_id) {
            log(&format!("[타이머 동기화] 예비 슬롯('{}') 로그인이 미완료되었거나 동일 조직이어서 대기합니다.", dst_slot));
            WARMUP_BUSY.store(false, Ordering::SeqCst);
            return;
        }
    }

    let now = now_ts();
    let skip = if let Ok(st) = shared_state.lock() {
        let ws_ok = st
            .get("window_sync")
            .and_then(|m| m.get(&dst_auth.org_id))
            .and_then(|e| e.get("expires_at"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        let cd_ok = st
            .get("org_cooldowns")
            .and_then(|m| m.get(&dst_auth.org_id))
            .and_then(|e| e.get("until"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            > now;
        ws_ok || cd_ok
    } else {
        true
    };

    if skip {
        WARMUP_BUSY.store(false, Ordering::SeqCst);
        return;
    }

    log(&format!(
        "[타이머 동기화] 첫 세션 감지 → 예비 계정('{}', {})에 Haiku-Low 1글자 호출 전송...",
        dst_auth.org_name, dst_slot
    ));
    let (ok, out) = ping_haiku_low(dst_slot);
    if ok {
        let mut exp_hhmm = String::new();
        if let Ok(mut st) = shared_state.lock() {
            mark_window_active(
                &mut st,
                &dst_auth.org_id,
                &dst_auth.org_name,
                &format!("haiku_low_warmup({})", dst_slot),
            );
            if let Some(s) = st
                .get("window_sync")
                .and_then(|m| m.get(&dst_auth.org_id))
                .and_then(|e| e.get("expires_str"))
                .and_then(|x| x.as_str())
            {
                if s.len() >= 16 {
                    exp_hhmm = s[11..16].to_string();
                }
            }
        }
        log(&format!(
            "[타이머 동기화] 성공! '{}' 5시간 한도 타이머 동시 시작됨 (초기화 예정 ~ {})",
            dst_auth.org_name, exp_hhmm
        ));
        notify(
            "Claude 5시간 타이머 동기화 완료",
            &format!(
                "예비 계정({})에 Haiku-Low 호출 1회를 보내 5시간 타이머를 함께 시작했습니다 (~{} 초기화).",
                dst_auth.org_name, exp_hhmm
            ),
            false,
        );
    } else if contains_limit_pattern(&out) {
        let until_ts = parse_cooldown_until(&out);
        let until_str = fmt_local(until_ts);
        if let Ok(mut st) = shared_state.lock() {
            if let Some(cds) = st.as_obj_mut().and_then(|o| o.get_mut("org_cooldowns")).and_then(|v| v.as_obj_mut()) {
                let mut e = BTreeMap::new();
                e.insert("orgName".into(), Value::Str(dst_auth.org_name.clone()));
                e.insert("until".into(), Value::Num(until_ts));
                e.insert("until_str".into(), Value::Str(until_str.clone()));
                e.insert("reason".into(), Value::Str(out.chars().take(160).collect()));
                let key = if dst_auth.org_id.is_empty() { dst_slot.to_string() } else { dst_auth.org_id.clone() };
                cds.insert(key, Value::Obj(e));
            }
            save_state_locked(&mut st);
        }
        log(&format!(
            "[타이머 동기화] '{}' 계정이 아직 이전 한도 쿨다운 중입니다 ({} 해제 후 자동 시작 예정)",
            dst_auth.org_name, until_str
        ));
    } else {
        log(&format!(
            "[타이머 동기화] Haiku-Low 호출 실패 ({}): {}",
            dst_slot,
            out.chars().take(160).collect::<String>()
        ));
    }
    WARMUP_BUSY.store(false, Ordering::SeqCst);
}

fn warmup_single_slot(slot: &str, shared_state: &Arc<Mutex<Value>>, source_prefix: &str) {
    let auth = read_auth_fast(slot);
    if !auth.logged_in || auth.org_id.is_empty() {
        return;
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
        ws_ok || cd_ok
    } else {
        true
    };
    if skip {
        return;
    }

    log(&format!(
        "[부팅 타이머 시작] 계정('{}', {})에 Haiku-Low 1글자 호출 전송...",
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
            "[부팅 타이머 시작] 성공! '{}' 5시간 타이머 시작됨 (초기화 예정 ~ {})",
            auth.org_name, exp_hhmm
        ));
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
            "[부팅 타이머 시작] '{}' 계정이 이전 한도 쿨다운 중입니다 ({} 해제 후 자동 시작 예정)",
            auth.org_name, until_str
        ));
    } else {
        log(&format!(
            "[부팅 타이머 시작] Haiku-Low 호출 실패 ({}): {}",
            slot,
            out.chars().take(160).collect::<String>()
        ));
    }
}

fn trigger_boot_warmup_both(shared_state: &Arc<Mutex<Value>>) {
    let st = Arc::clone(shared_state);
    thread::spawn(move || {
        // 재부팅 직후 네트워크가 올라올 수 있도록 짧게 대기
        thread::sleep(std::time::Duration::from_secs(3));
        let mut started_orgs = Vec::new();
        for slot in ["default", "alt"] {
            let before = read_auth_fast(slot);
            if before.logged_in && !before.org_id.is_empty() {
                let had_active = st
                    .lock()
                    .ok()
                    .and_then(|s| {
                        s.get("window_sync")
                            .and_then(|m| m.get(&before.org_id))
                            .and_then(|e| e.get("expires_at"))
                            .and_then(|x| x.as_f64())
                    })
                    .unwrap_or(0.0)
                    > now_ts();
                warmup_single_slot(slot, &st, "boot_haiku_warmup");
                let now_active = st
                    .lock()
                    .ok()
                    .and_then(|s| {
                        s.get("window_sync")
                            .and_then(|m| m.get(&before.org_id))
                            .and_then(|e| e.get("expires_at"))
                            .and_then(|x| x.as_f64())
                    })
                    .unwrap_or(0.0)
                    > now_ts();
                if !had_active && now_active {
                    started_orgs.push(before.org_name);
                }
            }
        }
        if warmup_agy_gemini(&st, "boot_warmup(gemini-hydrogen-low)", false) {
            started_orgs.push(AGY_GEMINI_NAME.to_string());
        }
        if !started_orgs.is_empty() {
            notify(
                "Claude 부팅 5시간 타이머 자동 시작",
                &format!("{} 계정에 Haiku-Low 호출을 보내 5시간 타이머를 바로 시작했습니다.", started_orgs.join(", ")),
                false,
            );
        }
    });
}

fn trigger_warmup_async(src_slot: &str, shared_state: &Arc<Mutex<Value>>, allow_login_prompt: bool) {
    if WARMUP_BUSY.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let s = src_slot.to_string();
    let st = Arc::clone(shared_state);
    thread::spawn(move || warmup_worker(s, st, allow_login_prompt));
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
    let mut cmd = Command::new(claude_bin());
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
        if alt.org_id == oid && def.org_id != oid {
            return "alt";
        }
        if def.org_id == oid {
            return "default";
        }
    }
    "default"
}

fn open_attached_terminal(slot: &str, bg_id: &str, org_name: &str, title: &str, cwd: &str) -> bool {
    if which_bin("gnome-terminal").is_none() {
        log("gnome-terminal을 찾지 못해 창 자동 열기를 건너뜁니다.");
        return false;
    }
    let env_prefix = if slot == "alt" {
        format!("CLAUDE_CONFIG_DIR={} ", shell_quote(&alt_dir().to_string_lossy()))
    } else {
        String::new()
    };
    let win_title = format!("[Claude · {}] {} ({})", org_name, title, bg_id);
    let inner_cmd = format!(
        "cd {} 2>/dev/null || true; printf '\\033[1;32m[자동 연결됨]\\033[0m 계정: %s | 세션: %s\\n\\n' {} {}; {}{} attach {}; exec bash",
        shell_quote(cwd),
        shell_quote(org_name),
        shell_quote(bg_id),
        env_prefix,
        shell_quote(&claude_bin()),
        shell_quote(bg_id),
    );
    let mut cmd = Command::new("gnome-terminal");
    cmd.arg(format!("--title={}", win_title))
        .arg("--")
        .arg("bash")
        .arg("-lc")
        .arg(&inner_cmd)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(_) => {
            log(&format!("데스크톱 터미널 창 자동 오픈 완료: {}", win_title));
            true
        }
        Err(e) => {
            log(&format!("터미널 창 오픈 실패: {}", e));
            false
        }
    }
}

fn extract_bg_id(text: &str) -> Option<String> {
    let needle = "backgrounded · ";
    if let Some(idx) = text.find(needle) {
        let rest = &text[idx + needle.len()..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if id.len() >= 6 {
            return Some(id);
        }
    }
    None
}

fn perform_failover(jsonl_path: &Path, limit_text: &str, shared_state: &Arc<Mutex<Value>>) {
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

    // 백그라운드 에이전트가 멈춰 있으면 안전하게 정지
    for ag in list_agents(src_slot) {
        let same = ag.get("sessionId").and_then(|x| x.as_str()) == Some(meta.session_id.as_str());
        let is_bg = ag.get("kind").and_then(|x| x.as_str()) == Some("background");
        if same && is_bg {
            if let Some(id) = ag.get("id").and_then(|x| x.as_str()) {
                log(&format!("기존 백그라운드 세션 정지: {} ({})", id, src_slot));
                let mut cmd = Command::new(claude_bin());
                configure_slot_cmd(&mut cmd, src_slot);
                let _ = cmd.args(["stop", id]).output();
            }
        }
    }

    let dst_slot = if src_slot == "default" { "alt" } else { "default" };
    let mut dst_auth = read_auth_fast(dst_slot);

    // Antigravity Gemini 5시간 타이머도 비어 있으면 함께 시작
    warmup_agy_gemini(&shared_state, "session_sync(gemini-hydrogen-low)", true);
    if !dst_auth.logged_in || (!src_org.is_empty() && dst_auth.org_id == src_org) {
        log(&format!("슬롯 '{}' 브라우저 로그인 요청", dst_slot));
        notify(
            "Claude 계정 전환 — 브라우저 승인 필요",
            "열린 Chrome 창에서 전환할 계정(Team 또는 개인)을 한 번 선택해 주세요. 승인 즉시 작업이 자동 재개됩니다.",
            true,
        );
        run_login_browser(dst_slot);
        dst_auth = read_auth_fast(dst_slot);
        if !dst_auth.logged_in || (!src_org.is_empty() && dst_auth.org_id == src_org) {
            log(&format!("슬롯 '{}' 로그인 미완료 또는 동일 조직 — 전환 중단", dst_slot));
            return;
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
    let mut cmd = Command::new(claude_bin());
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

fn inspect_line_events(line: &str) -> (bool, Option<String>, Option<String>, Option<String>) {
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

fn collect_project_subdirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let root = projects_dir();
    if let Ok(rd) = fs::read_dir(&root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    dirs
}

fn process_jsonl_delta(
    path: &Path,
    shared_state: &Arc<Mutex<Value>>,
    saw_activity_slot: &mut Option<&'static str>,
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

    let session_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut last_org: Option<String> = None;
    let mut has_activity = false;

    let chunk = String::from_utf8_lossy(&buf);
    for raw_line in chunk.lines() {
        let (is_act, org_id, limit_text, event_uid) = inspect_line_events(raw_line);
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

    if has_activity && saw_activity_slot.is_none() {
        let resolved_org = last_org.or_else(|| inspect_session_file(path).org_id);
        *saw_activity_slot = Some(detect_slot_fast(resolved_org.as_deref()));
    }
}

fn run_daemon() -> i32 {
    ensure_alt_profile();
    let shared_state = Arc::new(Mutex::new(load_state()));

    let mut watcher = match InotifyWatcher::new() {
        Ok(w) => w,
        Err(e) => {
            log(&format!("inotify 초기화 실패: {}", e));
            return 1;
        }
    };

    let root = projects_dir();
    let _ = fs::create_dir_all(&root);
    watcher.watch_dir(&root, IN_CREATE | IN_MOVED_TO);

    // 시작 워터마크 등록: 기존 .jsonl 파일 크기 기록 (과거 한도 로그 재감지 방지)
    if let Ok(mut st) = shared_state.lock() {
        if let Some(offs) = st.as_obj_mut().and_then(|o| o.get_mut("offsets")).and_then(|v| v.as_obj_mut()) {
            for dir in collect_project_subdirs() {
                watcher.watch_dir(&dir, IN_MODIFY | IN_CREATE | IN_MOVED_TO);
                if let Ok(rd) = fs::read_dir(&dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            if let Ok(m) = p.metadata() {
                                offs.insert(p.to_string_lossy().into_owned(), Value::Num(m.len() as f64));
                            }
                        }
                    }
                }
            }
        }
        save_state_locked(&mut st);
    }

    log("claude-auto-failover Rust(inotify) 데몬 시작 완료 (유휴 CPU 0% · 평상시 서브프로세스 0회 · 부팅 시 양쪽 계정 자동 워밍업)");
    trigger_boot_warmup_both(&shared_state);

    let mut last_real_activity_ts: f64 = 0.0;

    loop {
        // 30초 타임아웃 커널 블로킹 대기 (이벤트 없으면 CPU 0%)
        let events = watcher.wait_events(30_000);
        let mut saw_activity_slot: Option<&'static str> = None;

        if !events.is_empty() {
            let mut changed_files = HashSet::new();
            for (path, _mask) in events {
                if path.is_dir() {
                    watcher.watch_dir(&path, IN_MODIFY | IN_CREATE | IN_MOVED_TO);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    changed_files.insert(path);
                }
            }
            for p in changed_files {
                process_jsonl_delta(&p, &shared_state, &mut saw_activity_slot);
            }
        }

        if let Some(slot) = saw_activity_slot {
            last_real_activity_ts = now_ts();
            trigger_warmup_async(slot, &shared_state, true);
        } else if now_ts() - last_real_activity_ts <= 1800.0 {
            // 최근 30분 이내 실제 사용자 세션 활동이 있었고, 반대 계정의 한도 쿨다운이 방금 풀렸을 때만 동기화 (새벽 워밍업끼리 핑퐁 방지)
            let now = now_ts();
            let active_slot = if let Ok(st) = shared_state.lock() {
                let ws = st.get("window_sync");
                let mut found: Option<&'static str> = None;
                for slot in ["default", "alt"] {
                    let auth = read_auth_fast(slot);
                    if auth.logged_in && !auth.org_id.is_empty() {
                        if let Some(entry) = ws.and_then(|m| m.get(&auth.org_id)) {
                            let exp = entry.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0);
                            let src = entry.get("source").and_then(|x| x.as_str()).unwrap_or("");
                            let is_real = src.starts_with("active_session") || src.starts_with("failover_resume");
                            if exp > now && is_real {
                                found = Some(slot);
                                break;
                            }
                        }
                    }
                }
                found
            } else {
                None
            };
            if let Some(slot) = active_slot {
                trigger_warmup_async(slot, &shared_state, false);
            }
        }
    }
}

fn cmd_status() -> i32 {
    ensure_alt_profile();
    let st = load_state();
    let now = now_ts();
    println!("=== Claude Auto-Failover 슬롯 & 5시간 윈도우 상태 (Rust) ===");
    for (slot, path) in [("default", default_dir()), ("alt", alt_dir())] {
        let info = read_auth_fast(slot);
        let cd_txt = st
            .get("org_cooldowns")
            .and_then(|m| m.get(&info.org_id))
            .filter(|e| e.get("until").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
            .and_then(|e| e.get("until_str").and_then(|x| x.as_str()))
            .map(|u| format!(" | [쿨다운 ~ {}]", u))
            .unwrap_or_default();

        let ws_txt = st
            .get("window_sync")
            .and_then(|m| m.get(&info.org_id))
            .filter(|e| e.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
            .map(|e| {
                let s = e.get("started_str").and_then(|x| x.as_str()).unwrap_or("");
                let ex = e.get("expires_str").and_then(|x| x.as_str()).unwrap_or("");
                let src = e.get("source").and_then(|x| x.as_str()).unwrap_or("");
                let s_hm = if s.len() >= 16 { &s[11..16] } else { s };
                let e_hm = if ex.len() >= 16 { &ex[11..16] } else { ex };
                format!(" | [5h 타이머 가동중: {} ~ {} ({})]", s_hm, e_hm, src)
            })
            .unwrap_or_else(|| " | [5h 타이머 대기]".into());

        if info.logged_in {
            println!(
                "  • {:7} ({}): 로그인됨 | 조직={} | 유형={}{}{}",
                slot,
                path.display(),
                info.org_name,
                info.sub_type,
                ws_txt,
                cd_txt
            );
        } else {
            println!(
                "  • {:7} ({}): 미로그인 (세션 활동 시 자동 로그인 안내 또는 'claude-failover login-alt')",
                slot,
                path.display()
            );
        }
    }

    if agy_bin().is_file() {
        let agy_ws = st
            .get("window_sync")
            .and_then(|m| m.get(AGY_GEMINI_KEY))
            .filter(|e| e.get("expires_at").and_then(|x| x.as_f64()).unwrap_or(0.0) > now)
            .map(|e| {
                let s = e.get("started_str").and_then(|x| x.as_str()).unwrap_or("");
                let ex = e.get("expires_str").and_then(|x| x.as_str()).unwrap_or("");
                let src = e.get("source").and_then(|x| x.as_str()).unwrap_or("");
                let s_hm = if s.len() >= 16 { &s[11..16] } else { s };
                let e_hm = if ex.len() >= 16 { &ex[11..16] } else { ex };
                format!("[5h 타이머 가동중: {} ~ {} ({})]", s_hm, e_hm, src)
            })
            .unwrap_or_else(|| "[5h 타이머 대기]".into());
        println!(
            "  • {:7} ({}): 설치됨 | 모델=gemini-4-hydrogen-low | {}",
            "agy",
            agy_bin().display(),
            agy_ws
        );
    }
    0
}

fn cmd_login_alt() -> i32 {
    ensure_alt_profile();
    let def = read_auth_fast("default");
    println!("현재 기본(default) 슬롯 조직: {} ({})", def.org_name, def.sub_type);
    println!("예비(alt) 슬롯에 반대편 계정을 로그인하고 5시간 타이머 동기화를 점검합니다...");
    run_login_browser("alt");
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    warmup_worker("default".into(), shared, false);
    cmd_status()
}

fn cmd_sync_from(src_slot: &str) -> i32 {
    ensure_alt_profile();
    let slot = if src_slot == "alt" || src_slot == "pro" { "alt" } else { "default" };
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    warmup_worker(slot.into(), shared, false);
    0
}

fn cmd_warmup() -> i32 {
    ensure_alt_profile();
    let shared = Arc::new(Mutex::new(load_state()));
    WARMUP_BUSY.store(true, Ordering::SeqCst);
    warmup_worker("default".into(), shared, true);
    cmd_status()
}

fn cmd_open(target_id: Option<&str>) -> i32 {
    ensure_alt_profile();
    let mut best: Option<(u64, &'static str, Value)> = None;
    for slot in ["default", "alt"] {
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
        Some("warmup") => cmd_warmup(),
        Some("sync-from") => cmd_sync_from(args.get(2).map(|s| s.as_str()).unwrap_or("default")),
        Some("open") => cmd_open(args.get(2).map(|s| s.as_str())),
        Some("status") | None => cmd_status(),
        Some("-h") | Some("--help") => {
            println!("사용법: claude-failover [status|daemon|login-alt|warmup|sync-from <default|alt>|open [id]]");
            0
        }
        Some(other) => {
            eprintln!("알 수 없는 명령: {}", other);
            1
        }
    };
    std::process::exit(code);
}
