#!/bin/sh
# Linux(systemd)와 macOS(launchd)에 claude-failover 데몬을 설치한다.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
cd "$ROOT"

if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo가 없습니다. https://rustup.rs 로 Rust를 설치한 뒤 셸을 다시 열고 ./install.sh 를 실행하세요."
  exit 1
fi

cargo build --release
mkdir -p "$HOME/.local/bin" "$HOME/.local/state/claude-failover"
install -m 0755 "$ROOT/target/release/claude-failover" "$HOME/.local/bin/claude-failover"
install -m 0755 "$ROOT/scripts/daily-warmup.sh" "$HOME/.local/bin/claude-failover-daily-warmup"

OS=$(uname -s)
if [ "$OS" = Darwin ]; then
  PLIST_DIR="$HOME/Library/LaunchAgents"
  mkdir -p "$PLIST_DIR"
  UID_NUM=$(id -u)
  for name in com.claude.failover com.claude.failover.daily-warmup; do
    PLIST="$PLIST_DIR/${name}.plist"
    sed "s#__HOME__#$HOME#g" "$ROOT/launchd/${name}.plist" > "$PLIST"
    launchctl bootout "gui/${UID_NUM}/${name}" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/${UID_NUM}" "$PLIST"
    launchctl enable "gui/${UID_NUM}/${name}" || true
  done
  launchctl kickstart -k "gui/${UID_NUM}/com.claude.failover" || true
  RC="$HOME/.zshrc"
else
  mkdir -p "$HOME/.config/systemd/user"
  install -m 0644 "$ROOT/systemd/claude-auto-failover.service" \
    "$HOME/.config/systemd/user/claude-auto-failover.service"
  install -m 0644 "$ROOT/systemd/claude-failover-daily-warmup.service" \
    "$HOME/.config/systemd/user/claude-failover-daily-warmup.service"
  install -m 0644 "$ROOT/systemd/claude-failover-daily-warmup.timer" \
    "$HOME/.config/systemd/user/claude-failover-daily-warmup.timer"
  systemctl --user daemon-reload
  systemctl --user enable claude-auto-failover.service
  systemctl --user restart claude-auto-failover.service
  systemctl --user enable --now claude-failover-daily-warmup.timer
  RC="${HOME}/.bashrc"
fi

SNIP=$(cat <<'EOF'
# >>> claude-failover >>>
export PATH="$HOME/.local/bin:$PATH"
claude-team() {
  ("$HOME/.local/bin/claude-failover" sync-from default >/dev/null 2>&1 &)
  env -u CLAUDE_CONFIG_DIR claude "$@"
}
claude-pro() {
  ("$HOME/.local/bin/claude-failover" sync-from alt >/dev/null 2>&1 &)
  CLAUDE_CONFIG_DIR="$HOME/.claude-profiles/alt" claude "$@"
}
# <<< claude-failover <<<
EOF
)

touch "$RC"
MARK_BEGIN="# >>> claude-failover >>>"
MARK_END="# <<< claude-failover <<<"
OLD_BEGIN="# >>> Claude 계정 단축 명령 >>>"
OLD_END="# <<< Claude 계정 단축 명령 <<<"
if grep -q "$MARK_BEGIN" "$RC" || grep -q "$OLD_BEGIN" "$RC"; then
  tmp=$(mktemp)
  awk -v begin="$MARK_BEGIN" -v end="$MARK_END" -v oldb="$OLD_BEGIN" -v olde="$OLD_END" '
    $0 == begin || $0 == oldb { skip = 1; next }
    $0 == end || $0 == olde { skip = 0; next }
    skip != 1 { print }
  ' "$RC" > "$tmp"
  printf '\n%s\n' "$SNIP" >> "$tmp"
  mv "$tmp" "$RC"
else
  printf '\n%s\n' "$SNIP" >> "$RC"
fi

echo "설치 완료. 새 터미널을 열거나 다음을 실행하세요: source $RC"
echo "팀 계정과 개인 계정이 서로 다른 슬롯에 있어야 1글자 동기화가 나갑니다."
"$HOME/.local/bin/claude-failover" doctor || true
