<div align="center">
  <img src="desktop/src-tauri/icons/icon.png" width="92" alt="Blocker icon" />
  <h1>Blocker</h1>
  <p>
    A pomodoro timer, recurring focus windows and a managed site list — all backed by your
    system hosts file. Windows, macOS and Linux from one codebase.
  </p>
</div>

<p align="center">
  <a href="../../actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/ekaksh-12/blocker-gui/ci.yml?branch=main&label=CI" /></a>
  <a href="../../releases"><img alt="Release" src="https://img.shields.io/github/v/release/ekaksh-12/blocker-gui?label=release" /></a>
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg" />
  <img alt="Built with Rust" src="https://img.shields.io/badge/rust-2024%20edition-orange" />
</p>

---

## What it does

> **Credit:** Blocker is a fork of [Lmpkessels/blocker](https://github.com/Lmpkessels/blocker) by
> Luuk Kessels. The original Rust CLI, its hosts-file writing, the domain handling and the
> 10,000-keystroke unblock all come from that project — this fork adds the desktop app, schedules,
> allow-list mode and the rest of the list below. Licensed MIT, like the original.

Blocker writes a clearly marked section into your hosts file so every site on your list resolves
to `127.0.0.1` while a block is running. Unlike a browser extension it applies to *every* browser,
and to apps that use the system resolver.

- **Pomodoro timer** — focus/break cycles with presets, session dots, auto-start and one-click
  blocking while the timer runs.
- **Schedules** — recurring windows such as *Mon–Fri 09:00–17:00* or *22:30–07:00* (windows that
  end before they start run past midnight).
- **Site management** — paste any URL and Blocker normalises it, or add a whole pack (social,
  video, chat, shopping, news) in one go.
- **Progress** — daily/weekly totals, a seven-day chart, streaks and recent sessions.
- **A focus page** — blocked plain-HTTP requests land on a local page with a live countdown
  instead of a connection error. A hosts file cannot change the protocol or port, so `https://`
  sites are simply blocked (the browser shows its own connection error).
- **Plain blocks** — *Block right now* arms a block for a preset or a length you type, with no
  pomodoro involved.
- **Emergency escape hatch** — the CLI keeps the keystroke passphrase (10,000 by default), and
  *Settings → Early exit* makes the GUI's Stop button ask for the same passphrase, at a length you
  choose (1 to 50,000 keystrokes). The check runs in the elevated helper, so it cannot be skipped
  from the window.
- **Explained in place** — an ⓘ button beside every setting opens a plain-language explanation.
- **Survives a reboot** — the hosts entries and the deadline persist, and Blocker reconciles them
  on launch: an expired block is cleaned up, a block that is still counting down gets its unlock
  watcher and local focus page back.

## Download

Grab the file for your platform from the [latest release](../../releases/latest). Every tag builds
all three on GitHub Actions:

| Platform | Artifact | Notes |
| --- | --- | --- |
| Windows 10/11 | `Blocker_*_x64-setup.exe` | NSIS installer. Approve the UAC prompt when a block starts. |
| Linux | `Blocker_*_amd64.AppImage` | `chmod +x` and run. A `.deb` is published alongside it. |

The downloads contain the desktop app, which embeds the whole engine (hosts writing, both modes,
the domain feed and the focus-page servers). The standalone `blocker` CLI is not bundled — build it
with `cargo build --release` and copy `target/release/blocker` somewhere on your `PATH` if you want
it; every command it offers is also available in the app, including `kill` from the desktop binary.
| macOS 10.15+ | `Blocker_*_universal.dmg` | Universal (Apple Silicon + Intel). Approve the admin prompt when a block starts. |

The workflow targets are `ubuntu-22.04`, `windows-latest` and `macos-latest`; see
[`.github/workflows/release.yml`](.github/workflows/release.yml).

## How a block works

1. The UI asks for a length (timer, schedule window or a quick chip).
2. The privileged helper — `pkexec` on Linux, `osascript … with administrator privileges` on
   macOS, `ShellExecuteExW("runas")` on Windows — re-launches the app in a headless helper mode.
   The caller waits for it to exit and checks its exit code before reporting success.
3. The helper writes `/etc/blocker/session.json` (a versioned session record replaced
   atomically), rewrites the marked hosts section, and starts a detached watcher. It then waits
   for the watcher to confirm it reached its polling loop before committing; a failed write or a
   watcher that never starts restores the previous hosts file, session and domain list from a
   durable transaction journal instead of orphaning the block.
4. The watcher lifts the block at the wall-clock unlock time even if you quit the app, and the UI
   also self-heals if it notices an expired block.

Only the marked region is touched:

```
# BLOCKER START
127.0.0.1 youtube.com
127.0.0.1 www.youtube.com
# BLOCKER END
```

Blocker never changes the hosts file's permissions or ownership and never writes it in place: the
new content goes to a temp file in the same directory and is renamed over the original, so a
failure leaves the file untouched. File mode and (on Unix) owner/group are carried over.

Before the first write of a session, a verified copy of the clean hosts file is kept at
`/etc/blocker/hosts.original`. It is not rewritten while a block runs, so it always holds the
file as it was before the block. It is deleted once a restore succeeds. Replacing an existing
block is transactional: if the new hosts write or session commit fails, the previous hosts file,
session and domain list are restored byte-for-byte.

If a managed section is ever damaged (a missing, duplicated or unbalanced marker), cleanup fails
loudly instead of silently reporting success, and `sudo blocker repair` removes the damaged
section. Repair writes a verified copy of the damaged file to `/etc/blocker/repair-backups/`
before touching anything, and `sudo blocker restore [file]` puts the latest (or a named) backup
back.

## The app

| View | What lives there |
| --- | --- |
| **Focus** | Ring timer, presets (25/5, 50/10, 90/15), session dots, timer controls, quick blocks (15m–2h), "Stop" with an explicit confirmation, behaviour switches. |
| **Schedules** | Recurring windows with day toggles and a *blocking now* badge. Stopping a block by hand suppresses that window until it ends. |
| **Sites** | Add/edit/remove domains, filter, packs. |
| **Progress** | Today, this week, streak, session count, seven-day chart, recent sessions. |
| **Settings** | Durations, launch at login, permission test, data reset. |

Keyboard: <kbd>Space</kbd> start/pause, <kbd>1</kbd>–<kbd>5</kbd> switch views, <kbd>Esc</kbd>
close a dialog.

## Command line

The CLI still ships and works without the GUI:

```bash
sudo blocker add youtube.com     # add a domain to the block list
blocker list                     # show the list
sudo blocker block 30 min        # block everything on the list for 30 minutes
blocker status                   # time left on the current block
sudo blocker unblock             # keystrokes to lift it early (10,000 by default)
sudo blocker repair              # preview, then remove a damaged managed section
sudo blocker repair-preview      # show exactly what repair would delete
sudo blocker restore             # restore the latest pre-repair hosts backup
sudo blocker kill                # emergency: stop the app and lift every block
```

`blocker block 2 hour` also works, and `sudo blocker remove youtube.com` removes a domain.

## If something goes wrong

You are never trapped by a block: every block has a timer and ends on its own, and this one command
stops the app and clears everything it changed:

```bash
sudo ./Blocker_*_amd64.AppImage kill        # AppImage
sudo /usr/bin/blocker-desktop kill          # installed .deb
sudo blocker kill                           # the CLI, if you built it
```

```powershell
& "C:\Program Files\Blocker\Blocker.exe" kill   # Administrator PowerShell
```

```bash
sudo /Applications/Blocker.app/Contents/MacOS/Blocker kill   # macOS
```

It restores the original hosts file, drops the deadline so nothing re-arms, and stops
the Blocker window. It deliberately does **not** ask for the passphrase — it is the way out when the
GUI is misbehaving. The leftover watcher process notices the missing deadline and exits within a few
seconds, which also closes the local focus-page servers.

A reboot alone never lifts a block (the hosts entries and the deadline survive); the app reconciles
them on its next launch — see the feature list above.

## Modes: blacklist vs allow-list

Blocker can either deny a list of sites or permit only a list.

```bash
sudo blocker block 30 min                     # blacklist (default): block these sites
sudo blocker block 30 min --mode whitelist    # allow-list: block everything except these
```

- **Blacklist** — the domains on your list are pointed at `127.0.0.1`, so only they are blocked.
- **Allow-list** — the listed domains are left alone and every other domain is denied, using a
  bundled list of the top 100,000 domains. The UI has a mode switch, and the app remembers the
  last mode so the CLI and GUI always agree.

**Limitation:** a hosts file has no wildcards. Allow-list mode is therefore an approximation:
anything outside the bundled 100k list is not covered, and browsers using their own
"secure DNS"/DoH resolver can bypass the hosts file entirely.

The bundled allow-list seed data is derived from the
[Majestic Million](https://majestic.com/reports/majestic-million), licensed CC-BY 3.0.

## Build from source

Requirements: Rust (2024 edition), and for the desktop shell the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/)
(WebKitGTK 4.1 + GTK 3 on Linux, WebView2 on Windows, Xcode CLT on macOS).

```bash
# CLI only
cargo build --release
./target/release/blocker --help

# Desktop app (dev)
cd desktop/src-tauri
cargo tauri dev

# Desktop app + installers for the current platform
cargo tauri build
# bundles land in desktop/src-tauri/target/release/bundle/
```

`cargo tauri` comes from `cargo install tauri-cli --version "^2"`, or use
`npx @tauri-apps/cli@^2`.

### Layout

```
src/                 core: hosts editing, block lifecycle, focus-page server, CLI
desktop/ui/          the UI (plain HTML/CSS/JS, no bundler)
desktop/src-tauri/   Tauri shell: state, elevation, notifications, autostart
tests/               domain normalisation and block-lifecycle tests
.github/workflows/   CI and the multi-platform release
```

## Platform notes

- **Windows** — the hosts file needs administrator rights, so every block start shows a UAC prompt.
  Installations are per-machine because the app edits a machine-wide file.
- **macOS** — Gatekeeper may ask you to confirm the app the first time. Blocking raises the standard
  admin dialog.
- **Linux** — elevation uses `pkexec`; a polkit agent must be running (any desktop environment has
  one). Passwordless `sudo` is used as a fallback.
- **The focus page** is plain HTTP on port 80 only, and needs permission to bind that port. When
  it is unavailable the block still works; blocked requests just fail to connect. HTTPS sites never
  show the page, because a hosts file cannot redirect port 443.
- **Recovery** — the unlock watcher retries a failed restore every 15 seconds and records the last
  error in `/etc/blocker/recovery_error` (shown in the app and by `blocker status`). If you ever
  need to intervene by hand, `/etc/blocker/hosts.original` is the pre-block file.
- **Schedules only fire while the app is running** — enable *Launch at login* in Settings.

## License

MIT. This project is a fork of [Lmpkessels/blocker](https://github.com/Lmpkessels/blocker) by Luuk
Kessels — the original CLI, hosts-writing approach and block page come from there. See
[LICENSE](LICENSE).
