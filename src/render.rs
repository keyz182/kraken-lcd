use crate::config::{AppearanceConfig, CustomMetricRow, FONT_CANDIDATES};
use crate::desktop::NowPlayingInfo;
use crate::ipc::NotificationPayload;
use crate::telemetry::{HistoryPoint, SystemTelemetry};
use ab_glyph::{Font, FontArc, PxScale, ScaleFont, point};
use anyhow::Result;
use chrono::{Local, Timelike};
use image::{Rgb, RgbImage, RgbaImage, imageops};
use std::f32::consts::PI;
use std::fs;
use std::path::Path;
use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

pub struct Renderer {
    font: FontArc,
    loaded_path: String,
}

impl Renderer {
    pub fn new(font_path: &str) -> Result<Self> {
        let (font, loaded_path) = load_font_with_fallback(font_path)?;
        Ok(Self { font, loaded_path })
    }

    pub fn ensure_font(&mut self, font_path: &str) {
        if self.loaded_path == font_path {
            return;
        }
        if let Ok((font, path)) = load_font_with_fallback(font_path) {
            self.font = font;
            self.loaded_path = path;
        }
    }

    pub fn render_temps(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, _h) = size;
        let s = w as f32 / 240.0;
        let mut img = self.base_canvas("TEMPS", app, size);

        let rows = [
            (
                "CPU",
                fmt_val(tel.cpu_temp, "°"),
                temp_color(tel.cpu_temp, app.cpu_warm, app.cpu_hot, app),
            ),
            (
                "GPU",
                fmt_val(tel.gpu_temp, "°"),
                temp_color(tel.gpu_temp, app.gpu_warm, app.gpu_hot, app),
            ),
            (
                "LIQ",
                fmt_val(tel.kraken.coolant_c, "°"),
                temp_color(tel.kraken.coolant_c, app.coolant_warm, app.coolant_hot, app),
            ),
        ];

