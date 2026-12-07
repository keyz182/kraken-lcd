use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/TTF/RobotoMonoNerdFont-Bold.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub brightness: u8,
    pub orientation: u16,
    pub dwell_secs: f32,
    pub refresh_secs: f32,
    pub screens: Vec<ScreenConfig>,
    pub sensors: SensorConfig,
    pub appearance: AppearanceConfig,
    pub power: PowerConfig,
    pub alerts: AlertConfig,
    pub profiles: Vec<ProfileConfig>,
    pub cooling: CoolingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScreenConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub dwell_secs: Option<f32>,
    #[serde(flatten)]
    pub kind: ScreenKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MediaTransform {
    /// Zoom factor (1.0 = fit, up to 3.0 = zoomed in)
    pub zoom: f32,
    /// Horizontal pan in normalized [-1.0, 1.0] units
    pub offset_x: f32,
    /// Vertical pan in normalized [-1.0, 1.0] units
    pub offset_y: f32,
    /// Playback speed multiplier for GIFs (0.25..=3.0)
    pub speed: f32,
}

impl Default for MediaTransform {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            speed: 1.0,
        }
    }
}

impl MediaTransform {
    pub fn sanitize(&mut self) {
        self.zoom = self.zoom.clamp(1.0, 3.0);
        self.offset_x = self.offset_x.clamp(-1.0, 1.0);
        self.offset_y = self.offset_y.clamp(-1.0, 1.0);
        self.speed = self.speed.clamp(0.25, 3.0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenKind {
    Gif {
        name: String,
        path: String,
        #[serde(default)]
        transform: MediaTransform,
    },
    Temps,
    Fans,
    RadialGauges,
    Sparkline,
    GpuDetails,
    SystemLoad,
    NowPlaying,
    Clock {
        #[serde(default)]
        analog: bool,
        #[serde(default = "default_true")]
        hour_24: bool,
    },
    CustomMetrics {
        name: String,
        title: String,
        rows: Vec<CustomMetricRow>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomMetricRow {
    pub label: String,
    pub source: MetricSource,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub warm: Option<f32>,
    #[serde(default)]
    pub hot: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MetricSource {
    CpuTemp,
    GpuTemp,
    GpuJunction,
    GpuMemTemp,
    CoolantTemp,
    CpuPercent,
    RamUsedGb,
    RamPercent,
    CpuWatts,
    GpuWatts,
    GpuBusy,
    GpuClockMhz,
    GpuFanRpm,
    PumpRpm,
    FanRpm,
    Hwmon { chip: String, feature: String },
}

impl MetricSource {
    pub fn display_name(&self) -> String {
        match self {
            Self::CpuTemp => "CPU Temp (°C)".into(),
            Self::GpuTemp => "GPU Edge Temp (°C)".into(),
            Self::GpuJunction => "GPU Hotspot Temp (°C)".into(),
            Self::GpuMemTemp => "GPU Memory Temp (°C)".into(),
            Self::CoolantTemp => "Coolant Temp (°C)".into(),
            Self::CpuPercent => "CPU Usage (%)".into(),
            Self::RamUsedGb => "RAM Used (GB)".into(),
            Self::RamPercent => "RAM Usage (%)".into(),
            Self::CpuWatts => "CPU Package Power (W)".into(),
            Self::GpuWatts => "GPU Power (W)".into(),
            Self::GpuBusy => "GPU Load (%)".into(),
            Self::GpuClockMhz => "GPU Clock (MHz)".into(),
            Self::GpuFanRpm => "GPU Fan (RPM)".into(),
            Self::PumpRpm => "Kraken Pump (RPM)".into(),
            Self::FanRpm => "Kraken Fan (RPM)".into(),
            Self::Hwmon { chip, feature } => format!("{chip} / {feature}"),
        }
    }

    pub fn default_suffix(&self) -> &'static str {
        match self {
            Self::CpuTemp
            | Self::GpuTemp
            | Self::GpuJunction
            | Self::GpuMemTemp
            | Self::CoolantTemp
            | Self::Hwmon { .. } => "°",
            Self::CpuPercent | Self::RamPercent | Self::GpuBusy => "%",
            Self::RamUsedGb => "G",
            Self::CpuWatts | Self::GpuWatts => "W",
            Self::GpuClockMhz => "M",
            Self::GpuFanRpm | Self::PumpRpm | Self::FanRpm => "",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SensorConfig {
    pub cpu_chip: Option<String>,
    pub cpu_feature: Option<String>,
    pub gpu_chip: Option<String>,
    pub gpu_feature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppearanceConfig {
    pub font_path: String,
    pub background: [u8; 3],
    pub title_color: [u8; 3],
    pub label_color: [u8; 3],
    pub ok_color: [u8; 3],
    pub warm_color: [u8; 3],
    pub hot_color: [u8; 3],
    pub fan_color: [u8; 3],
    pub cpu_warm: f32,
    pub cpu_hot: f32,
    pub gpu_warm: f32,
    pub gpu_hot: f32,
    pub coolant_warm: f32,
    pub coolant_hot: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PowerConfig {
    pub dim_on_lock_or_sleep: bool,
    pub idle_brightness: u8,
    pub schedule_enabled: bool,
    pub day_start_hour: u8,
    pub night_start_hour: u8,
    pub day_brightness: u8,
    pub night_brightness: u8,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            dim_on_lock_or_sleep: true,
            idle_brightness: 0,
            schedule_enabled: false,
            day_start_hour: 7,
            night_start_hour: 22,
            day_brightness: 60,
            night_brightness: 20,
        }
    }
}

impl PowerConfig {
    pub fn scheduled_brightness(&self, base_brightness: u8, current_hour: u8) -> u8 {
        if !self.schedule_enabled {
            return base_brightness.min(100);
        }
        let is_day = if self.day_start_hour < self.night_start_hour {
            current_hour >= self.day_start_hour && current_hour < self.night_start_hour
        } else {
            current_hour >= self.day_start_hour || current_hour < self.night_start_hour
        };
        if is_day {
            self.day_brightness.min(100)
        } else {
            self.night_brightness.min(100)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AlertConfig {
    pub enabled: bool,
    pub hysteresis_c: f32,
    pub override_gifs: bool,
    pub cpu_alert_c: Option<f32>,
    pub gpu_alert_c: Option<f32>,
    pub coolant_alert_c: Option<f32>,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hysteresis_c: 5.0,
            override_gifs: true,
            cpu_alert_c: Some(97.0),
            gpu_alert_c: Some(90.0),
            coolant_alert_c: Some(52.0),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProfileConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Process names (matched against /proc/*/comm) that activate this profile
    pub process_matches: Vec<String>,
    /// Subset of screen IDs to display while active (empty = all enabled screens)
    pub screen_ids: Vec<String>,
    pub brightness_override: Option<u8>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            id: "gaming".into(),
            name: "Gaming".into(),
            enabled: false,
            process_matches: vec![
                "gamescope".into(),
                "mangohud".into(),
                "reaper".into(),
                "wine64-preloader".into(),
            ],
            screen_ids: vec!["radial-1".into(), "gpu-1".into(), "temps".into()],
            brightness_override: Some(75),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CoolingConfig {
    /// Disabled by default so we never fight CoolerControl or other fan daemons.
    pub enabled: bool,
    /// Must be explicitly ticked if an external controller (e.g. coolercontrold) is detected.
    pub override_external: bool,
    /// (coolant_temp_c, duty_percent) control points for Kraken pump (min 20%)
    pub pump_curve: Vec<(u8, u8)>,
    /// (coolant_temp_c, duty_percent) control points for Kraken radiator fan (0..=100%)
    pub fan_curve: Vec<(u8, u8)>,
}

impl Default for CoolingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            override_external: false,
            pump_curve: vec![(25, 60), (35, 75), (42, 90), (48, 100)],
            fan_curve: vec![(25, 35), (35, 55), (42, 80), (48, 100)],
        }
    }
}

impl CoolingConfig {
    pub fn sanitize(&mut self) {
        for (t, d) in &mut self.pump_curve {
            *t = (*t).clamp(20, 59);
            *d = (*d).clamp(20, 100);
        }
        self.pump_curve.sort_by_key(|(t, _)| *t);
        if self.pump_curve.is_empty() {
            self.pump_curve = Self::default().pump_curve;
        }
        for (t, d) in &mut self.fan_curve {
            *t = (*t).clamp(20, 59);
            *d = (*d).min(100);
        }
        self.fan_curve.sort_by_key(|(t, _)| *t);
        if self.fan_curve.is_empty() {
            self.fan_curve = Self::default().fan_curve;
        }
    }
}

fn default_true() -> bool {
    true
}

impl ScreenConfig {
    pub fn display_name(&self) -> String {
        match &self.kind {
            ScreenKind::Gif { name, path, .. } => {
                if !name.trim().is_empty() {
                    name.clone()
                } else {
                    Path::new(path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("GIF")
                        .to_string()
                }
            }
            ScreenKind::Temps => "Temperatures".to_string(),
            ScreenKind::Fans => "Fans & Pump".to_string(),
            ScreenKind::RadialGauges => "Radial Gauges".to_string(),
            ScreenKind::Sparkline => "Thermal Graph".to_string(),
            ScreenKind::GpuDetails => "GPU Deep-Dive".to_string(),
            ScreenKind::SystemLoad => "System Load".to_string(),
            ScreenKind::NowPlaying => "Now Playing".to_string(),
            ScreenKind::Clock { analog, .. } => {
                if *analog {
                    "Analog Clock".to_string()
                } else {
                    "Digital Clock".to_string()
                }
            }
            ScreenKind::CustomMetrics { name, .. } => {
                if name.trim().is_empty() {
                    "Custom Metrics".to_string()
                } else {
                    name.clone()
                }
            }
        }
    }

    pub fn kind_badge(&self) -> &'static str {
        match &self.kind {
            ScreenKind::Gif { .. } => "GIF",
            ScreenKind::Temps => "TEMPS",
            ScreenKind::Fans => "FANS",
            ScreenKind::RadialGauges => "ARCS",
            ScreenKind::Sparkline => "GRAPH",
            ScreenKind::GpuDetails => "GPU",
            ScreenKind::SystemLoad => "LOAD",
            ScreenKind::NowPlaying => "MEDIA",
            ScreenKind::Clock { .. } => "CLOCK",
            ScreenKind::CustomMetrics { .. } => "CUSTOM",
        }
    }

    pub fn effective_dwell(&self, global_dwell: f32) -> f32 {
        self.dwell_secs.unwrap_or(global_dwell).max(0.5)
    }
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        let font_path = FONT_CANDIDATES
            .iter()
            .find(|p| Path::new(p).exists())
            .copied()
            .unwrap_or(FONT_CANDIDATES[0])
            .to_string();

        Self {
            font_path,
            background: [10, 12, 16],
            title_color: [120, 130, 145],
            label_color: [150, 160, 175],
            ok_color: [80, 210, 120],
            warm_color: [240, 190, 70],
            hot_color: [240, 90, 80],
            fan_color: [110, 180, 240],
            cpu_warm: 75.0,
            cpu_hot: 90.0,
            gpu_warm: 65.0,
            gpu_hot: 85.0,
            coolant_warm: 45.0,
            coolant_hot: 55.0,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let default_gif = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("/home/keyz/.config"))
            .join("fry.gif")
            .to_string_lossy()
            .to_string();

        Self {
            brightness: 60,
            orientation: 0,
            dwell_secs: 5.0,
            refresh_secs: 2.0,
            screens: vec![
                ScreenConfig {
                    id: "gif-1".to_string(),
                    enabled: true,
                    dwell_secs: None,
                    kind: ScreenKind::Gif {
                        name: "Fry GIF".to_string(),
                        path: default_gif,
                        transform: MediaTransform::default(),
                    },
                },
                ScreenConfig {
                    id: "temps".to_string(),
                    enabled: true,
                    dwell_secs: None,
                    kind: ScreenKind::Temps,
                },
                ScreenConfig {
                    id: "fans".to_string(),
                    enabled: true,
                    dwell_secs: None,
                    kind: ScreenKind::Fans,
                },
                ScreenConfig {
                    id: "radial-1".to_string(),
                    enabled: true,
                    dwell_secs: None,
                    kind: ScreenKind::RadialGauges,
                },
                ScreenConfig {
                    id: "sparkline-1".to_string(),
                    enabled: false,
                    dwell_secs: None,
                    kind: ScreenKind::Sparkline,
                },
                ScreenConfig {
                    id: "gpu-1".to_string(),
                    enabled: false,
                    dwell_secs: None,
                    kind: ScreenKind::GpuDetails,
                },
                ScreenConfig {
                    id: "load-1".to_string(),
                    enabled: false,
                    dwell_secs: None,
                    kind: ScreenKind::SystemLoad,
                },
                ScreenConfig {
                    id: "media-1".to_string(),
                    enabled: false,
                    dwell_secs: None,
                    kind: ScreenKind::NowPlaying,
                },
                ScreenConfig {
                    id: "clock-1".to_string(),
                    enabled: false,
                    dwell_secs: None,
                    kind: ScreenKind::Clock {
                        analog: false,
                        hour_24: true,
                    },
                },
            ],
            sensors: SensorConfig::default(),
            appearance: AppearanceConfig::default(),
            power: PowerConfig::default(),
            alerts: AlertConfig::default(),
            profiles: vec![ProfileConfig::default()],
            cooling: CoolingConfig::default(),
        }
    }
}

impl Config {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("kraken-lcd")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    pub fn media_dir() -> PathBuf {
        Self::config_dir().join("media")
    }

    pub fn runtime_dir() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("kraken-lcd")
    }

    pub fn socket_path() -> PathBuf {
        Self::runtime_dir().join("control.sock")
    }

    pub fn settings_socket_path() -> PathBuf {
        Self::runtime_dir().join("settings.sock")
    }

    pub fn sanitize(&mut self) {
        self.brightness = self.brightness.min(100);
        self.orientation = match self.orientation {
            90 | 180 | 270 => self.orientation,
            _ => 0,
        };
        self.dwell_secs = self.dwell_secs.clamp(1.0, 3600.0);
        self.refresh_secs = self.refresh_secs.clamp(0.5, 60.0);
        self.power.idle_brightness = self.power.idle_brightness.min(100);
        self.power.day_brightness = self.power.day_brightness.min(100);
        self.power.night_brightness = self.power.night_brightness.min(100);
        self.power.day_start_hour %= 24;
        self.power.night_start_hour %= 24;
        self.alerts.hysteresis_c = self.alerts.hysteresis_c.clamp(1.0, 20.0);
        if let Some(t) = &mut self.alerts.cpu_alert_c {
            *t = t.clamp(40.0, 115.0);
        }
        if let Some(t) = &mut self.alerts.gpu_alert_c {
            *t = t.clamp(40.0, 115.0);
        }
        if let Some(t) = &mut self.alerts.coolant_alert_c {
            *t = t.clamp(30.0, 75.0);
        }
        self.cooling.sanitize();
        for screen in &mut self.screens {
            if let ScreenKind::Gif { transform, .. } = &mut screen.kind {
                transform.sanitize();
            }
        }
        if self.screens.is_empty() {
            self.screens = Self::default().screens;
        }
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            let mut cfg = Self::default();
            if let Ok(mut dev) = crate::kraken::KrakenDevice::open() {
                if let Ok(info) = dev.query_lcd_info() {
                    cfg.orientation = u16::from(info.orientation_code) * 90;
                }
            }
            let _ = cfg.save();
            return Ok(cfg);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parsing config {}", path.display()))?;
        cfg.sanitize();
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating config directory {}", parent.display()))?;
        }
        let mut clean = self.clone();
        clean.sanitize();
        let raw = toml::to_string_pretty(&clean).context("serializing config to TOML")?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, raw).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("replacing config {}", path.display()))?;
        Ok(())
    }

    pub fn next_screen_id(&self, prefix: &str) -> String {
        let mut n = 1usize;
        loop {
            let candidate = format!("{prefix}-{n}");
            if !self.screens.iter().any(|s| s.id == candidate) {
                return candidate;
            }
            n += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_legacy_v01_config_seamlessly() {
        let legacy = r#"
brightness = 60
orientation = 270
dwell_secs = 5.0
refresh_secs = 2.0

[[screens]]
id = "gif-1"
enabled = true
kind = "gif"
name = "Fry GIF"
path = "/home/keyz/.config/fry.gif"

[[screens]]
id = "temps"
enabled = true
kind = "temps"

[sensors]
[appearance]
"#;
        let mut cfg: Config = toml::from_str(legacy).expect("legacy config should parse");
        cfg.sanitize();
        assert_eq!(cfg.orientation, 270);
        assert_eq!(cfg.screens.len(), 2);
        assert!(!cfg.cooling.enabled);
        assert!(!cfg.cooling.override_external);
        assert!(cfg.power.dim_on_lock_or_sleep);
    }

    #[test]
    fn schedule_brightness_handles_day_and_night() {
        let power = PowerConfig {
            schedule_enabled: true,
            day_start_hour: 7,
            night_start_hour: 22,
            day_brightness: 70,
            night_brightness: 15,
            ..Default::default()
        };
        assert_eq!(power.scheduled_brightness(60, 12), 70);
        assert_eq!(power.scheduled_brightness(60, 23), 15);
        assert_eq!(power.scheduled_brightness(60, 3), 15);
    }
}
