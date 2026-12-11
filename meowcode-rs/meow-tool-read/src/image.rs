//! 图片附件与超限降级（对齐 `src/agent/tools.ts` 的 `IMAGE_MIME_BY_EXT` / `attachOversizedImage`）。
//!
//! 超限图片先试自动缩图；不可用或失败则「卸载」成一段可操作的文字说明，
//! 而不是硬报错——模型可以改用别的手段（缩放 / 裁剪后再读）继续任务。

use std::path::Path;

use base64::Engine as _;

use crate::jsutil::{number_to_string, to_fixed_1};
use crate::result::{ToolImage, ToolResult};

/// `read_file` 能直接当图片交给模型的扩展名（键含点、已小写）。
pub const IMAGE_MIME_BY_EXT: [(&str, &str); 5] = [
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".webp", "image/webp"),
    (".gif", "image/gif"),
];

/// 单张图片上限：超过就自动缩图；缩不了则「卸载」并说明。
pub const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// 图片长边上限：Anthropic 推荐的 1568px；小图不重编码，大图按这个边长缩。
pub const MAX_IMAGE_EDGE: f64 = 1_568.0;

/// 缩图请求（对应 Node 的 `{ path, maxBytes, maxEdge }`）。
#[derive(Debug, Clone)]
pub struct ShrinkRequest<'a> {
    pub path: &'a Path,
    pub max_bytes: u64,
    pub max_edge: f64,
}

/// 缩图结果（对应 Node `shrinkImage` 的 resolve 值）。
#[derive(Debug, Clone, Default)]
pub struct ShrinkOutcome {
    pub ok: bool,
    pub data: Option<String>,
    pub mime_type: Option<String>,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub bytes: Option<f64>,
    pub original_width: Option<f64>,
    pub original_height: Option<f64>,
    pub error: Option<String>,
}

impl ShrinkOutcome {
    /// Node 的 `.catch(error => ({ ok: false, error: message }))`。
    pub fn rejected(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            ..Self::default()
        }
    }
}

/// 桌面端经 nativeImage 实现的缩图器。
pub trait ShrinkImage {
    /// `Err(message)` 对应 Promise reject（调用方一律吞掉转成「卸载」分支）。
    fn shrink(&self, request: &ShrinkRequest<'_>) -> Result<ShrinkOutcome, String>;
}

impl<F> ShrinkImage for F
where
    // 显式 HRTB：请求里借用了路径与 `ShrinkRequest<'b>` 的生命周期，
    // 写成 `Fn(&ShrinkRequest<'_>)` 会被推断成某个具体生命周期而拒绝闭包
    F: for<'a, 'b> Fn(&'a ShrinkRequest<'b>) -> Result<ShrinkOutcome, String>,
{
    fn shrink(&self, request: &ShrinkRequest<'_>) -> Result<ShrinkOutcome, String> {
        self(request)
    }
}

fn mime_for_ext(extension: &str) -> Option<&'static str> {
    IMAGE_MIME_BY_EXT
        .iter()
        .find(|(key, _)| *key == extension)
        .map(|(_, mime)| *mime)
}

/// JS 的 `a && b` 数字真值判定：0 / NaN 都是假。
fn truthy(value: Option<f64>) -> bool {
    value.is_some_and(|number| number != 0.0 && !number.is_nan())
}

fn megabytes(bytes: f64) -> String {
    to_fixed_1(bytes / (1024.0 * 1024.0))
}

