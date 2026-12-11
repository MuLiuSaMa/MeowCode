//! 超限图片自动缩图：`desktop/browser-host.cjs` 里 `shrinkImage`（Electron `nativeImage`）的
//! Rust 等价实现，供 [`crate::image::ShrinkImage`] 注入点使用。
//!
//! 口径与 Node 逐条对应：
//! - 缺省 `maxBytes = 4MiB`、`maxEdge = 1568`（请求里 `<= 0` / 非数时用缺省）；
//! - `.png` 结尾优先 PNG，其余优先 JPEG；`scale = min(1, maxEdge / max(w, h))`，先按该比例缩一版；
//! - 体积仍超限：最多 4 轮，每轮 `scale *= 0.7`、JPEG 质量 `max(50, q - 12)`；
//! - PNG 连缩两轮仍超限且更省 → 转 JPEG（质量沿用当前值，此时仍是 88）；
//! - 缩完还超限 → `ok: false` + `still too large after downscale (N bytes)`，不产出数据。
//!
//! 与 nativeImage 的已知差异：
//! - WebP 只解码不编码（nativeImage 也只暴露 `toPNG` / `toJPEG`，同样没有 WebP 编码）；
//! - 缩放用 [`image::imageops::FilterType::Lanczos3`]，是 Chromium `quality: "good"`
//!   （两遍双线性+精化）的近似，不是逐像素等价；
//! - 像素级编码结果取决于编码器实现（`image` 的 zune-jpeg / png 与 Skia 不同），
//!   同一张图压缩后的具体字节数会有出入。

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat};

use crate::image::{MAX_IMAGE_BYTES, MAX_IMAGE_EDGE, ShrinkImage, ShrinkRequest, ShrinkResult};

/// 缺省体积上限（↔ Node 的 `IMAGE_SHRINK_MAX_BYTES`）。
pub const DEFAULT_MAX_BYTES: f64 = MAX_IMAGE_BYTES;
/// 缺省长边上限（↔ Node 的 `IMAGE_SHRINK_MAX_EDGE`）。
pub const DEFAULT_MAX_EDGE: f64 = MAX_IMAGE_EDGE;
/// 首次 JPEG 编码质量（↔ Node 的 `quality = 88`）。
pub const JPEG_QUALITY: u8 = 88;
/// 每轮 JPEG 质量递减量（↔ Node 的 `quality - 12`）。
pub const JPEG_QUALITY_STEP: u8 = 12;
/// JPEG 质量下限（↔ Node 的 `Math.max(50, ...)`）。
pub const MIN_JPEG_QUALITY: u8 = 50;
/// 每轮边长缩放系数（↔ Node 的 `scale *= 0.7`）。
pub const SCALE_STEP: f64 = 0.7;
/// 最多再压几轮（↔ Node 的 `attempts < 4`）。
pub const MAX_ATTEMPTS: u32 = 4;
/// 解码失败 / 空图（↔ Node 的 `unsupported or unreadable image`）。
pub const UNREADABLE_ERROR: &str = "unsupported or unreadable image";

/// 基于 `image` crate 的缩图器：对应桌面端 `nativeImage` 的那条路径。
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeShrinker;

impl ShrinkImage for NativeShrinker {
    fn shrink(&self, request: &ShrinkRequest) -> Result<ShrinkResult, String> {
        let path = request.path.trim();
        if path.is_empty() {
            return Ok(failed("shrink_image requires a path"));
        }
        // `Number(x) > 0 ? x : 缺省`：NaN 与负数同样落到缺省
        let max_bytes = if request.max_bytes > 0.0 {
            request.max_bytes
        } else {
            DEFAULT_MAX_BYTES
        };
        let max_edge = if request.max_edge > 0.0 {
            request.max_edge
        } else {
            DEFAULT_MAX_EDGE
        };

        // nativeImage 按内容嗅探格式；读不到 / 解不开都归成「不可读」
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(failed(UNREADABLE_ERROR)),
        };
        let original = match image::load_from_memory(&bytes) {
            Ok(image) if image.width() > 0 && image.height() > 0 => image,
            _ => return Ok(failed(UNREADABLE_ERROR)),
        };

