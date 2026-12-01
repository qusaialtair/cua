// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform PNG / JPEG / crosshair / resize helpers.
//!
//! These functions are pure consumers of the [`image`] crate with no
//! platform-specific dependencies, so they were perfect candidates for
//! deduplication. Until 2026-05 they lived as near-identical copies in
//! `platform-{macos,windows,linux}/src/capture.rs` — see
//! [`CUA_DRIVER_RS_DEDUP_AUDIT.md`] for the full audit trail.
//!
//! Each platform's `capture.rs` still owns its own
//! `screenshot_window_bytes` / `screenshot_display_bytes` (CGImage on
//! macOS, BitBlt+PrintWindow on Windows, XGetImage / ImageMagick
//! `import` on Linux). Everything downstream of "I have RGBA pixels" —
//! PNG encoding, JPEG encoding, downscaling to a max long edge, drawing
//! a crosshair, reading width/height from an IHDR — is here.
//!
//! No public API removed: the platform `capture.rs` modules re-export
//! the same function names so existing callers keep compiling.

use anyhow::{Result, anyhow, bail};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageFormat};

// ── PNG → JPEG ────────────────────────────────────────────────────────────

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
///
/// Strips alpha (RGBA → RGB) since JPEG doesn't carry alpha. Quality is
/// clamped to the encoder's accepted range by the underlying `image`
/// crate.
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    // RGBA → RGB if needed (drop the alpha channel — JPEG can't store it).
    let rgb_buf: Vec<u8> = if color == ColorType::Rgba8 {
        buf.chunks_exact(4)
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect()
    } else {
        buf
    };

    let mut jpeg_bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
    enc.encode(&rgb_buf, w, h, ColorType::Rgb8.into())?;
    Ok(jpeg_bytes)
}

/// MIME type of an encoded PNG or JPEG image, identified by magic bytes.
pub fn encoded_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        Some("image/jpeg")
    } else {
        None
    }
}

// ── Screenshot encoding ───────────────────────────────────────────────────

/// Default JPEG quality for a screenshot requested as `jpeg`.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

/// Highest accepted JPEG quality.
pub const MAX_JPEG_QUALITY: u8 = 95;

/// How a screenshot is encoded for the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotEncoding {
    /// Lossless PNG with alpha (the default).
    Png,
    /// Baseline JPEG at `quality` (1 to [`MAX_JPEG_QUALITY`]); alpha is dropped.
    Jpeg { quality: u8 },
}

impl ScreenshotEncoding {
    /// The image's MIME type.
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg { .. } => "image/jpeg",
        }
    }

    /// Resolve the encoding from a `format` (`"png"` or `"jpeg"`) and a JPEG
    /// `quality` argument. Both omitted (or `null`) is PNG; a quality without
    /// `"jpeg"` is refused rather than ignored. `Err` names the problem.
    pub fn from_args(
        format_name: &str,
        format: Option<&serde_json::Value>,
        quality_name: &str,
        quality: Option<&serde_json::Value>,
    ) -> std::result::Result<Self, String> {
        use serde_json::Value;
        let format = match format {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s == "png" => Some(false),
            Some(Value::String(s)) if s == "jpeg" => Some(true),
            Some(other) => {
                return Err(format!(
                    "{format_name} must be \"png\" or \"jpeg\", got {other}"
                ));
            }
        };
        let quality = match quality {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(q) if (1..=u64::from(MAX_JPEG_QUALITY)).contains(&q) => Some(q as u8),
                _ => {
                    return Err(format!(
                        "{quality_name} must be an integer from 1 to {MAX_JPEG_QUALITY}, got {value}"
                    ));
                }
            },
        };
        match (format, quality) {
            (Some(true), quality) => Ok(Self::Jpeg {
                quality: quality.unwrap_or(DEFAULT_JPEG_QUALITY),
            }),
            (_, Some(_)) => Err(format!(
                "{quality_name} applies only with {format_name}: \"jpeg\""
            )),
            (_, None) => Ok(Self::Png),
        }
    }
}

/// Straight-alpha RGBA8 pixels, top-down and row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A capture as a backend produced it: raw pixels from an in-process
/// capture, or PNG bytes from one that only writes files.
///
/// Keeping the pixels lets [`CapturedImage::encode`] resize and encode once,
/// instead of encoding a PNG, decoding it again and re-encoding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapturedImage {
    Png(Vec<u8>),
    Rgba(RgbaFrame),
    /// Windows capture backends produce BGRA; keep channel order zero-copy
    /// until the single final encode step.
    Bgra(RgbaFrame),
}

