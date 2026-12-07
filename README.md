# kraken-lcd

> Native Rust controller for **NZXT Kraken Z (Z53 / Z63 / Z73)** circular LCD liquid coolers on Linux & KDE Plasma Wayland — direct USB HID + Bulk driver (no `liquidctl` dependency), rootless `/sys/class/hwmon` telemetry, native system tray icon, and a live-preview `egui` configuration UI.

[![License: MIT](https://img.shields.io/badge/License-MIT-50d2a0.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-orange.svg)](Cargo.toml)
[![Platform: Linux Wayland/X11](https://img.shields.io/badge/Linux-Wayland%20%7C%20X11-6eb4f0.svg)](#)

<p align="center">
  <img src="docs/screenshots/ui-screens.png" alt="Kraken LCD Settings UI — Screens & Live Circular Preview" width="880" />
</p>

---

## LCD Screen Gallery

Every screen renders natively at **320×320** using `tiny-skia` anti-aliased vector graphics and `ab_glyph` typography (with hardware rotation support for `0°`, `90°`, `180°`, and `270°`):

| Radial Arc Gauges | 60s Thermal Sparkline | AMD GPU Deep-Dive | System Load & Power |
| :---: | :---: | :---: | :---: |
| <img src="docs/screenshots/lcd-radial-gauges.png" width="180" alt="Radial Arc Gauges" /> | <img src="docs/screenshots/lcd-sparkline.png" width="180" alt="Thermal Sparkline Graph" /> | <img src="docs/screenshots/lcd-gpu.png" width="180" alt="AMD GPU Deep-Dive" /> | <img src="docs/screenshots/lcd-system-load.png" width="180" alt="System Load and Power" /> |

| Classic Temperatures | Pump & Radiator Fans | Digital Watchface | Analog Watchface |
| :---: | :---: | :---: | :---: |
| <img src="docs/screenshots/lcd-temps.png" width="180" alt="Classic Temperatures" /> | <img src="docs/screenshots/lcd-fans.png" width="180" alt="Fans and Pump" /> | <img src="docs/screenshots/lcd-clock-digital.png" width="180" alt="Digital Clock" /> | <img src="docs/screenshots/lcd-clock-analog.png" width="180" alt="Analog Clock" /> |

| Now Playing (MPRIS) | Transient Notification | Thermal Alert Override |
| :---: | :---: | :---: |
| <img src="docs/screenshots/lcd-now-playing.png" width="180" alt="Now Playing MPRIS" /> | <img src="docs/screenshots/lcd-notify.png" width="180" alt="Transient Notification" /> | <img src="docs/screenshots/lcd-thermal-alert.png" width="180" alt="Thermal Alert Override" /> |

Also included: **Animated GIF / Static Image** screens (with drag-to-pan circular crop, zoom, speed control, and one-click `ffmpeg` MP4/WebM → GIF import) and a **Custom Metrics Builder** (1–4 rows from any `hwmon` sensor or `/proc` metric).

---

## Settings UI Tour

<details open>
<summary><strong>Display &amp; Power</strong> — Brightness, hardware orientation, screen-lock/sleep auto-dimming, day/night schedule, and per-sensor thermal alerts</summary>
<p align="center">
  <img src="docs/screenshots/ui-display-power.png" alt="Display and Power settings" width="840" />
</p>
</details>

<details>
<summary><strong>Sensors &amp; Cooling</strong> — Direct <code>/sys/class/hwmon</code> sensor pickers + opt-in Kraken pump/fan curve editor with automatic CoolerControl detection</summary>
<p align="center">
  <img src="docs/screenshots/ui-sensors-cooling.png" alt="Sensors and Cooling settings" width="840" />
</p>
</details>

<details>
<summary><strong>Context-Aware Profiles</strong> — Auto-switch screens and brightness when games or matching apps are running</summary>
<p align="center">
  <img src="docs/screenshots/ui-profiles.png" alt="Profiles settings" width="840" />
</p>
</details>

<details>
<summary><strong>Appearance</strong> — TrueType font picker, full RGB palette customization, and thermal color thresholds</summary>
<p align="center">
  <img src="docs/screenshots/ui-appearance.png" alt="Appearance settings" width="840" />
</p>
</details>

---

## Key Features

- **Direct USB HID + USB Bulk Driver (`src/kraken.rs`)**
  - Talks directly to `/dev/hidraw*` (`hidapi` `linux-shared-hidraw`, coexisting cleanly with the Linux `nzxt-kraken3` hwmon kernel driver) and USB Interface 0 Bulk EP `0x02` (`rusb`) — **zero `liquidctl` dependency**.
  - **Pinned On-Device GIF Buckets**: Uploads GIFs once into onboard buckets `2..=15` and ping-pongs live static screens across buckets `0..=1`, turning repeat GIF switches into a single 64-byte HID command (~1 ms, zero USB bulk re-upload, reduced flash wear).
- **Zero-Subprocess Rootless Telemetry (`src/telemetry.rs`)**
  - Reads `/sys/class/hwmon`, `/proc/stat`, `/proc/meminfo`, `zenergy` (`Esocket0` → live CPU package watts), and `amdgpu` DRM stats directly, maintaining a 60-sample rolling sparkline buffer.
- **Desktop & Power Integration (`src/desktop.rs`)**
  - **Auto-Dim on Lock / Sleep**: Watches `org.freedesktop.ScreenSaver` and `org.freedesktop.login1` (`PrepareForSleep`) over D-Bus to drop LCD brightness (default `0%`) and pause uploads while locked or asleep.
  - **Day / Night Brightness Schedule**: Automatically transitions between daytime and nighttime brightness by local clock hour.
  - **MPRIS Now Playing**: Displays active player `Identity`, track title, artist, and cached album art; automatically skips itself when nothing is playing.
  - **Thermal Alert Override**: Independent per-sensor CPU / GPU / Coolant warning thresholds with configurable hysteresis.
  - **Context-Aware Profiles**: Automatically switches active screen sets & brightness when matching processes (e.g., `gamescope`, `mangohud`, games) are running.
- **Safe CoolerControl Coexistence**
  - Automatically scans `/proc` for external cooling daemons (`coolercontrold`, `fancontrol`, `nbfc_service`, `liquidcfg`). Direct HID pump & radiator fan curve control (`0x72`) is **disabled by default** and requires explicitly ticking an override confirmation checkbox if an external controller is active.
- **System Tray (`ksni`) & Single-Instance Settings UI (`eframe`/`egui`)**
  - Native KDE Plasma Wayland `StatusNotifierItem` with status-colored ring icon, live CPU/GPU/Watts/RPM tooltip, pause/resume, screen switcher, profile switcher, quick brightness presets, and click-to-focus Settings window.

---

## CLI Usage

```bash
# Run background daemon + system tray (default, managed by systemd --user)
kraken-lcd

# Open (or focus existing) graphical Settings UI
kraken-lcd --settings

# Control the running daemon over Unix socket IPC
kraken-lcd --status
kraken-lcd --next
kraken-lcd --pause
kraken-lcd --resume
kraken-lcd --toggle-pause
kraken-lcd --brightness 60
kraken-lcd --profile gaming       # or `--profile auto`
kraken-lcd --screen radial-1
kraken-lcd --reload

# Flash a transient notification banner on the LCD (great for builds/scripts/hooks)
kraken-lcd --notify "Build Passed" --body "11 tests ok" --seconds 6 --accent green
```

Configuration is stored at `~/.config/kraken-lcd/config.toml` (auto-initialized on first run, inheriting the Kraken's current hardware LCD orientation so mounted coolers are never rotated unexpectedly).

---

## Requirements

- Linux with udev `uaccess` permissions for NZXT Kraken Z (`1e71:3008` — e.g. from `liquidctl`'s `71-liquidctl.rules` or equivalent `SUBSYSTEMS=="usb", ATTRS{idVendor}=="1e71", ATTRS{idProduct}=="3008", TAG+="uaccess"`).
- Build/runtime libraries: `libusb-1.0`, `hidapi` (`libhidapi-hidraw`), `dbus`, and a TrueType font (e.g. `DejaVuSans` / `NotoSans` / `RobotoMonoNerdFont`).
- Optional: `ffmpeg` (for MP4/WebM/MKV → GIF import inside the Settings UI).

---

## Build & Install

```bash
cargo build --release

# Install binary, systemd --user unit, and KDE desktop launcher + icon
install -Dm755 target/release/kraken-lcd ~/.local/bin/kraken-lcd
install -Dm644 kraken-lcd.service ~/.config/systemd/user/kraken-lcd-cycler.service
install -Dm644 kraken-lcd.desktop ~/.local/share/applications/kraken-lcd.desktop
install -Dm644 assets/kraken-lcd.svg ~/.local/share/icons/hicolor/scalable/apps/kraken-lcd.svg

systemctl --user daemon-reload
systemctl --user enable --now kraken-lcd-cycler.service
```

---

## Architecture

| Module | Responsibility |
| :--- | :--- |
| [src/kraken.rs](src/kraken.rs) | Direct USB HID (`hidraw`) + Bulk (`rusb`) driver, pinned GIF buckets, ping-pong static slots, opt-in HID speed curves |
| [src/telemetry.rs](src/telemetry.rs) | Rootless `/sys/class/hwmon`, `/proc`, `zenergy`, DRM GPU telemetry, 60-sample history ring buffer, external controller detection |
| [src/desktop.rs](src/desktop.rs) | Session & system D-Bus watcher (`ScreenSaver`, `logind`, `MPRIS` + album art cache) |
| [src/render.rs](src/render.rs) | `320×320` circular LCD renderer (`tiny-skia` + `ab_glyph`) with chord-aware text fitting & bezel preview |
| [src/media.rs](src/media.rs) | Square crop/zoom/pan/speed transform for GIFs/images and `ffmpeg` video-to-GIF importer |
| [src/cycler.rs](src/cycler.rs) | Interruptible cycling daemon, profile matching, thermal alert hysteresis, notifications, and power dimming |
| [src/ipc.rs](src/ipc.rs) | JSON-line Unix socket (`$XDG_RUNTIME_DIR/kraken-lcd/control.sock`) & settings focus socket |
| [src/tray.rs](src/tray.rs) | Native `StatusNotifierItem` (`ksni`) system tray icon & menu |
| [src/ui.rs](src/ui.rs) | `eframe`/`egui` 5-tab Settings UI with live circular preview & drag-to-crop |

---

## License

Licensed under the [MIT License](LICENSE).
