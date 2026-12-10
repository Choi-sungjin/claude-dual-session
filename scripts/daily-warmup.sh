#!/bin/sh
# 매일 06:00 / 11:01 / 16:02 / 21:03 (≈5h1m) — Claude×2 + Antigravity×2 각 1토큰.
set -eu

export PATH="${HOME}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
LOG_DIR="${HOME}/.local/state/claude-failover"
mkdir -p "$LOG_DIR"
LOG="${LOG_DIR}/daily-warmup.log"

log() {
  printf '[%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" | tee -a "$LOG"
}

# macOS: Keychain → .credentials.json 동기화 (failover 로그인 감지용)
# security(1)는 ACL/잠금 시 무한 대기할 수 있으므로 반드시 timeout + 기존 파일 fallback.
sync_keychain_creds() {
  [ "$(uname -s)" = Darwin ] || return 0
  command -v python3 >/dev/null 2>&1 || return 0
  python3 - <<'PY' >>"$LOG" 2>&1 || true
import hashlib, json, os, subprocess, base64
from pathlib import Path

HOME = Path.home()
STATE = HOME / ".local/state/claude-failover"
STATE.mkdir(parents=True, exist_ok=True)
TIMEOUT = 5


# NEVER touch Electron/IDE Safe Storage — those trigger macOS password popups.
FORBIDDEN_SERVICES = {
    "Antigravity IDE Safe Storage",
    "Gemini Safe Storage",
    "Claude Safe Storage",
}


def run_security(args, timeout=TIMEOUT):
    # Guard: refuse any find-generic-password for forbidden services.
    if "find-generic-password" in args:
        for i, a in enumerate(args):
            if a in ("-s", "-l") and i + 1 < len(args) and args[i + 1] in FORBIDDEN_SERVICES:
                print(f"keychain refuse (popup risk): {args[i + 1]}")
                return None
    try:
        return subprocess.run(
            ["security", *args],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return None


def keychain_json(svc: str, acct: str | None = None):
    # Allowed Claude services only. Never Safe Storage.
    if not svc.startswith("Claude Code-credentials"):
        print(f"keychain refuse (not Claude Code-credentials*): {svc}")
        return None
    # Claude Code-credentials* 는 보통 acct=$USER. -a 실패 시 서비스명만으로 재시도.
    preferred = acct if acct is not None else (os.environ.get("USER") or os.environ.get("LOGNAME") or "")
    attempts = []
    if preferred:
        attempts.append(["find-generic-password", "-s", svc, "-a", preferred, "-w"])
    attempts.append(["find-generic-password", "-s", svc, "-w"])
    last_err = ""
    for cmd in attempts:
        r = run_security(cmd)
        if r is None:
            print(f"keychain timeout: {svc} — keeping existing file")
            return None
        if r.returncode == 0 and r.stdout.strip():
            raw = r.stdout.strip()
            try:
                return json.loads(raw)
            except Exception:
                print(f"keychain non-json: {svc}")
                return None
        err = (r.stderr or "").strip().splitlines()
        last_err = err[-1] if err else f"rc={r.returncode}"
    print(f"keychain miss: {svc} {last_err}")
    return None


def parse_agy_blob(raw: str):
    raw = (raw or "").strip()
    if not raw or raw.startswith("keychain:"):
        return None
    try:
        if raw.startswith("go-keyring-base64:"):
            payload = json.loads(base64.b64decode(raw.split(":", 1)[1]))
        else:
            payload = json.loads(raw)
        email = payload.get("id_token_email") or ""
        if not email and not (isinstance(payload, dict) and payload.get("token")):
            return None
        return {"raw": raw, "email": email, "payload": payload}
    except Exception:
        return None


def load_agy_mirror(path: Path):
    if not path.exists():
        return None
    try:
        return parse_agy_blob(path.read_text())
    except Exception:
        return None


def oauth_from(path: Path):
    if not path.exists():
        return {}
    try:
        return json.loads(path.read_text()).get("oauthAccount") or {}
    except Exception:
        return {}


def write_cred(path: Path, data: dict, oa: dict):
    co = data.setdefault("claudeAiOauth", {})
    if oa.get("organizationUuid"):
        co["organizationUuid"] = oa["organizationUuid"]
    if oa.get("accountUuid"):
        co["accountUuid"] = oa["accountUuid"]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data))
    os.chmod(path, 0o600)


alt_dir = HOME / ".claude-profiles" / "alt"
alt_hash = hashlib.sha256(str(alt_dir).encode()).hexdigest()[:8]
wrote = []

def sync_claude_slot(label, svc, cred_path, profile_path):
    # Prefer existing credentials file — avoids keychain ACL popups on LaunchAgent.
    if cred_path.exists():
        wrote.append(f"{label}(file)")
        return
    data = keychain_json(svc)
    if data:
        write_cred(cred_path, data, oauth_from(profile_path))
        wrote.append(label)
    else:
        wrote.append(f"{label}(missing)")