impl CapturedImage {
    /// True when the backend produced no image data.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Png(bytes) => bytes.is_empty(),
            Self::Rgba(frame) | Self::Bgra(frame) => frame.rgba.is_empty(),
        }
    }

    /// Pixel dimensions of the capture.
    pub fn dimensions(&self) -> Result<(u32, u32)> {
        match self {
            Self::Png(bytes) => png_dimensions(bytes),
            Self::Rgba(frame) | Self::Bgra(frame) => Ok((frame.width, frame.height)),
        }
    }

    /// The capture as PNG bytes, identical to what the backend used to return.
    pub fn into_png(self) -> Result<Vec<u8>> {
        match self {
            Self::Png(bytes) => Ok(bytes),
            Self::Rgba(frame) => encode_rgba_to_png(&frame.rgba, frame.width, frame.height),
            Self::Bgra(frame) => encode_bgra_to_png(&frame.rgba, frame.width, frame.height),
        }
    }

    /// Downscale so neither edge exceeds `max_dim` (`0`: no cap) and encode.
    /// Returns the bytes and their dimensions.
    ///
    /// With [`ScreenshotEncoding::Png`] the bytes are identical to
    /// `resize_png_if_needed(&self.into_png()?, max_dim)`: PNG is lossless, so
    /// resizing the raw pixels gives the same image as resizing the decoded
    /// PNG, and both encode through the same encoder.
    pub fn encode(self, max_dim: u32, encoding: ScreenshotEncoding) -> Result<(Vec<u8>, u32, u32)> {
        let RgbaFrame {
            width: w,
            height: h,
            rgba,
        } = match self {
            Self::Png(bytes) => {
                let png = resize_png_if_needed(&bytes, max_dim)?;
                let (w, h) = png_dimensions(&png)?;
                let out = match encoding {
                    ScreenshotEncoding::Png => png,
                    ScreenshotEncoding::Jpeg { quality } => png_bytes_to_jpeg(&png, quality)?,
                };
                return Ok((out, w, h));
            }
            Self::Rgba(frame) => frame,
            Self::Bgra(frame) => {
                let mut rgba = frame.rgba;
                for px in rgba.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                RgbaFrame {
                    width: frame.width,
                    height: frame.height,
                    rgba,
                }
            }
        };
        if encoding == ScreenshotEncoding::Png && !needs_resize(w, h, max_dim) {
            return Ok((encode_rgba_to_png(&rgba, w, h)?, w, h));
        }
        let buffer: ImageBuffer<image::Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, rgba)
            .ok_or_else(|| anyhow!("invalid RGBA buffer for w={w} h={h}"))?;
        let mut img = DynamicImage::ImageRgba8(buffer);
        if needs_resize(w, h, max_dim) {
            let (new_w, new_h) = resized_dimensions(w, h, max_dim);
            img = img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3);
        }
        let (out_w, out_h) = (img.width(), img.height());
        let mut out = Vec::new();
        match encoding {
            ScreenshotEncoding::Png => {
                img.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
            }
            ScreenshotEncoding::Jpeg { quality } => {
                let rgb = img.to_rgb8();
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
                enc.encode(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())?;
            }
        }
        Ok((out, out_w, out_h))
    }
}

/// Whether a `w`×`h` image exceeds a `max_dim` long edge (`0`: no cap).
fn needs_resize(w: u32, h: u32, max_dim: u32) -> bool {
    max_dim != 0 && (w > max_dim || h > max_dim)
}

/// Dimensions after scaling the long edge down to `max_dim`, aspect kept.
fn resized_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let scale = (max_dim as f64) / (w.max(h) as f64);
    (
        (w as f64 * scale).round() as u32,
        (h as f64 * scale).round() as u32,
    )
}

// ── Downscale ─────────────────────────────────────────────────────────────

/// The screenshot long-edge limits that apply to one capture.
///
/// Fields are named because every source is a `u32` or `Option<u32>`, and
/// positional arguments invite swapping the per-call override with the legacy
/// cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensionLimits {
    /// The session or global `max_image_dimension` ceiling. `0` means no limit.
    pub configured: u32,
    /// The legacy per-call `max_dimension` cap.
    pub legacy_max_dimension: Option<u32>,
    /// The canonical per-call `max_image_dimension` override.
    pub max_image_dimension: Option<u32>,
}

impl ImageDimensionLimits {
    /// Resolve the `max_dim` to pass to [`resize_png_if_needed`].
    ///
    /// The canonical per-call override wins outright, including `0` for native
    /// resolution. Without it, the legacy cap folds with the configured
    /// ceiling: an unlimited (`0`) ceiling defers to the cap, otherwise the
    /// tighter of the two wins. Returns `0` only when nothing imposes a limit.
    pub fn resolve(self) -> u32 {
        self.max_image_dimension
            .unwrap_or(match self.legacy_max_dimension {
                Some(cap) if self.configured == 0 => cap,
                Some(cap) => self.configured.min(cap),
                None => self.configured,
            })
    }
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
///
/// `max_dim == 0` is treated as "no cap"; the original bytes are
/// returned unchanged. Aspect ratio is preserved. The resampler is
/// Lanczos3 — same choice the platform crates made before extraction.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    if max_dim == 0 {
        return Ok(png_bytes.to_vec());
    }
    let (w, h) = png_dimensions(png_bytes)?;
    if !needs_resize(w, h, max_dim) {
        return Ok(png_bytes.to_vec());
    }
    let (new_w, new_h) = resized_dimensions(w, h, max_dim);

    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for resize: {color:?}"),
    };

    let resized = img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3);
    let mut out = Vec::new();
    resized.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

// ── Crosshair ─────────────────────────────────────────────────────────────

