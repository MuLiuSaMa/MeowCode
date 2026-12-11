//! read_file 的图片附件分支（对齐 `src/agent/tools.ts` 的 `attachOversizedImage` 与内联缩图）。
//!
//! 口径：
//! - 单张图片上限 4MB：超过就先试自动缩图（桌面端 nativeImage），缩不了就「卸载」成一句
//!   文字说明，而不是硬报错 —— 模型可以改用别的手段继续任务；
//! - 体积没超限也可能边长很大（4K 截图压得很小）：按长边 1568 再问一次缩图器，只有原图边长
//!   确实超限才替换；小图继续用原字节，避免无谓重编码。

use std::collections::HashMap;

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::js::{js_number, math_round, number_to_string, to_fixed, truthy};

/// read_file 能直接当图片交给模型的扩展名。
pub fn image_mime_by_ext() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        HashMap::from([
            (".png", "image/png"),
            (".jpg", "image/jpeg"),
            (".jpeg", "image/jpeg"),
            (".webp", "image/webp"),
            (".gif", "image/gif"),
        ])
    })
}

/// 单张图片上限：超过就自动缩图；缩不了则「卸载」并说明。
pub const MAX_IMAGE_BYTES: f64 = 4.0 * 1024.0 * 1024.0;
/// 图片长边上限：Anthropic 推荐的 1568px。
pub const MAX_IMAGE_EDGE: f64 = 1_568.0;

/// 交给缩图器的请求（Node 的 `{ path, maxBytes, maxEdge }`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ShrinkRequest {
    pub path: String,
    pub max_bytes: f64,
    pub max_edge: f64,
}

impl ShrinkRequest {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("path".to_owned(), json!(self.path));
        map.insert("maxBytes".to_owned(), js_number(self.max_bytes));
        map.insert("maxEdge".to_owned(), js_number(self.max_edge));
        Value::Object(map)
    }
}

/// 缩图器的返回值。字段与 Node 的 `shrinkImage` 完全对应（都可缺省）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShrinkResult {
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

impl ShrinkResult {
    fn data_is_truthy(&self) -> bool {
        self.data.as_deref().is_some_and(|data| !data.is_empty())
    }

    fn number(value: Option<f64>) -> f64 {
        value.unwrap_or(0.0)
    }

    fn truthy_number(value: Option<f64>) -> bool {
        value.is_some_and(|value| value != 0.0 && !value.is_nan())
    }
}

/// 缩图器：超限图片的自动降级路径（桌面端经 nativeImage 实现）。
pub trait ShrinkImage {
    /// `Err` 对应 Node 的「promise 抛错」，调用方各自决定怎么降级。
    fn shrink(&self, request: &ShrinkRequest) -> Result<ShrinkResult, String>;
}

fn ok_with_images(output: String, images: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(true));
    map.insert("output".to_owned(), json!(output));
    map.insert("images".to_owned(), Value::Array(images));
    Value::Object(map)
}

fn ok_text(output: String) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(true));
    map.insert("output".to_owned(), json!(output));
    Value::Object(map)
}

fn image_value(data: &str, mime_type: &str) -> Value {
    let mut map = Map::new();
    map.insert("data".to_owned(), json!(data));
    map.insert("mimeType".to_owned(), json!(mime_type));
    Value::Object(map)
}