        let centers = [96.0 * s, 140.0 * s, 184.0 * s];
        self.draw_rows(
            &mut img,
            &rows,
            &centers,
            14.0 * s,
            24.0 * s,
            40.0 * s,
            app.label_color,
        );
        img
    }

    pub fn render_fans(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, _h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let mut img = self.base_canvas("FANS", app, size);

        let rows = [
            (
                "PUMP",
                fmt_val(tel.kraken.pump_rpm.map(f32::from), ""),
                app.fan_color,
            ),
            (
                "FAN",
                fmt_val(tel.kraken.fan_rpm.map(f32::from), ""),
                app.fan_color,
            ),
        ];

        let centers = [108.0 * s, 154.0 * s];
        self.draw_rows(
            &mut img,
            &rows,
            &centers,
            14.0 * s,
            22.0 * s,
            34.0 * s,
            app.label_color,
        );

        let duty = format!(
            "pump {}  fan {}",
            fmt_val(tel.kraken.pump_duty, "%"),
            fmt_val(tel.kraken.fan_duty, "%")
        );
        self.draw_text_centered(&mut img, &duty, cx, 188.0 * s, 17.0 * s, app.label_color);
        img
    }

    /// Smartwatch-style dual curved bezel arcs for CPU (left) and GPU (right).
    pub fn render_radial_gauges(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let cy = h as f32 / 2.0;
        let mut pix = new_pixmap(w, h, app.background);

        let radius = 104.0 * s;
        let stroke_w = 13.0 * s;
        let track_color = blend_rgb(app.background, [255, 255, 255], 0.12);

        // Left arc (bottom-left 130° sweeping clockwise up to 230°, total 100°)
        draw_arc(&mut pix, cx, cy, radius, 130.0, 100.0, stroke_w, track_color, 1.0);
        let cpu_frac = tel
            .cpu_temp
            .map(|t| ((t - 25.0) / (app.cpu_hot - 25.0).max(20.0)).clamp(0.05, 1.0))
            .unwrap_or(0.0);
        if cpu_frac > 0.01 {
            let col = temp_color(tel.cpu_temp, app.cpu_warm, app.cpu_hot, app);
            draw_arc(&mut pix, cx, cy, radius, 130.0, 100.0 * cpu_frac, stroke_w, col, 1.0);
        }

        // Right arc (bottom-right 50° sweeping counter-clockwise up to -50°, total -100°)
        draw_arc(&mut pix, cx, cy, radius, 50.0, -100.0, stroke_w, track_color, 1.0);
        let gpu_frac = tel
            .gpu_temp
            .map(|t| ((t - 25.0) / (app.gpu_hot - 25.0).max(20.0)).clamp(0.05, 1.0))
            .unwrap_or(0.0);
        if gpu_frac > 0.01 {
            let col = temp_color(tel.gpu_temp, app.gpu_warm, app.gpu_hot, app);
            draw_arc(&mut pix, cx, cy, radius, 50.0, -100.0 * gpu_frac, stroke_w, col, 1.0);
        }

        // Center divider hairline
        draw_line(
            &mut pix,
            cx,
            78.0 * s,
            cx,
            156.0 * s,
            1.5 * s,
            blend_rgb(app.background, app.title_color, 0.35),
        );

        let mut img = pixmap_to_rgb(&pix);

        // Top subtle label
        self.draw_text_centered(&mut img, "THERMALS", cx, 42.0 * s, 16.0 * s, app.title_color);

        // Left side: CPU
        let lx = cx - 44.0 * s;
        let rx = cx + 44.0 * s;
        self.draw_text_centered(&mut img, "CPU", lx, 84.0 * s, 17.0 * s, app.label_color);
        self.draw_text_centered(
            &mut img,
            &fmt_val(tel.cpu_temp, "°"),
            lx,
            118.0 * s,
            34.0 * s,
            temp_color(tel.cpu_temp, app.cpu_warm, app.cpu_hot, app),
        );
        let cpu_sub = tel
            .cpu_watts
            .map(|w| format!("{}W", w.round() as i32))
            .or_else(|| tel.cpu_pct.map(|p| format!("{}%", p.round() as i32)))
            .unwrap_or_else(|| "--".into());
        self.draw_text_centered(&mut img, &cpu_sub, lx, 150.0 * s, 15.0 * s, app.title_color);

        // Right side: GPU
        self.draw_text_centered(&mut img, "GPU", rx, 84.0 * s, 17.0 * s, app.label_color);
        self.draw_text_centered(
            &mut img,
            &fmt_val(tel.gpu_temp, "°"),
            rx,
            118.0 * s,
            34.0 * s,
            temp_color(tel.gpu_temp, app.gpu_warm, app.gpu_hot, app),
        );
        let gpu_sub = tel
            .gpu
            .power_w
            .map(|w| format!("{}W", w.round() as i32))
            .or_else(|| tel.gpu.busy_pct.map(|p| format!("{}%", p.round() as i32)))
            .unwrap_or_else(|| "--".into());
        self.draw_text_centered(&mut img, &gpu_sub, rx, 150.0 * s, 15.0 * s, app.title_color);

        // Bottom coolant pill
        let liq_col = temp_color(tel.kraken.coolant_c, app.coolant_warm, app.coolant_hot, app);
        self.draw_text_centered(
            &mut img,
            &format!("LIQ {}", fmt_val(tel.kraken.coolant_c, "°")),
            cx,
            194.0 * s,
            20.0 * s,
            liq_col,
        );
        img
    }

    /// 60-second rolling multi-line thermal sparkline graph.
    pub fn render_sparkline(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        history: &[HistoryPoint],
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let mut pix = new_pixmap(w, h, app.background);

        let gx0 = 28.0 * s;
        let gx1 = 212.0 * s;
        let gy0 = 96.0 * s;
        let gy1 = 180.0 * s;
        let grid_col = blend_rgb(app.background, [255, 255, 255], 0.10);

        for step in 0..=3 {
            let y = gy0 + (gy1 - gy0) * (step as f32 / 3.0);
            draw_line(&mut pix, gx0, y, gx1, y, 1.0 * s, grid_col);
        }

        let min_t = 25.0f32;
        let max_t = 100.0f32;
        let cpu_col = app.warm_color;
        let gpu_col = app.fan_color;
        let liq_col = app.ok_color;

        if history.len() >= 2 {
            let map_series = |extract: fn(&HistoryPoint) -> Option<f32>| -> Vec<(f32, f32)> {
                let n = history.len().max(2);
                history
                    .iter()
                    .enumerate()
                    .filter_map(|(i, pt)| {
                        let v = extract(pt)?;
                        let frac_x = i as f32 / (n - 1) as f32;
                        let frac_y = ((v - min_t) / (max_t - min_t)).clamp(0.0, 1.0);
                        Some((gx0 + frac_x * (gx1 - gx0), gy1 - frac_y * (gy1 - gy0)))
                    })
                    .collect()
            };

            let liq_pts = map_series(|p| p.coolant_c);
            let gpu_pts = map_series(|p| p.gpu_c);
            let cpu_pts = map_series(|p| p.cpu_c);

            draw_polyline_filled(&mut pix, &liq_pts, gy1, 2.2 * s, liq_col, 0.14);
            draw_polyline_filled(&mut pix, &gpu_pts, gy1, 2.5 * s, gpu_col, 0.14);
            draw_polyline_filled(&mut pix, &cpu_pts, gy1, 2.8 * s, cpu_col, 0.16);
        }

        let mut img = pixmap_to_rgb(&pix);
        self.draw_text_centered(&mut img, "THERMAL GRAPH", cx, 36.0 * s, 16.0 * s, app.title_color);

        // Legend values row above graph
        self.draw_text_centered(
            &mut img,
            &format!("C {}", fmt_val(tel.cpu_temp, "°")),
            cx - 56.0 * s,
            68.0 * s,
            21.0 * s,
            cpu_col,
        );
        self.draw_text_centered(
            &mut img,
            &format!("G {}", fmt_val(tel.gpu_temp, "°")),
            cx,
            68.0 * s,
            21.0 * s,
            gpu_col,
        );
        self.draw_text_centered(
            &mut img,
            &format!("L {}", fmt_val(tel.kraken.coolant_c, "°")),
            cx + 56.0 * s,
            68.0 * s,
            21.0 * s,
            liq_col,
        );

        self.draw_text_centered(&mut img, "25° — 100°C", cx, 200.0 * s, 14.0 * s, app.title_color);
        img
    }

    /// AMD GPU deep-dive telemetry screen (Edge/Hotspot/Mem + PPT bar + Clock/Fan).
    pub fn render_gpu_details(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let mut pix = new_pixmap(w, h, app.background);

        let cap = tel.gpu.power_cap_w.unwrap_or(300.0).max(1.0);
        let pwr = tel.gpu.power_w.unwrap_or(0.0);
        let pwr_frac = (pwr / cap).clamp(0.0, 1.0);
        let bar_bg = blend_rgb(app.background, [255, 255, 255], 0.12);
        let bar_fg = if pwr_frac > 0.85 {
            app.hot_color
        } else if pwr_frac > 0.6 {
            app.warm_color
        } else {
            app.fan_color
        };
        draw_pill_bar(&mut pix, 42.0 * s, 144.0 * s, 156.0 * s, 12.0 * s, pwr_frac, bar_bg, bar_fg);

        let mut img = pixmap_to_rgb(&pix);
        self.draw_text_centered(&mut img, "AMD GPU", cx, 36.0 * s, 19.0 * s, app.title_color);

        // 3 thermal columns: EDGE / HOT / MEM
        let cols = [
            ("EDGE", tel.gpu.edge_c.or(tel.gpu_temp), app.gpu_warm, app.gpu_hot, cx - 60.0 * s),
            ("HOT", tel.gpu.junction_c, app.gpu_warm + 15.0, app.gpu_hot + 15.0, cx),
            ("MEM", tel.gpu.mem_c, app.gpu_warm + 15.0, app.gpu_hot + 15.0, cx + 60.0 * s),
        ];
        for (lbl, val, warm, hot, x) in cols {
            self.draw_text_centered(&mut img, lbl, x, 72.0 * s, 14.0 * s, app.label_color);
            self.draw_text_centered(
                &mut img,
                &fmt_val(val, "°"),
                x,
                100.0 * s,
                26.0 * s,
                temp_color(val, warm, hot, app),
            );
        }

        // Power text above/below bar
        let pwr_txt = format!(
            "PWR {} / {}",
            fmt_val(tel.gpu.power_w, "W"),
            fmt_val(tel.gpu.power_cap_w, "W")
        );
        self.draw_text_centered(&mut img, &pwr_txt, cx, 130.0 * s, 15.0 * s, app.label_color);

        // Clock & Fan footer
        let clk = tel
            .gpu
            .sclk_mhz
            .map(|m| format!("{m}MHz"))
            .unwrap_or_else(|| "--MHz".into());
        let fan = tel
            .gpu
            .fan_rpm
            .map(|r| format!("{r}rpm"))
            .unwrap_or_else(|| "--rpm".into());
        self.draw_text_centered(
            &mut img,
            &format!("{clk}  {fan}"),
            cx,
            176.0 * s,
            16.0 * s,
            app.fan_color,
        );

        if let Some(busy) = tel.gpu.busy_pct {
            self.draw_text_centered(
                &mut img,
                &format!("LOAD {}%", busy.round() as i32),
                cx,
                200.0 * s,
                14.0 * s,
                app.title_color,
            );
        }

        img
    }

    /// CPU utilization, RAM usage, and CPU + GPU socket power draw.
    pub fn render_system_load(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let mut pix = new_pixmap(w, h, app.background);

        let bar_bg = blend_rgb(app.background, [255, 255, 255], 0.12);
        let cpu_frac = (tel.cpu_pct.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
        let ram_frac = (tel.ram_pct.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);

        let cpu_col = temp_color(tel.cpu_pct, 60.0, 85.0, app);
        let ram_col = temp_color(tel.ram_pct, 75.0, 90.0, app);

        draw_pill_bar(&mut pix, 38.0 * s, 96.0 * s, 164.0 * s, 14.0 * s, cpu_frac, bar_bg, cpu_col);
        draw_pill_bar(&mut pix, 38.0 * s, 150.0 * s, 164.0 * s, 14.0 * s, ram_frac, bar_bg, ram_col);

        let mut img = pixmap_to_rgb(&pix);
        self.draw_text_centered(&mut img, "SYSTEM", cx, 36.0 * s, 20.0 * s, app.title_color);

        self.draw_text_centered(
            &mut img,
            &format!("CPU  {}", fmt_val(tel.cpu_pct, "%")),
            cx,
            78.0 * s,
            22.0 * s,
            cpu_col,
        );

        let ram_str = match (tel.ram_used_gb, tel.ram_total_gb) {
            (Some(u), Some(t)) => format!("RAM  {:.0}/{:.0}G", u, t),
            _ => format!("RAM  {}", fmt_val(tel.ram_pct, "%")),
        };
        self.draw_text_centered(&mut img, &ram_str, cx, 132.0 * s, 21.0 * s, ram_col);

        let power_line = format!(
            "CPU {}  GPU {}",
            fmt_val(tel.cpu_watts, "W"),
            fmt_val(tel.gpu.power_w, "W")
        );
        self.draw_text_centered(&mut img, &power_line, cx, 188.0 * s, 16.0 * s, app.fan_color);
        img
    }

    /// MPRIS Now Playing card with album art background & wrapped track info.
    pub fn render_now_playing(
        &self,
        app: &AppearanceConfig,
        media: Option<&NowPlayingInfo>,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;

        let mut img = if let Some(art_path) = media.and_then(|m| m.art_path.as_deref()) {
            load_darkened_art(Path::new(art_path), size, app.background)
                .unwrap_or_else(|| RgbImage::from_pixel(w, h, Rgb(app.background)))
        } else {
            let mut pix = new_pixmap(w, h, app.background);
            let ring_col = blend_rgb(app.background, app.fan_color, 0.35);
            draw_arc(&mut pix, cx, h as f32 / 2.0, 102.0 * s, 0.0, 359.5, 4.0 * s, ring_col, 1.0);
            pixmap_to_rgb(&pix)
        };

        let Some(info) = media else {
            self.draw_text_centered(&mut img, "NOW PLAYING", cx, 88.0 * s, 18.0 * s, app.title_color);
            self.draw_text_centered(&mut img, "Nothing Playing", cx, 128.0 * s, 20.0 * s, app.label_color);
            return img;
        };

        let player_label = info.player.to_uppercase();
        self.draw_text_fitted(
            &mut img,
            &player_label,
            cx,
            46.0 * s,
            15.0 * s,
            11.0 * s,
            app.fan_color,
        );

        let title_px = 21.0 * s;
        // Measure against the upper/lower title band chord with extra padding so lines never touch the inner ring
        let title_max_w = circle_safe_width(size, 84.0 * s, 26.0 * s);
        let title_lines = self.wrap_text_to_width(&info.title, title_px, title_max_w, 3);
        let line_step = 25.0 * s;
        let total_h = (title_lines.len().saturating_sub(1)) as f32 * line_step;
        let base_y = 114.0 * s - total_h / 2.0;
        for (i, line) in title_lines.iter().enumerate() {
            let ly = base_y + (i as f32) * line_step;
            self.draw_text_fitted(
                &mut img,
                line,
                cx,
                ly,
                title_px,
                14.0 * s,
                [245, 248, 255],
            );
        }

        if !info.artist.is_empty() {
            self.draw_text_fitted(
                &mut img,
                &info.artist,
                cx,
                176.0 * s,
                16.5 * s,
                12.0 * s,
                app.label_color,
            );
        }

        img
    }

    /// Minimal analog or digital watchface with coolant-colored bezel ring.
    pub fn render_clock(
        &self,
        app: &AppearanceConfig,
        tel: &SystemTelemetry,
        analog: bool,
        hour_24: bool,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let cy = h as f32 / 2.0;
        let now = Local::now();

        let ring_col = temp_color(tel.kraken.coolant_c, app.coolant_warm, app.coolant_hot, app);
        let mut pix = new_pixmap(w, h, app.background);
        draw_arc(&mut pix, cx, cy, 108.0 * s, 0.0, 359.5, 5.0 * s, ring_col, 0.85);

        if analog {
            for tick in 0..12 {
                let angle = (tick as f32 * 30.0 - 90.0).to_radians();
                let inner = if tick % 3 == 0 { 84.0 * s } else { 92.0 * s };
                let outer = 100.0 * s;
                let width = if tick % 3 == 0 { 3.5 * s } else { 2.0 * s };
                let col = if tick % 3 == 0 { [230, 236, 245] } else { app.title_color };
                draw_line(
                    &mut pix,
                    cx + angle.cos() * inner,
                    cy + angle.sin() * inner,
                    cx + angle.cos() * outer,
                    cy + angle.sin() * outer,
                    width,
                    col,
                );
            }

            let secs = now.second() as f32;
            let mins = now.minute() as f32 + secs / 60.0;
            let hrs = (now.hour() % 12) as f32 + mins / 60.0;

            let hr_ang = (hrs * 30.0 - 90.0).to_radians();
            let min_ang = (mins * 6.0 - 90.0).to_radians();
            let sec_ang = (secs * 6.0 - 90.0).to_radians();

            draw_line(
                &mut pix,
                cx,
                cy,
                cx + hr_ang.cos() * 52.0 * s,
                cy + hr_ang.sin() * 52.0 * s,
                6.0 * s,
                [240, 244, 250],
            );
            draw_line(
                &mut pix,
                cx,
                cy,
                cx + min_ang.cos() * 76.0 * s,
                cy + min_ang.sin() * 76.0 * s,
                4.0 * s,
                app.fan_color,
            );
            draw_line(
                &mut pix,
                cx,
                cy,
                cx + sec_ang.cos() * 82.0 * s,
                cy + sec_ang.sin() * 82.0 * s,
                1.8 * s,
                ring_col,
            );
            draw_circle(&mut pix, cx, cy, 5.5 * s, [245, 248, 255]);

            let mut img = pixmap_to_rgb(&pix);
            self.draw_text_centered(
                &mut img,
                &fmt_val(tel.kraken.coolant_c, "°"),
                cx,
                166.0 * s,
                17.0 * s,
                ring_col,
            );
            return img;
        }

        let mut img = pixmap_to_rgb(&pix);
        let time_str = if hour_24 {
            now.format("%H:%M").to_string()
        } else {
            now.format("%I:%M").to_string()
        };
        let date_str = now.format("%a %b %-d").to_string();

        self.draw_text_centered(&mut img, &date_str.to_uppercase(), cx, 70.0 * s, 17.0 * s, app.title_color);
        self.draw_text_centered(&mut img, &time_str, cx, 122.0 * s, 54.0 * s, [245, 248, 255]);
        if !hour_24 {
            self.draw_text_centered(
                &mut img,
                &now.format("%p").to_string(),
                cx,
                158.0 * s,
                16.0 * s,
                app.label_color,
            );
        }
        self.draw_text_centered(
            &mut img,
            &format!("LIQ {}", fmt_val(tel.kraken.coolant_c, "°")),
            cx,
            188.0 * s,
            18.0 * s,
            ring_col,
        );
        img
    }

    /// User-defined 1..=4 row custom metrics screen.
    pub fn render_custom_metrics(
        &self,
        app: &AppearanceConfig,
        title: &str,
        rows_cfg: &[CustomMetricRow],
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, _h) = size;
        let s = w as f32 / 240.0;
        let mut img = self.base_canvas(title, app, size);

        let rows: Vec<(&str, String, [u8; 3])> = rows_cfg
            .iter()
            .take(4)
            .map(|r| {
                let val = tel.resolve_metric(&r.source);
                let col = match (r.warm, r.hot) {
                    (Some(warm), Some(hot)) => temp_color(val, warm, hot, app),
                    _ => app.fan_color,
                };
                (r.label.as_str(), fmt_val(val, &r.suffix), col)
            })
            .collect();

        let (centers, label_sz, val_sz): (Vec<f32>, f32, f32) = match rows.len() {
            1 => (vec![130.0 * s], 26.0 * s, 44.0 * s),
            2 => (vec![106.0 * s, 158.0 * s], 24.0 * s, 38.0 * s),
            3 => (vec![94.0 * s, 138.0 * s, 182.0 * s], 22.0 * s, 36.0 * s),
            _ => (vec![82.0 * s, 118.0 * s, 154.0 * s, 190.0 * s], 18.0 * s, 28.0 * s),
        };

        self.draw_rows(&mut img, &rows, &centers, 12.0 * s, label_sz, val_sz, app.label_color);
        img
    }

    /// High-contrast thermal warning override screen.
    pub fn render_thermal_alert(
        &self,
        app: &AppearanceConfig,
        reason: &str,
        tel: &SystemTelemetry,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let cy = h as f32 / 2.0;
        let bg = [28, 8, 10];
        let mut pix = new_pixmap(w, h, bg);
        draw_arc(&mut pix, cx, cy, 106.0 * s, 0.0, 359.5, 10.0 * s, app.hot_color, 1.0);
        let mut img = pixmap_to_rgb(&pix);

        self.draw_text_fitted(&mut img, "THERMAL ALERT", cx, 56.0 * s, 18.0 * s, 13.0 * s, app.hot_color);
        self.draw_text_fitted(&mut img, reason, cx, 112.0 * s, 32.0 * s, 20.0 * s, [255, 240, 240]);
        self.draw_text_fitted(
            &mut img,
            &format!(
                "C {}  G {}  L {}",
                fmt_val(tel.cpu_temp, "°"),
                fmt_val(tel.gpu_temp, "°"),
                fmt_val(tel.kraken.coolant_c, "°")
            ),
            cx,
            168.0 * s,
            18.0 * s,
            13.0 * s,
            app.warm_color,
        );
        img
    }

    /// Transient notification overlay triggered by `kraken-lcd --notify`.
    pub fn render_notification(
        &self,
        app: &AppearanceConfig,
        notif: &NotificationPayload,
        size: (u32, u32),
    ) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let cy = h as f32 / 2.0;
        let mut pix = new_pixmap(w, h, app.background);
        draw_arc(&mut pix, cx, cy, 106.0 * s, 0.0, 359.5, 8.0 * s, notif.accent, 1.0);
        let mut img = pixmap_to_rgb(&pix);

        let title_px = 23.0 * s;
        let title_max_w = circle_safe_width(size, 90.0 * s, 18.0 * s);
        let title_lines = self.wrap_text_to_width(&notif.title, title_px, title_max_w, 2);
        let mut y = if notif.body.trim().is_empty() { 114.0 * s } else { 82.0 * s };
        for line in &title_lines {
            self.draw_text_fitted(&mut img, line, cx, y, title_px, 15.0 * s, notif.accent);
            y += 26.0 * s;
        }

        if !notif.body.trim().is_empty() {
            let body_px = 16.5 * s;
            let body_max_w = circle_safe_width(size, 146.0 * s, 18.0 * s);
            let body_lines = self.wrap_text_to_width(&notif.body, body_px, body_max_w, 3);
            y += 6.0 * s;
            for line in &body_lines {
                self.draw_text_fitted(&mut img, line, cx, y, body_px, 12.0 * s, [235, 240, 248]);
                y += 21.0 * s;
            }
        }
        img
    }

    fn base_canvas(&self, title: &str, app: &AppearanceConfig, size: (u32, u32)) -> RgbImage {
        let (w, h) = size;
        let s = w as f32 / 240.0;
        let cx = w as f32 / 2.0;
        let mut img = RgbImage::from_pixel(w, h, Rgb(app.background));
        self.draw_text_fitted(&mut img, title, cx, 42.0 * s, 22.0 * s, 13.0 * s, app.title_color);
        img
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rows(
        &self,
        img: &mut RgbImage,
        rows: &[(&str, String, [u8; 3])],
        centers: &[f32],
        gap: f32,
        label_px: f32,
        value_px: f32,
        label_color: [u8; 3],
    ) {
        let w = img.width() as f32;
        for ((label, value, value_color), &cy) in rows.iter().zip(centers.iter()) {
            let lw = self.measure_width(label, label_px);
            let vw = self.measure_width(value, value_px);
            let x0 = (w - (lw + gap + vw)) / 2.0;
            self.draw_text_left_middle(img, label, x0, cy, label_px, label_color);
            self.draw_text_left_middle(img, value, x0 + lw + gap, cy, value_px, *value_color);
        }
    }

    fn measure_width(&self, text: &str, px: f32) -> f32 {
        let scaled = self.font.as_scaled(PxScale::from(px));
        let mut width = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            if let Some(p) = prev {
                width += scaled.kern(p, id);
            }
            width += scaled.h_advance(id);
            prev = Some(id);
        }
        width
    }

    fn draw_text_centered(
        &self,
        img: &mut RgbImage,
        text: &str,
        cx: f32,
        cy: f32,
        px: f32,
        color: [u8; 3],
    ) {
        let w = self.measure_width(text, px);
        self.draw_text_left_middle(img, text, cx - w / 2.0, cy, px, color);
    }

    /// Draw centered text guaranteed to fit within the circular bezel chord at `cy`.
    /// Smoothly scales font down from `max_px` to `min_px`, and ellipsizes if still too wide.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_fitted(
        &self,
        img: &mut RgbImage,
        text: &str,
        cx: f32,
        cy: f32,
        max_px: f32,
        min_px: f32,
        color: [u8; 3],
    ) {
        let size = img.dimensions();
        let margin = (size.0 as f32 / 240.0) * 14.0;
        let max_w = circle_safe_width(size, cy, margin);
        let natural_w = self.measure_width(text, max_px);
        if natural_w <= max_w {
            self.draw_text_centered(img, text, cx, cy, max_px, color);
            return;
        }
        let scaled_px = (max_px * (max_w / natural_w.max(1.0))).clamp(min_px, max_px);
        let fitted = if self.measure_width(text, scaled_px) <= max_w {
            text.to_string()
        } else {
            self.truncate_to_width(text, scaled_px, max_w)
        };
        self.draw_text_centered(img, &fitted, cx, cy, scaled_px, color);
    }

    fn wrap_text_to_width(
        &self,
        text: &str,
        px: f32,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut overflowed = false;

        for word in text.split_whitespace() {
            let candidate = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if self.measure_width(&candidate, px) <= max_width {
                cur = candidate;
            } else if cur.is_empty() {
                lines.push(self.truncate_to_width(word, px, max_width));
                if lines.len() >= max_lines {
                    overflowed = true;
                    break;
                }
            } else {
                lines.push(cur);
                if lines.len() >= max_lines {
                    overflowed = true;
                    cur = String::new();
                    break;
                }
                cur = word.to_string();
            }
        }
        if !cur.is_empty() && lines.len() < max_lines {
            lines.push(self.truncate_to_width(&cur, px, max_width));
        }
        if overflowed {
            if let Some(last) = lines.last_mut() {
                if !last.ends_with('…') {
                    let with_ell = format!("{last}…");
                    *last = if self.measure_width(&with_ell, px) <= max_width {
                        with_ell
                    } else {
                        self.truncate_to_width(last, px, max_width)
                    };
                }
            }
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    fn truncate_to_width(&self, text: &str, px: f32, max_width: f32) -> String {
        if self.measure_width(text, px) <= max_width {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut end = chars.len();
        while end > 1 {
            end -= 1;
            let mut cand: String = chars[..end].iter().collect();
            cand = cand.trim_end().to_string();
            cand.push('…');
            if self.measure_width(&cand, px) <= max_width {
                return cand;
            }
        }
        "…".to_string()
    }

    fn draw_text_left_middle(
        &self,
        img: &mut RgbImage,
        text: &str,
        x0: f32,
        cy: f32,
        px: f32,
        color: [u8; 3],
    ) {
        let scaled = self.font.as_scaled(PxScale::from(px));
        let mut min_y = f32::MAX;
        let mut max_y = f32::MIN;
        let mut cursor_x = x0;
        let mut prev = None;
        let mut glyphs = Vec::new();

        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            if let Some(p) = prev {
                cursor_x += scaled.kern(p, id);
            }
            let glyph = id.with_scale_and_position(PxScale::from(px), point(cursor_x, 0.0));
            if let Some(outlined) = self.font.outline_glyph(glyph) {
                let bb = outlined.px_bounds();
                min_y = min_y.min(bb.min.y);
                max_y = max_y.max(bb.max.y);
                glyphs.push(outlined);
            }
            cursor_x += scaled.h_advance(id);
            prev = Some(id);
        }

        if glyphs.is_empty() {
            return;
        }

        let glyph_mid_y = (min_y + max_y) / 2.0;
        let y_shift = cy - glyph_mid_y;
        let img_w = img.width() as i32;
        let img_h = img.height() as i32;

        for outlined in glyphs {
            let bb = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px_x = (bb.min.x + gx as f32).round() as i32;
                let px_y = (bb.min.y + gy as f32 + y_shift).round() as i32;
                if px_x < 0 || px_y < 0 || px_x >= img_w || px_y >= img_h {
                    return;
                }
                let alpha = cov.clamp(0.0, 1.0);
                if alpha <= 0.001 {
                    return;
                }
                let dst = img.get_pixel_mut(px_x as u32, px_y as u32);
                let inv = 1.0 - alpha;
                dst[0] = (color[0] as f32 * alpha + dst[0] as f32 * inv).round() as u8;
                dst[1] = (color[1] as f32 * alpha + dst[1] as f32 * inv).round() as u8;
                dst[2] = (color[2] as f32 * alpha + dst[2] as f32 * inv).round() as u8;
            });
        }
    }
}

