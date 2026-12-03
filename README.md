<div align="center">

# Steam Status Scheduler

**Lightweight, native Windows tray app in Rust that automatically reconciles your Steam Friends status on a weekly schedule.**

[![Release](https://img.shields.io/github/v/release/pieinajar/steam-status-scheduler?style=flat-square&color=38bdf8)](https://github.com/pieinajar/steam-status-scheduler/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/pieinajar/steam-status-scheduler/ci.yml?style=flat-square&label=CI)](https://github.com/pieinajar/steam-status-scheduler/actions/workflows/ci.yml)
[![Downloads](https://img.shields.io/github/downloads/pieinajar/steam-status-scheduler/total?style=flat-square&color=4ade80)](https://github.com/pieinajar/steam-status-scheduler/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078D6?style=flat-square)](#installation)
[![License](https://img.shields.io/github/license/pieinajar/steam-status-scheduler?style=flat-square)](LICENSE)

<br />

[![Download Latest Release](https://img.shields.io/badge/Download_Latest_Release-Portable_.exe-2563eb?style=for-the-badge)](https://github.com/pieinajar/steam-status-scheduler/releases/latest)

<p>
  <a href="#features">Features</a> •
  <a href="#installation">Installation</a> •
  <a href="#tray--status-indicators">Tray Controls</a> •
  <a href="#configuration">Configuration</a> •
  <a href="#how-it-works">How It Works</a>
</p>

<br />

<img src="docs/screenshot.png" alt="Steam Status Scheduler — Settings Window" width="840" />

</div>

---

## Features

- **Bulletproof state reconciliation** — Handles PC restarts, sleep/hibernation wake-ups (`WM_POWERBROADCAST`), and late Steam launches. Never misses a scheduled switch just because your PC or Steam was off at the exact transition minute.
- **Respects manual overrides** — Applies each scheduled transition once per Steam session (`PID + occurrence + status`). If you manually change your status in Steam mid-day, the scheduler leaves it alone until the next scheduled transition or config edit.
- **Zero gaming overhead** — Single portable `.exe` with a dual-process architecture:
  - **Tray daemon (default):** Idle Win32 message loop using **~2 MB private RAM**, **0% CPU**, and **0% GPU**.
  - **Settings UI (`--ui`):** Spawned on demand from the tray and exits completely when closed, releasing all UI/GPU memory immediately.
- **Visual 7x24h schedule editor** — Live color-coded weekly preview, weekday/weekend presets, interactive time picker, conflict highlighting, **Skip Next** / pause controls, live `config.toml` reload, and Registry-backed **Start with Windows** toggle.
- **100% local, zero credentials** — Dispatches Steam's built-in `steam://friends/status/...` URIs locally. Never touches your account, tokens, or network traffic.

---

## Installation

### Portable Binary (Recommended)

1. Download **`steam-status-scheduler.exe`** from the [**Releases**](https://github.com/pieinajar/steam-status-scheduler/releases/latest) page.
2. Move it to a permanent folder (for example, `C:\Tools\steam-status-scheduler\`).
3. Run `steam-status-scheduler.exe`. On first launch, it creates a starter schedule and opens the Settings window.
4. Enable **Start with Windows** in Settings (or from the tray context menu) to launch automatically on sign-in.

> [!NOTE]
> Because the binary is portable and unsigned, Windows SmartScreen may show a warning on first run. You can verify the executable against the `.sha256` checksum attached to every GitHub Release, or build it yourself from source.

> [!TIP]
> **Updating:** Right-click the tray icon → **Exit**, replace `steam-status-scheduler.exe` in the same folder, and start it again. Your schedule and autostart entry remain intact.

<details>
<summary><strong>Building from source</strong></summary>

<br />

**Prerequisites:**
- Rust toolchain (`x86_64-pc-windows-msvc`) via [rustup](https://rustup.rs/)
- Visual Studio Build Tools (*Desktop development with C++* workload)

```powershell
git clone https://github.com/pieinajar/steam-status-scheduler.git
cd steam-status-scheduler
cargo build --release
```

The standalone executable will be generated at `target\release\steam-status-scheduler.exe`.

</details>

---

## Tray & Status Indicators

| Action | Behavior |
| :--- | :--- |
| **Double-click (Left)** | Open or focus the Settings window |
| **Right-click** | Open context menu (*Force Sync*, *Skip Next*, *Pause*, *Start with Windows*, *Exit*) |
| **Hover** | Show current status and next scheduled transition |

The tray icon and window badge update automatically to reflect the live state:

| Indicator | Meaning |
| :--- | :--- |
| 🔵 **Sky Blue** | `Online` |
| ⚪ **Slate Grey** | `Invisible` |
| 🟠 **Amber** | `Away` |
| 🔴 **Crimson** | `Offline` (scheduled or Steam not running) |
| 🟣 **Violet Ring** | `Manual` (no active rule — full manual control) |
| ⏸️ **Violet Pause** | Scheduler paused (`1h`, `2h`, or indefinitely) or active transition skipped |
| ❗ **Red Alert** | Configuration error (recovery screen in Settings, details in `app.log`) |

---

## Configuration

All files live in standard Windows user directories (accessible directly via **Advanced → Config Folder / Log File** or the tray menu):

| File | Location | Purpose |
| :--- | :--- | :--- |
| `config.toml` | `%APPDATA%\steam-status-scheduler\` | Weekly rules and polling settings (hot-reloaded live in daemon and UI; broken files can be repaired or reset with a `config.toml.bak` backup in Settings) |
| `state.json` | `%LOCALAPPDATA%\steam-status-scheduler\` | Applied session tracking, pause state, and queued skipped transition |
| `app.log` | `%LOCALAPPDATA%\steam-status-scheduler\` | Rotating diagnostics log (`512 KB` cap) |

<details>
<summary><strong>Example <code>config.toml</code></strong></summary>

```toml
version = 1

[settings]
poll_interval_secs = 15
steam_ready_delay_secs = 20

[[rules]]
enabled = true
at = "08:30"
status = "online"
days = ["mon", "tue", "wed", "thu", "fri"]

[[rules]]
enabled = true
at = "18:00"
status = "invisible"
days = ["mon", "tue", "wed", "thu", "fri"]
```

</details>

---

## How It Works

1. Enabled rules are compiled onto a cyclic weekly timeline (`Mon 00:00` → `Sun 23:59`).
2. On every poll tick, config change, or system wake-up, the engine resolves the most recent transition at or before local wall-clock time using pure calendar arithmetic (immune to DST 23h/25h shifts).
3. Once `steam.exe` and `steamwebhelper.exe` are running past `steam_ready_delay_secs`, the reconciler checks whether `(steam_pid, occurrence_key, status)` has already been applied or skipped.
4. If not, it dispatches the corresponding `steam://friends/status/...` URI once and records the result. Setting a rule to **`Manual`** hands control back to you until the next non-manual transition.

---

## Development

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

Released under the [GNU General Public License v3.0](LICENSE).