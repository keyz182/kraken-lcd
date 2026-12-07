use crate::config::{
    AppearanceConfig, Config, CustomMetricRow, FONT_CANDIDATES, MediaTransform, MetricSource,
    ProfileConfig, ScreenConfig, ScreenKind,
};
use crate::cycler::render_screen_kind;
use crate::ipc::{DaemonSnapshot, IpcRequest, IpcResponse, NotificationPayload, send_request};
use crate::kraken::interpolate_curve_20_to_59;
use crate::media::{PreviewFrame, import_video_as_gif, load_media_preview_frames};
use crate::render::{Renderer, apply_circular_mask};
use crate::telemetry::{
    SensorOption, SystemTelemetry, TelemetryCollector, detect_external_fan_controllers,
    list_hwmon_temperature_sensors,
};
use anyhow::Result;
use eframe::egui::{self, Color32, ColorImage, Pos2, Rect, RichText, Stroke, TextureHandle, TextureOptions, Vec2};
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const PREVIEW_PX: u32 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Screens,
    DisplayPower,
    Profiles,
    SensorsCooling,
    Appearance,
}

struct CachedGifPreview {
    path: String,
    transform: MediaTransform,
    frames: Vec<(TextureHandle, u64)>,
    frame_idx: usize,
    last_advance: Instant,
    error: Option<String>,
}

struct VideoImportDialog {
    input_path: String,
    start_secs: f32,
    duration_secs: f32,
    fps: u8,
    target_screen_id: Option<String>,
}

pub fn run_settings_ui() -> Result<()> {
    run_settings_ui_inner(None)
}

pub fn run_screenshot_capture(out_dir: &Path) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    export_lcd_screen_gallery(out_dir)?;
    run_settings_ui_inner(Some(out_dir.to_path_buf()))
}

fn export_lcd_screen_gallery(out_dir: &Path) -> Result<()> {
    use crate::desktop::NowPlayingInfo;
    use crate::render::render_bezel_frame;
    use crate::telemetry::{GpuTelemetry, HistoryPoint};

    let cfg = Config::load().unwrap_or_default();
    let renderer = Renderer::new(&cfg.appearance.font_path)?;
    let app = &cfg.appearance;
    let size = (320, 320);

    let mut tel = SystemTelemetry::default();
    tel.cpu_temp = Some(64.0);
    tel.gpu_temp = Some(51.0);
    tel.cpu_pct = Some(28.0);
    tel.cpu_watts = Some(68.0);
    tel.ram_used_gb = Some(34.0);
    tel.ram_total_gb = Some(64.0);
    tel.ram_pct = Some(53.0);
    tel.gpu = GpuTelemetry {
        edge_c: Some(51.0),
        junction_c: Some(64.0),
        mem_c: Some(68.0),
        power_w: Some(145.0),
        power_cap_w: Some(330.0),
        busy_pct: Some(62.0),
        sclk_mhz: Some(2340),
        mclk_mhz: Some(1249),
        fan_rpm: Some(1420),
        vram_used_gb: Some(7.4),
        vram_total_gb: Some(20.0),
    };
    tel.kraken.coolant_c = Some(36.4);
    tel.kraken.pump_rpm = Some(2840);
    tel.kraken.pump_duty = Some(88.0);
    tel.kraken.fan_rpm = Some(1440);
    tel.kraken.fan_duty = Some(72.0);

    let history: Vec<HistoryPoint> = (0..60)
        .map(|i| {
            let t = i as f32 / 59.0;
            let wave = (t * 9.0).sin() * 4.5;
            HistoryPoint {
                cpu_c: Some(54.0 + t * 18.0 + wave),
                gpu_c: Some(42.0 + t * 14.0 + (t * 6.0).cos() * 2.5),
                coolant_c: Some(33.5 + t * 3.2),
                cpu_pct: Some(25.0 + t * 35.0),
                gpu_watts: Some(50.0 + t * 120.0),
            }
        })
        .collect();

    let media = NowPlayingInfo {
        playing: true,
        player: "Music Assistant".into(),
        title: "Slim Pickens Does The Right Thing".into(),
        artist: "The Offspring".into(),
        album: "Days Go By".into(),
        art_path: None,
    };

    let notif = NotificationPayload {
        title: "Build Passed".into(),
        body: "11 tests ok in 0.05s".into(),
        duration_secs: 6.0,
        accent: [80, 210, 120],
    };

    let mut alert_tel = tel.clone();
    alert_tel.cpu_temp = Some(98.0);

    let shots: Vec<(&str, image::RgbImage)> = vec![
        ("lcd-radial-gauges.png", renderer.render_radial_gauges(app, &tel, size)),
        ("lcd-sparkline.png", renderer.render_sparkline(app, &tel, &history, size)),
        ("lcd-gpu.png", renderer.render_gpu_details(app, &tel, size)),
        ("lcd-system-load.png", renderer.render_system_load(app, &tel, size)),
        ("lcd-temps.png", renderer.render_temps(app, &tel, size)),
        ("lcd-fans.png", renderer.render_fans(app, &tel, size)),
        ("lcd-clock-digital.png", renderer.render_clock(app, &tel, false, true, size)),
        ("lcd-clock-analog.png", renderer.render_clock(app, &tel, true, true, size)),
        ("lcd-now-playing.png", renderer.render_now_playing(app, Some(&media), size)),
        ("lcd-notify.png", renderer.render_notification(app, &notif, size)),
        ("lcd-thermal-alert.png", renderer.render_thermal_alert(app, "CPU 98°C", &alert_tel, size)),
    ];

    for (name, rgb) in shots {
        let framed = render_bezel_frame(&rgb);
        framed.save(out_dir.join(name))?;
    }
    Ok(())
}