/// 超限图片的降级路径。
pub fn attach_oversized_image(
    file: &str,
    name: &str,
    image_mime: &str,
    size: f64,
    shrink: Option<&dyn ShrinkImage>,
) -> Value {
    let limit_mb = math_round(MAX_IMAGE_BYTES / (1024.0 * 1024.0));
    let original_mb = to_fixed(size / (1024.0 * 1024.0), 1);

    let Some(shrink) = shrink else {
        return ok_text(format!(
            "Image {name} is {original_mb}MB, over the {}MB attach limit, and no image resizer is available in this environment. It was NOT attached. Downscale or crop it first and read it again.",
            number_to_string(limit_mb)
        ));
    };

    let request = ShrinkRequest {
        path: file.to_owned(),
        max_bytes: MAX_IMAGE_BYTES,
        max_edge: MAX_IMAGE_EDGE,
    };
    // 抛错等价于 `{ ok: false, error: message }`
    let result = shrink
        .shrink(&request)
        .unwrap_or_else(|message| ShrinkResult {
            ok: false,
            error: Some(message),
            ..ShrinkResult::default()
        });

    if result.ok && result.data_is_truthy() {
        let from = if ShrinkResult::truthy_number(result.original_width)
            && ShrinkResult::truthy_number(result.original_height)
        {
            format!(
                "{}x{} ",
                number_to_string(result.original_width.unwrap_or_default()),
                number_to_string(result.original_height.unwrap_or_default())
            )
        } else {
            String::new()
        };
        let to = if ShrinkResult::truthy_number(result.width)
            && ShrinkResult::truthy_number(result.height)
        {
            format!(
                "{}x{} ",
                number_to_string(result.width.unwrap_or_default()),
                number_to_string(result.height.unwrap_or_default())
            )
        } else {
            String::new()
        };
        let shrunk_mb = if ShrinkResult::truthy_number(result.bytes) {
            format!(
                "{}MB ",
                to_fixed(result.bytes.unwrap_or_default() / (1024.0 * 1024.0), 1)
            )
        } else {
            String::new()
        };
        let mime = result.mime_type.as_deref().unwrap_or(image_mime);
        // 注意：这里的缺省 MIME 是 image/png，不是原图的 MIME
        let attached_mime = result.mime_type.as_deref().unwrap_or("image/png");
        return ok_with_images(
            format!(
                "Image {name} was {original_mb}MB (over the {}MB limit); auto-downscaled from {from}to {to}({shrunk_mb}{mime}) and attached. Note it is a downscaled copy, not the original file.",
                number_to_string(limit_mb)
            ),
            vec![image_value(
                result.data.as_deref().unwrap_or_default(),
                attached_mime,
            )],
        );
    }

    let reason = match &result.error {
        Some(error) if !error.is_empty() => {
            format!(" and could not be downscaled automatically ({error})")
        }
        _ => String::new(),
    };
    ok_text(format!(
        "Image {name} is {original_mb}MB, over the {}MB attach limit{reason}. It was NOT attached. Downscale or crop it first (e.g. via run_command) and read it again.",
        number_to_string(limit_mb)
    ))
}

/// 体积没超限时的长边检查：只有原图边长确实超限才替换成缩图。
pub fn maybe_downscale_by_edge(
    file: &str,
    name: &str,
    image_mime: &str,
    shrink: &dyn ShrinkImage,
) -> Option<Value> {
    let request = ShrinkRequest {
        path: file.to_owned(),
        max_bytes: MAX_IMAGE_BYTES,
        max_edge: MAX_IMAGE_EDGE,
    };
    // `.catch(() => null)`：缩图器炸了就不替换，继续用原字节
    let shrunk = shrink.shrink(&request).ok()?;
    if !shrunk.ok || !shrunk.data_is_truthy() {
        return None;
    }
    let edge_exceeded = ShrinkResult::number(shrunk.original_width) > MAX_IMAGE_EDGE
        || ShrinkResult::number(shrunk.original_height) > MAX_IMAGE_EDGE;
    if !edge_exceeded {
        return None;
    }
    let from = if ShrinkResult::truthy_number(shrunk.original_width)
        && ShrinkResult::truthy_number(shrunk.original_height)
    {
        format!(
            "from {}x{} ",
            number_to_string(shrunk.original_width.unwrap_or_default()),
            number_to_string(shrunk.original_height.unwrap_or_default())
        )
    } else {
        String::new()
    };
    let to = if ShrinkResult::truthy_number(shrunk.width)
        && ShrinkResult::truthy_number(shrunk.height)
    {
        format!(
            "to {}x{} ",
            number_to_string(shrunk.width.unwrap_or_default()),
            number_to_string(shrunk.height.unwrap_or_default())
        )
    } else {
        String::new()
    };
    let bytes = if ShrinkResult::truthy_number(shrunk.bytes) {
        format!(
            "{}MB ",
            to_fixed(shrunk.bytes.unwrap_or_default() / (1024.0 * 1024.0), 1)
        )
    } else {
        String::new()
    };
    let mime = shrunk.mime_type.as_deref().unwrap_or(image_mime);
    Some(ok_with_images(
        format!(
            "Image {name} was auto-downscaled {from}{to}({bytes}{mime}) by long-edge limit and attached. Note it is a downscaled copy, not the original file."
        ),
        vec![image_value(
            shrunk.data.as_deref().unwrap_or_default(),
            mime,
        )],
    ))
}

