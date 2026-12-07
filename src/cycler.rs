use crate::config::{Config, MediaTransform, ProfileConfig, ScreenConfig, ScreenKind};
use crate::desktop::DesktopWatcher;
use crate::ipc::{DaemonSnapshot, IpcRequest, IpcResponse, NotificationPayload};
use crate::kraken::{KrakenDevice, SpeedChannel};
use crate::media::{PreparedMedia, prepare_media_file};
use crate::render::Renderer;
use crate::telemetry::{
    SystemTelemetry, TelemetryCollector, detect_external_fan_controllers, matching_running_process,
};
use anyhow::Result;
use chrono::{Local, Timelike};
use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tracing::{error, info, warn};

#[derive(Debug, Clone)]
enum ControlAction {
    ReloadConfig,
    NextScreen,
    JumpToScreen(String),
    ApplyDisplaySettings,
    Wake,
}

struct InnerState {
    config: Config,
    snapshot: DaemonSnapshot,
    pending_actions: Vec<ControlAction>,
    active_notification: Option<(NotificationPayload, Instant)>,
    alert_muted_until: Option<Instant>,
}

pub struct DaemonController {
    running: Arc<AtomicBool>,
    state: Mutex<InnerState>,
    wake: Condvar,
    tray_notify: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl DaemonController {
    pub fn new(config: Config, running: Arc<AtomicBool>) -> Arc<Self> {
        let external = detect_external_fan_controllers();
        let snapshot = DaemonSnapshot {
            brightness: config.brightness,
            effective_brightness: config.brightness,
            orientation: config.orientation,
            external_controllers: external,
            ..Default::default()
        };
        Arc::new(Self {
            running,
            state: Mutex::new(InnerState {
                config,
                snapshot,
                pending_actions: Vec::new(),
                active_notification: None,
                alert_muted_until: None,
            }),
            wake: Condvar::new(),
            tray_notify: Mutex::new(None),
        })
    }

    pub fn set_tray_notifier<F>(&self, f: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        *self.tray_notify.lock().unwrap() = Some(Box::new(f));
    }

    fn notify_tray(&self) {
        if let Some(cb) = self.tray_notify.lock().unwrap().as_ref() {
            cb();
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn request_shutdown(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.wake.notify_all();
    }

    pub fn wake_cycler(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.pending_actions.push(ControlAction::Wake);
        }
        self.wake.notify_all();
    }

    pub fn config(&self) -> Config {
        self.state.lock().unwrap().config.clone()
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        self.state.lock().unwrap().snapshot.clone()
    }

    pub fn handle_request(&self, req: IpcRequest) -> IpcResponse {
        match req {
            IpcRequest::GetStatus => IpcResponse::Status {
                snapshot: self.snapshot(),
            },
            IpcRequest::ReloadConfig => match Config::load() {
                Ok(cfg) => {
                    {
                        let mut st = self.state.lock().unwrap();
                        st.snapshot.brightness = cfg.brightness;
                        st.snapshot.orientation = cfg.orientation;
                        st.config = cfg;
                        st.pending_actions.push(ControlAction::ReloadConfig);
                    }
                    self.wake.notify_all();
                    self.notify_tray();
                    IpcResponse::Ok
                }
                Err(e) => IpcResponse::Error {
                    message: format!("failed to reload config: {e}"),
                },
            },
            IpcRequest::SetBrightness { value } => {
                let value = value.min(100);
                let cfg_to_save = {
                    let mut st = self.state.lock().unwrap();
                    st.config.brightness = value;
                    st.snapshot.brightness = value;
                    st.pending_actions.push(ControlAction::ApplyDisplaySettings);
                    st.config.clone()
                };
                if let Err(e) = cfg_to_save.save() {
                    warn!("Failed to persist brightness: {e}");
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::SetOrientation { degrees } => {
                let deg = match degrees {
                    90 | 180 | 270 => degrees,
                    _ => 0,
                };
                let cfg_to_save = {
                    let mut st = self.state.lock().unwrap();
                    st.config.orientation = deg;
                    st.snapshot.orientation = deg;
                    st.pending_actions.push(ControlAction::ApplyDisplaySettings);
                    st.config.clone()
                };
                if let Err(e) = cfg_to_save.save() {
                    warn!("Failed to persist orientation: {e}");
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::SetPaused { paused } => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.snapshot.paused = paused;
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::TogglePause => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.snapshot.paused = !st.snapshot.paused;
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::NextScreen => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.pending_actions.push(ControlAction::NextScreen);
                }
                self.wake.notify_all();
                IpcResponse::Ok
            }
            IpcRequest::ShowScreen { id } => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.pending_actions.push(ControlAction::JumpToScreen(id));
                }
                self.wake.notify_all();
                IpcResponse::Ok
            }
            IpcRequest::SetProfileOverride { id } => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.snapshot.manual_profile_override = id;
                    st.pending_actions.push(ControlAction::Wake);
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::Notify(payload) => {
                let dur = Duration::from_secs_f32(payload.duration_secs.clamp(1.0, 60.0));
                {
                    let mut st = self.state.lock().unwrap();
                    st.active_notification = Some((payload, Instant::now() + dur));
                    st.pending_actions.push(ControlAction::Wake);
                }
                self.wake.notify_all();
                IpcResponse::Ok
            }
            IpcRequest::ClearAlert => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.snapshot.thermal_alert = None;
                    st.alert_muted_until = Some(Instant::now() + Duration::from_secs(120));
                    st.pending_actions.push(ControlAction::Wake);
                }
                self.wake.notify_all();
                self.notify_tray();
                IpcResponse::Ok
            }
            IpcRequest::Quit => {
                self.request_shutdown();
                IpcResponse::Ok
            }
        }
    }