/// `attachOversizedImage`。
pub fn attach_oversized_image(
    file: &Path,
    name: &str,
    image_mime: &str,
    size: u64,
    shrink: Option<&dyn ShrinkImage>,
) -> ToolResult {
    let limit_mb = (MAX_IMAGE_BYTES as f64 / (1024.0 * 1024.0)).round();
    let original_mb = megabytes(size as f64);
    let Some(shrink) = shrink else {
        return ToolResult::ok_output(
            format!(
                "Image {name} is {original_mb}MB, over the {limit_mb}MB attach limit, and no image resizer is available in this environment. It was NOT attached. Downscale or crop it first and read it again."
            ),
            true,
        );
    };

    let result = shrink
        .shrink(&ShrinkRequest {
            path: file,
            max_bytes: MAX_IMAGE_BYTES,
            max_edge: MAX_IMAGE_EDGE,
        })
        .unwrap_or_else(ShrinkOutcome::rejected);

    if result.ok && result.data.is_some() {
        let from = if truthy(result.original_width) && truthy(result.original_height) {
            format!(
                "{}x{} ",
                number_to_string(result.original_width.unwrap_or_default()),
                number_to_string(result.original_height.unwrap_or_default())
            )
        } else {
            String::new()
        };
        let to = if truthy(result.width) && truthy(result.height) {
            format!(
                "{}x{} ",
                number_to_string(result.width.unwrap_or_default()),
                number_to_string(result.height.unwrap_or_default())
            )
        } else {
            String::new()
        };
        let shrunk_mb = if truthy(result.bytes) {
            format!("{}MB ", megabytes(result.bytes.unwrap_or_default()))
        } else {
            String::new()
        };
        let mime = result
            .mime_type
            .clone()
            .unwrap_or_else(|| image_mime.to_owned());
        let output = format!(
            "Image {name} was {original_mb}MB (over the {limit_mb}MB limit); auto-downscaled from {from}to {to}({shrunk_mb}{mime}) and attached. Note it is a downscaled copy, not the original file."
        );
        // 注意：这里的缺省 MIME 是 image/png，与文案里的 imageMime 不同（Node 原文如此）
        return ToolResult::ok_output(output, true).with_images(vec![ToolImage {
            data: result.data.clone().unwrap_or_default(),
            mime_type: result
                .mime_type
                .clone()
                .unwrap_or_else(|| "image/png".to_owned()),
        }]);
    }

    let reason = match &result.error {
        Some(error) => format!(" and could not be downscaled automatically ({error})"),
        None => String::new(),
    };
    ToolResult::ok_output(
        format!(
            "Image {name} is {original_mb}MB, over the {limit_mb}MB attach limit{reason}. It was NOT attached. Downscale or crop it first (e.g. via run_command) and read it again."
        ),
        true,
    )
}

/// 体积没超限但长边可能很大：只有原图边长确实超限才替换；小图继续用原字节。
///
/// 返回 `Some` 表示用了缩图结果；`None` 表示继续走「原字节直附」。
pub fn try_long_edge_shrink(
    file: &Path,
    name: &str,
    image_mime: &str,
    shrink: Option<&dyn ShrinkImage>,
) -> Option<ToolResult> {
    let shrink = shrink?;
    // Node 的 `.catch(() => null)`：失败一律当作没缩图
    let shrunk = shrink
        .shrink(&ShrinkRequest {
            path: file,
            max_bytes: MAX_IMAGE_BYTES,
            max_edge: MAX_IMAGE_EDGE,
        })
        .ok()?;
    if !shrunk.ok || shrunk.data.is_none() {
        return None;
    }
    let edge_exceeded = shrunk.original_width.unwrap_or(0.0) > MAX_IMAGE_EDGE
        || shrunk.original_height.unwrap_or(0.0) > MAX_IMAGE_EDGE;
    if !edge_exceeded {
        return None;
    }
    let from = if truthy(shrunk.original_width) && truthy(shrunk.original_height) {
        format!(
            "from {}x{} ",
            number_to_string(shrunk.original_width.unwrap_or_default()),
            number_to_string(shrunk.original_height.unwrap_or_default())
        )
    } else {
        String::new()
    };
    let to = if truthy(shrunk.width) && truthy(shrunk.height) {
        format!(
            "to {}x{} ",
            number_to_string(shrunk.width.unwrap_or_default()),
            number_to_string(shrunk.height.unwrap_or_default())
        )
    } else {
        String::new()
    };
    let bytes = if truthy(shrunk.bytes) {
        format!("{}MB ", megabytes(shrunk.bytes.unwrap_or_default()))
    } else {
        String::new()
    };
    let mime = shrunk
        .mime_type
        .clone()
        .unwrap_or_else(|| image_mime.to_owned());
    Some(
        ToolResult::ok_output(
            format!(
                "Image {name} was auto-downscaled {from}{to}({bytes}{mime}) by long-edge limit and attached. Note it is a downscaled copy, not the original file."
            ),
            true,
        )
        .with_images(vec![ToolImage {
            data: shrunk.data.clone().unwrap_or_default(),
            mime_type: mime,
        }]),
    )
}

