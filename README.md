# claude-dual-session

외부 크레이트 의존성 없는 순수 Rust 기반 Claude Code 이중 계정(`default` ↔ `alt`) 자동 전환 및 **Claude(Team·Pro) + Antigravity Gemini** 5시간 한도 타이머 동시 동기화 데몬입니다. 파일 감시는 Linux `inotify`, macOS `kqueue`입니다.

## 주요 기능

- **초경량 상주 데몬**: Linux `inotify` 또는 macOS `kqueue` 이벤트 대기로 유휴 시 CPU `0%`, 전용 메모리(PSS) `~0.65 MB` 수준 유지
- **평상시 서브프로세스 스폰 `0회`**: 각 슬롯의 로컬 `.credentials.json` / `.claude.json`을 직접 판독해 불필요한 CLI 스파이크 제거
- **부팅 & 첫 세션 다중(Team + Pro + Antigravity×2) 5시간 타이머 동시 시작**:
  - 재부팅(로그인) 직후 및 첫 세션 시작 시 비어 있는 **Claude Team(`default`) · Claude Pro(`alt`)** 슬롯에는 `Haiku-Low` 1글자 호출(`--no-session-persistence`)을, **Antigravity(`agy` / `agy-alt`)**에는 가장 가벼운 `gemini-4-hydrogen-low` 1글자 호출을 자동 전송해 로그인된 모든 곳의 5시간 한도 타이머를 동시에 출발
  - `agy` 워밍업 직후 생성된 임시 대화 ID는 `agy conversations clean -y <id>`로 즉시 자동 정리해 대화 목록 오염 방지
  - 터미널 CLI(`session-owner`)·Desktop(`bridge-session`)·Antigravity(`transcript.jsonl`)·`.bashrc`(`sync-from`) 양방향 감지로 어느 도구를 먼저 쓰든 나머지 로그인된 계정들의 5시간 타이머를 함께 출발
  - **환경별 자동 적응 (Universal Mode)**: Antigravity 미설치 PC, Claude 단일 계정(팀 또는 개인 1개만 로그인) PC, Antigravity 단독(Claude 미설치) PC 어디에 배포해도 불필요한 브라우저 팝업이나 에러 없이 설치·로그인된 대상만 자동 운영
  - Antigravity 2계정: 기본은 login keychain(`gemini`/`antigravity`), 두 번째는 `~/.agy-profiles/alt/.../agy-alt.keychain-db` (`claude-failover login-agy-alt`)
- **무인 자동 전환 & 터미널 창 자동 연결**: `5-hour limit` / `weekly limit` 감지 시 반대편 슬롯으로 동일 세션을 `--resume`하고 `gnome-terminal` 창을 자동으로 띄워 `claude attach`까지 연결

## 설치 (맥북 · 리눅스)

Rust(`cargo`)와 Claude Code CLI가 있어야 합니다. 맥에서는 `~/.zshrc`, 리눅스에서는 `~/.bashrc`에 `claude-team` / `claude-pro`가 들어갑니다.

```bash
git clone https://github.com/Choi-sungjin/claude-dual-session.git
cd claude-dual-session
./install.sh
```

- macOS: `~/Library/LaunchAgents/com.claude.failover.plist` (로그인 시 자동 시작, 파일 감시는 kqueue)
- macOS: `~/Library/LaunchAgents/com.claude.failover.daily-warmup.plist` (매일 06:00 / 11:01 / 16:02 / 21:03 ≈5h1m, Claude×2 + Antigravity×2 각 1토큰)
- Linux: systemd 사용자 서비스 `claude-auto-failover.service` (파일 감시는 inotify)
- Linux: systemd 타이머 `claude-failover-daily-warmup.timer` (같은 시각 스케줄)

설치 뒤 슬롯이 같은 조직이면 1글자 호출은 나가지 않습니다. `claude-failover doctor`가 그 경우를 알려 주고, 다른 계정은 `claude-failover login-alt`로 예비 슬롯에 로그인합니다. 조직 이름은 각 슬롯 자격 증명의 `organizationUuid`와 일치하는 설정에서만 읽습니다. `~/.claude.json`에 남아 있는 이전 팀 조직 이름은 쓰지 않습니다.

## 수동 빌드

```bash
cargo build --release
install -m 0755 target/release/claude-failover ~/.local/bin/claude-failover
```

Linux에서 서비스만 따로 등록할 때:

```bash
install -Dm 0644 systemd/claude-auto-failover.service ~/.config/systemd/user/claude-auto-failover.service
systemctl --user daemon-reload
systemctl --user enable --now claude-auto-failover.service
```

## 터미널 단축 명령어 (`~/.zshrc` 또는 `~/.bashrc`)

```bash
claude-team() {
  ("$HOME/.local/bin/claude-failover" sync-from default >/dev/null 2>&1 &)
  env -u CLAUDE_CONFIG_DIR claude "$@"
}
claude-pro() {
  ("$HOME/.local/bin/claude-failover" sync-from alt >/dev/null 2>&1 &)
  CLAUDE_CONFIG_DIR="$HOME/.claude-profiles/alt" claude "$@"
}
```

## CLI 명령어

```bash
claude-failover status                    # 두 계정 슬롯 및 5시간 타이머 상태 확인
claude-failover doctor                    # 같은 조직으로 겹쳤는지, 서비스가 떠 있는지 확인
claude-failover daemon                    # 실시간 inotify 감시 데몬 실행
claude-failover login-alt                 # 예비(alt) Claude 슬롯 계정 로그인 및 동기화
claude-failover login-agy-alt             # 2번째 Antigravity 계정 로그인 (~/.agy-profiles/alt 전용 keychain)
claude-failover warmup                    # 로그인된 모든 대상(Claude+agy×2) Haiku/Gemini 타이머 동기화
claude-failover warmup-daily              # Claude×2 + Antigravity×2 각 1토큰 (06:00/11:01/16:02/21:03)
claude-failover sync-from <default|alt|agy|agy-alt>
claude-failover open [id]                 # 백그라운드 세션을 데스크톱 터미널 창으로 열기
claude-failover-daily-warmup              # 스케줄 래퍼 (= warmup-daily)
claude-failover-daily-warmup --sync-only  # Keychain→자격증명 파일 동기화만 (timeout+fallback)
```



