use crate::cycler::DaemonController;
use crate::ipc::{IpcRequest, NotificationPayload, try_focus_existing_settings};
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Handle, Icon, ToolTip, Tray, TrayService};
use std::process::Command;
use std::sync::Arc;
use tracing::{info, warn};

const BRIGHTNESS_PRESETS: &[u8] = &[0, 20, 40, 60, 80, 100];

pub struct KrakenTray {
    ctrl: Arc<DaemonController>,
}

impl KrakenTray {
    pub fn spawn(ctrl: Arc<DaemonController>) -> Option<Handle<Self>> {
        let tray = Self {
            ctrl: Arc::clone(&ctrl),
        };
        let service = TrayService::new(tray);
        let handle = service.handle();
        let notify_handle = handle.clone();
        ctrl.set_tray_notifier(move || {
            notify_handle.update(|_| {});
        });
        service.spawn();
        info!("System tray icon started (StatusNotifierItem)");
        Some(handle)
    }
}

impl Tray for KrakenTray {
    fn id(&self) -> String {
        "kraken-lcd".into()
    }

    fn title(&self) -> String {
        "Kraken LCD".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let snap = self.ctrl.snapshot();
        let accent = if !snap.connected || snap.last_error.is_some() || snap.thermal_alert.is_some()
        {
            [240, 90, 80] // red
        } else if snap.paused || snap.screen_dimmed {
            [240, 190, 70] // amber
        } else if snap.active_profile_id.is_some() {
            [160, 130, 245] // purple for active profile
        } else {
            [80, 210, 160] // cyan-green
        };
        vec![render_tray_icon(32, accent)]
    }

    fn tool_tip(&self) -> ToolTip {
        let snap = self.ctrl.snapshot();
        let title = if !snap.connected {
            "Kraken LCD (Disconnected)".to_string()
        } else if let Some(alert) = &snap.thermal_alert {
            format!("Kraken LCD — THERMAL ALERT: {alert}")
        } else if snap.screen_dimmed {
            "Kraken LCD (Dimmed / Locked)".to_string()
        } else if snap.paused {
            format!(
                "Kraken LCD (Paused — {})",
                snap.active_screen_name.as_deref().unwrap_or("Idle")
            )
        } else {
            format!(
                "Kraken LCD — {}",
                snap.active_screen_name.as_deref().unwrap_or("Starting")
            )
        };

        let mut lines = Vec::new();
        let fmt_t = |v: Option<f32>| {
            v.map(|n| format!("{}°C", n.round() as i32))
                .unwrap_or_else(|| "--".into())
        };
        lines.push(format!(
            "CPU {}  •  GPU {}  •  LIQ {}",
            fmt_t(snap.cpu_temp),
            fmt_t(snap.gpu_temp),
            fmt_t(snap.kraken.coolant_c)
        ));
        if snap.telemetry.cpu_watts.is_some() || snap.telemetry.gpu.power_w.is_some() {
            let cw = snap
                .telemetry
                .cpu_watts
                .map(|w| format!("{}W", w.round() as i32))
                .unwrap_or_else(|| "--".into());
            let gw = snap
                .telemetry
                .gpu
                .power_w
                .map(|w| format!("{}W", w.round() as i32))
                .unwrap_or_else(|| "--".into());
            lines.push(format!("Power: CPU {cw}  •  GPU {gw}"));
        }
        if snap.kraken.pump_rpm.is_some() || snap.kraken.fan_rpm.is_some() {
            let pump = snap
                .kraken
                .pump_rpm
                .map(|v| format!("{v} RPM"))
                .unwrap_or_else(|| "--".into());
            let fan = snap
                .kraken
                .fan_rpm
                .map(|v| format!("{v} RPM"))
                .unwrap_or_else(|| "--".into());
            lines.push(format!("Pump {pump}  •  Fan {fan}"));
        }
        if let Some(prof) = &snap.active_profile_name {
            lines.push(format!("Profile: {prof}"));
        }
        if let Some(err) = &snap.last_error {
            lines.push(format!("Error: {err}"));
        }

        ToolTip {
            title,
            description: lines.join("\n"),
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        launch_or_focus_settings_ui();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let snap = self.ctrl.snapshot();
        let cfg = self.ctrl.config();

        let status_label = if !snap.connected {
            "Status: Disconnected".to_string()
        } else {
            let fmt_t = |v: Option<f32>| {
                v.map(|n| format!("{}°", n.round() as i32))
                    .unwrap_or_else(|| "--".into())
            };
            format!(
                "CPU {}  GPU {}  LIQ {}",
                fmt_t(snap.cpu_temp),
                fmt_t(snap.gpu_temp),
                fmt_t(snap.kraken.coolant_c)
            )
        };

        let enabled_screens: Vec<_> = cfg.screens.iter().filter(|s| s.enabled).cloned().collect();
        let selected_screen = snap
            .active_screen_id
            .as_deref()
            .and_then(|id| enabled_screens.iter().position(|s| s.id == id))
            .unwrap_or(0);

        let screen_ids: Vec<String> = enabled_screens.iter().map(|s| s.id.clone()).collect();
        let screen_items: Vec<RadioItem> = enabled_screens
            .iter()
            .map(|s| RadioItem {
                label: s.display_name(),
                ..Default::default()
            })
            .collect();

        let selected_brightness = BRIGHTNESS_PRESETS
            .iter()
            .enumerate()
            .min_by_key(|(_, b)| (**b as i16 - snap.effective_brightness as i16).abs())
            .map(|(i, _)| i)
            .unwrap_or(3);

        let brightness_items: Vec<RadioItem> = BRIGHTNESS_PRESETS
            .iter()
            .map(|b| RadioItem {
                label: if *b == 0 {
                    "0% (Off)".into()
                } else {
                    format!("{b}%")
                },
                ..Default::default()
            })
            .collect();

        // Profile selector submenu: Auto + each configured profile
        let mut profile_ids: Vec<Option<String>> = vec![None];
        let mut profile_items = vec![RadioItem {
            label: "Auto (Default)".into(),
            ..Default::default()
        }];
        for p in &cfg.profiles {
            profile_ids.push(Some(p.id.clone()));
            profile_items.push(RadioItem {
                label: p.name.clone(),
                ..Default::default()
            });
        }
        let selected_profile = match &snap.manual_profile_override {
            None => 0,
            Some(id) => profile_ids
                .iter()
                .position(|opt| opt.as_deref() == Some(id.as_str()))
                .unwrap_or(0),
        };

        let mut items = vec![
            MenuItem::Standard(StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Configure…".into(),
                activate: Box::new(|_| launch_or_focus_settings_ui()),
                ..Default::default()
            }),
            MenuItem::Separator,
        ];

        if snap.thermal_alert.is_some() {
            items.push(MenuItem::Standard(StandardItem {
                label: "Mute Thermal Alert (2 min)".into(),
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::ClearAlert);
                }),
                ..Default::default()
            }));
        }

        items.extend([
            MenuItem::Standard(StandardItem {
                label: if snap.paused {
                    "Resume Cycling".into()
                } else {
                    "Pause Cycling".into()
                },
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::TogglePause);
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Next Screen".into(),
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::NextScreen);
                }),
                ..Default::default()
            }),
            MenuItem::SubMenu(SubMenu {
                label: "Switch Screen".into(),
                submenu: vec![MenuItem::RadioGroup(RadioGroup {
                    selected: selected_screen,
                    select: Box::new(move |this: &mut Self, idx| {
                        if let Some(id) = screen_ids.get(idx) {
                            this.ctrl
                                .handle_request(IpcRequest::ShowScreen { id: id.clone() });
                        }
                    }),
                    options: screen_items,
                })],
                ..Default::default()
            }),
            MenuItem::SubMenu(SubMenu {
                label: match &snap.active_profile_name {
                    Some(name) => format!("Profile ({name})"),
                    None => "Profile (Default)".into(),
                },
                submenu: vec![MenuItem::RadioGroup(RadioGroup {
                    selected: selected_profile,
                    select: Box::new(move |this: &mut Self, idx| {
                        if let Some(id) = profile_ids.get(idx) {
                            this.ctrl
                                .handle_request(IpcRequest::SetProfileOverride { id: id.clone() });
                        }
                    }),
                    options: profile_items,
                })],
                ..Default::default()
            }),
            MenuItem::SubMenu(SubMenu {
                label: format!("Brightness ({}%)", snap.effective_brightness),
                submenu: vec![MenuItem::RadioGroup(RadioGroup {
                    selected: selected_brightness,
                    select: Box::new(|this: &mut Self, idx| {
                        if let Some(&val) = BRIGHTNESS_PRESETS.get(idx) {
                            this.ctrl
                                .handle_request(IpcRequest::SetBrightness { value: val });
                        }
                    }),
                    options: brightness_items,
                })],
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Test Notification".into(),
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::Notify(NotificationPayload {
                        title: "Kraken LCD".into(),
                        body: "Notifications active!".into(),
                        duration_secs: 4.0,
                        accent: [80, 210, 160],
                    }));
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Reload Config".into(),
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::ReloadConfig);
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| {
                    this.ctrl.handle_request(IpcRequest::Quit);
                }),
                ..Default::default()
            }),
        ]);

        items
    }
}

