use anyhow::{Context, Result, anyhow, bail};
use hidapi::{HidApi, HidDevice};
use image::RgbImage;
use image::imageops;
use rusb::{Context as UsbContext, DeviceHandle, UsbContext as _};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tracing::{debug, info, warn};

const VID_NZXT: u16 = 0x1E71;
const REPORT_LEN: usize = 64;
const HID_TIMEOUT_MS: i32 = 5000;
const USB_TIMEOUT: Duration = Duration::from_millis(5000);
const MAX_READ_ATTEMPTS: usize = 24;
const BULK_ENDPOINT_OUT: u8 = 0x02;
const LCD_TOTAL_MEMORY_KB: u16 = 24320;
const CRITICAL_TEMP_C: u8 = 59;

/// Buckets 0 and 1 ping-pong for live static frames; buckets 2..=15 pin GIFs on-device.
const FIRST_PINNED_BUCKET: u8 = 2;
const MAX_BUCKETS: u8 = 16;

const BULK_MAGIC: [u8; 12] = [
    0x12, 0xFA, 0x01, 0xE8, 0xAB, 0xCD, 0xEF, 0x98, 0x76, 0x54, 0x32, 0x10,
];

#[derive(Debug, Clone, Copy)]
pub struct KrakenModel {
    pub pid: u16,
    pub name: &'static str,
    pub resolution: (u32, u32),
    pub bulk_chunk_size: usize,
}