/// Apply circular bezel mask with a subtle dark metallic Kraken ring for README screenshots.
pub fn render_bezel_frame(rgb: &RgbImage) -> RgbaImage {
    let (w, h) = rgb.dimensions();
    let pad = 12u32;
    let out_w = w + pad * 2;
    let out_h = h + pad * 2;
    let cx = out_w as f32 / 2.0;
    let cy = out_h as f32 / 2.0;
    let inner_r = (w.min(h) as f32 / 2.0) - 1.5;
    let outer_r = inner_r + pad as f32 - 1.0;

    let mut out = RgbaImage::new(out_w, out_h);
    for y in 0..out_h {
        for x in 0..out_w {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= inner_r - 1.0 {
                let px = rgb.get_pixel(x - pad, y - pad);
                out.put_pixel(x, y, image::Rgba([px[0], px[1], px[2], 255]));
            } else if dist <= inner_r + 1.0 {
                let t = ((dist - (inner_r - 1.0)) / 2.0).clamp(0.0, 1.0);
                let sx = (x.saturating_sub(pad)).min(w - 1);
                let sy = (y.saturating_sub(pad)).min(h - 1);
                let px = rgb.get_pixel(sx, sy);
                let ring = [42u8, 48, 58];
                let mix = |a: u8, b: u8| (a as f32 * (1.0 - t) + b as f32 * t).round() as u8;
                out.put_pixel(
                    x,
                    y,
                    image::Rgba([mix(px[0], ring[0]), mix(px[1], ring[1]), mix(px[2], ring[2]), 255]),
                );
            } else if dist <= outer_r {
                let rim_t = ((dist - inner_r) / (outer_r - inner_r)).clamp(0.0, 1.0);
                let shade = if rim_t > 0.72 && rim_t < 0.92 {
                    [74u8, 84, 102]
                } else {
                    [28u8, 32, 40]
                };
                let alpha = if dist >= outer_r - 1.5 {
                    (((outer_r - dist) / 1.5).clamp(0.0, 1.0) * 255.0) as u8
                } else {
                    255
                };
                out.put_pixel(x, y, image::Rgba([shade[0], shade[1], shade[2], alpha]));
            }
        }
    }
    out
}