/// 原字节直附：`Image <name> (<mime>, <size> bytes) is attached. Look at it directly.`
pub fn attach_original(
    file: &str,
    name: &str,
    image_mime: &str,
    size: f64,
) -> Result<Value, String> {
    let bytes = std::fs::read(file).map_err(|error| error.to_string())?;
    Ok(ok_with_images(
        format!(
            "Image {name} ({image_mime}, {} bytes) is attached. Look at it directly.",
            number_to_string(size)
        ),
        vec![image_value(
            &base64::engine::general_purpose::STANDARD.encode(bytes),
            image_mime,
        )],
    ))
}

/// `vision` 是否为真（Node 用的是 `imageMime && vision` 的真值判定）。
pub fn vision_enabled(vision: &Value) -> bool {
    truthy(vision)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(ShrinkResult);
    impl ShrinkImage for Fixed {
        fn shrink(&self, _request: &ShrinkRequest) -> Result<ShrinkResult, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn oversize_without_shrinker_is_unloaded_not_an_error() {
        let value = attach_oversized_image(
            "big.png",
            "big.png",
            "image/png",
            4.0 * 1024.0 * 1024.0 + 1.0,
            None,
        );
        assert_eq!(value["ok"], json!(true));
        assert!(
            value["output"]
                .as_str()
                .unwrap()
                .contains("no image resizer is available in this environment")
        );
    }

    #[test]
    fn oversize_with_shrinker_attaches_the_downscaled_copy() {
        let shrinker = Fixed(ShrinkResult {
            ok: true,
            data: Some("c2hydW5r".to_owned()),
            mime_type: Some("image/jpeg".to_owned()),
            width: Some(1568.0),
            height: Some(1176.0),
            bytes: Some(2.0 * 1024.0 * 1024.0),
            original_width: Some(4000.0),
            original_height: Some(3000.0),
            error: None,
        });
        let value = attach_oversized_image(
            "big.png",
            "big.png",
            "image/png",
            4.0 * 1024.0 * 1024.0 + 1.0,
            Some(&shrinker),
        );
        assert_eq!(
            value["output"].as_str().unwrap(),
            "Image big.png was 4.0MB (over the 4MB limit); auto-downscaled from 4000x3000 to 1568x1176 (2.0MB image/jpeg) and attached. Note it is a downscaled copy, not the original file."
        );
        assert_eq!(value["images"][0]["mimeType"], json!("image/jpeg"));
    }

    #[test]
    fn edge_check_only_replaces_when_the_original_exceeds_the_limit() {
        let small = Fixed(ShrinkResult {
            ok: true,
            data: Some("ZWRnZQ==".to_owned()),
            original_width: Some(1568.0),
            original_height: Some(1568.0),
            ..ShrinkResult::default()
        });
        assert!(maybe_downscale_by_edge("pic.png", "pic.png", "image/png", &small).is_none());

        let big = Fixed(ShrinkResult {
            ok: true,
            data: Some("ZWRnZQ==".to_owned()),
            original_width: Some(3840.0),
            original_height: Some(2160.0),
            width: Some(1568.0),
            height: Some(880.0),
            bytes: Some(1024.0 * 512.0),
            ..ShrinkResult::default()
        });
        let value = maybe_downscale_by_edge("pic.png", "pic.png", "image/png", &big).unwrap();
        assert!(value["output"].as_str().unwrap().starts_with(
            "Image pic.png was auto-downscaled from 3840x2160 to 1568x880 (0.5MB image/png)"
        ));
    }
}