const SUPPORTED_MODELS: &[KrakenModel] = &[
    KrakenModel {
        pid: 0x3008,
        name: "NZXT Kraken Z (Z53/Z63/Z73)",
        resolution: (320, 320),
        bulk_chunk_size: 512,
    },
    KrakenModel {
        pid: 0x300E,
        name: "NZXT Kraken 2023",
        resolution: (240, 240),
        bulk_chunk_size: 2 * 1024 * 1024,
    },
    KrakenModel {
        pid: 0x3012,
        name: "NZXT Kraken 2024 Elite RGB",
        resolution: (640, 640),
        bulk_chunk_size: 2 * 1024 * 1024,
    },
    KrakenModel {
        pid: 0x3014,
        name: "NZXT Kraken 2024 Plus",
        resolution: (240, 240),
        bulk_chunk_size: 2 * 1024 * 1024,
    },
];

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct KrakenStatus {
    pub coolant_c: Option<f32>,
    pub pump_rpm: Option<u16>,
    pub pump_duty: Option<f32>,
    pub fan_rpm: Option<u16>,
    pub fan_duty: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
pub struct LcdInfo {
    pub brightness: u8,
    pub orientation_code: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedChannel {
    Pump,
    Fan,
}

pub struct KrakenDevice {
    model: KrakenModel,
    serial: Option<String>,
    hid: HidDevice,
    hwmon_dir: Option<PathBuf>,
    brightness: u8,
    orientation_code: u8,
    /// Map of GIF content key hash -> onboard Kraken bucket index (2..=15)
    pinned_gifs: HashMap<u64, u8>,
    active_bucket: Option<u8>,
    next_static_bucket: u8,
}

impl KrakenDevice {
    pub fn open() -> Result<Self> {
        let api = HidApi::new().context("initializing hidapi")?;
        let mut found = None;

        for info in api.device_list() {
            if info.vendor_id() != VID_NZXT {
                continue;
            }
            if let Some(model) = SUPPORTED_MODELS.iter().find(|m| m.pid == info.product_id()) {
                found = Some((
                    *model,
                    info.path().to_owned(),
                    info.serial_number().map(str::to_owned),
                ));
                break;
            }
        }

        let (model, path, serial) = found.ok_or_else(|| {
            anyhow!("no supported NZXT Kraken Z device found (expected VID 1e71)")
        })?;

        let hid = api.open_path(&path).with_context(|| {
            format!(
                "opening HID device {:?} (check udev uaccess permissions for 1e71:{:04x})",
                path, model.pid
            )
        })?;

        let hwmon_dir = find_kraken_hwmon();
        let mut dev = Self {
            model,
            serial,
            hid,
            hwmon_dir,
            brightness: 60,
            orientation_code: 0,
            pinned_gifs: HashMap::new(),
            active_bucket: None,
            next_static_bucket: 0,
        };

        if let Ok(info) = dev.query_lcd_info() {
            dev.brightness = info.brightness;
            dev.orientation_code = info.orientation_code;
            debug!(
                "Connected to {} (brightness={}%, orientation={}°)",
                dev.model.name,
                dev.brightness,
                u16::from(dev.orientation_code) * 90
            );
        }

        Ok(dev)
    }

    pub fn model(&self) -> KrakenModel {
        self.model
    }

    pub fn resolution(&self) -> (u32, u32) {
        self.model.resolution
    }

    pub fn clear_pinned_gif_cache(&mut self) {
        self.pinned_gifs.clear();
    }

    pub fn query_lcd_info(&mut self) -> Result<LcdInfo> {
        self.clear_enqueued_reports();
        self.hid_write(&[0x30, 0x01])?;
        let msg = self.hid_read_prefix([0x31, 0x01])?;
        let info = LcdInfo {
            brightness: msg[0x18],
            orientation_code: msg[0x1A],
        };
        self.brightness = info.brightness;
        self.orientation_code = info.orientation_code;
        Ok(info)
    }

    pub fn set_brightness_and_orientation(
        &mut self,
        brightness: u8,
        orientation_deg: u16,
    ) -> Result<()> {
        let brightness = brightness.min(100);
        let orientation_code = match orientation_deg {
            90 => 1,
            180 => 2,
            270 => 3,
            _ => 0,
        };
        if orientation_code != self.orientation_code {
            self.pinned_gifs.clear();
        }
        self.hid_write(&[
            0x30,
            0x02,
            0x01,
            brightness,
            0x00,
            0x00,
            0x01,
            orientation_code,
        ])?;
        self.brightness = brightness;
        self.orientation_code = orientation_code;
        Ok(())
    }

    /// Write a 40-point coolant-temperature speed curve (20°C..=59°C) directly over HID.
    /// Caller MUST check `CoolingConfig::enabled` and external controller override guard!
    pub fn set_speed_curve(&mut self, channel: SpeedChannel, points: &[(u8, u8)]) -> Result<()> {
        let (cid, min_duty) = match channel {
            SpeedChannel::Pump => ([0x01u8, 0x00, 0x00], 20u8),
            SpeedChannel::Fan => ([0x02u8, 0x00, 0x00], 0u8),
        };
        let interp = interpolate_curve_20_to_59(points, min_duty, 100);
        let mut packet = Vec::with_capacity(4 + interp.len());
        packet.push(0x72);
        packet.extend_from_slice(&cid);
        packet.extend_from_slice(&interp);
        self.hid_write(&packet)?;
        Ok(())
    }

    pub fn read_status(&mut self) -> Result<KrakenStatus> {
        if let Some(status) = self.hwmon_dir.as_ref().and_then(read_status_from_hwmon) {
            return Ok(status);
        }
        if self.hwmon_dir.is_none() {
            self.hwmon_dir = find_kraken_hwmon();
            if let Some(status) = self.hwmon_dir.as_ref().and_then(read_status_from_hwmon) {
                return Ok(status);
            }
        }
        self.read_status_direct_hid()
    }

    fn read_status_direct_hid(&mut self) -> Result<KrakenStatus> {
        self.clear_enqueued_reports();
        self.hid_write(&[0x74, 0x01])?;
        let msg = self.hid_read_prefix([0x75, 0x01])?;
        let coolant_c = if msg[15] == 0xFF && msg[16] == 0xFF {
            None
        } else {
            Some(msg[15] as f32 + (msg[16] as f32) / 10.0)
        };
        Ok(KrakenStatus {
            coolant_c,
            pump_rpm: Some(u16::from_le_bytes([msg[17], msg[18]])),
            pump_duty: Some(msg[19] as f32),
            fan_rpm: Some(u16::from_le_bytes([msg[23], msg[24]])),
            fan_duty: Some(msg[25] as f32),
        })
    }

    /// Upload and display a static RGB image using ping-pong buckets 0/1 so pinned GIFs
    /// in buckets 2..=15 remain untouched on-device.
    pub fn show_static_image(&mut self, img: &RgbImage, orientation_deg: u16) -> Result<()> {
        let prepared = prepare_static_bytes(img, self.model.resolution, orientation_deg);
        let len_bytes = (prepared.len() as u32).to_le_bytes();
        let bulk_info = [
            0x02,
            0x00,
            0x00,
            0x00,
            len_bytes[0],
            len_bytes[1],
            len_bytes[2],
            len_bytes[3],
        ];
        // Choose a static bucket (0 or 1) that is NOT currently displayed
        let target = if self.active_bucket == Some(self.next_static_bucket) {
            1 - self.next_static_bucket
        } else {
            self.next_static_bucket
        };
        let used = self.upload_to_bucket(target, &prepared, bulk_info)?;
        self.next_static_bucket = 1 - (used & 1);
        Ok(())
    }

    /// Display an animated GIF using on-device bucket pinning:
    /// - If `gif_hash` is already pinned in a bucket, switches instantly with one 64-byte HID command!
    /// - Otherwise uploads to a pinned bucket (`2..=15`) and remembers it for future cycles.
    pub fn show_pinned_gif(&mut self, gif_hash: u64, gif_bytes: &[u8]) -> Result<()> {
        if let Some(&bucket) = self.pinned_gifs.get(&gif_hash) {
            if self.active_bucket == Some(bucket) {
                return Ok(());
            }
            self.clear_enqueued_reports();
            if self.switch_bucket(bucket, 0x04)? {
                self.active_bucket = Some(bucket);
                debug!("Instant-switched to pinned GIF bucket {bucket} (0 bytes uploaded)");
                return Ok(());
            }
            warn!("Pinned GIF bucket {bucket} switch failed; re-uploading");
            self.pinned_gifs.remove(&gif_hash);
        }

        if gif_bytes.len() / 1000 >= usize::from(LCD_TOTAL_MEMORY_KB) {
            bail!(
                "prepared GIF is {:.2} MB, exceeding the 24 MB Kraken Z memory limit",
                gif_bytes.len() as f64 / 1_000_000.0
            );
        }

        let len_bytes = (gif_bytes.len() as u32).to_le_bytes();
        let bulk_info = [
            0x01,
            0x00,
            0x00,
            0x00,
            len_bytes[0],
            len_bytes[1],
            len_bytes[2],
            len_bytes[3],
        ];

        // Pick a free pinned bucket in 2..=15 (not active, not already pinning another GIF)
        let preferred = (FIRST_PINNED_BUCKET..MAX_BUCKETS)
            .find(|b| {
                self.active_bucket != Some(*b) && !self.pinned_gifs.values().any(|&used| used == *b)
            })
            .unwrap_or_else(|| {
                // Evict a non-active pinned bucket
                let victim = (FIRST_PINNED_BUCKET..MAX_BUCKETS)
                    .find(|b| self.active_bucket != Some(*b))
                    .unwrap_or(FIRST_PINNED_BUCKET);
                self.pinned_gifs.retain(|_, v| *v != victim);
                victim
            });

        let actual_bucket = self.upload_to_bucket(preferred, gif_bytes, bulk_info)?;
        // If memory reset occurred and landed in bucket 0/1, don't pin over static ping-pong slots;
        // otherwise pin it so future cycles are instant!
        if actual_bucket >= FIRST_PINNED_BUCKET {
            self.pinned_gifs.insert(gif_hash, actual_bucket);
            info!(
                "Pinned GIF ({:.1} KB) in Kraken bucket {actual_bucket} for instant switching",
                gif_bytes.len() as f64 / 1024.0
            );
        }
        Ok(())
    }

    fn upload_to_bucket(
        &mut self,
        preferred_bucket: u8,
        data: &[u8],
        bulk_info: [u8; 8],
    ) -> Result<u8> {
        let bulk = BulkTransferHandle::open(VID_NZXT, self.model.pid, self.serial.as_deref())?;

        self.clear_enqueued_reports();
        self.hid_write(&[0x36, 0x03])?;
        let _ = self.hid_read_prefix([0x37, 0x03])?;

        let buckets = self.query_buckets()?;
        let occupied = !buckets[usize::from(preferred_bucket)][15..]
            .iter()
            .all(|&b| b == 0);
        let mut bucket_index = self.prepare_bucket(preferred_bucket, occupied)?;

        let mut header = [0u8; 20];
        header[..12].copy_from_slice(&BULK_MAGIC);
        header[12..20].copy_from_slice(&bulk_info);

        let data_size_kb = ((header.len() + data.len()).div_ceil(1024)) as u16;
        let mem_start = match get_bucket_memory_offset(&buckets, bucket_index, data_size_kb) {
            Some(offset) => offset,
            None => {
                info!("Kraken LCD memory full; clearing all buckets and resetting pins");
                self.delete_all_buckets()?;
                self.pinned_gifs.clear();
                bucket_index = preferred_bucket;
                [0x00, 0x00]
            }
        };

        if !self.setup_bucket(
            bucket_index,
            bucket_index + 1,
            mem_start,
            data_size_kb.to_le_bytes(),
        )? {
            warn!("Kraken setup_bucket returned failure for bucket {bucket_index}");
        }

        // Start bulk transfer
        self.hid_write(&[0x36, 0x01, bucket_index])?;
        let _ = self.hid_read_prefix([0x37, 0x01])?;

        bulk.write_all(&header)?;
        for chunk in data.chunks(self.model.bulk_chunk_size) {
            bulk.write_all(chunk)?;
        }

        // End bulk transfer
        self.hid_write(&[0x36, 0x02])?;

        // Switch active bucket to newly uploaded image/GIF
        if !self.switch_bucket(bucket_index, 0x04)? {
            warn!("Kraken switch_bucket returned failure for bucket {bucket_index}");
        } else {
            self.active_bucket = Some(bucket_index);
        }

        Ok(bucket_index)
    }

    fn query_buckets(&mut self) -> Result<[[u8; REPORT_LEN]; 16]> {
        let mut buckets = [[0u8; REPORT_LEN]; 16];
        for (idx, slot) in buckets.iter_mut().enumerate() {
            self.hid_write(&[0x30, 0x04, idx as u8])?;
            *slot = self.hid_read_prefix([0x31, 0x04])?;
        }
        Ok(buckets)
    }

    fn prepare_bucket(&mut self, mut bucket_index: u8, mut bucket_filled: bool) -> Result<u8> {
        let mut attempts = 0u8;
        loop {
            if attempts >= MAX_BUCKETS {
                bail!("all 16 Kraken LCD buckets rejected delete");
            }
            let deleted = self.delete_bucket(bucket_index)?;
            if !deleted {
                bucket_index = (bucket_index + 1) % MAX_BUCKETS;
                bucket_filled = true;
                attempts += 1;
            } else if bucket_filled {
                bucket_filled = false;
            } else {
                return Ok(bucket_index);
            }
        }
    }

    fn delete_bucket(&mut self, bucket_index: u8) -> Result<bool> {
        self.hid_write(&[0x32, 0x02, bucket_index])?;
        let msg = self.hid_read_prefix([0x33, 0x02])?;
        Ok(msg[14] == 0x01)
    }

    fn delete_all_buckets(&mut self) -> Result<()> {
        let _ = self.switch_bucket(0, 0x02)?;
        self.active_bucket = None;
        for idx in 0..MAX_BUCKETS {
            let _ = self.delete_bucket(idx)?;
        }
        Ok(())
    }

    fn switch_bucket(&mut self, bucket_index: u8, mode: u8) -> Result<bool> {
        self.hid_write(&[0x38, 0x01, mode, bucket_index])?;
        let msg = self.hid_read_prefix([0x39, 0x01])?;
        Ok(msg[14] == 0x01)
    }

    fn setup_bucket(
        &mut self,
        start_bucket: u8,
        end_bucket: u8,
        mem_start: [u8; 2],
        mem_size: [u8; 2],
    ) -> Result<bool> {
        self.hid_write(&[
            0x32,
            0x01,
            start_bucket,
            end_bucket,
            mem_start[0],
            mem_start[1],
            mem_size[0],
            mem_size[1],
            0x01,
        ])?;
        let msg = self.hid_read_prefix([0x33, 0x01])?;
        Ok(msg[14] == 0x01)
    }

    fn clear_enqueued_reports(&self) {
        let mut discard = [0u8; REPORT_LEN];
        for _ in 0..64 {
            match self.hid.read_timeout(&mut discard, 0) {
                Ok(n) if n > 0 => continue,
                _ => break,
            }
        }
    }

    fn hid_write(&self, data: &[u8]) -> Result<()> {
        if data.len() > REPORT_LEN {
            bail!("HID report too long: {} > {REPORT_LEN}", data.len());
        }
        let mut buf = [0u8; REPORT_LEN];
        buf[..data.len()].copy_from_slice(data);
        self.hid
            .write(&buf)
            .with_context(|| format!("HID write failed (report 0x{:02x})", data[0]))?;
        Ok(())
    }

    fn hid_read(&self) -> Result<[u8; REPORT_LEN]> {
        let mut buf = [0u8; REPORT_LEN];
        let n = self
            .hid
            .read_timeout(&mut buf, HID_TIMEOUT_MS)
            .context("HID read failed")?;
        if n == 0 {
            bail!("HID read timed out after {HID_TIMEOUT_MS}ms");
        }
        Ok(buf)
    }

    fn hid_read_prefix(&self, expected: [u8; 2]) -> Result<[u8; REPORT_LEN]> {
        for _ in 0..MAX_READ_ATTEMPTS {
            let msg = self.hid_read()?;
            if msg[0] == expected[0] && msg[1] == expected[1] {
                return Ok(msg);
            }
        }
        bail!(
            "timed out waiting for HID response {:02x} {:02x} after {MAX_READ_ATTEMPTS} reports",
            expected[0],
            expected[1]
        );
    }
}

struct BulkTransferHandle {
    handle: DeviceHandle<UsbContext>,
    detached_kernel_driver: bool,
}

impl BulkTransferHandle {
    fn open(vid: u16, pid: u16, serial: Option<&str>) -> Result<Self> {
        let ctx = UsbContext::new().context("initializing libusb context")?;
        let devices = ctx.devices().context("listing USB devices")?;
        let mut fallback = None;

        for device in devices.iter() {
            let Ok(desc) = device.device_descriptor() else {
                continue;
            };
            if desc.vendor_id() != vid || desc.product_id() != pid {
                continue;
            }
            let Ok(handle) = device.open() else {
                continue;
            };
            if let Some(want_serial) = serial {
                let dev_serial = handle
                    .read_languages(USB_TIMEOUT)
                    .ok()
                    .and_then(|langs| langs.first().copied())
                    .and_then(|lang| {
                        handle
                            .read_serial_number_string(lang, &desc, USB_TIMEOUT)
                            .ok()
                    });
                if dev_serial.as_deref() == Some(want_serial) {
                    return Self::claim(handle);
                }
                if fallback.is_none() {
                    fallback = Some(handle);
                }
            } else {
                return Self::claim(handle);
            }
        }

        if let Some(handle) = fallback {
            return Self::claim(handle);
        }

        bail!("could not open Kraken USB bulk device ({vid:04x}:{pid:04x})");
    }

    fn claim(handle: DeviceHandle<UsbContext>) -> Result<Self> {
        let mut detached = false;
        if handle.kernel_driver_active(0).unwrap_or(false) {
            handle
                .detach_kernel_driver(0)
                .context("detaching kernel driver from USB interface 0")?;
            detached = true;
        }
        handle
            .claim_interface(0)
            .context("claiming Kraken USB bulk interface 0")?;
        Ok(Self {
            handle,
            detached_kernel_driver: detached,
        })
    }

    fn write_all(&self, data: &[u8]) -> Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            let written = self
                .handle
                .write_bulk(BULK_ENDPOINT_OUT, &data[offset..], USB_TIMEOUT)
                .context("USB bulk write to Kraken LCD failed")?;
            if written == 0 {
                bail!("USB bulk write transferred 0 bytes");
            }
            offset += written;
        }
        Ok(())
    }
}

