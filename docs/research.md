# 시장 조사 (2026-11)

결론: LLM이 판단해 사람 확인 없이 백그라운드로 지우는 소비자 제품은 확인되지 않음.
상주형은 전부 결정론적 규칙 + 재생성 가능 캐시 한정 + 휴지통/복구함.

## 상주형 / 자동 정리
| 제품 | 트리거 | 무확인 자동 삭제 | 안전장치 | LLM |
|---|---|---|---|---|
| lysosome (lysosome.dev) | 상시 감시·예측 알림, 자동은 스케줄 규칙 | 재생성 가능 캐시(예: 14일 경과) | dry-run 기본, 실행 직전 재검사, worktree 보호 | 없음 |
| SpaceWise | 디스크 임계값, 스케줄 | "안전한 캐시" | Recovery Bin, 원클릭 복원 | 설명 기능에만 |
| Windows Storage Sense | 부족 시/주기 | temp, 휴지통, (옵션) Downloads | 휴지통 안 거침 | 없음 |
| macOS Optimize Storage | 부족 시 | 휴지통 30일, 일부 캐시 | OS 내장 | 없음 |
| systemd-tmpfiles | 타이머 | tmpfiles.d 정의 경로 | 선언형 | 없음 |

## AI 에이전트용 클리너 (승인형)
agent-cleandrive, agent-disk-clean(MCP), clean-my-mac(shihabshahrier), mac_cleanup(Ravilochan),
lu-cleaner, Disk Clean AI — 모두 propose → approve 구조.

## 수동/규칙 기반
Mole, CleanMyMac, ClearDisk, DevCleaner, Shedi, devclean, npkill, kondo.

## Mole 사실 (v1.68 로컬, v1.72 최신)
- 데몬/스케줄/감시 모드 없음. `mo status --watch`는 읽기 전용.
- `mo clean`: 확인 프롬프트 없음, non-TTY면 사용자 영역만. 캐시는 영구 삭제.
- JSON: `mo analyze --json`, `mo status --json`, `mo history --json`. clean dry-run은 텍스트 + `~/.config/mole/clean-list.txt`.
- 설정: `~/.config/mole/whitelist`, `purge_paths`. 로그: `~/Library/Logs/mole/{operations,deletions}.log`.
- 구현: Bash + Go(analyze, status).
- **플랫폼: macOS(main, v1.7x) 외에 Windows(`windows` 브랜치, v1.45, PowerShell 5.1 + Go)와 Linux(`linux` 브랜치, v0.6, Bash + Go) CLI가 별도 브랜치로 있음.** 명령 체계는 거의 같지만(clean --dry-run, purge, analyze, status --json, history --json) 구현이 따로라 출력 형식은 플랫폼별 검증 필요.

## 사고 사례 → 설계 시사점
- Storage Sense의 Downloads 삭제 반발 (2019).
- systemd 256 `tmpfiles --purge`가 /home 삭제 (2024).
- GNOME housekeeping 버그 (2014).
- AI 에이전트가 정리 중 `$HOME` 삭제 보고 (사용자 보고, 미검증).

→ LLM이 경로를 고르지 않게, 실행 직전 재검증, 사용자 데이터는 반드시 승인, 하드 룰 우선.
