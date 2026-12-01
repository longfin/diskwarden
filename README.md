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

Each removal re-checks all of this at the moment you press the button, then runs `git worktree remove` without `--force`. Branches are kept. Git-ignored files (build outputs, `node_modules`, `.env` …) go with the worktree. Use the "agent worktrees" section of the review window or `diskwarden worktrees [--clean]`. Patterns, roots and the idle period are set under `[worktrees]` in the config.

Worktrees that fail a check are held. In the review window a held one can still be removed with "remove anyway" (그래도 삭제). It moves uncommitted changes, untracked files included, to the repository's `git stash`, puts commits no branch or remote has on a `diskwarden/<name>` branch, and then removes the worktree, again without `--force`: if anything changed after the stash, git refuses and the worktree stays (re-locked if it was locked). A worktree that has had submodules checked out is refused: their commits live inside the worktree's git data and would go with it. Git-ignored files (build outputs, `node_modules`, `.env` …) are not stashed and are deleted with it. The CLI has no remove-anyway option. One locked by a live Claude Code session is never removed. Other locks (Codex, Cursor, a manual `git worktree lock`) carry no process to check, so "remove anyway" unlocks them too.

## Build and install
```bash
cargo install --path crates/cli --locked                 # with GUI (tray, review window, notifications)
cargo install --path crates/cli --locked --no-default-features   # headless, CLI only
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

## Installing with a coding agent
To have Claude Code, Codex or another coding agent install diskwarden, give it this:

> Install diskwarden by following the "Instructions for agents" section of https://github.com/longfin/diskwarden/blob/main/README.md

### Instructions for agents
You are installing diskwarden for the person you are working with. Follow these steps in order. Run each check and stop on the first failure: tell the person what failed and what they can do, and don't work around it.

**Ground rules**
- Install only. Run no `mo` command except `mo --version`, and none of `diskwarden approve`, `run`, `reject`, `worktrees --clean` or `tick` (with or without `--force`). These delete files, change proposals, or spend the person's Claude usage, and the person decides that from the review window.
- Don't use `sudo` and don't change system settings. Before installing anything outside this repository (Rust, Xcode Command Line Tools, Mole, Linux packages), ask the person first.
- Leave the config at its defaults unless the person asks for a change. Never set `auto_execute = true` on your own. If `~/.config/diskwarden/config.toml` already exists with `auto_execute = true`, tell the person before step 4: with it on, a scan can run `mo clean` by itself when the disk is nearly full.

**1. Check the platform.** Run `uname -s`.
- `Darwin` (macOS): this is the tested platform. Continue.
- `Linux`: builds, but scanning and the tray have never been run there. Tell the person this and continue only if they agree.
- Anything else: stop. Windows is untested and Mole's Windows CLI is separate.

**2. Check the prerequisites.**
- macOS: `xcode-select -p`. If it fails, ask the person to run `xcode-select --install`; git and the Rust linker need it.
- Linux: `cc --version`. The Rust linker needs a C toolchain for every build. If it is missing, ask before installing `build-essential` (it is in the package line in step 4); if the person declines, stop.
- `cargo --version`. If it isn't found, try `~/.cargo/bin/cargo --version` before calling Rust missing: agent shells often lack `~/.cargo/bin` on PATH. If that works, continue, but your shell may not keep variables between commands, so start each later command that needs cargo or diskwarden with `PATH="$HOME/.cargo/bin:$PATH"`. It must be 1.90 or newer (the locked `tray-icon` and `muda` need it; a `--no-default-features` build needs 1.89 for std `File::try_lock`). If it is missing, ask the person to install Rust from https://rustup.rs; if it is older, ask before running `rustup update` (a distro-packaged cargo is usually too old).
- `mo --version`. diskwarden can't scan without Mole, so if it is missing, stop until it is installed. On macOS, ask before running `brew install tw93/tap/mole`. Elsewhere, point the person to https://github.com/tw93/Mole. Scheduled scans find `mo` only on the job's PATH or at `/opt/homebrew/bin/mo`, `/usr/local/bin/mo` or `~/.local/bin/mo`. If `command -v mo` points anywhere else (Linuxbrew, for example), tell the person scheduled scans will fail to find it until it is linked into one of those.
- `claude --version`. This one is optional: without it diskwarden judges plans with built-in rules. If it is missing, mention this and continue. Scheduled scans don't use your shell's PATH: they find `claude` only on the job's PATH (macOS: `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`) or at `~/.local/bin/claude`. If `command -v claude` points elsewhere (nvm, a custom npm prefix), tell the person scheduled scans will use the built-in rules.

**3. Get the source.**
```bash
git clone https://github.com/longfin/diskwarden.git
cd diskwarden
```

**4. Build and register.** Before you start, tell the person: the first scan can start as soon as diskwarden is registered. On macOS, until they grant Full Disk Access (step 6), macOS may ask whether diskwarden can access "data from other apps". Allowing or denying is safe; the scan only reads.

On macOS:
```bash
scripts/make-signing-identity.sh    # once; adds a local signing certificate to the login keychain
scripts/bundle-macos.sh --install   # builds the app, copies it to ~/Applications, runs `diskwarden install`
mkdir -p ~/.local/bin
ln -sf ~/Applications/diskwarden.app/Contents/MacOS/diskwarden ~/.local/bin/diskwarden
```
- macOS may ask for the keychain password, or ask to let `codesign` use the "diskwarden local" key, during `make-signing-identity.sh` or the first signing in `bundle-macos.sh`. The build waits on that dialog. Tell the person to approve it ("Always Allow" stops it on later rebuilds). Skipping this step still works, but macOS then asks for permissions again after every rebuild.
- If `~/.local/bin` is not on `PATH`, say so, or use the full path from here on.

On Linux:
```bash
sudo apt-get update && sudo apt-get install -y build-essential libgtk-3-dev libxdo-dev libayatana-appindicator3-dev libwebkit2gtk-4.1-dev   # ask first; Debian/Ubuntu names
cargo install --path crates/cli --locked
diskwarden install
```
- `cargo install` puts `diskwarden` in `~/.cargo/bin`. If that is not on PATH, use `~/.cargo/bin/diskwarden` for `install` and every later command, and tell the person.
- The `apt-get` line is the one exception to the no-`sudo` rule, and only with the person's OK.
- Without the GTK/WebKit packages, or for a CLI-only setup, keep `build-essential` and use `cargo install --path crates/cli --locked --no-default-features`. It has no tray and no review window; notifications are plain `notify-send` messages.

**5. Verify.** Run `diskwarden status`. One of the lines it prints contains `scheduler: … · tray: …`. Expect:
- `scheduler: installed`
- `tray: running`, on macOS GUI builds. It may take a few seconds after install. On Linux GUI builds, `tray: not running` is expected until the next login, because the tray is set to autostart then. Headless builds have no tray, so it always says `not running`.

A fresh install usually scans once right away, on both platforms, then ticks every 15 minutes. Scans delete nothing unless `auto_execute` is on (see the ground rules). With the `claude` CLI, a scan may spend a small amount of the person's Claude usage.

**6. Hand over to the person.** Tell them:
- On macOS, they must grant Full Disk Access themselves: System Settings › Privacy & Security › Full Disk Access › add `~/Applications/diskwarden.app`. Without it, macOS asks about "data from other apps" on every scan. You cannot do this step for them.
- diskwarden now checks the disk every 15 minutes. When cleanup is worth doing, it sends a notification. On macOS, clicking it opens the review window, where they choose what to run. On Linux the notification can't be clicked yet: open the window from the tray menu (검토 창 열기) or with `diskwarden ui`. With a headless build there is no window: they read a proposal with `diskwarden show` (ignore its `diskwarden ui` hint, which needs a GUI build) and act on it themselves with `diskwarden run <action>` or `diskwarden approve`.
- On Linux the schedule is a `systemctl --user` timer, so it runs only while they are logged in unless lingering is on (`loginctl enable-linger`, their call; it may need `sudo`). Notifications go through `notify-send` and silently go nowhere without a desktop notification daemon, so on a server they should check `diskwarden status` and `diskwarden show` themselves.
- `diskwarden uninstall` removes the scheduled jobs. On macOS, the app is in `~/Applications/diskwarden.app`.

## CLI
```bash
diskwarden tick --force         # scan once now (deletes nothing unless auto_execute is on)
diskwarden ui [id]              # review window
diskwarden actions [id]         # list one-off actions
diskwarden run <action>         # preview → confirm → run
diskwarden approve [id]         # run the full Mole plan (re-verified first)
diskwarden worktrees [--clean]  # list leftover agent worktrees / remove the safe ones
diskwarden reject [id] · show [id] · status · tray
diskwarden agent-files        # list agent leftovers (never deletes)
```
Config: copy [`config.example.toml`](config.example.toml) to `~/.config/diskwarden/config.toml` (Windows: `%APPDATA%`).
State: `~/.local/state/diskwarden` (Windows: `%LOCALAPPDATA%`). Override with `DISKWARDEN_CONFIG` / `DISKWARDEN_STATE`.

## Agent leftovers
`diskwarden agent-files` lists files that coding agents appear to have left behind, grouped by project, using Claude Code session transcripts (`~/.claude/projects/**/*.jsonl`) as provenance. The command only lists; it never deletes.

- Candidates: files git does not track (untracked, plus ignored directories). Dependency and build output such as `node_modules`, `target` and `dist` is Mole's territory and is skipped.
- **Recorded** (기록 확인): a transcript shows the agent creating the file with `Write`. Files outside a repository are listed only with this evidence.
- **Modified during a session** (세션 중 수정 추정): the file was last modified while a session was active in that repository. This is an inference meant to catch output created through the shell, so files a person added during a session can show up too. It is not applied to hidden files (`.env` and the like).
- Options: `--min-mb`, `--min-idle-days`, `--top`, `--json`. Codex sessions are not read.
- Proposals created by `tick` carry the same candidates in an "에이전트 산출물 후보" section (report and review window). By default only groups of 50MB or more that have been idle for over 14 days are shown; change this under `[agent_files]`. Paths are not sent to the LLM judge, and neither `approve` nor one-off actions delete these files.
- In the review window each group has two buttons: show it in the file manager, or move it to the Trash (휴지통으로, two presses). Trashing re-scans first and moves only files that are still candidates, refuses a group modified since the idle threshold, and sends the whole directory as one item when it holds nothing else. It is recoverable from the Trash and frees space only when the Trash is emptied. A directory is only sent whole inside a repository, and a group that has gained files since the proposal is refused. On macOS Finder does the move (which keeps "Put Back") and the first use asks for permission to control Finder; if Finder cannot be asked (permission refused, or a hardened-runtime build without the Apple Events entitlement), the file manager API is used instead.

## Layout
```
crates/core   diskwarden-core (library)
  config.rs     config and paths
  disk.rs       measurement (statvfs / GetDiskFreeSpaceExW), growth trend, triggers
  mole.rs       Mole adapter: runs `mo clean` (dry run and real), parses the dry run
  judge.rs      LLM judgment, hard rules, guard merge, size grounding
  actions.rs    one-off action catalog and relevance matching
  agentfiles.rs agent leftovers traced through session transcripts (read-only)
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