impl Drop for BulkTransferHandle {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(0);
        if self.detached_kernel_driver {
            let _ = self.handle.attach_kernel_driver(0);
        }
    }
}

/// Linearly interpolate user `(temp_c, duty_pct)` points into the 40-byte
/// 20°C..=59°C table expected by Kraken Z firmware.
pub fn interpolate_curve_20_to_59(points: &[(u8, u8)], min_duty: u8, max_duty: u8) -> [u8; 40] {
    let mut sorted: Vec<(u8, u8)> = points.to_vec();
    sorted.sort_by_key(|(t, _)| *t);
    if sorted.is_empty() {
        sorted.push((20, min_duty.max(50)));
    }
    // Safety floor: 100% at critical temp (59°C)
    if sorted.last().map(|(t, _)| *t).unwrap_or(0) < CRITICAL_TEMP_C {
        sorted.push((CRITICAL_TEMP_C, 100));
    }

    let mut out = [min_duty; 40];
    for (idx, slot) in out.iter_mut().enumerate() {
        let temp = 20u8 + idx as u8;
        let duty = if temp <= sorted[0].0 {
            sorted[0].1
        } else if temp >= sorted[sorted.len() - 1].0 {
            sorted[sorted.len() - 1].1
        } else {
            let mut val = sorted[0].1;
            for win in sorted.windows(2) {
                let (t0, d0) = win[0];
                let (t1, d1) = win[1];
                if temp >= t0 && temp <= t1 {
                    if t1 == t0 {
                        val = d1;
                    } else {
                        let frac = f32::from(temp - t0) / f32::from(t1 - t0);
                        val = (f32::from(d0) + frac * (f32::from(d1) - f32::from(d0))).round() as u8;
                    }
                    break;
                }
            }
            val
        };
        *slot = duty.clamp(min_duty, max_duty);
    }
    out
}

