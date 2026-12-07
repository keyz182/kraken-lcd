use crate::config::{MetricSource, SensorConfig};
use crate::kraken::KrakenStatus;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const HISTORY_CAPACITY: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SensorOption {
    pub chip: String,
    pub feature: String,
    pub temp_c: f32,
}

impl SensorOption {
    pub fn display_label(&self) -> String {
        format!("{} / {} ({:.0}°C)", self.chip, self.feature, self.temp_c)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuTelemetry {
    pub edge_c: Option<f32>,
    pub junction_c: Option<f32>,
    pub mem_c: Option<f32>,
    pub power_w: Option<f32>,
    pub power_cap_w: Option<f32>,
    pub busy_pct: Option<f32>,
    pub sclk_mhz: Option<u32>,
    pub mclk_mhz: Option<u32>,
    pub fan_rpm: Option<u16>,
    pub vram_used_gb: Option<f32>,
    pub vram_total_gb: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemTelemetry {
    pub cpu_temp: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub cpu_pct: Option<f32>,
    pub cpu_watts: Option<f32>,
    pub ram_used_gb: Option<f32>,
    pub ram_total_gb: Option<f32>,
    pub ram_pct: Option<f32>,
    pub gpu: GpuTelemetry,
    pub kraken: KrakenStatus,
    /// Map of (chip, feature) -> temp_c for custom metric rows
    #[serde(skip)]
    pub all_temps: HashMap<(String, String), f32>,
}

impl SystemTelemetry {
    pub fn resolve_metric(&self, source: &MetricSource) -> Option<f32> {
        match source {
            MetricSource::CpuTemp => self.cpu_temp,
            MetricSource::GpuTemp => self.gpu_temp.or(self.gpu.edge_c),
            MetricSource::GpuJunction => self.gpu.junction_c,
            MetricSource::GpuMemTemp => self.gpu.mem_c,
            MetricSource::CoolantTemp => self.kraken.coolant_c,
            MetricSource::CpuPercent => self.cpu_pct,
            MetricSource::RamUsedGb => self.ram_used_gb,
            MetricSource::RamPercent => self.ram_pct,
            MetricSource::CpuWatts => self.cpu_watts,
            MetricSource::GpuWatts => self.gpu.power_w,
            MetricSource::GpuBusy => self.gpu.busy_pct,
            MetricSource::GpuClockMhz => self.gpu.sclk_mhz.map(|v| v as f32),
            MetricSource::GpuFanRpm => self.gpu.fan_rpm.map(f32::from),
            MetricSource::PumpRpm => self.kraken.pump_rpm.map(f32::from),
            MetricSource::FanRpm => self.kraken.fan_rpm.map(f32::from),
            MetricSource::Hwmon { chip, feature } => {
                self.all_temps.get(&(chip.clone(), feature.clone())).copied()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub cpu_c: Option<f32>,
    pub gpu_c: Option<f32>,
    pub coolant_c: Option<f32>,
    pub cpu_pct: Option<f32>,
    pub gpu_watts: Option<f32>,
}

struct HwmonEntry {
    dir: PathBuf,
    driver_name: String,
    chip_name: String,
}

/// Stateful rootless telemetry collector using `/sys/class/hwmon`, `/proc/stat`,
/// `/proc/meminfo`, and `/sys/class/drm`. Zero subprocesses spawned.
pub struct TelemetryCollector {
    prev_cpu_ticks: Option<(u64, u64)>,
    prev_energy_uj: Option<(u64, Instant)>,
    pub history: VecDeque<HistoryPoint>,
}

impl Default for TelemetryCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryCollector {
    pub fn new() -> Self {
        Self {
            prev_cpu_ticks: read_cpu_ticks(),
            prev_energy_uj: read_zenergy_socket_uj().map(|e| (e, Instant::now())),
            history: VecDeque::with_capacity(HISTORY_CAPACITY),
        }
    }

    pub fn sample(
        &mut self,
        sensor_cfg: &SensorConfig,
        kraken_override: Option<KrakenStatus>,
    ) -> SystemTelemetry {
        let entries = discover_hwmon_entries();
        let mut all_temps = HashMap::new();
        let mut kraken = kraken_override.unwrap_or_default();
        let mut gpu = GpuTelemetry::default();
        let mut auto_cpu: Option<f32> = None;
        let mut auto_gpu: Option<f32> = None;
        let mut auto_gpu_is_discrete = false;

        for entry in &entries {
            let temps = read_hwmon_temps(&entry.dir);
            for (feat, val) in &temps {
                all_temps.insert((entry.chip_name.clone(), feat.clone()), *val);
            }

            // Kraken z53/z63/z73 hwmon fallback if not supplied by KrakenDevice
            if kraken_override.is_none()
                && matches!(
                    entry.driver_name.as_str(),
                    "z53" | "z63" | "z73" | "kraken2023" | "kraken2023elite"
                )
            {
                if let Some(st) = crate::kraken::read_status_from_hwmon(&entry.dir) {
                    kraken = st;
                }
            }

            // Auto-detect CPU temp (k10temp / zenpower / coretemp)
            if auto_cpu.is_none() {
                if entry.driver_name == "k10temp" || entry.driver_name == "zenpower" {
                    auto_cpu = temps
                        .iter()
                        .find(|(f, _)| f == "Tctl" || f == "Tdie")
                        .map(|(_, v)| *v);
                } else if entry.driver_name == "coretemp" {
                    auto_cpu = temps
                        .iter()
                        .find(|(f, _)| f == "Package id 0")
                        .or_else(|| temps.first())
                        .map(|(_, v)| *v);
                }
            }

            // Auto-detect discrete AMD GPU (prefer one with fan1 or power1_average/mem)
            if entry.driver_name == "amdgpu" {
                let edge = temps.iter().find(|(f, _)| f == "edge").map(|(_, v)| *v);
                let junction = temps.iter().find(|(f, _)| f == "junction").map(|(_, v)| *v);
                let mem = temps.iter().find(|(f, _)| f == "mem").map(|(_, v)| *v);
                let fan_rpm = read_u64(&entry.dir.join("fan1_input"))
                    .map(|v| v.min(u16::MAX as u64) as u16);
                let power_w = read_u64(&entry.dir.join("power1_average"))
                    .or_else(|| read_u64(&entry.dir.join("power1_input")))
                    .map(|uw| uw as f32 / 1_000_000.0);
                let power_cap_w =
                    read_u64(&entry.dir.join("power1_cap")).map(|uw| uw as f32 / 1_000_000.0);
                let sclk_mhz =
                    read_u64(&entry.dir.join("freq1_input")).map(|hz| (hz / 1_000_000) as u32);
                let mclk_mhz =
                    read_u64(&entry.dir.join("freq2_input")).map(|hz| (hz / 1_000_000) as u32);

                let looks_discrete = fan_rpm.is_some()
                    || power_cap_w.map(|w| w > 80.0).unwrap_or(false)
                    || mem.is_some();

                if looks_discrete || (!auto_gpu_is_discrete && auto_gpu.is_none()) {
                    if let Some(t) = edge.or(junction) {
                        auto_gpu = Some(t);
                        auto_gpu_is_discrete = looks_discrete;
                    }
                    let (busy_pct, vram_used_gb, vram_total_gb) = read_drm_gpu_stats(&entry.dir);
                    gpu = GpuTelemetry {
                        edge_c: edge,
                        junction_c: junction,
                        mem_c: mem,
                        power_w,
                        power_cap_w,
                        busy_pct,
                        sclk_mhz,
                        mclk_mhz,
                        fan_rpm,
                        vram_used_gb,
                        vram_total_gb,
                    };
                }
            }
        }

        // Resolve user-configured CPU/GPU chip overrides (also supporting prefix match)
        let cpu_temp = resolve_configured_temp(
            &all_temps,
            sensor_cfg.cpu_chip.as_deref(),
            sensor_cfg.cpu_feature.as_deref(),
        )
        .or(auto_cpu);

        let gpu_temp = resolve_configured_temp(
            &all_temps,
            sensor_cfg.gpu_chip.as_deref(),
            sensor_cfg.gpu_feature.as_deref(),
        )
        .or(auto_gpu);

        let cpu_pct = self.sample_cpu_percent();
        let cpu_watts = self.sample_cpu_watts();
        let (ram_used_gb, ram_total_gb, ram_pct) = read_meminfo();

        let point = HistoryPoint {
            cpu_c: cpu_temp,
            gpu_c: gpu_temp,
            coolant_c: kraken.coolant_c,
            cpu_pct,
            gpu_watts: gpu.power_w,
        };
        if self.history.len() >= HISTORY_CAPACITY {
            self.history.pop_front();
        }
        self.history.push_back(point);

        SystemTelemetry {
            cpu_temp,
            gpu_temp,
            cpu_pct,
            cpu_watts,
            ram_used_gb,
            ram_total_gb,
            ram_pct,
            gpu,
            kraken,
            all_temps,
        }
    }

    pub fn history_vec(&self) -> Vec<HistoryPoint> {
        self.history.iter().copied().collect()
    }

    fn sample_cpu_percent(&mut self) -> Option<f32> {
        let now = read_cpu_ticks()?;
        let pct = if let Some(prev) = self.prev_cpu_ticks {
            let total_d = now.0.saturating_sub(prev.0);
            let idle_d = now.1.saturating_sub(prev.1);
            if total_d > 0 {
                let busy = total_d.saturating_sub(idle_d);
                Some((busy as f32 / total_d as f32 * 100.0).clamp(0.0, 100.0))
            } else {
                None
            }
        } else {
            None
        };
        self.prev_cpu_ticks = Some(now);
        pct
    }

    fn sample_cpu_watts(&mut self) -> Option<f32> {
        let now_uj = read_zenergy_socket_uj()?;
        let now = Instant::now();
        let watts = if let Some((prev_uj, prev_t)) = self.prev_energy_uj {
            let dt = now.duration_since(prev_t).as_secs_f64();
            if dt >= 0.25 && now_uj >= prev_uj {
                let duj = (now_uj - prev_uj) as f64;
                let w = (duj / 1_000_000.0) / dt;
                if (0.5..=600.0).contains(&w) {
                    Some(w as f32)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        self.prev_energy_uj = Some((now_uj, now));
        watts
    }
}

/// List all valid temperature sensors discovered directly from `/sys/class/hwmon`.
pub fn list_hwmon_temperature_sensors() -> Vec<SensorOption> {
    let mut out = Vec::new();
    for entry in discover_hwmon_entries() {
        for (feature, temp_c) in read_hwmon_temps(&entry.dir) {
            if (-40.0..=150.0).contains(&temp_c) {
                out.push(SensorOption {
                    chip: entry.chip_name.clone(),
                    feature,
                    temp_c,
                });
            }
        }
    }
    out.sort_by(|a, b| a.chip.cmp(&b.chip).then_with(|| a.feature.cmp(&b.feature)));
    out
}

/// Scan `/proc` for known external fan/pump control daemons (e.g. `coolercontrold`).
pub fn detect_external_fan_controllers() -> Vec<String> {
    const KNOWN: &[&str] = &[
        "coolercontrold",
        "fancontrol",
        "nbfc_service",
        "thinkfan",
        "liquidcfg",
    ];
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            let name = comm.trim();
            if KNOWN.contains(&name) && !found.iter().any(|x| x == name) {
                found.push(name.to_string());
            }
        }
    }
    found.sort();
    found
}

/// Check if any process name in `patterns` is currently running (case-insensitive substring on comm).
pub fn matching_running_process(patterns: &[String]) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    let lowered: Vec<String> = patterns
        .iter()
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    if lowered.is_empty() {
        return None;
    }
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            let comm_trim = comm.trim();
            let comm_low = comm_trim.to_ascii_lowercase();
            if lowered.iter().any(|p| comm_low == *p || comm_low.contains(p)) {
                return Some(comm_trim.to_string());
            }
        }
    }
    None
}

fn resolve_configured_temp(
    all_temps: &HashMap<(String, String), f32>,
    chip: Option<&str>,
    feature: Option<&str>,
) -> Option<f32> {
    let (chip, feature) = match (chip, feature) {
        (Some(c), Some(f)) if !c.is_empty() && !f.is_empty() => (c, f),
        _ => return None,
    };
    if let Some(&v) = all_temps.get(&(chip.to_string(), feature.to_string())) {
        return Some(v);
    }
    // Soft match if chip string differs slightly (e.g. ISA/HID suffix vs bare driver name)
    for ((k_chip, k_feat), &val) in all_temps {
        if k_feat == feature && (k_chip.starts_with(chip) || chip.starts_with(k_chip.as_str())) {
            return Some(val);
        }
    }
    None
}

fn discover_hwmon_entries() -> Vec<HwmonEntry> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hwmon") else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name_raw) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let driver_name = name_raw.trim().to_string();
        let chip_name = format_chip_name(&dir, &driver_name);
        out.push(HwmonEntry {
            dir,
            driver_name,
            chip_name,
        });
    }
    out.sort_by(|a, b| a.chip_name.cmp(&b.chip_name));
    out
}

/// Produce `lm-sensors`-style chip identifiers (e.g. `amdgpu-pci-0300`, `k10temp-pci-00c3`).
fn format_chip_name(hwmon_dir: &Path, driver_name: &str) -> String {
    if let Ok(target) = fs::read_link(hwmon_dir.join("device")) {
        if let Some(leaf) = target.file_name().and_then(|s| s.to_str()) {
            // PCI address like "0000:03:00.0" -> "pci-0300"
            let parts: Vec<&str> = leaf.split(':').collect();
            if parts.len() == 3 {
                let bus = parts[1];
                let dev = parts[2].split('.').next().unwrap_or("00");
                return format!("{driver_name}-pci-{bus}{dev}");
            }
            return format!("{driver_name}-{leaf}");
        }
    }
    driver_name.to_string()
}

fn read_hwmon_temps(dir: &Path) -> Vec<(String, f32)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else { continue };
        if let Some(prefix) = name.strip_suffix("_input") {
            if !prefix.starts_with("temp") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(millideg) = raw.trim().parse::<i64>() else {
                continue;
            };
            let temp_c = millideg as f32 / 1000.0;
            if temp_c <= -100.0 || temp_c >= 200.0 {
                continue;
            }
            let label = fs::read_to_string(dir.join(format!("{prefix}_label")))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| prefix.to_string());
            out.push((label, temp_c));
        }
    }
    out
}