/// Apply circular bezel mask to an RGB image (returning RGBA with transparent corners)
/// for realistic round LCD preview in the settings UI (always upright for readability).
pub fn apply_circular_mask(rgb: &RgbImage) -> RgbaImage {
    let (w, h) = rgb.dimensions();
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let radius = (w.min(h) as f32 / 2.0) - 1.5;

    let mut out = RgbaImage::new(w, h);
    for (x, y, px) in rgb.enumerate_pixels() {
        let dx = x as f32 + 0.5 - cx;
        let dy = y as f32 + 0.5 - cy;
        let dist = (dx * dx + dy * dy).sqrt();
        let alpha = if dist <= radius - 1.0 {
            255u8
        } else if dist >= radius + 1.0 {
            0u8
        } else {
            ((radius + 1.0 - dist) / 2.0 * 255.0).clamp(0.0, 255.0) as u8
        };
        out.put_pixel(x, y, image::Rgba([px[0], px[1], px[2], alpha]));
    }
    out
}

fn load_font_with_fallback(preferred: &str) -> Result<(FontArc, String)> {
    let mut candidates: Vec<&str> = Vec::new();
    if !preferred.is_empty() {
        candidates.push(preferred);
    }
    candidates.extend_from_slice(FONT_CANDIDATES);

    for path in candidates {
        if let Ok(bytes) = fs::read(path) {
            if let Ok(font) = FontArc::try_from_vec(bytes) {
                return Ok((font, path.to_string()));
            }
        }
    }
    anyhow::bail!("no usable TrueType font found (checked {preferred} and system defaults)")
}