sync_claude_slot(
    "claude-default",
    "Claude Code-credentials",
    HOME / ".claude" / ".credentials.json",
    HOME / ".claude.json",
)
sync_claude_slot(
    "claude-alt",
    f"Claude Code-credentials-{alt_hash}",
    alt_dir / ".credentials.json",
    alt_dir / ".claude.json",
)

# Antigravity: ONLY service=gemini account=antigravity (+ optional agy-alt.keychain-db).
# Prefer file mirrors so LaunchAgent warmup does not re-prompt keychain.
# NEVER touch Antigravity IDE / Gemini Safe Storage.
agy_meta = {"accounts": {}}


def read_agy_from_keychain(label: str, keychain_path: Path | None = None):
    # IMPORTANT: -w must come BEFORE the keychain path, otherwise security(1)
    # treats -w as another keychain name and prints attributes with rc=0.
    args = ["find-generic-password", "-s", "gemini", "-a", "antigravity", "-w"]
    if keychain_path is not None:
        args.append(str(keychain_path))
    r = run_security(args)
    if r is None:
        print(f"keychain timeout: gemini/antigravity ({label})")
        return None
    if r.returncode != 0 or not r.stdout.strip():
        return None
    parsed = parse_agy_blob(r.stdout)
    if not parsed:
        print(f"keychain token parse fail: gemini/antigravity ({label})")
    return parsed


def sync_agy_slot(label: str, mirror: Path, keychain_path: Path | None):
    # 1) Prefer existing valid mirror — NO security call (LaunchAgent must not prompt).
    cached = load_agy_mirror(mirror)
    if cached and cached.get("email"):
        agy_meta["accounts"][label] = {
            "email": cached["email"],
            "source": "file-mirror",
            "mirrored": str(mirror),
        }
        wrote.append(f"{label}(mirror:{cached['email']})")
        return

    # 2) No mirror yet — read ONLY gemini/antigravity (+ optional agy-alt.keychain-db).
    #    Never Safe Storage. Timeout keeps us from hanging on ACL prompts.
    fresh = read_agy_from_keychain(label, keychain_path)
    if fresh:
        mirror.write_text(fresh["raw"])
        os.chmod(mirror, 0o600)
        agy_meta["accounts"][label] = {
            "email": fresh["email"],
            "source": "login-keychain" if keychain_path is None else "alt-keychain",
            "mirrored": str(mirror),
        }
        wrote.append(f"{label}({fresh['email'] or 'token'})")
        return

    # 3) Clean invalid mirror leftovers
    if mirror.exists():
        try:
            mirror.unlink()
            print(f"removed invalid {label} mirror")
        except Exception:
            pass


sync_agy_slot("agy", STATE / "agy-default.oauth", None)
alt_kc = HOME / ".agy-profiles" / "alt" / "Library" / "Keychains" / "agy-alt.keychain-db"
sync_agy_slot("agy-alt", STATE / "agy-alt.oauth", alt_kc if alt_kc.exists() else None)

(STATE / "agy-accounts.json").write_text(json.dumps(agy_meta, indent=2) + "\n")
os.chmod(STATE / "agy-accounts.json", 0o600)
print("keychain sync ok: " + (", ".join(wrote) if wrote else "no updates (using existing files)"))
PY
}

ensure_agy_alt_profile() {
  [ "$(uname -s)" = Darwin ] || return 0
  ALT_HOME="${HOME}/.agy-profiles/alt"
  KC="${ALT_HOME}/Library/Keychains/agy-alt.keychain-db"
  mkdir -p "${ALT_HOME}/Library/Keychains"
  if [ ! -f "$KC" ]; then
    # 빈 비밀번호 전용 keychain — login keychain과 분리해 2번째 계정 저장
    security create-keychain -p "" "$KC" >/dev/null 2>&1 || true
    security set-keychain-settings -t 21600 "$KC" >/dev/null 2>&1 || true
  fi
  security unlock-keychain -p "" "$KC" >/dev/null 2>&1 || true
  # 주의: 여기서 list-keychains 를 바꾸지 않는다.
  # agy-alt 사용 시에만 claude-failover 가 검색 목록을 잠시 alt 단독으로 전환·복원한다.
}

ensure_agy_alt_profile
if [ "${1:-}" = "--sync-only" ]; then
  sync_keychain_creds
  exit 0
fi

log "daily warmup start"
sync_keychain_creds
if ! command -v claude-failover >/dev/null 2>&1; then
  log "claude-failover 없음 — 중단"
  exit 1
fi
claude-failover warmup-daily >>"$LOG" 2>&1 || log "warmup-daily exit=$?"
log "daily warmup done"