/// Draw a red crosshair at pixel (cx, cy) on a PNG and write it to `path`.
/// Used by `click`'s `debug_image_out` param to verify coordinate spaces.
/// The crosshair uses top-left-origin coords matching the click tool's
/// convention.
///
/// Tilde-expands `~` in `path` to `$HOME` (or `%USERPROFILE%` via the same
/// env-var name on Windows).
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> Result<()> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

    let path = if let Some(rest) = path.strip_prefix('~') {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map_err(|_| {
                anyhow::anyhow!(
                    "Cannot expand `~` in path {path:?}: neither HOME nor USERPROFILE is set"
                )
            })?;
        if home.is_empty() {
            anyhow::bail!("Cannot expand `~` in path {path:?}: HOME/USERPROFILE is empty");
        }
        format!("{home}{rest}")
    } else {
        path.to_owned()
    };
    img.save_with_format(&path, ImageFormat::Png)?;
    Ok(())
}

/// Draw a red crosshair at pixel (cx, cy) and return the modified PNG bytes.
/// Used by the recording subsystem's click-marker callback to produce
/// `click.png` without a temp file.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

fn validate_crosshair_point(
    img: &ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f64,
    cy: f64,
) -> Result<()> {
    if !cx.is_finite()
        || !cy.is_finite()
        || cx < 0.0
        || cy < 0.0
        || cx >= f64::from(img.width())
        || cy >= f64::from(img.height())
    {
        bail!("click point is outside the retained image");
    }
    Ok(())
}

/// Internal: decode PNG to a mutable RGBA8 image buffer.
fn decode_png_to_rgba8(png_bytes: &[u8]) -> Result<ImageBuffer<image::Rgba<u8>, Vec<u8>>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img: DynamicImage = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for crosshair: {color:?}"),
    };
    Ok(img.to_rgba8())
}

/// Internal: draw the red ring + horizontal + vertical arms in place.
fn draw_crosshair(img: &mut ImageBuffer<image::Rgba<u8>, Vec<u8>>, cx: f64, cy: f64) {
    let w = img.width();
    let h = img.height();

    let ring_r = (w as f64 / 80.0).max(6.0) as i32;
    let arm_len = (w as f64 / 40.0).max(12.0) as i32;
    let line_w = ((w as f64 / 400.0).max(1.5)) as i32;
    let red = image::Rgba([255u8, 26, 26, 242]);
    let cx = cx as i32;
    let cy = cy as i32;

    // Horizontal + vertical arms.
    for lw in 0..=line_w {
        let off = lw - line_w / 2;
        for dx in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + dx).clamp(0, w as i32 - 1) as u32,
                (cy + off).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
        for dy in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + off).clamp(0, w as i32 - 1) as u32,
                (cy + dy).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
    }

    // Stroked ring.
    let steps = (ring_r * 12).max(48) as usize;
    for i in 0..steps {
        let theta = 2.0 * std::f64::consts::PI * i as f64 / steps as f64;
        let rx = (cx as f64 + ring_r as f64 * theta.cos()) as i32;
        let ry = (cy as f64 + ring_r as f64 * theta.sin()) as i32;
        for lw in 0..=line_w {
            let off = lw - line_w / 2;
            for dx in 0..=1 {
                let fx = (rx + off + dx).clamp(0, w as i32 - 1) as u32;
                let fy = (ry + off).clamp(0, h as i32 - 1) as u32;
                *img.get_pixel_mut(fx, fy) = red;
            }
        }
    }
}

// ── PNG dimensions ────────────────────────────────────────────────────────

/// Parse width and height from a PNG file's IHDR chunk.
///
/// Pure byte-slice parsing — does not depend on the `image` crate's
/// decoder. Used by `resize_png_if_needed`'s fast-path size check.
pub fn png_dimensions(data: &[u8]) -> Result<(u32, u32)> {
    // PNG signature: 8 bytes.
    // Then IHDR chunk: 4-byte length, 4-byte "IHDR", 4-byte width, 4-byte height.
    if data.len() < 24 {
        bail!("PNG data too small");
    }
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if data[..8] != PNG_SIG {
        bail!("not a PNG: signature mismatch");
    }
    if &data[12..16] != b"IHDR" {
        bail!("not a PNG: missing IHDR chunk");
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Ok((w, h))
}

// ── Raw RGBA → PNG (used by Windows + Linux capture paths) ────────────────

/// Encode raw RGBA bytes (top-down, row-major) as a PNG.
///
/// Uses the `image` crate's encoder rather than the hand-rolled
/// uncompressed-PNG path that Windows + Linux previously carried — that
/// path was a workspace-local optimization that traded ~5x larger output
/// for less code, but the `image` crate's encoder is fast enough (it
/// already ships in every consumer of `image`, no new code paths) and
/// the smaller output saves more bytes downstream than the encode cost.
///
/// Caller guarantees `rgba.len() == w * h * 4`.
pub fn encode_rgba_to_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    if rgba.len() as u64 != (w as u64) * (h as u64) * 4 {
        bail!(
            "encode_rgba_to_png: buffer size {} != w({w}) * h({h}) * 4",
            rgba.len()
        );
    }
    let buf: ImageBuffer<image::Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, rgba.to_vec())
        .ok_or_else(|| anyhow!("invalid RGBA buffer for w={w} h={h}"))?;
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(buf)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

