//! 插件写路径的落盘层：插件数据（`/plugins/<id>/storage` 的磁盘那一半）。
//!
//! 对应 Node 的 `src/plugins/storage.ts`（`createPluginStorage`）：每插件一个
//! `~/.meowcode/plugin-data/<pluginId>.json`，整文件读写、同目录 tmp + rename 原子替换、
//! 进程内按实例缓存读。
//!
//! # 为什么叫 install.rs 却放 storage
//!
//! 插件的**安装 / 卸载**落盘已经在 `meow-marketplace::install`（官方 / 社区 / 第三方 /
//! 手动导入与卸载，`fixtures/marketplace-write/` 的 50 条契约覆盖），本模块只补上尚未迁移的
//! 插件写路径。`/plugins/<id>/storage` 是 `/plugins/*` 里唯一一条不依赖 Node 插件系统内存态的
//! 写路由：存在 / 启用看 `MEOWCODE_PLUGINS` 与磁盘清单，`storage` 权限看 `plugin.json`，
//! 其余全是这一个 JSON 文件。侧车路由表只做精确路径匹配，带 id 的路径暂不转发，所以这里先
//! 把落盘语义钉住，路由层只差一张参数化路由表。
//!
//! # 与 Node 对齐的点
//!
//! - 文件名净化：`pluginId.replace(/[^a-zA-Z0-9._-]/g, "_")`，空串落成 `_`（按 UTF-16 码元，
//!   一个非 BMP 字符会变成两个下划线）；
//! - 文件内容 `JSON.stringify(data, null, 2)`：两空格缩进、**没有结尾换行**、`undefined`
//!   不出现（调用方传的就是 JSON 值）；
//! - 写临时文件 `<file>.<pid>.tmp` 再 rename；目录不存在时先建；
//! - `delete` 对不存在的键**不写盘**（Node 的 `if (!(key in data)) return`）；
//! - 读失败（缺失 / 坏 JSON / 权限）一律当 `{}`，错误不外抛；
//! - 对象键序按 JS 规则：整数下标键升序在前，其余保持插入顺序。

use std::path::{Path, PathBuf};

use meow_store::harness_document::node_json;
use serde_json::{Map, Value};

/// 插件 id → 数据文件名（↔ `sanitizeId`）。
pub fn sanitize_plugin_id(plugin_id: &str) -> String {
    let mut out = String::with_capacity(plugin_id.len());
    for unit in plugin_id.encode_utf16() {
        let allowed = matches!(unit, 0x2D | 0x2E | 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A);
        if allowed {
            out.push(char::from_u32(u32::from(unit)).unwrap_or('_'));
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// `~/.meowcode/plugin-data/<sanitize(id)>.json`。
pub fn plugin_data_file(home_dir: &Path, plugin_id: &str) -> PathBuf {
    home_dir
        .join(".meowcode")
        .join("plugin-data")
        .join(format!("{}.json", sanitize_plugin_id(plugin_id)))
}

/// 一个插件的命名空间 KV（↔ `createPluginStorage(pluginId, homeDir)` 的返回值）。
#[derive(Debug, Clone)]
pub struct PluginData {
    file: PathBuf,
    data: Option<Map<String, Value>>,
}

impl PluginData {
    pub fn open(home_dir: &Path, plugin_id: &str) -> Self {
        Self {
            file: plugin_data_file(home_dir, plugin_id),
            data: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// `GET ?key=`：缺失返回 `None`（HTTP 层落成 `{ ok: true }`）。
    pub fn get(&mut self, key: &str) -> Option<Value> {
        self.load().get(key).cloned()
    }

    /// `POST {key,value}`：写盘后返回。
    pub fn set(&mut self, key: &str, value: Value) -> std::io::Result<()> {
        self.load().insert(key.to_owned(), value);
        self.flush()
    }

    /// `DELETE ?key=`：键不存在时**不写盘**（与 Node 一致）。
    pub fn delete(&mut self, key: &str) -> std::io::Result<()> {
        let data = self.load();
        if !data.contains_key(key) {
            return Ok(());
        }
        data.remove(key);
        self.flush()
    }

    /// `JSON.stringify(data, null, 2)` 的当前快照（调试 / 测试）。
    pub fn snapshot(&mut self) -> String {
        node_json(&Value::Object(self.load().clone()), Some(2))
    }

    fn load(&mut self) -> &mut Map<String, Value> {
        if self.data.is_none() {
            let data = std::fs::read(&self.file)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|value| match value {
                    Value::Object(map) => Some(map),
                    _ => None,
                })
                .unwrap_or_default();
            self.data = Some(data);
        }
        self.data.as_mut().expect("data 已在上面填入")
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let Some(data) = self.data.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = node_json(&Value::Object(ordered(data)), Some(2));
        let tmp = self.file.with_file_name(format!(
            "{}.{}.tmp",
            self.file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "plugin-data.json".to_owned()),
            std::process::id()
        ));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.file)
    }
}

/// JSON.stringify 的键序：整数下标键升序在前，其余保持插入顺序（↔ JS 对象的属性枚举顺序）。
fn ordered(data: &Map<String, Value>) -> Map<String, Value> {
    let mut indices: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::new();
    for (key, value) in data {
        match array_index(key) {
            Some(index) => indices.push((index, key, value)),
            None => rest.push((key, value)),
        }
    }
    indices.sort_by_key(|(index, _, _)| *index);
    let mut out = Map::new();
    for (_, key, value) in indices {
        out.insert(key.clone(), value.clone());
    }
    for (key, value) in rest {
        out.insert(key.clone(), value.clone());
    }
    out
}

/// `CanonicalNumericIndexString` 的子集：`"0"` / `"12"`（不含前导零、不超过 2^32-2）。
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|value| *value < u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_sanitized_like_the_node_regex() {
        assert_eq!(sanitize_plugin_id("demo.plugin-1_a"), "demo.plugin-1_a");
        assert_eq!(sanitize_plugin_id("a/b c"), "a_b_c");
        assert_eq!(sanitize_plugin_id(""), "_");
        // 非 BMP 字符在 UTF-16 里是两个码元，各换一个下划线
        assert_eq!(sanitize_plugin_id("插件"), "__");
        assert_eq!(sanitize_plugin_id("\u{1F600}"), "__");
    }

    #[test]
    fn integer_like_keys_come_first_in_ascending_order() {
        let mut data = Map::new();
        data.insert("b".to_owned(), Value::from(1));
        data.insert("10".to_owned(), Value::from(2));
        data.insert("2".to_owned(), Value::from(3));
        let ordered = ordered(&data);
        assert_eq!(
            ordered.keys().cloned().collect::<Vec<_>>(),
            vec!["2", "10", "b"]
        );
    }
}
