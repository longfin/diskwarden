# diskwarden

[Mole](https://github.com/tw93/Mole) 위에 얹은 **상주형 디스크 위생 에이전트**. Rust 단일 바이너리(CLI + 트레이 + 검토 창).
디스크를 감시하다가 필요할 때 `mo clean --dry-run` → LLM 판단 → **알림 → 눌러서 검토 창에서 바로 실행**.

> Mole 프로젝트와 무관한 독립 도구입니다. 사용자가 설치한 Mole CLI를 호출할 뿐, Mole 코드를 포함하거나 수정하지 않습니다.
> MIT 라이선스(이 저장소) · Mole은 GPL-3.0.

```
OS 스케줄러 (15분) → diskwarden tick
  measure  여유 공간 기록, 24h 소비 속도 / 가득 찰 때까지 남은 일수
  trigger  여유 < 30GB · 7일 내 가득 참 예측 · 하루 1회 (쿨다운 6h, 열린 제안 있으면 조용히)
  scan     mo clean --dry-run → digest (출력 포맷 변화 감지 시 중단)
  judge    claude -p (도구 없음, JSON schema) + 하드 룰 가드 (LLM이 못 뒤집음)
  propose  proposals/<id>.{json,md}

diskwarden tray (로그인 시 자동 실행)
  새 제안 감지 → 클릭 가능한 알림 → 클릭 → diskwarden ui <id> (검토 창)

diskwarden ui (검토 창, 시스템 웹뷰)
  바로 실행(건별)   docker builder prune, brew cleanup, npm cache clean … [미리보기] [실행]
  Mole 전체 정리    섹션별 내역 + [mo clean 전체 실행] (재스캔 후 계획이 커졌으면 중단)
```

## 건별 액션
LLM이 명령을 만들지 않는다. [`actions.rs`](crates/core/src/actions.rs)의 **고정 카탈로그**에서
이번 스캔에 해당 항목이 있고 도구가 설치된 것만 보여준다. 모두 argv로 실행(셸 없음), 실행 전 미리보기, `actions.jsonl`에 기록.

| id | 명령 | 등급 |
|---|---|---|
| docker-build-cache | `docker builder prune -f` | safe |
| docker-dangling-images | `docker image prune -f` | safe |
| docker-stopped-containers | `docker container prune -f` | caution |
| docker-old-images | `docker image prune -a -f --filter until=720h` | caution |
| brew-cleanup / brew-autoremove | `brew cleanup` / `brew autoremove` | safe / caution |
| npm-cache · pnpm-store · uv-cache · pip-cache | 각 도구의 캐시 정리 | safe |
| xcode-unavailable-sims | `xcrun simctl delete unavailable` | safe |
| lima-prune | `limactl prune` (VM 유지) | safe |
| nuget-packages | `dotnet nuget locals global-packages --clear` | caution |
| hf-cache · mole-purge | `huggingface-cli delete-cache` · `mo purge` (터미널에서 선택) | caution |
| open-trash | Finder로 휴지통 열기 | safe |

Docker 볼륨처럼 데이터가 있을 수 있는 대상은 카탈로그에 없다. 실행 버튼은 두 번 눌러야 동작한다.

## 에이전트 worktree
Claude Code · Codex · Cursor가 작업마다 만들고 남겨 둔 git worktree(`.claude/worktrees/`, `.codex/worktrees/`, `.cursor/worktrees/`)를 찾는다. 홈 아래 3단계까지 저장소를 찾아 각 저장소의 `git worktree list`로 확인한다. 지워도 잃을 게 없는 것만 삭제할 수 있다:

- 커밋 안 한 변경·추적 안 되는 파일 없음
- HEAD의 모든 커밋이 원격 브랜치에 있음 (원격이 없으면 보류)
- 실행 중인 세션이 잠그지 않음 — Claude Code 잠금의 pid·시작 시각으로 확인하고, 끝난 세션의 잠금은 풀고 지운다
- 3일 넘게 git 활동 없음

삭제는 누르는 순간 다시 확인한 뒤 `git worktree remove`(`--force` 없음)로 한다. 브랜치는 지우지 않는다. 검토 창의 "에이전트 worktree" 섹션, 또는 `diskwarden worktrees [--clean]`. 패턴·경로·기간은 `[worktrees]` 설정.

## 빌드 / 설치
```bash
cargo install --path crates/cli                          # GUI(트레이·검토 창·알림) 포함
cargo install --path crates/cli --no-default-features    # 헤드리스(CLI만)
diskwarden install    # tick(15분) + 로그인 시 tray 등록 · uninstall로 해제
```
macOS 앱 번들(메뉴 막대 전용, Dock 아이콘 없음):
```bash
scripts/bundle-macos.sh             # → target/release/diskwarden.app (ad-hoc 서명)
scripts/bundle-macos.sh --install   # ~/Applications에 복사 + launchd가 앱 안의 바이너리를 쓰도록 재등록
```
앱 안의 바이너리가 곧 CLI다(`…/diskwarden.app/Contents/MacOS/diskwarden`). 앱을 더블클릭하면 트레이를 띄우고, 이미 떠 있으면 검토 창을 연다. 앱으로 실행하면 알림이 Terminal 대신 diskwarden 이름으로 뜬다. 배포용 서명은 `SIGN_IDENTITY="Developer ID Application: …"`. 아이콘 원본은 `packaging/macos/icon.svg`, `scripts/make-icon.sh`로 `.icns` 재생성.

**권한 창이 반복해서 뜰 때.** Mole 스캔은 다른 앱의 데이터(`~/Library/Containers`)를 읽기 때문에, 권한이 없으면 macOS가 스캔할 때마다 “다른 앱의 데이터에 접근” 창을 띄운다. 한 번만 해 두면 된다:

1. `scripts/make-signing-identity.sh` — 로그인 키체인에 로컬 서명 인증서(“diskwarden local”)를 만든다. 이후 번들은 이걸로 서명돼서 다시 빌드해도 macOS가 같은 앱으로 알아본다(ad-hoc 서명은 빌드마다 새 앱 취급이라 허용한 권한이 사라진다).
2. `scripts/bundle-macos.sh --install`
3. 시스템 설정 › 개인정보 보호 및 보안 › **전체 디스크 접근 권한**에 `~/Applications/diskwarden.app` 추가. 검토 창에도 권한이 없으면 안내와 “설정 열기” 버튼이 뜬다.

요구 사항: Mole (`brew install tw93/tap/mole` 등), 선택: Claude Code CLI(`claude`) 로그인 — 없으면 규칙 기반 판단.

## CLI
```bash
diskwarden tick --force       # 지금 한 번 스캔 (삭제 안 함)
diskwarden ui [id]            # 검토 창
diskwarden actions [id]       # 건별 액션 목록
diskwarden run <action>       # 미리보기 → 확인 → 실행
diskwarden approve [id]       # Mole 전체 계획 실행 (재검증)
diskwarden worktrees [--clean] # 에이전트가 남긴 worktree 목록 / 안전한 것 삭제
diskwarden reject [id] · show [id] · status · tray
```
설정: [`config.example.toml`](config.example.toml) → `~/.config/diskwarden/config.toml` (Windows: `%APPDATA%`).
상태: `~/.local/state/diskwarden` (Windows: `%LOCALAPPDATA%`). `DISKWARDEN_CONFIG` / `DISKWARDEN_STATE`로 변경 가능.

## 구조
```
crates/core   diskwarden-core (라이브러리)
  config.rs     설정·경로
  disk.rs       측정(statvfs / GetDiskFreeSpaceExW)·성장 추세·트리거
  mole.rs       Mole 어댑터 — Mole을 실행하는 유일한 모듈, dry-run 파서
  judge.rs      LLM 판단 · 하드 룰 · 가드 병합 · 용량 grounding
  actions.rs    건별 액션 카탈로그 · 관련성 매칭
  warden.rs   tick / 제안 / 실행(재검증) / 액션 실행 / 트레이 존재 확인
  report.rs     Markdown + 검토 창 페이지(HTML/JS, IPC)
  schedule.rs   launchd · systemd --user + XDG autostart · schtasks
  notify.rs     폴백 알림 (osascript · notify-send)
crates/cli    diskwarden 바이너리
  main.rs       clap CLI
  tray.rs       tray-icon + tao: 상태 메뉴, 새 제안 알림(클릭 → 창)
  ui.rs         wry 검토 창 (별도 프로세스) — 페이지 요청을 검증 후 실행
```
트레이와 검토 창은 서로 다른 프로세스다(둘 다 메인 스레드 이벤트 루프가 필요). 트레이는 스캔 일정을 갖지 않으므로 꺼도 감시는 계속된다.

## 안전 원칙
- LLM은 경로/명령을 만들지 않는다. Mole 계획에 approve/hold만 판단하고, 건별 명령은 고정 카탈로그에서만 온다.
- 검토 창은 그 제안에 대해 렌더링된 액션 id만 실행할 수 있다.
- 하드 룰(예: 휴지통 비우기)은 항상 high → hold. hold 계획은 창에서 "위험 확인" 체크 후에만 실행 가능.
- 수치는 Mole 출력에서만 온다(LLM 숫자는 버림). 액션의 "근거"는 Mole 줄을 그대로 보여줄 뿐 확보량이 아니다.
- `auto_execute` 기본 off. 켜도 `critical_free_gb` 미만 + approve + high 위험 없음일 때만.

## 플랫폼 상태
| | macOS | Windows | Linux |
|---|---|---|---|
| 빌드/clippy | ✅ | ✅ (cross-check) | CI |
| tick·판단·제안 | ✅ 실측 | ❌ 미실행 | ❌ 미실행 |
| 검토 창 | ✅ 렌더링 확인 | 미검증 (WebView2) | 미검증 (WebKitGTK) |
| 클릭 가능한 알림 | mac-notification-sys (`diskwarden.app`이면 자체 신원, 맨 바이너리면 Terminal 신원 차용) | TODO | TODO |
| 스케줄러/자동 시작 | launchd ✅ | schtasks (미검증) | systemd + autostart (미검증) |

## 알려진 한계 / 다음
- 앱은 ad-hoc 또는 로컬 인증서 서명이라 다른 Mac에 배포하려면 Developer ID 서명 + 공증이 필요하다. 자동 업데이트 없음.
- `mo clean`은 섹션 선택 불가 → 전체 실행/보류만 (Mole에 기여 후보).
- dry-run 사람용 출력 파싱 → Mole 버전 변화에 취약(드리프트 감지는 있음).
- LLM은 Claude Code CLI 경유만. API 키 직접 호출은 TODO.

배경 조사: [docs/research.md](docs/research.md)
