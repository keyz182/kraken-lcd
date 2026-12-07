use crate::config::{Config, MediaTransform};
use anyhow::{Context, Result, bail};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, RgbImage, RgbaImage, imageops};
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub enum PreparedMedia {
    Gif(Vec<u8>),
    Static(RgbImage),
}

pub struct PreviewFrame {
    pub rgb: RgbImage,
    pub delay_ms: u64,
}

/// Crop a source RGBA frame to a square applying user zoom/pan transform, then resize to `target`.
pub fn apply_media_transform(
    src: &RgbaImage,
    target: (u32, u32),
    transform: &MediaTransform,
) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 {
        return RgbaImage::new(target.0, target.1);
    }
    let zoom = transform.zoom.clamp(1.0, 3.0);
    let base_side = sw.min(sh) as f32;
    let crop_side = (base_side / zoom).clamp(1.0, base_side);

    // Available slack for panning from center
    let max_dx = ((sw as f32 - crop_side) / 2.0).max(0.0);
    let max_dy = ((sh as f32 - crop_side) / 2.0).max(0.0);

    let cx = sw as f32 / 2.0 + transform.offset_x.clamp(-1.0, 1.0) * max_dx;
    let cy = sh as f32 / 2.0 + transform.offset_y.clamp(-1.0, 1.0) * max_dy;

    let x0 = (cx - crop_side / 2.0).clamp(0.0, (sw as f32 - crop_side).max(0.0)) as u32;
    let y0 = (cy - crop_side / 2.0).clamp(0.0, (sh as f32 - crop_side).max(0.0)) as u32;
    let side_u32 = (crop_side.round() as u32).clamp(1, sw.min(sh));
    let safe_w = side_u32.min(sw - x0);
    let safe_h = side_u32.min(sh - y0);

    let cropped = imageops::crop_imm(src, x0, y0, safe_w, safe_h).to_image();
    imageops::resize(&cropped, target.0, target.1, imageops::FilterType::Triangle)
}

/// Load a GIF or static image from disk, apply crop/zoom/speed transform, resize to `resolution`,
/// rotate clockwise by `orientation_deg`, and re-encode animated GIFs for the Kraken Z.
pub fn prepare_media_file(
    path: &Path,
    resolution: (u32, u32),
    orientation_deg: u16,
    transform: &MediaTransform,
) -> Result<PreparedMedia> {
    let is_gif = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false);

    if is_gif {
        let file = File::open(path).with_context(|| format!("opening GIF {}", path.display()))?;
        let decoder = GifDecoder::new(BufReader::new(file))
            .with_context(|| format!("decoding GIF {}", path.display()))?;
        let frames = decoder
            .into_frames()
            .collect_frames()
            .with_context(|| format!("reading GIF frames {}", path.display()))?;

        if frames.is_empty() {
            bail!("GIF {} contained 0 frames", path.display());
        }
        if frames.len() == 1 {
            let first = frames.into_iter().next().unwrap().into_buffer();
            let transformed = apply_media_transform(&first, resolution, transform);
            let rgb = image::DynamicImage::ImageRgba8(transformed).to_rgb8();
            return Ok(PreparedMedia::Static(rgb));
        }

        let (w, h) = resolution;
        let speed = transform.speed.clamp(0.25, 3.0);
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, w as u16, h as u16, &[])
                .context("initializing GIF encoder")?;
            encoder
                .set_repeat(gif::Repeat::Infinite)
                .context("setting GIF repeat")?;

            for frame in frames {
                let (num, den) = frame.delay().numer_denom_ms();
                let raw_ms = if den == 0 { 100.0 } else { num as f32 / den as f32 };
                let adj_ms = (raw_ms / speed).max(20.0);
                let delay_cs = ((adj_ms + 5.0) / 10.0).max(2.0) as u16;

                let rgba = frame.into_buffer();
                let transformed = apply_media_transform(&rgba, resolution, transform);
                let rotated = rotate_rgba_cw(&transformed, orientation_deg);
                let mut pixels = rotated.into_raw();

                let mut gif_frame =
                    gif::Frame::from_rgba_speed(w as u16, h as u16, &mut pixels, 10);
                gif_frame.delay = delay_cs;
                gif_frame.dispose = gif::DisposalMethod::Keep;
                encoder
                    .write_frame(&gif_frame)
                    .context("encoding GIF frame")?;
            }
        }
        return Ok(PreparedMedia::Gif(out));
    }

    let rgba = image::open(path)
        .with_context(|| format!("opening image {}", path.display()))?
        .to_rgba8();
    let transformed = apply_media_transform(&rgba, resolution, transform);
    let rgb = image::DynamicImage::ImageRgba8(transformed).to_rgb8();
    Ok(PreparedMedia::Static(rgb))
}

