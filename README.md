# claude-dual-session

외부 크레이트 의존성 없는 순수 Rust + Linux `inotify` 기반 Claude Code 이중 계정(`default` ↔ `alt`) 자동 전환 및 5시간 한도 타이머 동기화 데몬입니다.

## 주요 기능

- **초경량 상주 데몬**: Linux 커널 `inotify` + `poll` 이벤트 대기로 유휴 시 CPU `0%`, 상주 메모리 `~1.5~2.5 MB` 수준 유지
- **평상시 서브프로세스 스폰 `0회`**: 로컬 메타파일(`.claude.json`, `.credentials.json`)을 직접 판독해 불필요한 CLI 호출 스파이크 제거
- **부팅 시 양쪽 계정 5시간 타이머 즉시 시작**: PC 재부팅(로그인) 직후 개인·팀 두 계정 모두 5시간 타이머가 비어 있으면 즉시 `Haiku-Low` 1글자 호출(`--no-session-persistence`)을 보내 두 계정의 5시간 초기화 시계를 바로 출발
- **무인 자동 전환 & 터미널 창 자동 연결**: `5-hour limit` / `weekly limit` 감지 시 반대편 슬롯으로 동일 세션을 `--resume`하고 `gnome-terminal` 창을 자동으로 띄워 `claude attach`까지 연결

## 빌드 및 설치

```bash
cargo build --release
install -m 0755 target/release/claude-failover ~/.local/bin/claude-failover
systemctl --user restart claude-auto-failover.service
```

## CLI 명령어

```bash
claude-failover status      # 두 계정 슬롯 및 5시간 타이머 상태 확인
claude-failover daemon      # 실시간 inotify 감시 데몬 실행
claude-failover login-alt   # 예비(alt) 슬롯 계정 로그인 및 동기화
claude-failover warmup      # 반대편 계정에 Haiku-Low 타이머 동기화 1회 실행
claude-failover open [id]   # 백그라운드 세션을 데스크톱 터미널 창으로 열기
```
