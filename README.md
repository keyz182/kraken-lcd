# kraken-lcd

Full-featured Rust controller for NZXT Kraken Z (Z53/Z63/Z73) circular LCD coolers on Linux/KDE Wayland:

- **Direct USB HID + USB Bulk driver** (`hidapi` over `hidraw` + `rusb` Interface 0) with **pinned on-device GIF buckets** (instant 1ms switches with zero USB bulk re-upload and reduced flash wear) and ping-pong static slots.
- **Rootless direct `/sys/class/hwmon` + `/proc` + DRM telemetry** (CPU °C/%/Watts via `zenergy`, AMD GPU edge/junction/mem/PPT/clocks/fan/VRAM, Kraken coolant/pump/fan) with zero subprocess forks and a 60-sample rolling history buffer.
- **9 LCD Screen Types + Overlays** rendered natively at `320×320` with `tiny-skia` vector arcs/graphs and `ab_glyph` typography:
  - Animated GIF / Static Image (with interactive drag-to-pan, zoom, speed, and one-click `ffmpeg` MP4/WebM → GIF importer)
  - Dual Radial Arc Gauges
  - 60-second Thermal Sparkline Graph
  - AMD GPU Deep-Dive (Edge / Hotspot / Mem / PPT bar / Clock / Fan / Load)
  - System Load & Power (CPU %, RAM GB, CPU & GPU Watts)
  - Now Playing (MPRIS D-Bus album art & track info; auto-skips when idle)
  - Minimal Analog / Digital Watchface Clock (with coolant-temp bezel ring)
  - Custom Metric Screen Builder (1–4 user-defined rows from any `hwmon` or system metric)
  - Classic Temperatures & Fans screens
  - Thermal Alert Override (with hysteresis) & Transient Notification Banner (`--notify`)
- **Power & Context Automation**:
  - Auto-dim & pause uploads on desktop screen-lock (`org.freedesktop.ScreenSaver`) or sleep (`org.freedesktop.login1`)
  - Day / Night brightness schedule
  - Process-triggered Profiles (e.g., Gaming profile)
- **Opt-In Cooling Curves with External Controller Detection**: Automatically detects `coolercontrold` / `fancontrol` and keeps HID curve writes disabled unless explicitly overridden.
- **System Tray (`ksni`) + Settings UI (`eframe`/`egui`)**: Single-instance focus-on-click, live `240×240` circular preview for all screen types, and KDE `.desktop` launcher.

## CLI Usage

```bash
# Run daemon + system tray (default, managed by systemd --user)
kraken-lcd

# Open or focus graphical settings window
kraken-lcd --settings

# Live daemon control
kraken-lcd --status
kraken-lcd --next
kraken-lcd --pause | --resume | --toggle-pause
kraken-lcd --brightness 70
kraken-lcd --profile gaming     # or --profile auto
kraken-lcd --reload

# Flash a transient notification on the LCD
kraken-lcd --notify "Build Passed" --body "All tests green" --seconds 6 --accent green
```

Configuration is saved to `~/.config/kraken-lcd/config.toml`.

## Build & Install

```bash
cargo build --release
install -Dm755 target/release/kraken-lcd ~/.local/bin/kraken-lcd
install -Dm644 kraken-lcd.service ~/.config/systemd/user/kraken-lcd-cycler.service
install -Dm644 kraken-lcd.desktop ~/.local/share/applications/kraken-lcd.desktop
install -Dm644 assets/kraken-lcd.svg ~/.local/share/icons/hicolor/scalable/apps/kraken-lcd.svg
systemctl --user daemon-reload
systemctl --user enable --now kraken-lcd-cycler.service
```