fn read_drm_gpu_stats(hwmon_dir: &Path) -> (Option<f32>, Option<f32>, Option<f32>) {
    let dev_dir = hwmon_dir.join("device");
    let busy = read_u64(&dev_dir.join("gpu_busy_percent")).map(|v| (v as f32).clamp(0.0, 100.0));
    let vram_used =
        read_u64(&dev_dir.join("mem_info_vram_used")).map(|b| b as f32 / (1024.0 * 1024.0 * 1024.0));
    let vram_total = read_u64(&dev_dir.join("mem_info_vram_total"))
        .map(|b| b as f32 / (1024.0 * 1024.0 * 1024.0));
    (busy, vram_used, vram_total)
}

fn read_zenergy_socket_uj() -> Option<u64> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        if name.trim() != "zenergy" {
            continue;
        }
        // Look for Esocket0 label and read matching energy*_input
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                let fname = f.file_name();
                let Some(s) = fname.to_str() else { continue };
                if let Some(prefix) = s.strip_suffix("_label") {
                    if prefix.starts_with("energy") {
                        if let Ok(lbl) = fs::read_to_string(f.path()) {
                            if lbl.trim().eq_ignore_ascii_case("Esocket0") {
                                return read_u64(&dir.join(format!("{prefix}_input")));
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn read_cpu_ticks() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/stat").ok()?;
    let line = content.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((total, idle))
}

fn read_meminfo() -> (Option<f32>, Option<f32>, Option<f32>) {
    let Ok(content) = fs::read_to_string("/proc/meminfo") else {
        return (None, None, None);
    };
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }
    match (total_kb, avail_kb) {
        (Some(total), Some(avail)) if total > 0 => {
            let used = total.saturating_sub(avail);
            let total_gb = total as f32 / (1024.0 * 1024.0);
            let used_gb = used as f32 / (1024.0 * 1024.0);
            let pct = (used as f32 / total as f32 * 100.0).clamp(0.0, 100.0);
            (Some(used_gb), Some(total_gb), Some(pct))
        }
        _ => (None, None, None),
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_configured_and_prefix_temps() {
        let mut all = HashMap::new();
        all.insert(("k10temp-pci-00c3".into(), "Tctl".into()), 67.5);
        all.insert(("amdgpu-pci-0300".into(), "edge".into()), 42.0);
        assert_eq!(
            resolve_configured_temp(&all, Some("k10temp-pci-00c3"), Some("Tctl")),
            Some(67.5)
        );
        assert_eq!(
            resolve_configured_temp(&all, Some("amdgpu"), Some("edge")),
            Some(42.0)
        );
    }

    #[test]
    fn reads_proc_meminfo_and_stat() {
        let (used, total, pct) = read_meminfo();
        assert!(total.unwrap_or(0.0) > 0.5);
        assert!(used.is_some());
        assert!(pct.is_some());
        assert!(read_cpu_ticks().is_some());
    }
}