pub fn launch_or_focus_settings_ui() {
    if try_focus_existing_settings() {
        return;
    }
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = Command::new(exe).arg("--settings").spawn() {
                warn!("Failed to launch settings UI: {e}");
            }
        }
        Err(e) => warn!("Failed to resolve current executable path: {e}"),
    }
}

fn render_tray_icon(size: i32, accent: [u8; 3]) -> Icon {
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    let c = (size as f32 - 1.0) / 2.0;
    let outer_r = size as f32 * 0.46;
    let ring_r = size as f32 * 0.36;
    let dot_r = size as f32 * 0.14;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();

            let (r, g, b, a) = if dist <= outer_r + 0.8 {
                let outer_alpha = ((outer_r + 0.8 - dist) / 1.6).clamp(0.0, 1.0);
                let in_ring = dist >= ring_r - 0.5;
                let in_center_dot = dist <= dot_r + 0.5;
                if in_ring {
                    (accent[0], accent[1], accent[2], (outer_alpha * 255.0) as u8)
                } else if in_center_dot {
                    let dot_alpha = ((dot_r + 0.5 - dist) / 1.0).clamp(0.0, 1.0);
                    let mix = |a: u8, b: u8| {
                        (a as f32 * dot_alpha + b as f32 * (1.0 - dot_alpha)).round() as u8
                    };
                    (
                        mix(accent[0], 18),
                        mix(accent[1], 22),
                        mix(accent[2], 30),
                        255,
                    )
                } else {
                    (18, 22, 30, (outer_alpha * 255.0) as u8)
                }
            } else {
                (0, 0, 0, 0)
            };

            data.push(a);
            data.push(r);
            data.push(g);
            data.push(b);
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}