fn get_bucket_memory_offset(
    buckets: &[[u8; REPORT_LEN]; 16],
    bucket_index: u8,
    data_size_kb: u16,
) -> Option<[u8; 2]> {
    let cur = &buckets[usize::from(bucket_index)];
    let cur_offset = u16::from_le_bytes([cur[17], cur[18]]);
    let cur_size = u16::from_le_bytes([cur[19], cur[20]]);

    if data_size_kb <= cur_size {
        return Some([cur[17], cur[18]]);
    }

    let mut min_occupied = cur_offset;
    let mut max_occupied = 0u16;
    let mut overlaps = false;

    for (idx, bucket) in buckets.iter().enumerate() {
        let start = u16::from_le_bytes([bucket[17], bucket[18]]);
        let size = u16::from_le_bytes([bucket[19], bucket[20]]);
        let end = start.saturating_add(size);

        if end > max_occupied {
            max_occupied = end;
        }
        if start < min_occupied {
            min_occupied = start;
        }
        if (start > cur_offset && start < cur_offset.saturating_add(data_size_kb))
            || (start < cur_offset && end > start)
            || (start == cur_offset && idx != usize::from(bucket_index))
        {
            overlaps = true;
        }
    }

    if !overlaps {
        return Some([cur[17], cur[18]]);
    }

    if max_occupied.saturating_add(data_size_kb) < LCD_TOTAL_MEMORY_KB {
        return Some(max_occupied.to_le_bytes());
    }

    if data_size_kb < min_occupied {
        return Some([0x00, 0x00]);
    }

    None
}