/// `bytes.toString("base64")`。
pub fn base64_standard(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `IMAGE_MIME_BY_EXT[path.extname(file).toLowerCase()]`。
pub fn image_mime_for(file: &Path) -> Option<&'static str> {
    let extension = crate::jsutil::node_extname(&file.to_string_lossy()).to_lowercase();
    mime_for_ext(&extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_lookup_is_case_insensitive() {
        assert_eq!(image_mime_for(Path::new("a.PNG")), Some("image/png"));
        assert_eq!(image_mime_for(Path::new("a.jpeg")), Some("image/jpeg"));
        assert_eq!(image_mime_for(Path::new("a.txt")), None);
        assert_eq!(image_mime_for(Path::new(".png")), None);
    }

    #[test]
    fn without_a_resizer_the_image_is_unloaded_with_a_hint() {
        let result =
            attach_oversized_image(Path::new("a.png"), "a.png", "image/png", 5_000_000, None);
        assert!(result.ok());
        assert_eq!(
            result.output(),
            "Image a.png is 4.8MB, over the 4MB attach limit, and no image resizer is available in this environment. It was NOT attached. Downscale or crop it first and read it again."
        );
    }

    #[test]
    fn a_failing_resizer_mentions_its_error() {
        let shrink =
            |_: &ShrinkRequest<'_>| -> Result<ShrinkOutcome, String> { Err("boom".into()) };
        let result = attach_oversized_image(
            Path::new("a.png"),
            "a.png",
            "image/png",
            5_000_000,
            Some(&shrink),
        );
        assert!(
            result
                .output()
                .contains("could not be downscaled automatically (boom)")
        );
    }

    #[test]
    fn a_successful_resize_attaches_the_downscale() {
        let shrink = |_: &ShrinkRequest<'_>| {
            Ok(ShrinkOutcome {
                ok: true,
                data: Some("ZGF0YQ==".into()),
                mime_type: Some("image/jpeg".into()),
                width: Some(800.0),
                height: Some(600.0),
                bytes: Some(1_048_576.0),
                original_width: Some(3200.0),
                original_height: Some(2400.0),
                error: None,
            })
        };
        let result = attach_oversized_image(
            Path::new("a.png"),
            "a.png",
            "image/png",
            5_000_000,
            Some(&shrink),
        );
        assert_eq!(
            result.output(),
            "Image a.png was 4.8MB (over the 4MB limit); auto-downscaled from 3200x2400 to 800x600 (1.0MB image/jpeg) and attached. Note it is a downscaled copy, not the original file."
        );
        assert_eq!(
            result.to_json_string(),
            r#"{"ok":true,"output":"Image a.png was 4.8MB (over the 4MB limit); auto-downscaled from 3200x2400 to 800x600 (1.0MB image/jpeg) and attached. Note it is a downscaled copy, not the original file.","images":[{"data":"ZGF0YQ==","mimeType":"image/jpeg"}]}"#
        );
    }

    #[test]
    fn a_small_image_is_not_replaced_by_the_resizer() {
        let shrink = |_: &ShrinkRequest<'_>| {
            Ok(ShrinkOutcome {
                ok: true,
                data: Some("eA==".into()),
                original_width: Some(100.0),
                original_height: Some(80.0),
                ..ShrinkOutcome::default()
            })
        };
        assert!(
            try_long_edge_shrink(Path::new("a.png"), "a.png", "image/png", Some(&shrink)).is_none()
        );
    }
}