    fn drain_actions(&self) -> Vec<ControlAction> {
        let mut st = self.state.lock().unwrap();
        std::mem::take(&mut st.pending_actions)
    }

    fn has_pending_actions(&self) -> bool {
        !self.state.lock().unwrap().pending_actions.is_empty()
    }

    fn is_paused(&self) -> bool {
        self.state.lock().unwrap().snapshot.paused
    }

    fn active_notification(&self) -> Option<(NotificationPayload, Instant)> {
        let mut st = self.state.lock().unwrap();
        if let Some((_, deadline)) = &st.active_notification {
            if Instant::now() >= *deadline {
                st.active_notification = None;
            }
        }
        st.active_notification.clone()
    }

    fn is_alert_muted(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.alert_muted_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false)
    }

    fn manual_profile_override(&self) -> Option<String> {
        self.state.lock().unwrap().snapshot.manual_profile_override.clone()
    }

    fn wait_interruptible(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut st = self.state.lock().unwrap();
        loop {
            if !self.running.load(Ordering::Relaxed) || !st.pending_actions.is_empty() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, timeout) = self.wake.wait_timeout(st, deadline - now).unwrap();
            st = guard;
            if timeout.timed_out() {
                return !self.running.load(Ordering::Relaxed) || !st.pending_actions.is_empty();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_runtime_state(
        &self,
        tel: &SystemTelemetry,
        history: Vec<crate::telemetry::HistoryPoint>,
        now_playing: Option<crate::desktop::NowPlayingInfo>,
        active_profile: Option<&ProfileConfig>,
        thermal_alert: Option<String>,
        screen_dimmed: bool,
        effective_brightness: u8,
        external_controllers: Vec<String>,
        cooling_active: bool,
        err: Option<String>,
    ) {
        {
            let mut st = self.state.lock().unwrap();
            st.snapshot.cpu_temp = tel.cpu_temp;
            st.snapshot.gpu_temp = tel.gpu_temp;
            st.snapshot.kraken = tel.kraken;
            st.snapshot.telemetry = tel.clone();
            st.snapshot.history = history;
            st.snapshot.now_playing = now_playing;
            st.snapshot.active_profile_id = active_profile.map(|p| p.id.clone());
            st.snapshot.active_profile_name = active_profile.map(|p| p.name.clone());
            st.snapshot.thermal_alert = thermal_alert;
            st.snapshot.screen_dimmed = screen_dimmed;
            st.snapshot.effective_brightness = effective_brightness;
            st.snapshot.external_controllers = external_controllers;
            st.snapshot.cooling_active = cooling_active;
            st.snapshot.last_error = err;
        }
        self.notify_tray();
    }

    fn update_connection(&self, connected: bool, device_name: Option<String>, err: Option<String>) {
        {
            let mut st = self.state.lock().unwrap();
            st.snapshot.connected = connected;
            st.snapshot.device_name = device_name;
            st.snapshot.last_error = err;
        }
        self.notify_tray();
    }

    fn update_active_screen(&self, id: &str, name: &str) {
        {
            let mut st = self.state.lock().unwrap();
            st.snapshot.active_screen_id = Some(id.to_string());
            st.snapshot.active_screen_name = Some(name.to_string());
        }
        self.notify_tray();
    }
}

#[derive(Hash, Eq, PartialEq, Clone)]
struct MediaCacheKey {
    path: String,
    orientation: u16,
    resolution: (u32, u32),
    mtime: Option<SystemTime>,
    zoom_bits: u32,
    ox_bits: u32,
    oy_bits: u32,
    speed_bits: u32,
}

impl MediaCacheKey {
    fn new(
        path: &str,
        orientation: u16,
        resolution: (u32, u32),
        mtime: Option<SystemTime>,
        tr: &MediaTransform,
    ) -> Self {
        Self {
            path: path.to_string(),
            orientation,
            resolution,
            mtime,
            zoom_bits: tr.zoom.to_bits(),
            ox_bits: tr.offset_x.to_bits(),
            oy_bits: tr.offset_y.to_bits(),
            speed_bits: tr.speed.to_bits(),
        }
    }

    fn hash_u64(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

pub fn run_cycler(ctrl: Arc<DaemonController>) {
    let initial_cfg = ctrl.config();
    let mut renderer = match Renderer::new(&initial_cfg.appearance.font_path) {
        Ok(r) => r,
        Err(e) => {
            error!("Fatal: failed to load any TrueType font: {e}");
            return;
        }
    };

    let wake_ctrl = Arc::clone(&ctrl);
    let desktop = DesktopWatcher::spawn(Arc::clone(&ctrl.running), move || {
        wake_ctrl.wake_cycler();
    });

    let mut telemetry = TelemetryCollector::new();
    let mut device: Option<KrakenDevice> = None;
    let mut media_cache: HashMap<MediaCacheKey, Arc<PreparedMedia>> = HashMap::new();
    let mut screen_idx: usize = 0;
    let mut last_applied_display: Option<(u8, u16)> = None;
    let mut last_applied_cooling: Option<crate::config::CoolingConfig> = None;
    let mut thermal_alert_reason: Option<String> = None;
    let mut last_ext_scan = Instant::now() - Duration::from_secs(60);
    let mut external_controllers = detect_external_fan_controllers();

    if !external_controllers.is_empty() {
        info!(
            "Detected external fan controller(s): {} (curve writes disabled unless override enabled)",
            external_controllers.join(", ")
        );
    }

    while ctrl.is_running() {
        if last_ext_scan.elapsed() >= Duration::from_secs(30) {
            external_controllers = detect_external_fan_controllers();
            last_ext_scan = Instant::now();
        }

        // Ensure Kraken USB connection
        if device.is_none() {
            match KrakenDevice::open() {
                Ok(dev) => {
                    let name = dev.model().name.to_string();
                    info!(
                        "Opened {name} ({}x{})",
                        dev.resolution().0,
                        dev.resolution().1
                    );
                    ctrl.update_connection(true, Some(name), None);
                    device = Some(dev);
                    last_applied_display = None;
                    last_applied_cooling = None;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    warn!("Kraken device unavailable: {msg}");
                    ctrl.update_connection(false, None, Some(msg));
                    ctrl.wait_interruptible(Duration::from_secs(3));
                    let _ = ctrl.drain_actions();
                    continue;
                }
            }
        }

        let cfg = ctrl.config();
        renderer.ensure_font(&cfg.appearance.font_path);

        // Read desktop state (lock/sleep/MPRIS) and active profile
        let desk_state = desktop.snapshot();
        let active_profile = resolve_active_profile(&cfg, ctrl.manual_profile_override().as_deref());
        let dimmed = cfg.power.dim_on_lock_or_sleep && desk_state.is_idle_or_asleep();

        let base_brightness = active_profile
            .and_then(|p| p.brightness_override)
            .unwrap_or_else(|| {
                cfg.power
                    .scheduled_brightness(cfg.brightness, Local::now().hour() as u8)
            });
        let target_brightness = if dimmed {
            cfg.power.idle_brightness
        } else {
            base_brightness
        };

        // Apply brightness / orientation changes immediately
        if last_applied_display != Some((target_brightness, cfg.orientation)) {
            if let Some(dev) = device.as_mut() {
                match dev.set_brightness_and_orientation(target_brightness, cfg.orientation) {
                    Ok(()) => {
                        last_applied_display = Some((target_brightness, cfg.orientation));
                    }
                    Err(e) => {
                        warn!("Lost device while setting display settings: {e}");
                        device = None;
                        ctrl.update_connection(false, None, Some(format!("{e:#}")));
                        continue;
                    }
                }
            }
        }

        // Apply opt-in cooling curves ONLY when explicitly enabled AND safe wrt external controllers
        let cooling_allowed = cfg.cooling.enabled
            && (external_controllers.is_empty() || cfg.cooling.override_external);
        if cooling_allowed && last_applied_cooling.as_ref() != Some(&cfg.cooling) {
            if let Some(dev) = device.as_mut() {
                match dev
                    .set_speed_curve(SpeedChannel::Pump, &cfg.cooling.pump_curve)
                    .and_then(|()| dev.set_speed_curve(SpeedChannel::Fan, &cfg.cooling.fan_curve))
                {
                    Ok(()) => {
                        info!("Applied Kraken Z pump & fan cooling curves via HID");
                        last_applied_cooling = Some(cfg.cooling.clone());
                    }
                    Err(e) => {
                        warn!("Failed to apply cooling curves: {e}");
                    }
                }
            }
        }

        // Sample live telemetry directly from sysfs/proc/drm (zero subprocesses)
        let kraken_status = device.as_mut().and_then(|d| d.read_status().ok());
        let tel = telemetry.sample(&cfg.sensors, kraken_status);

        // Update thermal alert hysteresis
        thermal_alert_reason = evaluate_thermal_alert(
            &cfg,
            &tel,
            thermal_alert_reason.as_deref(),
            ctrl.is_alert_muted(),
        );

        ctrl.update_runtime_state(
            &tel,
            telemetry.history_vec(),
            desk_state.now_playing.clone(),
            active_profile,
            thermal_alert_reason.clone(),
            dimmed,
            target_brightness,
            external_controllers.clone(),
            cooling_allowed,
            None,
        );

        // If screen is locked/asleep and dim_on_lock_or_sleep is enabled, skip USB bulk uploads
        if dimmed {
            ctrl.wait_interruptible(Duration::from_secs(2));
            let _ = ctrl.drain_actions();
            continue;
        }

        // Process pending navigation / reload commands
        let cycle_screens = resolve_cycle_screens(&cfg, active_profile);
        let mut jumped = false;
        let mut need_reloop = false;
        for action in ctrl.drain_actions() {
            match action {
                ControlAction::ReloadConfig => {
                    media_cache.clear();
                    last_applied_display = None;
                    last_applied_cooling = None;
                    if let Some(dev) = device.as_mut() {
                        dev.clear_pinned_gif_cache();
                    }
                    need_reloop = true;
                }
                ControlAction::ApplyDisplaySettings => {
                    last_applied_display = None;
                    need_reloop = true;
                }
                ControlAction::NextScreen => {
                    if !cycle_screens.is_empty() {
                        screen_idx = (screen_idx + 1) % cycle_screens.len();
                        jumped = true;
                    }
                }
                ControlAction::JumpToScreen(id) => {
                    if let Some(pos) = cycle_screens.iter().position(|s| s.id == id) {
                        screen_idx = pos;
                        jumped = true;
                    }
                }
                ControlAction::Wake => {}
            }
        }
        if need_reloop {
            continue;
        }

        let dev = device.as_mut().unwrap();
        let refresh = Duration::from_secs_f32(cfg.refresh_secs.max(0.5));

        // 1. Transient notification banner has top priority
        if let Some((notif, deadline)) = ctrl.active_notification() {
            ctrl.update_active_screen("__notify", &format!("Alert: {}", notif.title));
            let img = renderer.render_notification(&cfg.appearance, &notif, dev.resolution());
            if let Err(e) = dev.show_static_image(&img, cfg.orientation) {
                warn!("Failed to display notification: {e}");
                device = None;
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ctrl.wait_interruptible(remaining.min(Duration::from_secs(30)));
            continue;
        }

        // 2. Thermal Alert override (interrupts GIFs when over hot threshold)
        if let Some(reason) = &thermal_alert_reason {
            if cfg.alerts.enabled && cfg.alerts.override_gifs {
                ctrl.update_active_screen("__alert", &format!("Thermal Alert ({reason})"));
                let img = renderer.render_thermal_alert(&cfg.appearance, reason, &tel, dev.resolution());
                if let Err(e) = dev.show_static_image(&img, cfg.orientation) {
                    warn!("Failed to display thermal alert: {e}");
                    device = None;
                    continue;
                }
                ctrl.wait_interruptible(refresh);
                continue;
            }
        }

        if cycle_screens.is_empty() {
            ctrl.wait_interruptible(Duration::from_secs(1));
            continue;
        }

        if screen_idx >= cycle_screens.len() {
            screen_idx = 0;
        }

        // Auto-skip NowPlaying when nothing is playing (unless it's the only screen or explicitly jumped to)
        let mut screen = cycle_screens[screen_idx].clone();
        if matches!(screen.kind, ScreenKind::NowPlaying)
            && desk_state.now_playing.is_none()
            && !jumped
            && cycle_screens.len() > 1
        {
            screen_idx = (screen_idx + 1) % cycle_screens.len();
            screen = cycle_screens[screen_idx].clone();
        }

        ctrl.update_active_screen(&screen.id, &screen.display_name());
        let dwell = Duration::from_secs_f32(screen.effective_dwell(cfg.dwell_secs));

        let screen_result: Result<()> = (|| -> Result<()> {
            match &screen.kind {
                ScreenKind::Gif {
                    path, transform, ..
                } => {
                    let (hash, media) = load_cached_media(
                        &mut media_cache,
                        path,
                        dev.resolution(),
                        cfg.orientation,
                        transform,
                    )?;
                    match &*media {
                        PreparedMedia::Gif(bytes) => dev.show_pinned_gif(hash, bytes)?,
                        PreparedMedia::Static(img) => dev.show_static_image(img, cfg.orientation)?,
                    }

                    // Keep telemetry & thermal alert monitoring alive during GIF dwell
                    let deadline = Instant::now() + dwell;
                    loop {
                        let k_stat = dev.read_status().ok();
                        let cur_tel = telemetry.sample(&cfg.sensors, k_stat);
                        let cur_desk = desktop.snapshot();
                        let cur_alert = evaluate_thermal_alert(
                            &cfg,
                            &cur_tel,
                            thermal_alert_reason.as_deref(),
                            ctrl.is_alert_muted(),
                        );
                        thermal_alert_reason = cur_alert.clone();

                        ctrl.update_runtime_state(
                            &cur_tel,
                            telemetry.history_vec(),
                            cur_desk.now_playing.clone(),
                            active_profile,
                            cur_alert.clone(),
                            false,
                            target_brightness,
                            external_controllers.clone(),
                            cooling_allowed,
                            None,
                        );

                        if !ctrl.is_running()
                            || ctrl.has_pending_actions()
                            || ctrl.active_notification().is_some()
                            || (cfg.alerts.enabled && cfg.alerts.override_gifs && cur_alert.is_some())
                            || (cfg.power.dim_on_lock_or_sleep && cur_desk.is_idle_or_asleep())
                        {
                            break;
                        }
                        if ctrl.is_paused() {
                            ctrl.wait_interruptible(refresh);
                            continue;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        ctrl.wait_interruptible((deadline - now).min(refresh));
                    }
                    Ok(())
                }
                _ => {
                    let deadline = Instant::now() + dwell;
                    loop {
                        let cur_cfg = ctrl.config();
                        renderer.ensure_font(&cur_cfg.appearance.font_path);
                        let k_stat = dev.read_status().ok();
                        let cur_tel = telemetry.sample(&cur_cfg.sensors, k_stat);
                        let cur_desk = desktop.snapshot();
                        let hist = telemetry.history_vec();

                        let cur_alert = evaluate_thermal_alert(
                            &cur_cfg,
                            &cur_tel,
                            thermal_alert_reason.as_deref(),
                            ctrl.is_alert_muted(),
                        );
                        thermal_alert_reason = cur_alert.clone();

                        ctrl.update_runtime_state(
                            &cur_tel,
                            hist.clone(),
                            cur_desk.now_playing.clone(),
                            active_profile,
                            cur_alert,
                            false,
                            target_brightness,
                            external_controllers.clone(),
                            cooling_allowed,
                            None,
                        );

                        let img = render_screen_kind(
                            &renderer,
                            &cur_cfg.appearance,
                            &screen.kind,
                            &cur_tel,
                            &hist,
                            cur_desk.now_playing.as_ref(),
                            dev.resolution(),
                        );
                        dev.show_static_image(&img, cur_cfg.orientation)?;

                        if !ctrl.is_running()
                            || ctrl.has_pending_actions()
                            || ctrl.active_notification().is_some()
                            || (cur_cfg.power.dim_on_lock_or_sleep && cur_desk.is_idle_or_asleep())
                        {
                            break;
                        }
                        if ctrl.is_paused() {
                            ctrl.wait_interruptible(refresh);
                            continue;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        ctrl.wait_interruptible((deadline - now).min(refresh));
                    }
                    Ok(())
                }
            }
        })();

        if let Err(e) = screen_result {
            let msg = format!("screen '{}': {e:#}", screen.display_name());
            error!("{msg}");
            let mut st = ctrl.state.lock().unwrap();
            st.snapshot.last_error = Some(msg);
            drop(st);
            ctrl.notify_tray();

            let is_missing_gif = match &screen.kind {
                ScreenKind::Gif { path, .. } => !Path::new(path).exists(),
                _ => false,
            };
            if !is_missing_gif {
                device = None;
                last_applied_display = None;
                last_applied_cooling = None;
            }
            ctrl.wait_interruptible(refresh);
        }

        if !ctrl.is_paused() && !ctrl.has_pending_actions() && !jumped {
            screen_idx = (screen_idx + 1) % cycle_screens.len();
        }
    }

    info!("Cycler loop exited cleanly");
}

pub fn render_screen_kind(
    renderer: &Renderer,
    app: &crate::config::AppearanceConfig,
    kind: &ScreenKind,
    tel: &SystemTelemetry,
    history: &[crate::telemetry::HistoryPoint],
    now_playing: Option<&crate::desktop::NowPlayingInfo>,
    size: (u32, u32),
) -> image::RgbImage {
    match kind {
        ScreenKind::Temps => renderer.render_temps(app, tel, size),
        ScreenKind::Fans => renderer.render_fans(app, tel, size),
        ScreenKind::RadialGauges => renderer.render_radial_gauges(app, tel, size),
        ScreenKind::Sparkline => renderer.render_sparkline(app, tel, history, size),
        ScreenKind::GpuDetails => renderer.render_gpu_details(app, tel, size),
        ScreenKind::SystemLoad => renderer.render_system_load(app, tel, size),
        ScreenKind::NowPlaying => renderer.render_now_playing(app, now_playing, size),
        ScreenKind::Clock { analog, hour_24 } => {
            renderer.render_clock(app, tel, *analog, *hour_24, size)
        }
        ScreenKind::CustomMetrics { title, rows, .. } => {
            renderer.render_custom_metrics(app, title, rows, tel, size)
        }
        ScreenKind::Gif { .. } => renderer.render_temps(app, tel, size),
    }
}

fn resolve_active_profile<'a>(
    cfg: &'a Config,
    manual_override: Option<&str>,
) -> Option<&'a ProfileConfig> {
    if let Some(id) = manual_override {
        return cfg.profiles.iter().find(|p| p.id == id);
    }
    for profile in &cfg.profiles {
        if profile.enabled && matching_running_process(&profile.process_matches).is_some() {
            return Some(profile);
        }
    }
    None
}

fn resolve_cycle_screens(cfg: &Config, active_profile: Option<&ProfileConfig>) -> Vec<ScreenConfig> {
    if let Some(prof) = active_profile {
        if !prof.screen_ids.is_empty() {
            let mut matched = Vec::new();
            for id in &prof.screen_ids {
                if let Some(s) = cfg.screens.iter().find(|s| &s.id == id) {
                    matched.push(s.clone());
                }
            }
            if !matched.is_empty() {
                return matched;
            }
        }
    }
    cfg.screens.iter().filter(|s| s.enabled).cloned().collect()
}

fn evaluate_thermal_alert(
    cfg: &Config,
    tel: &SystemTelemetry,
    current_alert: Option<&str>,
    muted: bool,
) -> Option<String> {
    if !cfg.alerts.enabled || muted {
        return None;
    }
    let hyst = if current_alert.is_some() {
        cfg.alerts.hysteresis_c
    } else {
        0.0
    };
    if let (Some(liq), Some(thresh)) = (tel.kraken.coolant_c, cfg.alerts.coolant_alert_c) {
        if liq >= thresh - hyst {
            return Some(format!("LIQ {}°C", liq.round() as i32));
        }
    }
    if let (Some(cpu), Some(thresh)) = (tel.cpu_temp, cfg.alerts.cpu_alert_c) {
        if cpu >= thresh - hyst {
            return Some(format!("CPU {}°C", cpu.round() as i32));
        }
    }
    if let (Some(gpu), Some(thresh)) = (tel.gpu_temp, cfg.alerts.gpu_alert_c) {
        if gpu >= thresh - hyst {
            return Some(format!("GPU {}°C", gpu.round() as i32));
        }
    }
    None
}

fn load_cached_media(
    cache: &mut HashMap<MediaCacheKey, Arc<PreparedMedia>>,
    path: &str,
    resolution: (u32, u32),
    orientation: u16,
    transform: &MediaTransform,
) -> Result<(u64, Arc<PreparedMedia>)> {
    let p = Path::new(path);
    let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
    let key = MediaCacheKey::new(path, orientation, resolution, mtime, transform);
    let hash = key.hash_u64();
    if let Some(existing) = cache.get(&key) {
        return Ok((hash, Arc::clone(existing)));
    }
    info!(
        "Preparing media {} ({}x{}, {}°, zoom={:.2}x)",
        path, resolution.0, resolution.1, orientation, transform.zoom
    );
    let prepared = Arc::new(prepare_media_file(p, resolution, orientation, transform)?);
    if cache.len() >= 12 {
        cache.clear();
    }
    cache.insert(key, Arc::clone(&prepared));
    Ok((hash, prepared))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_alert_respects_hysteresis() {
        let mut cfg = Config::default();
        cfg.alerts.cpu_alert_c = Some(90.0);
        cfg.alerts.hysteresis_c = 5.0;
        let mut tel = SystemTelemetry::default();
        tel.cpu_temp = Some(91.0);
        let a1 = evaluate_thermal_alert(&cfg, &tel, None, false);
        assert!(a1.is_some());

        // Still above 90 - 5 = 85 -> alert stays active
        tel.cpu_temp = Some(87.0);
        let a2 = evaluate_thermal_alert(&cfg, &tel, a1.as_deref(), false);
        assert!(a2.is_some());

        // Drops to 84 -> alert clears
        tel.cpu_temp = Some(84.0);
        let a3 = evaluate_thermal_alert(&cfg, &tel, a2.as_deref(), false);
        assert!(a3.is_none());
    }
}
