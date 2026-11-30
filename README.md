# diskwarden

A **resident disk-hygiene agent** built on top of [Mole](https://github.com/tw93/Mole). One Rust binary: CLI, tray icon and review window.
It watches your disk, and when a scan is due (space is low, the disk is on track to fill up, or once a day) it runs `mo clean --dry-run`, has an LLM judge the plan, and sends a **notification you can click to review and run the cleanup**.

> diskwarden is an independent tool, not part of the Mole project. It calls the Mole CLI you have installed; it does not bundle or modify Mole's code.
> This repository is MIT-licensed. Mole is GPL-3.0.

> The review window, notifications and LLM summaries are currently in Korean.

```
OS scheduler (every 15 min) → diskwarden tick
  measure  record free space; 24h consumption rate and days until full
  trigger  free < 30 GB · full within 7 days · once a day
           (6h cooldown; stays quiet while a proposal is open)
  scan     mo clean --dry-run → digest (aborts if the output format changed)
  judge    claude -p (no tools, JSON schema) + hard-rule guards the LLM can't override
  propose  proposals/<id>.{json,md}

diskwarden tray (starts at login)
  new proposal → clickable notification → click → diskwarden ui <id> (review window)

diskwarden ui (review window, system webview)
  One-off actions   docker builder prune, brew cleanup, npm cache clean … [Preview] [Run]
  Full Mole clean   per-section breakdown + [Run mo clean]
                    (re-scans first; aborts if the plan grew)
```

## One-off actions
The LLM never writes the commands that run. The review window shows entries from a **fixed catalog** in
[`actions.rs`](crates/core/src/actions.rs), and only those that match something in the current scan and whose tool is installed. Where a read-only probe exists ([`probe.rs`](crates/core/src/probe.rs): `docker system df`, `brew cleanup -n`, a directory size …), an action it finds nothing for is hidden and the rest show its estimate. Every action runs as an argv (no shell), can be previewed first, and is logged to `actions.jsonl`.

| id | command | level |
|---|---|---|
| docker-build-cache | `docker builder prune -f` | safe |
| docker-dangling-images | `docker image prune -f` | safe |
| docker-stopped-containers | `docker container prune -f` | caution |
| docker-old-images | `docker image prune -a -f --filter until=720h` | caution |
| brew-cleanup / brew-autoremove | `brew cleanup` / `brew autoremove` | safe / caution |
| npm-cache · pnpm-store · uv-cache · pip-cache | each tool's own cache clean | safe |
| xcode-unavailable-sims | `xcrun simctl delete unavailable` | safe |
| lima-prune | `limactl prune` (keeps VMs) | safe |
| nuget-packages | `dotnet nuget locals global-packages --clear` | caution |
| hf-cache · mole-purge | `huggingface-cli delete-cache` · `mo purge` (you pick in a terminal) | caution |
| open-trash | open the Trash in Finder | safe |

Anything that may hold data, such as Docker volumes, is deliberately left out of the catalog. Run buttons need two presses.

## Agent worktrees
Claude Code, Codex and Cursor create a git worktree per task (`.claude/worktrees/`, `.codex/worktrees/`, `.cursor/worktrees/`) and often leave them behind. diskwarden finds repositories up to three levels below your home directory and checks each one's `git worktree list`. A worktree is offered for removal when removing it loses nothing:

- no uncommitted changes and no untracked files
- every commit on its HEAD is on a remote branch (held if there is no remote)
- not locked by a running session. Claude Code locks are checked against their pid and start time; a lock left by a finished session is released and the worktree removed
- no git activity for more than 3 days

Each removal re-checks all of this at the moment you press the button, then runs `git worktree remove` without `--force`. Branches are kept. Use the "agent worktrees" section of the review window or `diskwarden worktrees [--clean]`. Patterns, roots and the idle period are set under `[worktrees]` in the config.

Worktrees that fail a check are held. In the review window a held one can still be removed with "remove anyway" (그래도 삭제). It moves uncommitted changes, untracked files included, to the repository's `git stash`, puts commits no branch or remote has on a `diskwarden/<name>` branch, and then removes the worktree with `--force`. The CLI has no remove-anyway option. One locked by a live Claude Code session is never removed. Other locks (Codex, Cursor, a manual `git worktree lock`) carry no process to check, so "remove anyway" unlocks them too.

## Build and install
```bash
cargo install --path crates/cli                          # with GUI (tray, review window, notifications)
cargo install --path crates/cli --no-default-features    # headless, CLI only
diskwarden install    # register tick (every 15 min) and tray-at-login; `uninstall` removes both
```
macOS app bundle (menu bar only, no Dock icon):
```bash
scripts/bundle-macos.sh             # → target/release/diskwarden.app (ad-hoc signed)
scripts/bundle-macos.sh --install   # copy to ~/Applications and point launchd at the bundled binary
```
The binary inside the app is the CLI (`…/diskwarden.app/Contents/MacOS/diskwarden`). Double-clicking the app starts the tray, or opens the review window if the tray is already running. Run from the app, notifications appear under diskwarden's name instead of Terminal's. To sign for distribution, set `SIGN_IDENTITY="Developer ID Application: …"`. The icon source is `packaging/macos/icon.svg`; `scripts/make-icon.sh` regenerates the `.icns`.

**If macOS keeps asking for permission.** Mole's scan reads other apps' data (`~/Library/Containers`), so without the right permission macOS shows an "access data from other apps" prompt on every scan. Fix it once:

1. `scripts/make-signing-identity.sh` creates a local code-signing certificate ("diskwarden local") in your login keychain. Bundles signed with it keep the same identity across rebuilds, so macOS recognises them as the same app. With ad-hoc signing every build looks like a new app and earlier grants are lost.
2. `scripts/bundle-macos.sh --install`
3. Add `~/Applications/diskwarden.app` under System Settings › Privacy & Security › **Full Disk Access**. If the permission is missing, the review window says so and offers an "Open Settings" (설정 열기) button.

Requirements: Mole (`brew install tw93/tap/mole` or similar). Optional: a logged-in Claude Code CLI (`claude`); without it diskwarden judges with built-in rules only.

## CLI
```bash
diskwarden tick --force         # scan once now (deletes nothing)
diskwarden ui [id]              # review window
diskwarden actions [id]         # list one-off actions
diskwarden run <action>         # preview → confirm → run
diskwarden approve [id]         # run the full Mole plan (re-verified first)
diskwarden worktrees [--clean]  # list leftover agent worktrees / remove the safe ones
diskwarden reject [id] · show [id] · status · tray
```
Config: copy [`config.example.toml`](config.example.toml) to `~/.config/diskwarden/config.toml` (Windows: `%APPDATA%`).
State: `~/.local/state/diskwarden` (Windows: `%LOCALAPPDATA%`). Override with `DISKWARDEN_CONFIG` / `DISKWARDEN_STATE`.

## Layout
```
crates/core   diskwarden-core (library)
  config.rs     config and paths
  disk.rs       measurement (statvfs / GetDiskFreeSpaceExW), growth trend, triggers
  mole.rs       Mole adapter: runs `mo clean` (dry run and real), parses the dry run
  judge.rs      LLM judgment, hard rules, guard merge, size grounding
  actions.rs    one-off action catalog and relevance matching
  probe.rs      read-only estimates of what each action would free
  worktrees.rs  agent worktree discovery and safety checks
  warden.rs     tick, proposals, execution (with re-verification), action runs, tray detection
  report.rs     Markdown and the review-window page (HTML/JS, IPC)
  schedule.rs   launchd · systemd --user + XDG autostart · schtasks
  notify.rs     fallback notifications (osascript · notify-send)
crates/cli    diskwarden binary
  main.rs       clap CLI
  tray.rs       tray-icon + tao: status menu, new-proposal notifications (click → window)
  ui.rs         wry review window (separate process); validates page requests before running them
```
The tray and the review window are separate processes, since each needs an event loop on its main thread. The tray does not own the scan schedule, so quitting it does not stop monitoring.

## Safety principles
- Nothing the LLM writes is executed. It only says approve or hold on Mole's plan and writes advice for a person to read; one-off commands come from the fixed catalog alone.
- The review window can run only the action ids it rendered for that proposal.
- Hard rules (for example, emptying the Trash) are always high risk and force a hold. A held plan can be run from the window only after ticking the risk acknowledgement (위험 항목을 확인했고 그래도 실행). The tick is dropped once every high risk behind the hold is resolved, say the Trash was emptied after the scan.
- Sizes attached to plans, suggestions and actions come from Mole's output and the read-only probes; any size the LLM supplies for a suggestion is discarded. The LLM's summary is prose for a person and may restate those figures. An action's "evidence" is the matching Mole line shown as-is, not a promise of space freed.
- `auto_execute` is off by default. Even when on, it runs only below `critical_free_gb`, on an approve verdict, with no high risks.

## Platform status
| | macOS | Windows | Linux |
|---|---|---|---|
| build / clippy | ✅ | ✅ (cross-check) | CI |
| tick · judge · propose | ✅ run on real machines | ❌ never run | ❌ never run |
| review window | ✅ rendering checked | untested (WebView2) | untested (WebKitGTK) |
| clickable notifications | mac-notification-sys (own identity inside `diskwarden.app`, Terminal's as a bare binary) | TODO | TODO |
| scheduler / autostart | launchd ✅ | schtasks (untested) | systemd + autostart (untested) |

## Known limits and next steps
- The app is ad-hoc or locally signed. Shipping it to other Macs needs Developer ID signing and notarization. No auto-update.
- `mo clean` can't run selected sections, so the Mole plan is all-or-nothing (a candidate contribution to Mole).
- diskwarden parses Mole's human-readable dry-run output, which can break across Mole versions. Format drift is detected and aborts the scan.
- The LLM is reached only through the Claude Code CLI. Calling the API directly with a key is TODO.

Background research: [docs/research.md](docs/research.md) (Korean)