/// Encode raw BGRA bytes (top-down, row-major) as a PNG.
///
/// Windows GDI gives us BGRA; we swap channels in-place then defer to
/// [`encode_rgba_to_png`]. Caller guarantees the buffer's size invariant.
pub fn encode_bgra_to_png(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let mut rgba = bgra.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2); // B ↔ R
    }
    encode_rgba_to_png(&rgba, w, h)
}

// ── Visual pixel comparison ───────────────────────────────────────────────

/// Pixel-level before/after metrics for action observation. Coordinates in
/// `region` and `changed_bounds` are `[left, top, right_exclusive,
/// bottom_exclusive]` in capture pixels. `width`/`height` are the compared
/// region dimensions; for a full-frame comparison they are the capture size.
#[derive(Clone, Debug, PartialEq)]
pub struct VisualPixelDiff {
    pub width: u32,
    pub height: u32,
    pub region: Option<[u32; 4]>,
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub changed_fraction: f64,
    pub max_channel_delta: u8,
    pub mean_channel_delta: f64,
    pub changed_bounds: Option<[u32; 4]>,
}

fn raw_capture_frame(image: &CapturedImage) -> Result<&RgbaFrame> {
    match image {
        CapturedImage::Rgba(frame) | CapturedImage::Bgra(frame) => Ok(frame),
        CapturedImage::Png(_) => bail!("visual pixel diff requires raw RGBA/BGRA captures"),
    }
}

fn clip_diff_region(width: u32, height: u32, region: [i32; 4]) -> Result<[u32; 4]> {
    let [x1, y1, x2, y2] = region;
    let x1 = x1.clamp(0, width as i32);
    let y1 = y1.clamp(0, height as i32);
    let x2 = x2.clamp(0, width as i32);
    let y2 = y2.clamp(0, height as i32);
    if x2 <= x1 || y2 <= y1 {
        bail!("visual pixel diff region clips to an empty rectangle");
    }
    Ok([x1 as u32, y1 as u32, x2 as u32, y2 as u32])
}

/// Compare same-sized raw RGBA/BGRA captures over their color channels,
/// optionally restricted to a signed capture-pixel rectangle that is clipped
/// to the image bounds. Channel order does not matter because both inputs
/// come from the same backend. PNG-backed captures are refused: visual
/// observation must not pay a lossless decode just to compute action evidence.
pub fn diff_captured_images_region(
    before: &CapturedImage,
    after: &CapturedImage,
    threshold: u8,
    region: Option<[i32; 4]>,
) -> Result<VisualPixelDiff> {
    let before = raw_capture_frame(before)?;
    let after = raw_capture_frame(after)?;
    if before.width != after.width || before.height != after.height {
        bail!(
            "visual pixel diff size mismatch: {}x{} vs {}x{}",
            before.width,
            before.height,
            after.width,
            after.height
        );
    }
    let expected = before.width as usize * before.height as usize * 4;
    if before.rgba.len() != expected || after.rgba.len() != expected {
        bail!("visual pixel diff input has an invalid pixel buffer length");
    }

    let region = region
        .map(|region| clip_diff_region(before.width, before.height, region))
        .transpose()?;
    let [x1, y1, x2, y2] = region.unwrap_or([0, 0, before.width, before.height]);
    let compared_width = x2 - x1;
    let compared_height = y2 - y1;

    let mut changed = 0u64;
    let mut sum = 0u64;
    let mut max_delta = 0u8;
    let mut bounds = None::<[u32; 4]>;
    let row_len = compared_width as usize * 4;
    for y in y1..y2 {
        let row_start = (y * before.width + x1) as usize * 4;
        let row_end = row_start + row_len;
        let before_row = &before.rgba[row_start..row_end];
        let after_row = &after.rgba[row_start..row_end];
        for (x_offset, (a, b)) in before_row
            .chunks_exact(4)
            .zip(after_row.chunks_exact(4))
            .enumerate()
        {
            // Most compared pixels are unchanged. Skipping them before the
            // per-channel delta work keeps full-window evidence cheap while
            // preserving the exact metrics for every nonzero delta.
            if a[0] == b[0] && a[1] == b[1] && a[2] == b[2] {
                continue;
            }
            let delta = a[0]
                .abs_diff(b[0])
                .max(a[1].abs_diff(b[1]))
                .max(a[2].abs_diff(b[2]));
            if delta == 0 {
                // Alpha-only differences do not contribute to the color-channel
                // metrics, matching the original pixel-by-pixel contract.
                continue;
            }
            let x = x1 + x_offset as u32;
            sum += u64::from(delta);
            max_delta = max_delta.max(delta);
            if delta > threshold {
                changed += 1;
                bounds = Some(match bounds {
                    None => [x, y, x + 1, y + 1],
                    Some([left, top, right, bottom]) => {
                        [left.min(x), top.min(y), right.max(x + 1), bottom.max(y + 1)]
                    }
                });
            }
        }
    }
    let total = u64::from(compared_width) * u64::from(compared_height);
    Ok(VisualPixelDiff {
        width: compared_width,
        height: compared_height,
        region,
        total_pixels: total,
        changed_pixels: changed,
        changed_fraction: if total == 0 {
            0.0
        } else {
            changed as f64 / total as f64
        },
        max_channel_delta: max_delta,
        mean_channel_delta: if total == 0 {
            0.0
        } else {
            sum as f64 / total as f64
        },
        changed_bounds: bounds,
    })
}