fn temp_color(celsius: Option<f32>, warm: f32, hot: f32, app: &AppearanceConfig) -> [u8; 3] {
    match celsius {
        None => app.label_color,
        Some(v) if v >= hot => app.hot_color,
        Some(v) if v >= warm => app.warm_color,
        Some(_) => app.ok_color,
    }
}

fn fmt_val(value: Option<f32>, suffix: &str) -> String {
    match value {
        None => "--".to_string(),
        Some(v) => format!("{}{}", v.round() as i32, suffix),
    }
}

fn blend_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 * (1.0 - t) + b[0] as f32 * t).round() as u8,
        (a[1] as f32 * (1.0 - t) + b[1] as f32 * t).round() as u8,
        (a[2] as f32 * (1.0 - t) + b[2] as f32 * t).round() as u8,
    ]
}

fn new_pixmap(w: u32, h: u32, bg: [u8; 3]) -> Pixmap {
    let mut pix = Pixmap::new(w.max(1), h.max(1)).expect("valid pixmap dimensions");
    pix.fill(Color::from_rgba8(bg[0], bg[1], bg[2], 255));
    pix
}

fn pixmap_to_rgb(pix: &Pixmap) -> RgbImage {
    let w = pix.width();
    let h = pix.height();
    let mut img = RgbImage::new(w, h);
    let data = pix.data();
    for (i, px) in img.pixels_mut().enumerate() {
        let base = i * 4;
        px.0 = [data[base], data[base + 1], data[base + 2]];
    }
    img
}