struct AutoCapture {
    out_dir: std::path::PathBuf,
    steps: Vec<(Tab, &'static str, ScreenKind)>,
    step_idx: usize,
    frames_waited: u32,
    requested: bool,
}

impl AutoCapture {
    fn new(out_dir: std::path::PathBuf) -> Self {
        Self {
            out_dir,
            steps: vec![
                (Tab::Screens, "ui-screens.png", ScreenKind::RadialGauges),
                (Tab::DisplayPower, "ui-display-power.png", ScreenKind::Sparkline),
                (Tab::Profiles, "ui-profiles.png", ScreenKind::GpuDetails),
                (Tab::SensorsCooling, "ui-sensors-cooling.png", ScreenKind::SystemLoad),
                (
                    Tab::Appearance,
                    "ui-appearance.png",
                    ScreenKind::Clock {
                        analog: true,
                        hour_24: true,
                    },
                ),
            ],
            step_idx: 0,
            frames_waited: 0,
            requested: false,
        }
    }
}

fn run_settings_ui_inner(capture_dir: Option<std::path::PathBuf>) -> Result<()> {
    let focus_flag = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(true));
    let sock_path = Config::settings_socket_path();
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock_path);

    let listener_flag = Arc::clone(&focus_flag);
    let listener_run = Arc::clone(&running);
    let listener_sock = sock_path.clone();
    let _ = thread::Builder::new()
        .name("kraken-settings-focus".into())
        .spawn(move || {
            let Ok(listener) = UnixListener::bind(&listener_sock) else {
                return;
            };
            let _ = listener.set_nonblocking(true);
            while listener_run.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok(_) => {
                        listener_flag.store(true, Ordering::Relaxed);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(80));
                    }
                    Err(_) => break,
                }
            }
            let _ = fs::remove_file(&listener_sock);
        });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 690.0])
            .with_min_inner_size([840.0, 580.0])
            .with_title("Kraken LCD Settings"),
        ..Default::default()
    };

    let res = eframe::run_native(
        "Kraken LCD Settings",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            install_system_fallback_fonts(&cc.egui_ctx);
            if capture_dir.is_some() {
                cc.egui_ctx.style_mut(|s| {
                    s.interaction.tooltip_delay = 3600.0;
                    s.interaction.show_tooltips_only_when_still = true;
                });
            }
            Ok(Box::new(SettingsApp::new(focus_flag, capture_dir)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"));

    running.store(false, Ordering::Relaxed);
    let _ = fs::remove_file(&sock_path);
    res
}

fn install_system_fallback_fonts(ctx: &egui::Context) {
    const FALLBACKS: &[&str] = &[
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/TTF/RobotoMonoNerdFont-Regular.ttf",
    ];

    let mut fonts = egui::FontDefinitions::default();
    let mut added = false;
    for (idx, path) in FALLBACKS.iter().enumerate() {
        if let Ok(bytes) = fs::read(path) {
            let key = format!("sys_fallback_{idx}");
            fonts.font_data.insert(
                key.clone(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                let insert_at = fam.len().min(1 + idx);
                fam.insert(insert_at, key.clone());
            }
            if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                let insert_at = fam.len().min(1 + idx);
                fam.insert(insert_at, key);
            }
            added = true;
        }
    }
    if added {
        ctx.set_fonts(fonts);
    }
}

struct SettingsApp {
    config: Config,
    saved_config: Config,
    tab: Tab,
    preview_screen_id: Option<String>,
    follow_active_screen: bool,
    focus_requested: Arc<AtomicBool>,

    daemon_online: bool,
    snapshot: DaemonSnapshot,
    local_collector: TelemetryCollector,
    local_telemetry: SystemTelemetry,
    sensor_options: Vec<SensorOption>,
    external_controllers: Vec<String>,

    renderer: Option<Renderer>,
    static_preview_tex: Option<TextureHandle>,
    gif_preview: Option<CachedGifPreview>,

    video_import: Option<VideoImportDialog>,
    new_profile_name: String,

    last_poll: Instant,
    status_message: Option<(String, bool, Instant)>,
    auto_capture: Option<AutoCapture>,
}

impl SettingsApp {
    fn new(focus_requested: Arc<AtomicBool>, capture_dir: Option<std::path::PathBuf>) -> Self {
        let config = Config::load().unwrap_or_default();
        let renderer = Renderer::new(&config.appearance.font_path).ok();
        let mut local_collector = TelemetryCollector::new();
        let local_telemetry = local_collector.sample(&config.sensors, None);
        let external_controllers = detect_external_fan_controllers();
        let mut app = Self {
            saved_config: config.clone(),
            config,
            tab: Tab::Screens,
            preview_screen_id: None,
            follow_active_screen: true,
            focus_requested,
            daemon_online: false,
            snapshot: DaemonSnapshot::default(),
            local_collector,
            local_telemetry,
            sensor_options: Vec::new(),
            external_controllers,
            renderer,
            static_preview_tex: None,
            gif_preview: None,
            video_import: None,
            new_profile_name: String::new(),
            last_poll: Instant::now() - Duration::from_secs(10),
            status_message: None,
            auto_capture: capture_dir.map(AutoCapture::new),
        };
        app.refresh_sensors();
        app.poll_daemon();
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error, Instant::now()));
    }

    fn refresh_sensors(&mut self) {
        self.sensor_options = list_hwmon_temperature_sensors();
        self.external_controllers = detect_external_fan_controllers();
        self.local_telemetry = self.local_collector.sample(&self.config.sensors, None);
    }

    fn poll_daemon(&mut self) {
        match send_request(&IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { snapshot }) => {
                self.daemon_online = true;
                if !snapshot.external_controllers.is_empty() {
                    self.external_controllers = snapshot.external_controllers.clone();
                }
                self.snapshot = snapshot;
            }
            _ => {
                self.daemon_online = false;
            }
        }
        self.local_telemetry = self.local_collector.sample(&self.config.sensors, None);
        self.last_poll = Instant::now();
    }

    fn effective_telemetry(&self) -> SystemTelemetry {
        let mut tel = self.local_telemetry.clone();
        if self.daemon_online {
            if self.snapshot.telemetry.cpu_watts.is_some() {
                tel.cpu_watts = self.snapshot.telemetry.cpu_watts;
            }
            if self.snapshot.telemetry.cpu_pct.is_some() {
                tel.cpu_pct = self.snapshot.telemetry.cpu_pct;
            }
            if self.snapshot.kraken.coolant_c.is_some() {
                tel.kraken = self.snapshot.kraken;
            }
        }
        tel
    }

    fn effective_history(&self) -> Vec<crate::telemetry::HistoryPoint> {
        if self.daemon_online && self.snapshot.history.len() >= 2 {
            self.snapshot.history.clone()
        } else {
            self.local_collector.history_vec()
        }
    }

    fn selected_preview_screen_id(&self) -> Option<String> {
        if self.follow_active_screen {
            if let Some(active_id) = &self.snapshot.active_screen_id {
                if self.config.screens.iter().any(|s| &s.id == active_id) {
                    return Some(active_id.clone());
                }
            }
        }
        if let Some(id) = &self.preview_screen_id {
            if self.config.screens.iter().any(|s| &s.id == id) {
                return Some(id.clone());
            }
        }
        self.config
            .screens
            .iter()
            .find(|s| s.enabled)
            .or_else(|| self.config.screens.first())
            .map(|s| s.id.clone())
    }

    fn save_and_apply(&mut self) {
        self.config.sanitize();
        match self.config.save() {
            Ok(()) => {
                self.saved_config = self.config.clone();
                if self.daemon_online {
                    match send_request(&IpcRequest::ReloadConfig) {
                        Ok(IpcResponse::Ok) => {
                            self.set_toast("Saved and applied to Kraken LCD daemon.", false);
                        }
                        Ok(IpcResponse::Error { message }) => {
                            self.set_toast(format!("Saved, daemon error: {message}"), true);
                        }
                        Err(e) => {
                            self.set_toast(format!("Saved, failed to notify daemon: {e}"), true);
                        }
                        _ => {}
                    }
                } else {
                    self.set_toast(
                        "Saved to config.toml (start kraken-lcd daemon to apply live).",
                        false,
                    );
                }
            }
            Err(e) => {
                self.set_toast(format!("Failed to save config: {e}"), true);
            }
        }
    }

    fn update_preview_texture(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<(TextureHandle, Option<String>, bool)> {
        let id = self.selected_preview_screen_id()?;
        let screen = self.config.screens.iter().find(|s| s.id == id)?.clone();

        match screen.kind {
            ScreenKind::Gif {
                path, transform, ..
            } => {
                let needs_reload = match &self.gif_preview {
                    Some(g) => g.path != path || g.transform != transform,
                    None => true,
                };
                if needs_reload {
                    let preview =
                        match load_media_preview_frames(Path::new(&path), PREVIEW_PX, &transform) {
                            Ok(frames) => {
                                let textures = frames
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, PreviewFrame { rgb, delay_ms })| {
                                        let masked = apply_circular_mask(&rgb);
                                        let ci = ColorImage::from_rgba_unmultiplied(
                                            [masked.width() as usize, masked.height() as usize],
                                            masked.as_raw(),
                                        );
                                        let tex = ctx.load_texture(
                                            format!("gif-preview-{i}"),
                                            ci,
                                            TextureOptions::LINEAR,
                                        );
                                        (tex, delay_ms)
                                    })
                                    .collect();
                                CachedGifPreview {
                                    path: path.clone(),
                                    transform: transform.clone(),
                                    frames: textures,
                                    frame_idx: 0,
                                    last_advance: Instant::now(),
                                    error: None,
                                }
                            }
                            Err(e) => CachedGifPreview {
                                path: path.clone(),
                                transform: transform.clone(),
                                frames: Vec::new(),
                                frame_idx: 0,
                                last_advance: Instant::now(),
                                error: Some(format!("{e}")),
                            },
                        };
                    self.gif_preview = Some(preview);
                }

                if let Some(gif) = self.gif_preview.as_mut() {
                    if let Some(err) = &gif.error {
                        let fallback = self.static_preview_tex.clone().unwrap_or_else(|| {
                            let ci = ColorImage::new([4, 4], Color32::from_rgb(18, 20, 26));
                            ctx.load_texture("blank-preview", ci, TextureOptions::NEAREST)
                        });
                        return Some((fallback, Some(err.clone()), true));
                    }
                    if !gif.frames.is_empty() {
                        let (_, delay_ms) = gif.frames[gif.frame_idx];
                        if gif.frames.len() > 1 {
                            let elapsed = gif.last_advance.elapsed().as_millis() as u64;
                            if elapsed >= delay_ms {
                                gif.frame_idx = (gif.frame_idx + 1) % gif.frames.len();
                                gif.last_advance = Instant::now();
                            }
                            ctx.request_repaint_after(Duration::from_millis(delay_ms.min(60)));
                        }
                        return Some((gif.frames[gif.frame_idx].0.clone(), None, true));
                    }
                }
                None
            }
            other => {
                if let Some(r) = self.renderer.as_mut() {
                    r.ensure_font(&self.config.appearance.font_path);
                } else {
                    self.renderer = Renderer::new(&self.config.appearance.font_path).ok();
                }
                let renderer = self.renderer.as_ref()?;
                let tel = self.effective_telemetry();
                let hist = self.effective_history();
                let rgb = render_screen_kind(
                    renderer,
                    &self.config.appearance,
                    &other,
                    &tel,
                    &hist,
                    self.snapshot.now_playing.as_ref(),
                    (PREVIEW_PX, PREVIEW_PX),
                );
                let masked = apply_circular_mask(&rgb);
                let ci = ColorImage::from_rgba_unmultiplied(
                    [masked.width() as usize, masked.height() as usize],
                    masked.as_raw(),
                );
                let tex = match &mut self.static_preview_tex {
                    Some(handle) => {
                        handle.set(ci, TextureOptions::LINEAR);
                        handle.clone()
                    }
                    None => {
                        let handle = ctx.load_texture("lcd-preview", ci, TextureOptions::LINEAR);
                        self.static_preview_tex = Some(handle.clone());
                        handle
                    }
                };
                Some((tex, None, false))
            }
        }
    }

    fn draw_left_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.vertical_centered(|ui| {
            ui.add_space(4.0);
            ui.heading("Live LCD Preview");
            ui.add_space(4.0);

            let size = Vec2::splat(246.0);
            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::drag());
            let painter = ui.painter();
            painter.circle_filled(rect.center(), 123.0, Color32::from_rgb(28, 32, 40));
            painter.circle_stroke(
                rect.center(),
                122.0,
                Stroke::new(3.0_f32, Color32::from_rgb(65, 74, 90)),
            );

            let mut is_gif = false;
            if let Some((tex, err, gif_flag)) = self.update_preview_texture(ctx) {
                is_gif = gif_flag;
                let inner = Rect::from_center_size(rect.center(), Vec2::splat(236.0));
                if let Some(err_msg) = err {
                    painter.circle_filled(rect.center(), 118.0, Color32::from_rgb(16, 18, 24));
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("Preview Error:\n{err_msg}"),
                        egui::FontId::proportional(12.0),
                        Color32::from_rgb(240, 100, 90),
                    );
                } else {
                    egui::Image::from_texture(&tex)
                        .fit_to_exact_size(inner.size())
                        .paint_at(ui, inner);
                }
            }

            // Drag directly on the circular preview to pan a GIF/Image!
            if is_gif {
                if resp.dragged() {
                    let delta = resp.drag_delta();
                    if let Some(id) = self.selected_preview_screen_id() {
                        if let Some(s) = self.config.screens.iter_mut().find(|s| s.id == id) {
                            if let ScreenKind::Gif { transform, .. } = &mut s.kind {
                                transform.offset_x =
                                    (transform.offset_x - delta.x / 100.0).clamp(-1.0, 1.0);
                                transform.offset_y =
                                    (transform.offset_y - delta.y / 100.0).clamp(-1.0, 1.0);
                            }
                        }
                    }
                }
                resp.on_hover_text("Drag inside the circle to pan the cropped image or GIF");
                ui.weak("Drag preview to pan crop");
            } else {
                resp.on_hover_text("Live upright preview of the 320×320 circular Kraken LCD");
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(self.follow_active_screen, "Auto")
                    .on_hover_text("Follow active LCD screen")
                    .clicked()
                {
                    self.follow_active_screen = true;
                }
                let selected_id = self.preview_screen_id.clone();
                for s in &self.config.screens {
                    let is_sel = !self.follow_active_screen
                        && selected_id.as_deref() == Some(s.id.as_str());
                    if ui
                        .selectable_label(is_sel, s.display_name())
                        .on_hover_text("Preview this screen locally (does not change the LCD)")
                        .clicked()
                    {
                        self.follow_active_screen = false;
                        self.preview_screen_id = Some(s.id.clone());
                    }
                }
            });
        });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);

        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot_color, label) = if !self.daemon_online {
                    (Color32::from_rgb(180, 120, 60), "Daemon Offline")
                } else if !self.snapshot.connected {
                    (Color32::from_rgb(240, 90, 80), "Kraken Disconnected")
                } else if self.snapshot.thermal_alert.is_some() {
                    (Color32::from_rgb(240, 80, 80), "Thermal Alert!")
                } else if self.snapshot.screen_dimmed {
                    (Color32::from_rgb(240, 190, 70), "Dimmed (Locked)")
                } else if self.snapshot.paused {
                    (Color32::from_rgb(240, 190, 70), "Paused")
                } else {
                    (Color32::from_rgb(80, 210, 120), "Running")
                };
                ui.label(RichText::new("●").color(dot_color));
                ui.strong(label);
            });
            if let Some(dev) = &self.snapshot.device_name {
                ui.small(format!(
                    "{dev} • {}% • {}°",
                    self.snapshot.effective_brightness, self.snapshot.orientation
                ));
            }
            if let Some(prof) = &self.snapshot.active_profile_name {
                ui.small(format!("Profile: {prof}"));
            }
            if let Some(err) = &self.snapshot.last_error {
                ui.colored_label(Color32::from_rgb(240, 100, 90), err);
            }

            ui.add_space(4.0);
            let tel = self.effective_telemetry();
            let fmt_t = |v: Option<f32>| {
                v.map(|n| format!("{}°C", n.round() as i32))
                    .unwrap_or_else(|| "--".into())
            };
            egui::Grid::new("live_telemetry_grid")
                .num_columns(2)
                .spacing([12.0, 3.0])
                .show(ui, |ui| {
                    ui.label("CPU:");
                    ui.monospace(format!(
                        "{} ({} / {})",
                        fmt_t(tel.cpu_temp),
                        tel.cpu_pct
                            .map(|p| format!("{}%", p.round() as i32))
                            .unwrap_or_else(|| "--".into()),
                        tel.cpu_watts
                            .map(|w| format!("{}W", w.round() as i32))
                            .unwrap_or_else(|| "--".into()),
                    ));
                    ui.end_row();
                    ui.label("GPU:");
                    ui.monospace(format!(
                        "{} ({})",
                        fmt_t(tel.gpu_temp),
                        tel.gpu
                            .power_w
                            .map(|w| format!("{}W", w.round() as i32))
                            .unwrap_or_else(|| "--".into()),
                    ));
                    ui.end_row();
                    ui.label("Coolant:");
                    ui.monospace(fmt_t(tel.kraken.coolant_c));
                    ui.end_row();
                    ui.label("Pump/Fan:");
                    ui.monospace(format!(
                        "{} / {} RPM",
                        tel.kraken
                            .pump_rpm
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "--".into()),
                        tel.kraken
                            .fan_rpm
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "--".into()),
                    ));
                    ui.end_row();
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let pause_label = if self.snapshot.paused {
                    "▶ Resume"
                } else {
                    "⏸ Pause"
                };
                if ui
                    .add_enabled(self.daemon_online, egui::Button::new(pause_label))
                    .on_hover_text("Hold the current screen on the Kraken LCD without advancing")
                    .clicked()
                {
                    let _ = send_request(&IpcRequest::TogglePause);
                    self.poll_daemon();
                }
                if ui
                    .add_enabled(self.daemon_online, egui::Button::new("⏭ Next"))
                    .on_hover_text("Immediately advance the Kraken LCD to the next enabled screen")
                    .clicked()
                {
                    let _ = send_request(&IpcRequest::NextScreen);
                    self.poll_daemon();
                }
                if ui
                    .add_enabled(self.daemon_online, egui::Button::new("Test Alert"))
                    .on_hover_text("Send a 4-second test notification to the LCD")
                    .clicked()
                {
                    let _ = send_request(&IpcRequest::Notify(NotificationPayload {
                        title: "Kraken LCD".into(),
                        body: "Test alert from Settings UI".into(),
                        duration_secs: 4.0,
                        accent: [80, 210, 160],
                    }));
                }
            });
        });
    }

    fn draw_screens_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Timing");
        egui::Grid::new("timing_grid")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                ui.label("Default dwell (seconds):")
                    .on_hover_text("How long each screen stays displayed before cycling to the next");
                ui.add(egui::Slider::new(&mut self.config.dwell_secs, 1.0..=120.0).step_by(0.5))
                    .on_hover_text("Default display duration per screen (can be overridden per screen below)");
                ui.end_row();
                ui.label("Live refresh cadence (seconds):")
                    .on_hover_text("How often telemetry screens re-render and push updated readings to the LCD");
                ui.add(egui::Slider::new(&mut self.config.refresh_secs, 0.5..=15.0).step_by(0.5))
                    .on_hover_text("Lower values update numbers faster; higher values reduce USB traffic");
                ui.end_row();
            });

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.heading("Screens");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Import Video → GIF")
                    .on_hover_text("Trim and convert an MP4/WebM/MKV clip into a 320×320 looping GIF via ffmpeg")
                    .clicked()
                {
                    if let Some(picked) = rfd::FileDialog::new()
                        .add_filter("Video clips", &["mp4", "webm", "mkv", "mov", "avi"])
                        .pick_file()
                    {
                        self.video_import = Some(VideoImportDialog {
                            input_path: picked.to_string_lossy().to_string(),
                            start_secs: 0.0,
                            duration_secs: 5.0,
                            fps: 15,
                            target_screen_id: None,
                        });
                    }
                }

                egui::ComboBox::from_id_salt("add_screen_menu")
                    .selected_text("+ Add Screen…")
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(false, "GIF / Static Image").clicked() {
                            let id = self.config.next_screen_id("gif");
                            let path = rfd::FileDialog::new()
                                .add_filter("Images & GIFs", &["gif", "png", "jpg", "jpeg", "webp"])
                                .pick_file()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let name = Path::new(&path)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(str::to_string)
                                .unwrap_or_else(|| "Custom GIF".to_string());
                            self.config.screens.push(ScreenConfig {
                                id: id.clone(),
                                enabled: true,
                                dwell_secs: None,
                                kind: ScreenKind::Gif {
                                    name,
                                    path,
                                    transform: MediaTransform::default(),
                                },
                            });
                            self.follow_active_screen = false;
                            self.preview_screen_id = Some(id);
                        }
                        if ui.selectable_label(false, "Radial Arc Gauges").clicked() {
                            self.add_screen("radial", ScreenKind::RadialGauges);
                        }
                        if ui.selectable_label(false, "Thermal Sparkline Graph").clicked() {
                            self.add_screen("sparkline", ScreenKind::Sparkline);
                        }
                        if ui.selectable_label(false, "AMD GPU Deep-Dive").clicked() {
                            self.add_screen("gpu", ScreenKind::GpuDetails);
                        }
                        if ui.selectable_label(false, "System Load & Power").clicked() {
                            self.add_screen("load", ScreenKind::SystemLoad);
                        }
                        if ui.selectable_label(false, "Now Playing (MPRIS)").clicked() {
                            self.add_screen("media", ScreenKind::NowPlaying);
                        }
                        if ui.selectable_label(false, "Clock Watchface").clicked() {
                            self.add_screen(
                                "clock",
                                ScreenKind::Clock {
                                    analog: false,
                                    hour_24: true,
                                },
                            );
                        }
                        if ui.selectable_label(false, "Custom Metrics Builder").clicked() {
                            self.add_screen(
                                "custom",
                                ScreenKind::CustomMetrics {
                                    name: "Custom Stats".into(),
                                    title: "STATS".into(),
                                    rows: vec![
                                        CustomMetricRow {
                                            label: "CPU".into(),
                                            source: MetricSource::CpuTemp,
                                            suffix: "°".into(),
                                            warm: Some(75.0),
                                            hot: Some(90.0),
                                        },
                                        CustomMetricRow {
                                            label: "PWR".into(),
                                            source: MetricSource::GpuWatts,
                                            suffix: "W".into(),
                                            warm: Some(200.0),
                                            hot: Some(290.0),
                                        },
                                    ],
                                },
                            );
                        }
                        if ui.selectable_label(false, "Temperatures (Classic)").clicked() {
                            self.add_screen("temps", ScreenKind::Temps);
                        }
                        if ui.selectable_label(false, "Fans & Pump (Classic)").clicked() {
                            self.add_screen("fans", ScreenKind::Fans);
                        }
                    });
            });
        });
        ui.add_space(4.0);

        let len = self.config.screens.len();
        let mut move_up: Option<usize> = None;
        let mut move_down: Option<usize> = None;
        let mut remove_idx: Option<usize> = None;
        let mut preview_id: Option<String> = None;
        let mut show_now_id: Option<String> = None;
        let sensor_opts = self.sensor_options.clone();

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, screen) in self.config.screens.iter_mut().enumerate() {
                let badge = screen.kind_badge();
                let title_text = screen.display_name();
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut screen.enabled, "")
                            .on_hover_text("Include or skip this screen in the active cycle");
                        ui.label(
                            RichText::new(badge)
                                .strong()
                                .color(badge_color(badge)),
                        )
                        .on_hover_text(screen_kind_tooltip(&screen.kind));
                        match &mut screen.kind {
                            ScreenKind::Gif { name, .. } | ScreenKind::CustomMetrics { name, .. } => {
                                ui.add(
                                    egui::TextEdit::singleline(name)
                                        .desired_width(145.0)
                                        .hint_text("Screen name"),
                                );
                            }
                            _ => {
                                ui.strong(title_text);
                            }
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if len > 1 {
                                if ui.small_button("🗑").on_hover_text("Remove screen").clicked() {
                                    remove_idx = Some(idx);
                                }
                            }
                            if ui
                                .add_enabled(idx + 1 < len, egui::Button::new("↓").small())
                                .on_hover_text("Move screen later in the cycle")
                                .clicked()
                            {
                                move_down = Some(idx);
                            }
                            if ui
                                .add_enabled(idx > 0, egui::Button::new("↑").small())
                                .on_hover_text("Move screen earlier in the cycle")
                                .clicked()
                            {
                                move_up = Some(idx);
                            }
                            if ui
                                .small_button("Preview")
                                .on_hover_text("Show this screen in the left preview circle")
                                .clicked()
                            {
                                preview_id = Some(screen.id.clone());
                            }
                            if self.daemon_online && screen.enabled {
                                if ui
                                    .small_button("Show")
                                    .on_hover_text("Jump the physical Kraken LCD to this screen now")
                                    .clicked()
                                {
                                    show_now_id = Some(screen.id.clone());
                                }
                            }
                        });
                    });

                    match &mut screen.kind {
                        ScreenKind::Gif {
                            path, transform, ..
                        } => {
                            ui.horizontal(|ui| {
                                ui.label("File:");
                                ui.add(
                                    egui::TextEdit::singleline(path)
                                        .desired_width(ui.available_width() - 80.0)
                                        .hint_text("/path/to/animation.gif"),
                                );
                                if ui.button("Browse…").clicked() {
                                    if let Some(picked) = rfd::FileDialog::new()
                                        .add_filter(
                                            "Images & GIFs",
                                            &["gif", "png", "jpg", "jpeg", "webp"],
                                        )
                                        .pick_file()
                                    {
                                        *path = picked.to_string_lossy().to_string();
                                    }
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("Zoom:")
                                    .on_hover_text("Zoom into the image/GIF (drag the preview circle to pan)");
                                ui.add(
                                    egui::Slider::new(&mut transform.zoom, 1.0..=3.0)
                                        .step_by(0.05)
                                        .suffix("x"),
                                )
                                .on_hover_text("1.0x fits the shortest side; higher values zoom in for circular framing");
                                ui.label("Speed:")
                                    .on_hover_text("Animated GIF playback speed multiplier");
                                ui.add(
                                    egui::DragValue::new(&mut transform.speed)
                                        .range(0.25..=3.0)
                                        .speed(0.05)
                                        .suffix("x"),
                                )
                                .on_hover_text("0.5x = half speed, 2.0x = double speed (applied when encoding for Kraken)");
                                if ui
                                    .small_button("Reset Crop")
                                    .on_hover_text("Reset zoom, pan offset, and playback speed to defaults")
                                    .clicked()
                                {
                                    *transform = MediaTransform::default();
                                }
                            });
                        }
                        ScreenKind::Clock { analog, hour_24 } => {
                            ui.horizontal(|ui| {
                                ui.checkbox(analog, "Analog hands")
                                    .on_hover_text("Show classic watch hands instead of large digital digits");
                                ui.add_enabled_ui(!*analog, |ui| {
                                    ui.checkbox(hour_24, "24-hour format")
                                        .on_hover_text("Use 24-hour clock (14:30) instead of 12-hour AM/PM");
                                });
                            });
                        }
                        ScreenKind::CustomMetrics { title, rows, .. } => {
                            ui.horizontal(|ui| {
                                ui.label("Header:");
                                ui.add(egui::TextEdit::singleline(title).desired_width(120.0));
                                if rows.len() < 4 && ui.small_button("+ Row").clicked() {
                                    rows.push(CustomMetricRow {
                                        label: "NEW".into(),
                                        source: MetricSource::CpuPercent,
                                        suffix: "%".into(),
                                        warm: None,
                                        hot: None,
                                    });
                                }
                            });
                            let mut rm_row = None;
                            let rows_len = rows.len();
                            for (r_idx, row) in rows.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut row.label)
                                            .desired_width(58.0)
                                            .hint_text("LBL"),
                                    );
                                    egui::ComboBox::from_id_salt(format!("cm_{}_{r_idx}", screen.id))
                                        .width(190.0)
                                        .selected_text(row.source.display_name())
                                        .show_ui(ui, |ui| {
                                            let presets = [
                                                MetricSource::CpuTemp,
                                                MetricSource::GpuTemp,
                                                MetricSource::GpuJunction,
                                                MetricSource::GpuMemTemp,
                                                MetricSource::CoolantTemp,
                                                MetricSource::CpuPercent,
                                                MetricSource::RamUsedGb,
                                                MetricSource::RamPercent,
                                                MetricSource::CpuWatts,
                                                MetricSource::GpuWatts,
                                                MetricSource::GpuBusy,
                                                MetricSource::GpuClockMhz,
                                                MetricSource::GpuFanRpm,
                                                MetricSource::PumpRpm,
                                                MetricSource::FanRpm,
                                            ];
                                            for p in presets {
                                                let sel = row.source == p;
                                                if ui
                                                    .selectable_label(sel, p.display_name())
                                                    .clicked()
                                                {
                                                    row.suffix = p.default_suffix().to_string();
                                                    row.source = p;
                                                }
                                            }
                                            ui.separator();
                                            for opt in &sensor_opts {
                                                let src = MetricSource::Hwmon {
                                                    chip: opt.chip.clone(),
                                                    feature: opt.feature.clone(),
                                                };
                                                let sel = row.source == src;
                                                if ui
                                                    .selectable_label(sel, opt.display_label())
                                                    .clicked()
                                                {
                                                    row.suffix = "°".into();
                                                    row.source = src;
                                                }
                                            }
                                        });
                                    ui.add(
                                        egui::TextEdit::singleline(&mut row.suffix)
                                            .desired_width(34.0)
                                            .hint_text("unit"),
                                    );
                                    if rows_len > 1 && ui.small_button("×").clicked() {
                                        rm_row = Some(r_idx);
                                    }
                                });
                            }
                            if let Some(r_idx) = rm_row {
                                rows.remove(r_idx);
                            }
                        }
                        _ => {}
                    }

                    ui.horizontal(|ui| {
                        let mut custom_dwell = screen.dwell_secs.is_some();
                        if ui
                            .checkbox(&mut custom_dwell, "Custom dwell:")
                            .on_hover_text("Override the global dwell time for this specific screen")
                            .changed()
                        {
                            screen.dwell_secs = if custom_dwell {
                                Some(self.config.dwell_secs)
                            } else {
                                None
                            };
                        }
                        if let Some(d) = &mut screen.dwell_secs {
                            ui.add(
                                egui::DragValue::new(d)
                                    .range(1.0..=300.0)
                                    .speed(0.5)
                                    .suffix(" s"),
                            );
                        } else {
                            ui.weak(format!("default ({:.1} s)", self.config.dwell_secs));
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });

        if let Some(i) = move_up {
            self.config.screens.swap(i, i - 1);
        }
        if let Some(i) = move_down {
            self.config.screens.swap(i, i + 1);
        }
        if let Some(i) = remove_idx {
            self.config.screens.remove(i);
        }
        if let Some(id) = preview_id {
            self.follow_active_screen = false;
            self.preview_screen_id = Some(id);
        }
        if let Some(id) = show_now_id {
            let _ = send_request(&IpcRequest::ShowScreen { id });
            self.poll_daemon();
        }
    }

    fn add_screen(&mut self, prefix: &str, kind: ScreenKind) {
        let id = self.config.next_screen_id(prefix);
        self.config.screens.push(ScreenConfig {
            id: id.clone(),
            enabled: true,
            dwell_secs: None,
            kind,
        });
        self.follow_active_screen = false;
        self.preview_screen_id = Some(id);
    }

    fn draw_display_power_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("LCD Hardware");
            egui::Grid::new("display_hw_grid")
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Base brightness:")
                        .on_hover_text("Default LCD backlight level when no schedule or profile override is active");
                    let resp = ui
                        .add(egui::Slider::new(&mut self.config.brightness, 0..=100).suffix("%"))
                        .on_hover_text("Release slider to preview live on the Kraken LCD");
                    if resp.drag_stopped() && self.daemon_online {
                        let _ = send_request(&IpcRequest::SetBrightness {
                            value: self.config.brightness,
                        });
                    }
                    ui.end_row();

                    ui.label("Orientation:")
                        .on_hover_text("Matches how your Kraken pump head is physically rotated in your case (preview always stays upright)");
                    ui.horizontal(|ui| {
                        for deg in [0u16, 90, 180, 270] {
                            if ui
                                .selectable_label(self.config.orientation == deg, format!("{deg}°"))
                                .on_hover_text("Hardware rotation sent to the Kraken Z LCD")
                                .clicked()
                            {
                                self.config.orientation = deg;
                            }
                        }
                    });
                    ui.end_row();
                });

            ui.add_space(14.0);
            ui.heading("Power & Screen-Lock Auto-Dimming");
            ui.checkbox(
                &mut self.config.power.dim_on_lock_or_sleep,
                "Dim LCD and pause uploads when desktop locks or system sleeps",
            )
            .on_hover_text("Listens to KDE ScreenSaver & systemd-logind PrepareForSleep over D-Bus");
            ui.add_enabled_ui(self.config.power.dim_on_lock_or_sleep, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Locked / Sleep brightness:")
                        .on_hover_text("Backlight % applied while screen is locked or sleeping (0% turns backlight off)");
                    ui.add(
                        egui::Slider::new(&mut self.config.power.idle_brightness, 0..=100)
                            .suffix("%"),
                    )
                    .on_hover_text("0% = backlight off while locked/asleep");
                });
            });

            ui.add_space(10.0);
            ui.heading("Day / Night Brightness Schedule");
            ui.checkbox(
                &mut self.config.power.schedule_enabled,
                "Enable automatic day / night brightness schedule",
            )
            .on_hover_text("Automatically switches between daytime and nighttime LCD brightness by local clock hour");
            ui.add_enabled_ui(self.config.power.schedule_enabled, |ui| {
                egui::Grid::new("schedule_grid")
                    .num_columns(4)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Day starts:");
                        ui.add(
                            egui::DragValue::new(&mut self.config.power.day_start_hour)
                                .range(0..=23)
                                .suffix(":00"),
                        );
                        ui.label("Day brightness:");
                        ui.add(
                            egui::DragValue::new(&mut self.config.power.day_brightness)
                                .range(0..=100)
                                .suffix("%"),
                        );
                        ui.end_row();

                        ui.label("Night starts:");
                        ui.add(
                            egui::DragValue::new(&mut self.config.power.night_start_hour)
                                .range(0..=23)
                                .suffix(":00"),
                        );
                        ui.label("Night brightness:");
                        ui.add(
                            egui::DragValue::new(&mut self.config.power.night_brightness)
                                .range(0..=100)
                                .suffix("%"),
                        );
                        ui.end_row();
                    });
            });

            ui.add_space(14.0);
            ui.heading("Thermal Alert Override");
            ui.checkbox(
                &mut self.config.alerts.enabled,
                "Trigger thermal warning screen when temperatures exceed thresholds below",
            )
            .on_hover_text("Displays a high-contrast red alert screen when any enabled sensor crosses its warning temp");
            ui.add_enabled_ui(self.config.alerts.enabled, |ui| {
                ui.checkbox(
                    &mut self.config.alerts.override_gifs,
                    "Immediately interrupt GIFs with high-contrast warning screen",
                )
                .on_hover_text("Breaks out of GIF playback right away instead of waiting for dwell to finish");
                ui.add_space(4.0);
                egui::Grid::new("alert_thresholds_grid")
                    .num_columns(3)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        alert_threshold_row(
                            ui,
                            "CPU warning at:",
                            &mut self.config.alerts.cpu_alert_c,
                            97.0,
                            40.0..=115.0,
                        );
                        alert_threshold_row(
                            ui,
                            "GPU warning at:",
                            &mut self.config.alerts.gpu_alert_c,
                            90.0,
                            40.0..=115.0,
                        );
                        alert_threshold_row(
                            ui,
                            "Coolant warning at:",
                            &mut self.config.alerts.coolant_alert_c,
                            52.0,
                            30.0..=75.0,
                        );
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Clear hysteresis:")
                        .on_hover_text("Degrees below the warning threshold the sensor must drop before clearing the alert (prevents flickering)");
                    ui.add(
                        egui::Slider::new(&mut self.config.alerts.hysteresis_c, 1.0..=15.0)
                            .step_by(0.5)
                            .suffix("°C"),
                    )
                    .on_hover_text("Example: 97°C alert with 5°C hysteresis clears once temp falls below 92°C");
                });
            });
        });
    }

    fn draw_profiles_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Context-Aware Profiles");
        ui.small(
            "Automatically switch screen set & brightness when matching processes (e.g. gamescope, mangohud, steam games) are running.",
        );
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_profile_name)
                    .hint_text("New profile name (e.g. Coding, Gaming)")
                    .desired_width(220.0),
            );
            if ui.button("+ Add Profile").clicked() {
                let name = if self.new_profile_name.trim().is_empty() {
                    format!("Profile {}", self.config.profiles.len() + 1)
                } else {
                    self.new_profile_name.trim().to_string()
                };
                let id = name
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>();
                self.config.profiles.push(ProfileConfig {
                    id,
                    name,
                    enabled: true,
                    process_matches: Vec::new(),
                    screen_ids: Vec::new(),
                    brightness_override: None,
                });
                self.new_profile_name.clear();
            }
        });
        ui.add_space(8.0);

        let all_screens: Vec<(String, String)> = self
            .config
            .screens
            .iter()
            .map(|s| (s.id.clone(), s.display_name()))
            .collect();
        let mut remove_idx = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, prof) in self.config.profiles.iter_mut().enumerate() {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut prof.enabled, "")
                            .on_hover_text("Enable automatic process detection for this profile (can still be forced manually from the tray)");
                        ui.add(egui::TextEdit::singleline(&mut prof.name).desired_width(150.0))
                            .on_hover_text("Display name shown in the system tray Profile menu");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("🗑")
                                .on_hover_text("Delete this profile")
                                .clicked()
                            {
                                remove_idx = Some(idx);
                            }
                        });
                    });

                    let mut joined = prof.process_matches.join(", ");
                    ui.horizontal(|ui| {
                        ui.label("Trigger processes:")
                            .on_hover_text("Comma-separated process names matched against /proc/*/comm (case-insensitive substring)");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut joined)
                                    .desired_width(ui.available_width())
                                    .hint_text("gamescope, mangohud, reaper"),
                            )
                            .on_hover_text("When any matching process runs, this profile activates automatically")
                            .changed()
                        {
                            prof.process_matches = joined
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                        }
                    });

                    ui.horizontal(|ui| {
                        let mut has_br = prof.brightness_override.is_some();
                        if ui.checkbox(&mut has_br, "Brightness override:").changed() {
                            prof.brightness_override = if has_br {
                                Some(self.config.brightness)
                            } else {
                                None
                            };
                        }
                        if let Some(br) = &mut prof.brightness_override {
                            ui.add(egui::Slider::new(br, 0..=100).suffix("%"));
                        }
                    });

                    ui.label("Screens shown in this profile (none checked = all enabled):");
                    ui.horizontal_wrapped(|ui| {
                        for (sid, sname) in &all_screens {
                            let mut checked = prof.screen_ids.iter().any(|x| x == sid);
                            if ui.checkbox(&mut checked, sname).changed() {
                                if checked {
                                    if !prof.screen_ids.contains(sid) {
                                        prof.screen_ids.push(sid.clone());
                                    }
                                } else {
                                    prof.screen_ids.retain(|x| x != sid);
                                }
                            }
                        }
                    });
                });
                ui.add_space(6.0);
            }
        });

        if let Some(idx) = remove_idx {
            self.config.profiles.remove(idx);
        }
    }

    fn draw_sensors_cooling_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Direct Sysfs Sensors (/sys/class/hwmon)");
                if ui
                    .button("↻ Rescan")
                    .on_hover_text("Re-read /sys/class/hwmon sensors and check for running external fan controllers")
                    .clicked()
                {
                    self.refresh_sensors();
                }
            });

            let cpu_lbl = match (&self.config.sensors.cpu_chip, &self.config.sensors.cpu_feature) {
                (Some(c), Some(f)) => format!("{c} / {f}"),
                _ => "Auto-detect (k10temp / coretemp)".to_string(),
            };
            let gpu_lbl = match (&self.config.sensors.gpu_chip, &self.config.sensors.gpu_feature) {
                (Some(c), Some(f)) => format!("{c} / {f}"),
                _ => "Auto-detect (discrete amdgpu / nvidia)".to_string(),
            };

            let mut changed = false;
            egui::Grid::new("hwmon_sensor_grid")
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.label("CPU Sensor:");
                    egui::ComboBox::from_id_salt("cpu_sensor_combo")
                        .width(360.0)
                        .selected_text(&cpu_lbl)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    self.config.sensors.cpu_chip.is_none(),
                                    "Auto-detect (k10temp / coretemp)",
                                )
                                .clicked()
                            {
                                self.config.sensors.cpu_chip = None;
                                self.config.sensors.cpu_feature = None;
                                changed = true;
                            }
                            for opt in &self.sensor_options {
                                let sel = self.config.sensors.cpu_chip.as_deref()
                                    == Some(opt.chip.as_str())
                                    && self.config.sensors.cpu_feature.as_deref()
                                        == Some(opt.feature.as_str());
                                if ui.selectable_label(sel, opt.display_label()).clicked() {
                                    self.config.sensors.cpu_chip = Some(opt.chip.clone());
                                    self.config.sensors.cpu_feature = Some(opt.feature.clone());
                                    changed = true;
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("GPU Sensor:");
                    egui::ComboBox::from_id_salt("gpu_sensor_combo")
                        .width(360.0)
                        .selected_text(&gpu_lbl)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    self.config.sensors.gpu_chip.is_none(),
                                    "Auto-detect (discrete amdgpu / nvidia)",
                                )
                                .clicked()
                            {
                                self.config.sensors.gpu_chip = None;
                                self.config.sensors.gpu_feature = None;
                                changed = true;
                            }
                            for opt in &self.sensor_options {
                                let sel = self.config.sensors.gpu_chip.as_deref()
                                    == Some(opt.chip.as_str())
                                    && self.config.sensors.gpu_feature.as_deref()
                                        == Some(opt.feature.as_str());
                                if ui.selectable_label(sel, opt.display_label()).clicked() {
                                    self.config.sensors.gpu_chip = Some(opt.chip.clone());
                                    self.config.sensors.gpu_feature = Some(opt.feature.clone());
                                    changed = true;
                                }
                            }
                        });
                    ui.end_row();
                });

            if changed {
                self.refresh_sensors();
            }

            ui.add_space(16.0);
            ui.separator();
            ui.add_space(8.0);
            ui.heading("Kraken Pump & Radiator Fan Curves (Opt-In)");

            let ext_detected = !self.external_controllers.is_empty();
            if ext_detected {
                ui.group(|ui| {
                    ui.colored_label(
                        Color32::from_rgb(240, 190, 70),
                        format!(
                            "⚠ External fan controller detected: {}.",
                            self.external_controllers.join(", ")
                        ),
                    );
                    ui.small(
                        "Kraken curve control is disabled by default so kraken-lcd does not fight your existing cooling daemon.",
                    );
                    ui.checkbox(
                        &mut self.config.cooling.override_external,
                        format!(
                            "Override detected external controller ({}) — I understand both may compete if left active",
                            self.external_controllers.join(", ")
                        ),
                    );
                });
                ui.add_space(6.0);
            }

            let can_enable = !ext_detected || self.config.cooling.override_external;
            ui.add_enabled_ui(can_enable, |ui| {
                ui.checkbox(
                    &mut self.config.cooling.enabled,
                    "Enable Kraken Z direct HID pump & fan curve control",
                )
                .on_hover_text("Sends the 40-point 20°C–59°C coolant curves below directly to Kraken firmware on Save & Apply");
            });
            if !can_enable {
                self.config.cooling.enabled = false;
            }

            ui.add_space(6.0);
            let coolant_now = self.effective_telemetry().kraken.coolant_c;
            draw_curve_plot(
                ui,
                &self.config.cooling.pump_curve,
                &self.config.cooling.fan_curve,
                coolant_now,
            );
            ui.add_space(6.0);

            ui.add_enabled_ui(self.config.cooling.enabled && can_enable, |ui| {
                ui.columns(2, |cols| {
                    cols[0].strong("Pump Curve (Coolant °C → Duty %)");
                    edit_curve_points(&mut cols[0], "pump", &mut self.config.cooling.pump_curve, 20);

                    cols[1].strong("Radiator Fan Curve (Coolant °C → Duty %)");
                    edit_curve_points(&mut cols[1], "fan", &mut self.config.cooling.fan_curve, 0);
                });
            });
        });
    }

    fn draw_appearance_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("Font");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.config.appearance.font_path)
                        .desired_width(ui.available_width() - 80.0),
                );
                if ui.button("Browse…").clicked() {
                    if let Some(picked) = rfd::FileDialog::new()
                        .add_filter("Fonts", &["ttf", "otf"])
                        .pick_file()
                    {
                        self.config.appearance.font_path = picked.to_string_lossy().to_string();
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                for &cand in FONT_CANDIDATES {
                    if Path::new(cand).exists() {
                        let short = Path::new(cand)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or(cand);
                        if ui
                            .selectable_label(self.config.appearance.font_path == cand, short)
                            .clicked()
                        {
                            self.config.appearance.font_path = cand.to_string();
                        }
                    }
                }
            });

            ui.add_space(12.0);
            ui.heading("Colors");
            egui::Grid::new("colors_grid")
                .num_columns(4)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    color_picker_row(ui, "Background", &mut self.config.appearance.background);
                    color_picker_row(ui, "Title", &mut self.config.appearance.title_color);
                    ui.end_row();
                    color_picker_row(ui, "Labels", &mut self.config.appearance.label_color);
                    color_picker_row(ui, "Fans / Accent", &mut self.config.appearance.fan_color);
                    ui.end_row();
                    color_picker_row(ui, "Temp Normal", &mut self.config.appearance.ok_color);
                    color_picker_row(ui, "Temp Warm", &mut self.config.appearance.warm_color);
                    ui.end_row();
                    color_picker_row(ui, "Temp Hot", &mut self.config.appearance.hot_color);
                    ui.end_row();
                });

            ui.add_space(12.0);
            ui.heading("Thermal Color Thresholds (°C)")
                .on_hover_text("Controls when temperature numbers change from Normal → Warm → Hot color (separate from full-screen Thermal Alert Override)");
            egui::Grid::new("thresholds_grid")
                .num_columns(3)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.strong("Sensor");
                    ui.strong("Warm (°C)");
                    ui.strong("Hot (°C)");
                    ui.end_row();

                    ui.label("CPU");
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.cpu_warm)
                            .range(20.0..=110.0)
                            .suffix("°C"),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.cpu_hot)
                            .range(25.0..=115.0)
                            .suffix("°C"),
                    );
                    ui.end_row();

                    ui.label("GPU");
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.gpu_warm)
                            .range(20.0..=110.0)
                            .suffix("°C"),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.gpu_hot)
                            .range(25.0..=115.0)
                            .suffix("°C"),
                    );
                    ui.end_row();

                    ui.label("Coolant");
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.coolant_warm)
                            .range(20.0..=70.0)
                            .suffix("°C"),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.config.appearance.coolant_hot)
                            .range(25.0..=80.0)
                            .suffix("°C"),
                    );
                    ui.end_row();
                });

            ui.add_space(12.0);
            if ui.button("Reset Appearance to Defaults").clicked() {
                self.config.appearance = AppearanceConfig::default();
            }
        });
    }

    fn draw_video_import_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut run_convert = None;

        if let Some(dlg) = &mut self.video_import {
            egui::Window::new("Import Video Clip → 320×320 GIF")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("Source: {}", dlg.input_path));
                    ui.add_space(6.0);
                    egui::Grid::new("vid_import_grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Start offset (s):");
                            ui.add(
                                egui::DragValue::new(&mut dlg.start_secs)
                                    .range(0.0..=3600.0)
                                    .speed(0.5)
                                    .suffix(" s"),
                            );
                            ui.end_row();
                            ui.label("Clip duration (s):");
                            ui.add(
                                egui::Slider::new(&mut dlg.duration_secs, 0.5..=12.0)
                                    .step_by(0.5)
                                    .suffix(" s"),
                            );
                            ui.end_row();
                            ui.label("Framerate (FPS):");
                            ui.add(egui::Slider::new(&mut dlg.fps, 8..=24).suffix(" fps"));
                            ui.end_row();
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Convert & Add Screen").clicked() {
                            run_convert = Some((
                                dlg.input_path.clone(),
                                dlg.start_secs,
                                dlg.duration_secs,
                                dlg.fps,
                                dlg.target_screen_id.clone(),
                            ));
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
        }

        if close {
            self.video_import = None;
        }
        if let Some((input, start, dur, fps, _target)) = run_convert {
            match import_video_as_gif(Path::new(&input), start, dur, fps) {
                Ok(gif_path) => {
                    let name = Path::new(&input)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Imported Clip")
                        .to_string();
                    let id = self.config.next_screen_id("gif");
                    self.config.screens.push(ScreenConfig {
                        id: id.clone(),
                        enabled: true,
                        dwell_secs: None,
                        kind: ScreenKind::Gif {
                            name,
                            path: gif_path.to_string_lossy().to_string(),
                            transform: MediaTransform::default(),
                        },
                    });
                    self.follow_active_screen = false;
                    self.preview_screen_id = Some(id);
                    self.set_toast(format!("Imported video to {}", gif_path.display()), false);
                }
                Err(e) => {
                    self.set_toast(format!("Video import failed: {e}"), true);
                }
            }
        }
    }
}

