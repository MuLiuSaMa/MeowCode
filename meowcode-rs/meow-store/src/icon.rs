//! 图标文件与 data URL 的共用工具：技能图标、市场插件的本地图标 sidecar 都走这里。
//!
//! 社区插件的源码是单文件 `<plugins>/<id>.ts`，安装时图标另存为 `<plugins>/<id>.icon.<ext>`。
//! 插件加载器只读这个 sidecar，不联网；市场列表/安装器负责把字节写进来。

use std::path::{Path, PathBuf};

use base64::Engine;

/// 图标文件的字节上限（与技能图标一致，↔ `buf.length > 64 * 1024`）。
pub const MAX_ICON_BYTES: usize = 64 * 1024;

/// 插件 sidecar 支持的扩展名；顺序即查找优先级。
pub const PLUGIN_ICON_EXTENSIONS: [&str; 7] = ["svg", "png", "jpg", "jpeg", "webp", "gif", "ico"];

pub fn mime_for_extension(extension: &str) -> Option<&'static str> {
    Some(match extension.to_ascii_lowercase().as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn extension_of(name: &str) -> String {
    basename(name)
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 图标名必须是安全的插件 id（会拼进文件名），拒绝路径分隔符与 Windows 保留字符。
fn safe_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
}

/// `data:<mime>;base64,<payload>`，与 `buf.toString("base64")` 一致。
pub fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// 反向解析本模块生成的 data URL；不是 base64 data URL 或超过图标上限时回 `None`。
pub fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let (head, payload) = url.split_once(',')?;
    if !head.starts_with("data:") || !head.ends_with(";base64") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return None;
    }
    Some(bytes)
}

/// 读一个图标文件并转成 data URL；缺失、空文件、超限、未知扩展名都回 `None`。
pub fn read_file_data_url(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_ICON_BYTES as u64 {
        return None;
    }
    let extension = path.extension()?.to_str()?;
    let mime = mime_for_extension(extension)?;
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return None;
    }
    Some(data_url(mime, &bytes))
}

/// 插件 sidecar 的路径（用图标原文件名取扩展名）。
pub fn plugin_icon_path(plugins_dir: &Path, id: &str, icon_name: &str) -> Option<PathBuf> {
    if !safe_plugin_id(id) {
        return None;
    }
    let extension = extension_of(icon_name);
    mime_for_extension(&extension)?;
    Some(plugins_dir.join(format!("{id}.icon.{extension}")))
}

/// 按扩展名优先级找已安装插件的图标并转 data URL。
pub fn plugin_icon_data_url(plugins_dir: &Path, id: &str) -> Option<String> {
    PLUGIN_ICON_EXTENSIONS.iter().find_map(|extension| {
        read_file_data_url(&plugins_dir.join(format!("{id}.icon.{extension}")))
    })
}

/// 写插件图标 sidecar：内容未变不落盘（避免插件宿主文件监听反复重载），同时清掉
/// 其他扩展名的旧图标，保证「一个插件只有一张图标」。
pub fn write_plugin_icon(plugins_dir: &Path, id: &str, icon_name: &str, bytes: &[u8]) -> bool {
    let Some(target) = plugin_icon_path(plugins_dir, id, icon_name) else {
        return false;
    };
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return false;
    }
    if std::fs::create_dir_all(plugins_dir).is_err() {
        return false;
    }
    let unchanged = std::fs::read(&target)
        .ok()
        .is_some_and(|existing| existing == bytes);
    if !unchanged && std::fs::write(&target, bytes).is_err() {
        return false;
    }
    let keep = target
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    for extension in PLUGIN_ICON_EXTENSIONS {
        if extension == keep {
            continue;
        }
        let _ = std::fs::remove_file(plugins_dir.join(format!("{id}.icon.{extension}")));
    }
    true
}

/// 删除插件的所有图标 sidecar（卸载/被其他来源覆盖时调用）。
pub fn clear_plugin_icon(plugins_dir: &Path, id: &str) {
    if !safe_plugin_id(id) {
        return;
    }
    for extension in PLUGIN_ICON_EXTENSIONS {
        let _ = std::fs::remove_file(plugins_dir.join(format!("{id}.icon.{extension}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-icon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn data_url_round_trips() {
        let url = data_url("image/png", b"png");
        assert_eq!(url, "data:image/png;base64,cG5n");
        assert_eq!(decode_data_url(&url).unwrap(), b"png");
        assert!(decode_data_url("not-a-data-url").is_none());
    }

    #[test]
    fn plugin_icon_sidecar_write_read_and_clear() {
        let dir = temp_dir("plugin");
        assert!(write_plugin_icon(&dir, "demo", "icon.svg", b"<svg/>"));
        assert_eq!(
            plugin_icon_data_url(&dir, "demo").unwrap(),
            "data:image/svg+xml;base64,PHN2Zy8+"
        );
        // 换扩展名：旧 svg 被清掉，避免加载器优先读到过期图标
        assert!(write_plugin_icon(&dir, "demo", "cover.png", b"png"));
        assert!(!dir.join("demo.icon.svg").exists());
        assert_eq!(
            plugin_icon_data_url(&dir, "demo").unwrap(),
            "data:image/png;base64,cG5n"
        );
        clear_plugin_icon(&dir, "demo");
        assert!(plugin_icon_data_url(&dir, "demo").is_none());
    }

    #[test]
    fn plugin_icon_rejects_unsafe_ids_and_bad_sizes() {
        let dir = temp_dir("unsafe");
        assert!(!write_plugin_icon(&dir, "../demo", "icon.svg", b"<svg/>"));
        assert!(!write_plugin_icon(&dir, "demo", "icon.txt", b"x"));
        assert!(!write_plugin_icon(
            &dir,
            "demo",
            "icon.svg",
            &vec![b'x'; MAX_ICON_BYTES + 1]
        ));
        assert!(!write_plugin_icon(&dir, "demo", "icon.svg", b""));
        assert!(read_file_data_url(&dir.join("missing.svg")).is_none());
    }
}