/// Shape-aware pixel evidence for stroke actions. Coverage is measured along
/// densely sampled stroke centerlines rather than over the whole tolerance
/// mask, so a thin but correct stroke can score highly. Unexpected pixels are
/// changed pixels outside that tolerance mask. Permille values are rounded
/// integers so the public contract remains exact and comparable.
#[derive(Clone, Debug, PartialEq)]
pub struct VisualShapeMatch {
    pub expected_samples: u64,
    pub covered_samples: u64,
    pub coverage_permille: u64,
    pub unexpected_changed_pixels: u64,
    pub unexpected_permille: u64,
    pub tolerance_px: u32,
}

#[derive(Clone, Copy, Debug)]
struct ShapeSegment {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

fn point_segment_distance(px: f64, py: f64, segment: ShapeSegment) -> f64 {
    let dx = segment.x2 - segment.x1;
    let dy = segment.y2 - segment.y1;
    let denominator = dx * dx + dy * dy;
    if denominator <= f64::EPSILON {
        return (px - segment.x1).hypot(py - segment.y1);
    }
    let fraction =
        (((px - segment.x1) * dx + (py - segment.y1) * dy) / denominator).clamp(0.0, 1.0);
    let x = segment.x1 + fraction * dx;
    let y = segment.y1 + fraction * dy;
    (px - x).hypot(py - y)
}

fn rounded_permille(numerator: u64, denominator: u64) -> u64 {
    if denominator == 0 {
        0
    } else {
        (numerator.saturating_mul(1000) + denominator / 2) / denominator
    }
}

/// Compare changed pixels with the expected stroke centerlines. `strokes` are
/// complete polylines in capture pixels. The metric is evidence, not intent
/// confirmation: tolerance masks cannot know the target app's brush width or
/// semantic drawing state.
pub fn shape_match_captured_images_region(
    before: &CapturedImage,
    after: &CapturedImage,
    threshold: u8,
    region: Option<[i32; 4]>,
    strokes: &[Vec<(f64, f64)>],
    tolerance_px: f64,
) -> Result<VisualShapeMatch> {
    if strokes.is_empty() {
        bail!("shape match requires at least one stroke");
    }
    if !tolerance_px.is_finite() || tolerance_px < 0.0 || tolerance_px > 64.0 {
        bail!("shape match tolerance must be finite and between 0 and 64 capture pixels");
    }
    let mut segments = Vec::new();
    for stroke in strokes {
        if stroke.len() < 2 {
            bail!("shape match strokes require at least two points");
        }
        for (a, b) in stroke.iter().zip(stroke.iter().skip(1)) {
            if ![a.0, a.1, b.0, b.1].iter().all(|value| value.is_finite()) {
                bail!("shape match stroke coordinates must be finite");
            }
            segments.push(ShapeSegment {
                x1: a.0,
                y1: a.1,
                x2: b.0,
                y2: b.1,
            });
        }
    }

    let before = raw_capture_frame(before)?;
    let after = raw_capture_frame(after)?;
    if before.width != after.width || before.height != after.height {
        bail!(
            "shape match size mismatch: {}x{} vs {}x{}",
            before.width,
            before.height,
            after.width,
            after.height
        );
    }
    let expected = before.width as usize * before.height as usize * 4;
    if before.rgba.len() != expected || after.rgba.len() != expected {
        bail!("shape match input has an invalid pixel buffer length");
    }
    let region = region
        .map(|region| clip_diff_region(before.width, before.height, region))
        .transpose()?;
    let [x1, y1, x2, y2] = region.unwrap_or([0, 0, before.width, before.height]);
    let total = u64::from(x2 - x1) * u64::from(y2 - y1);
    let tolerance = tolerance_px.max(0.5);
    let tolerance_i32 = tolerance.ceil() as i32;

    let pixel_count = before.width as usize * before.height as usize;
    let mut changed_mask = vec![false; pixel_count];
    let mut unexpected_changed_pixels = 0u64;
    for y in y1..y2 {
        for x in x1..x2 {
            let index = (y * before.width + x) as usize;
            let byte_index = index * 4;
            let a = &before.rgba[byte_index..byte_index + 4];
            let b = &after.rgba[byte_index..byte_index + 4];
            let changed = (0..3)
                .map(|channel| a[channel].abs_diff(b[channel]))
                .max()
                .unwrap_or(0)
                > threshold;
            if !changed {
                continue;
            }
            changed_mask[index] = true;
            let px = f64::from(x) + 0.5;
            let py = f64::from(y) + 0.5;
            let inside = segments
                .iter()
                .any(|segment| point_segment_distance(px, py, *segment) <= tolerance);
            if !inside {
                unexpected_changed_pixels += 1;
            }
        }
    }

    // Sample approximately once per capture pixel of arc length. Endpoints are
    // included; duplicate vertices slightly over-weight junctions, which is
    // acceptable for an evidence metric and preserves interior vertex fidelity.
    let mut expected_samples = 0u64;
    let mut covered_samples = 0u64;
    for segment in &segments {
        let length = (segment.x2 - segment.x1).hypot(segment.y2 - segment.y1);
        let divisions = length.ceil().max(1.0) as usize;
        for step in 0..=divisions {
            let fraction = step as f64 / divisions as f64;
            let sx = segment.x1 + (segment.x2 - segment.x1) * fraction;
            let sy = segment.y1 + (segment.y2 - segment.y1) * fraction;
            if sx < f64::from(x1)
                || sx >= f64::from(x2)
                || sy < f64::from(y1)
                || sy >= f64::from(y2)
            {
                continue;
            }
            expected_samples += 1;
            let cx = sx.round() as i32;
            let cy = sy.round() as i32;
            let left = (cx - tolerance_i32).max(x1 as i32);
            let right = (cx + tolerance_i32).min(x2 as i32 - 1);
            let top = (cy - tolerance_i32).max(y1 as i32);
            let bottom = (cy + tolerance_i32).min(y2 as i32 - 1);
            let mut covered = false;
            'search: for yy in top..=bottom {
                for xx in left..=right {
                    if (f64::from(xx) + 0.5 - sx).hypot(f64::from(yy) + 0.5 - sy) <= tolerance
                        && changed_mask[(yy as u32 * before.width + xx as u32) as usize]
                    {
                        covered = true;
                        break 'search;
                    }
                }
            }
            if covered {
                covered_samples += 1;
            }
        }
    }