fn edit_curve_points(ui: &mut egui::Ui, id: &str, pts: &mut Vec<(u8, u8)>, min_duty: u8) {
    let mut rm = None;
    let pts_len = pts.len();
    for (idx, (t, d)) in pts.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.push_id((id, idx), |ui| {
                ui.add(egui::DragValue::new(t).range(20..=59).suffix("°C"));
                ui.label("→");
                ui.add(egui::DragValue::new(d).range(min_duty..=100).suffix("%"));
                if pts_len > 2 && ui.small_button("×").clicked() {
                    rm = Some(idx);
                }
            });
        });
    }
    if let Some(i) = rm {
        pts.remove(i);
    }
    if pts.len() < 8 && ui.small_button("+ Add Point").clicked() {
        let last = pts.last().copied().unwrap_or((35, 60));
        pts.push(((last.0 + 4).min(58), (last.1 + 10).min(100)));
    }
}

fn draw_curve_plot(
    ui: &mut egui::Ui,
    pump_pts: &[(u8, u8)],
    fan_pts: &[(u8, u8)],
    coolant_now: Option<f32>,
) {
    let size = Vec2::new(ui.available_width().min(560.0), 140.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 6.0, Color32::from_rgb(16, 20, 26));
    p.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0_f32, Color32::from_rgb(50, 58, 72)),
        egui::StrokeKind::Inside,
    );

    let pad = 16.0;
    let inner = rect.shrink(pad);
    let to_pos = |temp: f32, duty: f32| -> Pos2 {
        let fx = ((temp - 20.0) / 39.0).clamp(0.0, 1.0);
        let fy = (duty / 100.0).clamp(0.0, 1.0);
        Pos2::new(inner.left() + fx * inner.width(), inner.bottom() - fy * inner.height())
    };

    // Grid lines
    for pct in [0.0, 25.0, 50.0, 75.0, 100.0] {
        let y = to_pos(20.0, pct).y;
        p.line_segment(
            [Pos2::new(inner.left(), y), Pos2::new(inner.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
        );
    }

    let pump_table = interpolate_curve_20_to_59(pump_pts, 20, 100);
    let fan_table = interpolate_curve_20_to_59(fan_pts, 0, 100);
    let pump_line: Vec<Pos2> = pump_table
        .iter()
        .enumerate()
        .map(|(i, &d)| to_pos(20.0 + i as f32, f32::from(d)))
        .collect();
    let fan_line: Vec<Pos2> = fan_table
        .iter()
        .enumerate()
        .map(|(i, &d)| to_pos(20.0 + i as f32, f32::from(d)))
        .collect();

    p.add(egui::Shape::line(
        pump_line,
        Stroke::new(2.0_f32, Color32::from_rgb(110, 180, 240)),
    ));
    p.add(egui::Shape::line(
        fan_line,
        Stroke::new(2.0_f32, Color32::from_rgb(80, 210, 140)),
    ));

    if let Some(c) = coolant_now {
        let x = to_pos(c, 0.0).x;
        p.line_segment(
            [Pos2::new(x, inner.top()), Pos2::new(x, inner.bottom())],
            Stroke::new(1.5_f32, Color32::from_rgb(240, 190, 70)),
        );
    }

    p.text(
        Pos2::new(inner.left() + 4.0, inner.top() + 2.0),
        egui::Align2::LEFT_TOP,
        "Blue: Pump • Green: Fan • Yellow: Live Coolant (20°C–59°C)",
        egui::FontId::proportional(11.0),
        Color32::from_rgb(160, 170, 185),
    );
}

fn badge_color(badge: &str) -> Color32 {
    match badge {
        "GIF" => Color32::from_rgb(165, 135, 245),
        "TEMPS" | "ARCS" => Color32::from_rgb(80, 210, 120),
        "GRAPH" => Color32::from_rgb(240, 190, 70),
        "GPU" => Color32::from_rgb(240, 110, 95),
        "FANS" | "LOAD" => Color32::from_rgb(110, 180, 240),
        "MEDIA" => Color32::from_rgb(230, 130, 200),
        "CLOCK" => Color32::from_rgb(140, 220, 210),
        _ => Color32::from_rgb(180, 190, 205),
    }
}

fn screen_kind_tooltip(kind: &ScreenKind) -> &'static str {
    match kind {
        ScreenKind::Gif { .. } => "Animated GIF or static image (pinned in Kraken onboard memory for instant switching)",
        ScreenKind::Temps => "Classic CPU, GPU, and Liquid coolant temperatures",
        ScreenKind::Fans => "Kraken pump & radiator fan RPM and PWM duty %",
        ScreenKind::RadialGauges => "Dual circular arcs hugging the round bezel for CPU & GPU temps and wattage",
        ScreenKind::Sparkline => "60-second rolling multi-line thermal graph for CPU, GPU, and Coolant",
        ScreenKind::GpuDetails => "AMD GPU edge/hotspot/memory temps, power draw bar, clock, fan RPM, and load",
        ScreenKind::SystemLoad => "CPU utilization %, RAM usage, and live CPU + GPU wattage",
        ScreenKind::NowPlaying => "Active MPRIS media player track, artist, and album art (auto-skips when nothing is playing)",
        ScreenKind::Clock { .. } => "Minimal analog or digital clock with coolant-temperature colored bezel ring",
        ScreenKind::CustomMetrics { .. } => "Custom 1–4 row screen showing any hwmon sensor or system metric",
    }
}