/// Decode a GIF or static image into preview frames applying the exact crop/zoom/speed transform.
pub fn load_media_preview_frames(
    path: &Path,
    preview_size: u32,
    transform: &MediaTransform,
) -> Result<Vec<PreviewFrame>> {
    let is_gif = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false);

    if is_gif {
        let file = File::open(path).with_context(|| format!("opening GIF {}", path.display()))?;
        let decoder = GifDecoder::new(BufReader::new(file))
            .with_context(|| format!("decoding GIF {}", path.display()))?;
        let frames = decoder
            .into_frames()
            .collect_frames()
            .with_context(|| format!("reading GIF frames {}", path.display()))?;
        let speed = transform.speed.clamp(0.25, 3.0);
        let mut out = Vec::with_capacity(frames.len());
        for frame in frames {
            let (num, den) = frame.delay().numer_denom_ms();
            let raw_ms = if den == 0 { 100.0 } else { num as f32 / den as f32 };
            let delay_ms = (raw_ms / speed).max(20.0) as u64;
            let rgba = frame.into_buffer();
            let transformed = apply_media_transform(&rgba, (preview_size, preview_size), transform);
            let rgb = image::DynamicImage::ImageRgba8(transformed).to_rgb8();
            out.push(PreviewFrame { rgb, delay_ms });
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }

    let rgba = image::open(path)
        .with_context(|| format!("opening image {}", path.display()))?
        .to_rgba8();
    let transformed = apply_media_transform(&rgba, (preview_size, preview_size), transform);
    let rgb = image::DynamicImage::ImageRgba8(transformed).to_rgb8();
    Ok(vec![PreviewFrame {
        rgb,
        delay_ms: 1000,
    }])
}

/// Convert an MP4/WebM/MKV video clip into an optimized 320x320 looping GIF using ffmpeg.
pub fn import_video_as_gif(
    input: &Path,
    start_secs: f32,
    duration_secs: f32,
    fps: u8,
) -> Result<PathBuf> {
    let media_dir = Config::media_dir();
    fs::create_dir_all(&media_dir)
        .with_context(|| format!("creating media dir {}", media_dir.display()))?;

    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let out_path = media_dir.join(format!("{stem}-{ts}.gif"));

    let fps = fps.clamp(5, 30);
    let duration = duration_secs.clamp(0.5, 15.0);
    let start = start_secs.max(0.0);

    let filter = format!(
        "fps={fps},scale=320:320:force_original_aspect_ratio=increase,crop=320:320,split[s0][s1];[s0]palettegen=max_colors=192:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3"
    );

    let output = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-ss", &format!("{start:.2}")])
        .args(["-t", &format!("{duration:.2}")])
        .arg("-i")
        .arg(input)
        .args(["-vf", &filter])
        .args(["-loop", "0"])
        .arg(&out_path)
        .output()
        .context("invoking ffmpeg (is ffmpeg installed?)")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg failed: {}", stderr.trim());
    }

    Ok(out_path)
}

fn rotate_rgba_cw(img: &RgbaImage, orientation_deg: u16) -> RgbaImage {
    match orientation_deg {
        90 => imageops::rotate90(img),
        180 => imageops::rotate180(img),
        270 => imageops::rotate270(img),
        _ => img.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_transform_crops_to_target_square() {
        let img = RgbaImage::from_pixel(400, 200, image::Rgba([255, 0, 0, 255]));
        let tr = MediaTransform {
            zoom: 2.0,
            offset_x: 0.5,
            offset_y: -0.25,
            speed: 1.0,
        };
        let out = apply_media_transform(&img, (320, 320), &tr);
        assert_eq!(out.dimensions(), (320, 320));
        assert_eq!(out.get_pixel(160, 160).0, [255, 0, 0, 255]);
    }
}