fn draw_arc(
    pix: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    start_deg: f32,
    sweep_deg: f32,
    width: f32,
    rgb: [u8; 3],
    alpha: f32,
) {
    let steps = (sweep_deg.abs() / 3.0).ceil().max(8.0) as usize;
    let mut pb = PathBuilder::new();
    for i in 0..=steps {
        let frac = i as f32 / steps as f32;
        let rad = (start_deg + sweep_deg * frac) * PI / 180.0;
        let x = cx + rad.cos() * radius;
        let y = cy + rad.sin() * radius;
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(
        rgb[0],
        rgb[1],
        rgb[2],
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    ));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn draw_line(
    pix: &mut Pixmap,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    rgb: [u8; 3],
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    pb.line_to(x1, y1);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 255));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        ..Default::default()
    };
    pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn draw_circle(pix: &mut Pixmap, cx: f32, cy: f32, r: f32, rgb: [u8; 3]) {
    let Some(path) = PathBuilder::from_circle(cx, cy, r) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 255));
    paint.anti_alias = true;
    pix.fill_path(&path, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
}

fn draw_polyline_filled(
    pix: &mut Pixmap,
    pts: &[(f32, f32)],
    baseline_y: f32,
    width: f32,
    rgb: [u8; 3],
    fill_alpha: f32,
) {
    if pts.len() < 2 {
        return;
    }
    // Translucent area under curve
    let mut area = PathBuilder::new();
    area.move_to(pts[0].0, baseline_y);
    for &(x, y) in pts {
        area.line_to(x, y);
    }
    area.line_to(pts[pts.len() - 1].0, baseline_y);
    area.close();
    if let Some(area_path) = area.finish() {
        let mut fill = Paint::default();
        fill.set_color(Color::from_rgba8(
            rgb[0],
            rgb[1],
            rgb[2],
            (fill_alpha.clamp(0.0, 1.0) * 255.0) as u8,
        ));
        fill.anti_alias = true;
        pix.fill_path(
            &area_path,
            &fill,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // Crisp stroke
    let mut pb = PathBuilder::new();
    for (i, &(x, y)) in pts.iter().enumerate() {
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 255));
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_bar(
    pix: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    frac: f32,
    bg: [u8; 3],
    fg: [u8; 3],
) {
    let draw_rect = |pix: &mut Pixmap, rw: f32, col: [u8; 3]| {
        if rw <= 0.5 {
            return;
        }
        let Some(rect) = Rect::from_xywh(x, y, rw, h) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(col[0], col[1], col[2], 255));
        paint.anti_alias = true;
        pix.fill_path(&path, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
    };
    draw_rect(pix, w, bg);
    draw_rect(pix, w * frac.clamp(0.0, 1.0), fg);
}

fn load_darkened_art(path: &Path, size: (u32, u32), bg: [u8; 3]) -> Option<RgbImage> {
    let img = image::open(path).ok()?.to_rgb8();
    let (sw, sh) = img.dimensions();
    let side = sw.min(sh);
    let x0 = (sw - side) / 2;
    let y0 = (sh - side) / 2;
    let cropped = imageops::crop_imm(&img, x0, y0, side, side).to_image();
    let mut resized = imageops::resize(&cropped, size.0, size.1, imageops::FilterType::Triangle);
    // Darken by 62% so white text stays highly legible on the round LCD
    for px in resized.pixels_mut() {
        px.0 = blend_rgb(px.0, bg, 0.62);
    }
    Some(resized)
}

/// Safe horizontal chord width at vertical position `cy` inside a circular display.
fn circle_safe_width(size: (u32, u32), cy: f32, margin: f32) -> f32 {
    let r = (size.0.min(size.1) as f32 / 2.0) - margin;
    let center_y = size.1 as f32 / 2.0;
    let dy = (cy - center_y).abs();
    if dy >= r {
        return 24.0;
    }
    (2.0 * (r * r - dy * dy).sqrt()).max(24.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_new_screens_at_320x320() {
        let app = AppearanceConfig::default();
        let Ok(r) = Renderer::new(&app.font_path) else {
            return;
        };
        let mut tel = SystemTelemetry::default();
        tel.cpu_temp = Some(68.0);
        tel.gpu_temp = Some(44.0);
        tel.kraken.coolant_c = Some(37.5);
        tel.cpu_pct = Some(32.0);
        tel.cpu_watts = Some(55.0);
        tel.gpu.power_w = Some(42.0);
        tel.gpu.power_cap_w = Some(330.0);

        let hist = vec![
            HistoryPoint { cpu_c: Some(60.0), gpu_c: Some(40.0), coolant_c: Some(36.0), ..Default::default() },
            HistoryPoint { cpu_c: Some(68.0), gpu_c: Some(44.0), coolant_c: Some(37.5), ..Default::default() },
        ];

        assert_eq!(r.render_radial_gauges(&app, &tel, (320, 320)).dimensions(), (320, 320));
        assert_eq!(r.render_sparkline(&app, &tel, &hist, (320, 320)).dimensions(), (320, 320));
        assert_eq!(r.render_gpu_details(&app, &tel, (320, 320)).dimensions(), (320, 320));
        assert_eq!(r.render_system_load(&app, &tel, (320, 320)).dimensions(), (320, 320));
        assert_eq!(r.render_clock(&app, &tel, true, true, (320, 320)).dimensions(), (320, 320));
        assert_eq!(r.render_clock(&app, &tel, false, false, (320, 320)).dimensions(), (320, 320));
    }
}