/// Resize an RGB image to the Kraken LCD resolution, rotate clockwise to match
/// orientation, and pack as `[R, G, B, 0]` bytes.
pub fn prepare_static_bytes(
    img: &RgbImage,
    resolution: (u32, u32),
    orientation_deg: u16,
) -> Vec<u8> {
    let resized = if img.dimensions() == resolution {
        img.clone()
    } else {
        imageops::resize(
            img,
            resolution.0,
            resolution.1,
            imageops::FilterType::CatmullRom,
        )
    };
    let rotated = rotate_rgb_cw(&resized, orientation_deg);
    let mut out = Vec::with_capacity((resolution.0 * resolution.1 * 4) as usize);
    for px in rotated.pixels() {
        out.push(px[0]);
        out.push(px[1]);
        out.push(px[2]);
        out.push(0);
    }
    out
}

fn rotate_rgb_cw(img: &RgbImage, orientation_deg: u16) -> RgbImage {
    match orientation_deg {
        90 => imageops::rotate90(img),
        180 => imageops::rotate180(img),
        270 => imageops::rotate270(img),
        _ => img.clone(),
    }
}

pub fn find_kraken_hwmon() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(name) = fs::read_to_string(path.join("name")) else {
            continue;
        };
        let name = name.trim();
        if matches!(name, "z53" | "z63" | "z73" | "kraken2023" | "kraken2023elite") {
            return Some(path);
        }
    }
    None
}