        let original_width = original.width();
        let original_height = original.height();
        let prefer_png = path.to_ascii_lowercase().ends_with(".png");
        let mut scale = (max_edge / f64::from(original_width.max(original_height))).min(1.0);
        // 缩放过滤器用 Lanczos3，作为 Chromium "good"（quality: "good"）的近似
        let resized = |ratio: f64| -> DynamicImage {
            if ratio < 1.0 {
                let width = ((f64::from(original_width) * ratio).round() as u32).max(1);
                let height = ((f64::from(original_height) * ratio).round() as u32).max(1);
                original.resize_exact(width, height, FilterType::Lanczos3)
            } else {
                original.clone()
            }
        };

        let mut current = resized(scale);
        let mut as_png = prefer_png;
        let mut quality = JPEG_QUALITY;
        let mut encoded = encode(&current, as_png, quality)?;
        let mut attempts = 0;
        while (encoded.len() as f64) > max_bytes && attempts < MAX_ATTEMPTS {
            attempts += 1;
            scale *= SCALE_STEP;
            current = resized(scale);
            if !as_png {
                quality = quality
                    .saturating_sub(JPEG_QUALITY_STEP)
                    .max(MIN_JPEG_QUALITY);
            }
            encoded = encode(&current, as_png, quality)?;
            // PNG 连缩两轮仍超限：多半是照片类内容，转 JPEG 更省
            if as_png && attempts >= 2 && (encoded.len() as f64) > max_bytes {
                as_png = false;
                encoded = encode(&current, false, quality)?;
            }
        }
        if (encoded.len() as f64) > max_bytes {
            return Ok(failed(&format!(
                "still too large after downscale ({} bytes)",
                encoded.len()
            )));
        }

        let width = current.width();
        let height = current.height();
        Ok(ShrinkResult {
            ok: true,
            data: Some(base64::engine::general_purpose::STANDARD.encode(&encoded)),
            mime_type: Some(if as_png { "image/png" } else { "image/jpeg" }.to_owned()),
            width: Some(f64::from(width)),
            height: Some(f64::from(height)),
            bytes: Some(encoded.len() as f64),
            original_width: Some(f64::from(original_width)),
            original_height: Some(f64::from(original_height)),
            error: None,
        })
    }
}

fn failed(error: &str) -> ShrinkResult {
    ShrinkResult {
        ok: false,
        error: Some(error.to_owned()),
        ..ShrinkResult::default()
    }
}