    Ok(VisualShapeMatch {
        expected_samples,
        covered_samples,
        coverage_permille: rounded_permille(covered_samples, expected_samples),
        unexpected_changed_pixels,
        unexpected_permille: rounded_permille(unexpected_changed_pixels, total),
        tolerance_px: tolerance_px.ceil() as u32,
    })
}

/// Full-frame variant of [`diff_captured_images_region`].
pub fn diff_captured_images(
    before: &CapturedImage,
    after: &CapturedImage,
    threshold: u8,
) -> Result<VisualPixelDiff> {
    diff_captured_images_region(before, after, threshold, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with varied pixels and partial alpha, so resampling and
    /// encoding differences would show.
    fn gradient_frame(width: u32, height: u32) -> RgbaFrame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 7 % 256) as u8,
                    (y * 13 % 256) as u8,
                    ((x + y) * 3 % 256) as u8,
                    if (x + y) % 5 == 0 { 128 } else { 255 },
                ]);
            }
        }
        RgbaFrame {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn png_from_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = CapturedImage::Rgba(gradient_frame(300, 200));
        let png = frame.clone().into_png().unwrap();
        for max_dim in [0, 300, 1366, 120, 77] {
            let (bytes, w, h) = frame
                .clone()
                .encode(max_dim, ScreenshotEncoding::Png)
                .unwrap();
            let expected = resize_png_if_needed(&png, max_dim).unwrap();
            assert_eq!(bytes, expected, "max_dim {max_dim}");
            assert_eq!((w, h), png_dimensions(&expected).unwrap());
        }
    }

    #[test]
    fn jpeg_keeps_the_resized_dimensions() {
        for image in [
            CapturedImage::Rgba(gradient_frame(300, 200)),
            CapturedImage::Png(
                CapturedImage::Rgba(gradient_frame(300, 200))
                    .into_png()
                    .unwrap(),
            ),
        ] {
            let (bytes, w, h) = image
                .encode(150, ScreenshotEncoding::Jpeg { quality: 80 })
                .unwrap();
            assert_eq!((w, h), (150, 100));
            assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "JPEG SOI marker");
            let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (150, 100));
        }
    }

    #[test]
    fn encoded_image_mime_type_detects_png_and_jpeg_magic() {
        let png = CapturedImage::Rgba(gradient_frame(2, 2))
            .into_png()
            .unwrap();
        let jpeg = png_bytes_to_jpeg(&png, 85).unwrap();
        assert_eq!(encoded_image_mime_type(&png), Some("image/png"));
        assert_eq!(encoded_image_mime_type(&jpeg), Some("image/jpeg"));
        assert_eq!(encoded_image_mime_type(b"not an image"), None);
    }

    #[test]
    fn screenshot_encoding_defaults_to_png_and_validates_quality() {
        use serde_json::json;
        let parse = |format: Option<serde_json::Value>, quality: Option<serde_json::Value>| {
            ScreenshotEncoding::from_args("f", format.as_ref(), "q", quality.as_ref())
        };
        assert_eq!(parse(None, None), Ok(ScreenshotEncoding::Png));
        assert_eq!(parse(Some(json!("png")), None), Ok(ScreenshotEncoding::Png));
        assert_eq!(
            parse(Some(json!("jpeg")), None),
            Ok(ScreenshotEncoding::Jpeg {
                quality: DEFAULT_JPEG_QUALITY
            })
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(60))),
            Ok(ScreenshotEncoding::Jpeg { quality: 60 })
        );
        assert_eq!(
            parse(Some(json!("webp")), None),
            Err("f must be \"png\" or \"jpeg\", got \"webp\"".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(0))),
            Err("q must be an integer from 1 to 95, got 0".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(96))),
            Err("q must be an integer from 1 to 95, got 96".to_string())
        );
        let only_jpeg = Err("q applies only with f: \"jpeg\"".to_string());
        assert_eq!(parse(None, Some(json!(60))), only_jpeg);
        assert_eq!(parse(Some(json!("png")), Some(json!(60))), only_jpeg);
    }

    #[test]
    fn image_dimension_override_wins_and_legacy_cap_folds_with_ceiling() {
        // (configured, legacy max_dimension, max_image_dimension) -> max_dim
        for (configured, legacy, canonical, expected) in [
            // The canonical override wins outright, including 0 = native.
            (1568, None, Some(800), 800),
            (800, None, Some(1568), 1568),
            (1568, None, Some(0), 0),
            (1568, Some(400), Some(1200), 1200),
            (1024, Some(512), Some(2048), 2048),
            (1024, Some(512), Some(0), 0),
            // Without it, the tighter non-zero cap wins.
            (1024, Some(2048), None, 1024),
            (4096, Some(512), None, 512),
            (800, Some(1568), None, 800),
            (1568, Some(800), None, 800),
            // An unlimited (0) ceiling defers to the legacy cap.
            (0, Some(768), None, 768),
            // No per-call limit passes the ceiling through.
            (1600, None, None, 1600),
            (0, None, None, 0),
        ] {
            let limits = ImageDimensionLimits {
                configured,
                legacy_max_dimension: legacy,
                max_image_dimension: canonical,
            };
            assert_eq!(limits.resolve(), expected, "{limits:?}");
        }
    }

    #[test]
    fn png_dimensions_round_trip() {
        // Build a tiny 3x2 RGBA image then read its dimensions back.
        let rgba = vec![0xFFu8; 3 * 2 * 4];
        let png = encode_rgba_to_png(&rgba, 3, 2).expect("encode");
        let (w, h) = png_dimensions(&png).expect("dimensions");
        assert_eq!((w, h), (3, 2));
    }

    #[test]
    fn png_dimensions_rejects_non_png() {
        assert!(png_dimensions(&[0; 100]).is_err());
        assert!(png_dimensions(b"not a PNG file at all").is_err());
        assert!(png_dimensions(&[]).is_err());
    }

    #[test]
    fn resize_no_op_when_within_bound() {
        let rgba = vec![0u8; 10 * 10 * 4];
        let png = encode_rgba_to_png(&rgba, 10, 10).unwrap();
        let resized = resize_png_if_needed(&png, 100).unwrap();
        // Returned bytes should match the input exactly (no re-encode).
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_no_op_when_max_dim_zero() {
        let rgba = vec![0u8; 100 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 100, 100).unwrap();
        let resized = resize_png_if_needed(&png, 0).unwrap();
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_downscales_to_long_edge() {
        // 200x100 → max_dim=50 → 50x25 (long edge dictates).
        let rgba = vec![0u8; 200 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 200, 100).unwrap();
        let resized = resize_png_if_needed(&png, 50).unwrap();
        let (w, h) = png_dimensions(&resized).unwrap();
        assert_eq!(w, 50);
        assert_eq!(h, 25);
    }

    #[test]
    fn png_to_jpeg_strips_alpha() {
        let rgba = vec![0x80u8; 4 * 4 * 4];
        let png = encode_rgba_to_png(&rgba, 4, 4).unwrap();
        let jpeg = png_bytes_to_jpeg(&png, 80).unwrap();
        // JPEG file signature: FF D8 FF.
        assert_eq!(&jpeg[..3], &[0xFF, 0xD8, 0xFF]);
    }

    #[test]
    fn crosshair_returns_valid_png() {
        let rgba = vec![0u8; 40 * 40 * 4];
        let png = encode_rgba_to_png(&rgba, 40, 40).unwrap();
        let marked = crosshair_png_bytes(&png, 20.0, 20.0).unwrap();
        let (w, h) = png_dimensions(&marked).unwrap();
        assert_eq!((w, h), (40, 40));
    }

    #[test]
    fn crosshair_rejects_invalid_centers_instead_of_clamping_to_an_edge() {
        let png = encode_rgba_to_png(&vec![0u8; 40 * 40 * 4], 40, 40).unwrap();
        for point in [
            (-1.0, 20.0),
            (20.0, -1.0),
            (40.0, 20.0),
            (20.0, 40.0),
            (f64::NAN, 20.0),
            (20.0, f64::INFINITY),
        ] {
            assert!(crosshair_png_bytes(&png, point.0, point.1).is_err());
        }
        assert!(crosshair_png_bytes(&png, 0.0, 0.0).is_ok());
        assert!(crosshair_png_bytes(&png, 39.0, 39.0).is_ok());
    }

    #[test]
    fn bgra_to_png_swaps_channels() {
        // 1x1 BGRA pixel: B=10, G=20, R=30, A=40.
        let bgra = vec![10u8, 20, 30, 40];
        let png = encode_bgra_to_png(&bgra, 1, 1).unwrap();
        // Decode and check the RGBA bytes have R↔B swapped.
        let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&png)).unwrap();
        let mut decoded = vec![0u8; decoder.total_bytes() as usize];
        decoder.read_image(&mut decoded).unwrap();
        assert_eq!(decoded, vec![30u8, 20, 10, 40]); // RGBA: R=30, G=20, B=10, A=40
    }

    #[test]
    fn visual_diff_reports_changed_pixels_and_bounds() {
        let before = CapturedImage::Bgra(RgbaFrame {
            width: 3,
            height: 2,
            rgba: vec![0u8; 3 * 2 * 4],
        });
        let mut pixels = vec![0u8; 3 * 2 * 4];
        // Pixel (1,0): one channel changes by 40.
        pixels[4] = 40;
        // Pixel (2,1): below the default 25 threshold.
        let low = (2 + 3) * 4;
        pixels[low] = 20;
        let after = CapturedImage::Bgra(RgbaFrame {
            width: 3,
            height: 2,
            rgba: pixels,
        });
        let diff = diff_captured_images(&before, &after, 25).unwrap();
        assert_eq!(diff.total_pixels, 6);
        assert_eq!(diff.changed_pixels, 1);
        assert_eq!(diff.changed_bounds, Some([1, 0, 2, 1]));
        assert_eq!(diff.max_channel_delta, 40);
    }

    #[test]
    fn visual_diff_region_clips_and_reports_absolute_bounds() {
        let before = CapturedImage::Bgra(RgbaFrame {
            width: 5,
            height: 4,
            rgba: vec![0u8; 5 * 4 * 4],
        });
        let mut pixels = vec![0u8; 5 * 4 * 4];
        // Outside the clipped region: must be ignored.
        pixels[0] = 90;
        // Inside the clipped region at capture pixel (3,2).
        let inside = ((2 * 5 + 3) * 4) as usize;
        pixels[inside] = 80;
        let after = CapturedImage::Bgra(RgbaFrame {
            width: 5,
            height: 4,
            rgba: pixels,
        });
        let diff = diff_captured_images_region(&before, &after, 25, Some([2, 1, 9, 9])).unwrap();
        assert_eq!(diff.region, Some([2, 1, 5, 4]));
        assert_eq!((diff.width, diff.height), (3, 3));
        assert_eq!(diff.total_pixels, 9);
        assert_eq!(diff.changed_pixels, 1);
        assert_eq!(diff.changed_bounds, Some([3, 2, 4, 3]));
        assert!(diff_captured_images_region(&before, &after, 25, Some([9, 9, 10, 10])).is_err());
    }

    #[test]
    fn shape_match_separates_expected_stroke_coverage_from_unexpected_ink() {
        let before = CapturedImage::Bgra(RgbaFrame {
            width: 12,
            height: 8,
            rgba: vec![0u8; 12 * 8 * 4],
        });
        let mut pixels = vec![0u8; 12 * 8 * 4];
        // Expected horizontal stroke centered on row 2: changed pixels x=2..8.
        for x in 2..=8 {
            pixels[((2 * 12 + x) * 4) as usize] = 90;
        }
        // Unexpected connector/noise pixel far from the expected stroke.
        pixels[((6 * 12 + 9) * 4) as usize] = 90;
        let after = CapturedImage::Bgra(RgbaFrame {
            width: 12,
            height: 8,
            rgba: pixels,
        });
        let shape = shape_match_captured_images_region(
            &before,
            &after,
            25,
            None,
            &[vec![(1.0, 2.5), (9.0, 2.5)]],
            1.0,
        )
        .unwrap();
        assert!(shape.expected_samples >= 8, "{shape:?}");
        assert!(shape.covered_samples >= 7, "{shape:?}");
        assert!(shape.coverage_permille >= 750, "{shape:?}");
        assert_eq!(shape.unexpected_changed_pixels, 1);
        assert_eq!(shape.tolerance_px, 1);
    }

    #[test]
    fn shape_match_rejects_invalid_inputs() {
        let raw = CapturedImage::Bgra(RgbaFrame {
            width: 2,
            height: 2,
            rgba: vec![0u8; 2 * 2 * 4],
        });
        assert!(shape_match_captured_images_region(&raw, &raw, 25, None, &[], 1.0).is_err());
        assert!(
            shape_match_captured_images_region(&raw, &raw, 25, None, &[vec![(0.0, 0.0)]], 1.0,)
                .is_err()
        );
        assert!(shape_match_captured_images_region(
            &raw,
            &CapturedImage::Png(vec![]),
            25,
            None,
            &[vec![(0.0, 0.0), (1.0, 1.0)]],
            1.0,
        )
        .is_err());
        assert!(shape_match_captured_images_region(
            &raw,
            &raw,
            25,
            None,
            &[vec![(0.0, 0.0), (f64::NAN, 1.0)]],
            1.0,
        )
        .is_err());
    }

    #[test]
    fn visual_diff_rejects_size_mismatch_and_png_inputs() {
        let raw = CapturedImage::Bgra(RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        });
        let larger = CapturedImage::Bgra(RgbaFrame {
            width: 2,
            height: 1,
            rgba: vec![0; 8],
        });
        assert!(diff_captured_images(&raw, &larger, 25).is_err());
        assert!(diff_captured_images(&raw, &CapturedImage::Png(vec![]), 25).is_err());
    }
}