pub fn read_status_from_hwmon(dir: &PathBuf) -> Option<KrakenStatus> {
    let read_i64 = |file: &str| -> Option<i64> {
        fs::read_to_string(dir.join(file))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    let coolant_c = read_i64("temp1_input").map(|v| v as f32 / 1000.0);
    let pump_rpm = read_i64("fan1_input").map(|v| v.clamp(0, u16::MAX as i64) as u16);
    let pump_duty = read_i64("pwm1").map(|v| (v as f32) * 100.0 / 255.0);
    let fan_rpm = read_i64("fan2_input").map(|v| v.clamp(0, u16::MAX as i64) as u16);
    let fan_duty = read_i64("pwm2").map(|v| (v as f32) * 100.0 / 255.0);

    if coolant_c.is_none() && pump_rpm.is_none() && fan_rpm.is_none() {
        return None;
    }

    Some(KrakenStatus {
        coolant_c,
        pump_rpm,
        pump_duty,
        fan_rpm,
        fan_duty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_allocation_reuses_fitting_bucket() {
        let mut buckets = [[0u8; REPORT_LEN]; 16];
        buckets[0][15] = 1;
        buckets[0][17..19].copy_from_slice(&0u16.to_le_bytes());
        buckets[0][19..21].copy_from_slice(&500u16.to_le_bytes());
        assert_eq!(get_bucket_memory_offset(&buckets, 0, 400), Some([0, 0]));
    }

    #[test]
    fn bucket_allocation_places_after_max_when_overlapping() {
        let mut buckets = [[0u8; REPORT_LEN]; 16];
        buckets[0][15] = 1;
        buckets[0][17..19].copy_from_slice(&0u16.to_le_bytes());
        buckets[0][19..21].copy_from_slice(&400u16.to_le_bytes());

        buckets[1][15] = 1;
        buckets[1][17..19].copy_from_slice(&400u16.to_le_bytes());
        buckets[1][19..21].copy_from_slice(&600u16.to_le_bytes());

        assert_eq!(
            get_bucket_memory_offset(&buckets, 2, 400),
            Some(1000u16.to_le_bytes())
        );
    }

    #[test]
    fn static_bytes_format_rgb0() {
        let mut img = RgbImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgb([10, 20, 30]));
        let bytes = prepare_static_bytes(&img, (2, 2), 0);
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[0..4], &[10, 20, 30, 0]);
    }

    #[test]
    fn curve_interpolation_respects_min_and_critical_floor() {
        let table = interpolate_curve_20_to_59(&[(30, 40), (40, 80)], 20, 100);
        assert_eq!(table[0], 40); // 20C clamps to first point
        assert_eq!(table[10], 40); // 30C
        assert_eq!(table[15], 60); // 35C midpoint
        assert_eq!(table[20], 80); // 40C
        assert_eq!(table[39], 100); // 59C critical floor
    }
}