fn alert_threshold_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut Option<f32>,
    default_val: f32,
    range: std::ops::RangeInclusive<f32>,
) {
    let mut enabled = value.is_some();
    if ui
        .checkbox(&mut enabled, label)
        .on_hover_text("Enable or disable thermal alert triggering for this sensor")
        .changed()
    {
        *value = if enabled { Some(default_val) } else { None };
    }
    if let Some(v) = value.as_mut() {
        ui.add(egui::DragValue::new(v).range(range).speed(0.5).suffix("°C"))
            .on_hover_text("Drag or click to edit the °C threshold that triggers the warning screen");
    } else {
        ui.weak("disabled");
    }
    ui.end_row();
}

fn color_picker_row(ui: &mut egui::Ui, label: &str, rgb: &mut [u8; 3]) {
    ui.label(label);
    ui.color_edit_button_srgb(rgb)
        .on_hover_text(format!("Click to customize the {label} color"));
}

impl eframe::App for SettingsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.focus_requested.swap(false, Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        // Automated screenshot capture state machine (for `--capture-screenshots`)
        if let Some(cap) = self.auto_capture.as_mut() {
            let screenshot_img = ctx.input(|i| {
                i.events.iter().find_map(|e| {
                    if let egui::Event::Screenshot { image, .. } = e {
                        Some(Arc::clone(image))
                    } else {
                        None
                    }
                })
            });

            if let Some(img) = screenshot_img {
                if let Some((_, filename, _)) = cap.steps.get(cap.step_idx) {
                    let w = img.width() as u32;
                    let h = img.height() as u32;
                    let raw: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                    if let Some(rgba) = image::RgbaImage::from_raw(w, h, raw) {
                        let _ = rgba.save(cap.out_dir.join(filename));
                    }
                }
                cap.step_idx += 1;
                cap.frames_waited = 0;
                cap.requested = false;
            }

            if cap.step_idx >= cap.steps.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }

            let (want_tab, _, want_kind) = cap.steps[cap.step_idx].clone();
            self.tab = want_tab;
            if let Some(s) = self
                .config
                .screens
                .iter()
                .find(|s| std::mem::discriminant(&s.kind) == std::mem::discriminant(&want_kind))
            {
                self.follow_active_screen = false;
                self.preview_screen_id = Some(s.id.clone());
            }
            cap.frames_waited += 1;
            if cap.frames_waited >= 6 && !cap.requested {
                cap.requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            ctx.request_repaint();
        }

        if self.last_poll.elapsed() >= Duration::from_secs(2) {
            self.poll_daemon();
        }
        ctx.request_repaint_after(Duration::from_millis(500));

        let dirty = self.config != self.saved_config;

        egui::TopBottomPanel::bottom("bottom_bar")
            .resizable(false)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if let Some((msg, is_err, ts)) = &self.status_message {
                        if ts.elapsed() < Duration::from_secs(6) {
                            let color = if *is_err {
                                Color32::from_rgb(240, 100, 90)
                            } else {
                                Color32::from_rgb(80, 210, 120)
                            };
                            ui.colored_label(color, msg);
                        }
                    } else if dirty {
                        ui.colored_label(Color32::from_rgb(240, 190, 70), "Unsaved changes");
                    } else {
                        ui.weak(format!("Config: {}", Config::config_path().display()));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(egui::Button::new(RichText::new("Save & Apply").strong()))
                            .on_hover_text("Write config.toml and reload the running Kraken LCD daemon immediately")
                            .clicked()
                        {
                            self.save_and_apply();
                        }
                        if ui
                            .add_enabled(dirty, egui::Button::new("Revert"))
                            .on_hover_text("Discard unsaved edits and restore last saved settings")
                            .clicked()
                        {
                            self.config = self.saved_config.clone();
                            self.refresh_sensors();
                        }
                        if ui
                            .button("Defaults")
                            .on_hover_text("Reset all settings to defaults (preserves your hardware LCD orientation)")
                            .clicked()
                        {
                            let orient = self.config.orientation;
                            self.config = Config::default();
                            self.config.orientation = orient;
                            self.refresh_sensors();
                        }
                    });
                });
                ui.add_space(4.0);
            });

        egui::SidePanel::left("preview_panel")
            .resizable(false)
            .exact_width(278.0)
            .show(ctx, |ui| {
                self.draw_left_panel(ui, ctx);
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Screens, "Screens")
                    .on_hover_text("Manage screen order, dwell timing, GIF crop/zoom, video import, and custom metrics");
                ui.selectable_value(&mut self.tab, Tab::DisplayPower, "Display & Power")
                    .on_hover_text("Brightness, rotation, screen-lock auto-dim, day/night schedule, and thermal alerts");
                ui.selectable_value(&mut self.tab, Tab::Profiles, "Profiles")
                    .on_hover_text("Auto-switch screens and brightness when games or specific apps are running");
                ui.selectable_value(&mut self.tab, Tab::SensorsCooling, "Sensors & Cooling")
                    .on_hover_text("Pick CPU/GPU hwmon sensors and optional Kraken pump/fan curves");
                ui.selectable_value(&mut self.tab, Tab::Appearance, "Appearance")
                    .on_hover_text("Customize LCD font, color palette, and color-coding temperature thresholds");
            });
            ui.separator();
            ui.add_space(6.0);

            match self.tab {
                Tab::Screens => self.draw_screens_tab(ui),
                Tab::DisplayPower => self.draw_display_power_tab(ui),
                Tab::Profiles => self.draw_profiles_tab(ui),
                Tab::SensorsCooling => self.draw_sensors_cooling_tab(ui),
                Tab::Appearance => self.draw_appearance_tab(ui),
            }
        });

        self.draw_video_import_modal(ctx);
    }
}