/// `current.toPNG()` / `current.toJPEG(quality)`：编码失败等价于 Node 的抛错。
fn encode(image: &DynamicImage, as_png: bool, quality: u8) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::new();
    if as_png {
        image
            .write_to(&mut std::io::Cursor::new(&mut buffer), ImageFormat::Png)
            .map_err(|error| error.to_string())?;
    } else {
        // JPEG 不支持 alpha：先落成 RGB（与 Skia 的 toJPEG 一致地丢掉透明通道）
        let rgb = image.to_rgb8();
        JpegEncoder::new_with_quality(std::io::Cursor::new(&mut buffer), quality)
            .write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use image::{ImageBuffer, Rgb, RgbImage};

    /// 临时文件：名字唯一，Drop 时尽力删除（断言 panic 也不留垃圾）。
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default();
            let unique = format!(
                "meow-native-shrink-{}-{nanos}-{}-{name}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            Self(std::env::temp_dir().join(unique))
        }

        fn path(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// 现场生成噪点图：PNG 压不动、体积够大，正好逼近超限路径。
    fn noise_image(width: u32, height: u32) -> RgbImage {
        ImageBuffer::from_fn(width, height, |x, y| {
            let mut value = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ 0x9e37_79b9;
            value ^= value >> 13;
            value = value.wrapping_mul(0x85eb_ca6b);
            value ^= value >> 16;
            Rgb([
                (value & 0xff) as u8,
                ((value >> 8) & 0xff) as u8,
                ((value >> 16) & 0xff) as u8,
            ])
        })
    }

    fn request(path: &str, max_bytes: f64, max_edge: f64) -> ShrinkRequest {
        ShrinkRequest {
            path: path.to_owned(),
            max_bytes,
            max_edge,
        }
    }

    fn decode(result: &ShrinkResult) -> Vec<u8> {
        let data = result.data.as_deref().expect("ok result carries data");
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("data is standard-alphabet base64 with padding")
    }

    #[test]
    fn shrinker_is_send_sync_default() {
        fn assert_bounds<T: Send + Sync + Default>() {}
        assert_bounds::<NativeShrinker>();
    }

    #[test]
    fn default_params_shrink_to_the_edge_limit() {
        let file = TempFile::new("big.png");
        let source = noise_image(3000, 1000);
        source.save_with_format(&file.0, ImageFormat::Png).unwrap();

        // 0 表示「用缺省」：maxBytes=4MiB、maxEdge=1568
        let result = NativeShrinker
            .shrink(&request(&file.path(), 0.0, 0.0))
            .unwrap();
        assert!(result.ok, "unexpected failure: {:?}", result.error);
        assert_eq!(result.original_width, Some(3000.0));
        assert_eq!(result.original_height, Some(1000.0));
        let width = result.width.unwrap();
        let height = result.height.unwrap();
        assert!(width <= 1568.0 && height <= 1568.0, "{width}x{height}");
        assert!(
            width >= 1000.0,
            "default budget should keep the long edge: {width}"
        );
        assert_eq!(result.mime_type.as_deref(), Some("image/png"));

        let encoded = decode(&result);
        assert_eq!(result.bytes, Some(encoded.len() as f64));
        let decoded = image::load_from_memory(&encoded).expect("payload decodes as an image");
        assert_eq!(
            (f64::from(decoded.width()), f64::from(decoded.height())),
            (width, height)
        );
    }

    #[test]
    fn tiny_budget_forces_extra_rounds() {
        let file = TempFile::new("huge.png");
        let source = noise_image(3000, 1000);
        source.save_with_format(&file.0, ImageFormat::Png).unwrap();

        // 512KiB 远小于首轮 PNG 体积，必然触发多轮降级
        let result = NativeShrinker
            .shrink(&request(&file.path(), 512.0 * 1024.0, 0.0))
            .unwrap();
        assert!(result.ok, "unexpected failure: {:?}", result.error);
        let encoded = decode(&result);
        assert_eq!(result.bytes, Some(encoded.len() as f64));
        assert!(encoded.len() as f64 <= 512.0 * 1024.0);
        assert!(
            result.width.unwrap() < 1568.0,
            "must shrink beyond the first pass"
        );
        image::load_from_memory(&encoded).expect("payload decodes as an image");
    }

    #[test]
    fn undecodable_file_is_reported_not_thrown() {
        let file = TempFile::new("not-an-image.png");
        std::fs::write(&file.0, b"definitely not an image").unwrap();

        let result = NativeShrinker
            .shrink(&request(&file.path(), 0.0, 0.0))
            .unwrap();
        assert!(!result.ok);
        assert_eq!(result.error.as_deref(), Some(UNREADABLE_ERROR));
        assert!(result.data.is_none());

        // 文件不存在同样落到「不可读」，而不是抛错
        let missing = TempFile::new("missing.png");
        let result = NativeShrinker
            .shrink(&request(&missing.path(), 0.0, 0.0))
            .unwrap();
        assert!(!result.ok);
        assert_eq!(result.error.as_deref(), Some(UNREADABLE_ERROR));
    }

    #[test]
    fn oversized_png_still_yields_a_usable_mime() {
        let file = TempFile::new("photo.png");
        let source = noise_image(3000, 1000);
        source.save_with_format(&file.0, ImageFormat::Png).unwrap();

        let result = NativeShrinker
            .shrink(&request(&file.path(), 512.0 * 1024.0, 0.0))
            .unwrap();
        assert!(result.ok, "unexpected failure: {:?}", result.error);
        let encoded = decode(&result);
        let format = image::guess_format(&encoded).expect("payload has a sniffable format");
        let mime = result.mime_type.as_deref().unwrap();
        // PNG 内容宽裕就留 PNG，照片类被转 JPEG —— 两者都得和实际字节一致
        match format {
            ImageFormat::Png => assert_eq!(mime, "image/png"),
            ImageFormat::Jpeg => assert_eq!(mime, "image/jpeg"),
            other => panic!("unexpected output format: {other:?}"),
        }
        assert!(result.width.unwrap() >= 1.0 && result.height.unwrap() >= 1.0);
    }
}
