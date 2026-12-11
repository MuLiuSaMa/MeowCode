//! 会话写入用到的两个不确定量：条目 id 与时钟。
//!
//! Node 端 `newEntryId()` 是 `randomUUID().replace(/-/g, "").slice(0, 16)`，`createdAt` /
//! `timestamp` 是 `new Date().toISOString()`——都是随机的。契约测试要逐字节比对文件，所以这两
//! 个必须能注入：录制脚本给 Node 打补丁（`crypto.randomUUID` + `globalThis.Date`），Rust 这边
//! 用脚本化的 [`IdSource`] / [`Clock`] 回放同一串值。
//!
//! 默认实现（[`RandomIds`] / [`SystemClock`]）是生产用的；它们只保证「够随机 / 够准」，不参与
//! 契约。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::JsString;

/// id 的来源。拆成 `next_uuid` 是因为 Node 端有三种消费者共用同一个 `randomUUID()`：
/// 会话头 id、条目 id（`newEntryId()`）、原子写的临时文件名后缀。
pub trait IdSource {
    /// `randomUUID()` 的等价物。
    fn next_uuid(&mut self) -> String;

    /// `newEntryId()`：`randomUUID()` 去掉连字符后取前 16 个码元。
    fn next_entry_id(&mut self) -> String {
        entry_id_from_uuid(&self.next_uuid())
    }
}

/// `newEntryId()` 的纯函数部分。
pub fn entry_id_from_uuid(uuid: &str) -> String {
    let units: Vec<u16> = uuid.encode_utf16().filter(|unit| *unit != 0x2D).collect();
    let sliced = JsString::new(units).slice_to(16);
    sliced.to_string_lossy()
}

/// 生产用的 id：进程内随机种子 + 计数器 + 纳秒，凑成 UUID v4 的形状。
///
/// 不是 CSPRNG——条目 id 只要求「一条会话里不撞」，Node 用 `randomUUID()` 是因为它顺手。
pub struct RandomIds {
    state: RandomState,
    counter: u64,
}

impl Default for RandomIds {
    fn default() -> Self {
        Self {
            state: RandomState::new(),
            counter: 0,
        }
    }
}

impl IdSource for RandomIds {
    fn next_uuid(&mut self) -> String {
        self.counter += 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let mut high = self.state.build_hasher();
        high.write_u64(self.counter);
        high.write_u128(nanos);
        let mut low = self.state.build_hasher();
        low.write_u64(self.counter.rotate_left(17));
        low.write_u128(nanos.rotate_left(7) ^ 0x9E37_79B9_7F4A_7C15);
        format_uuid_v4(high.finish(), low.finish())
    }
}

/// 把两个 64 位哈希拼成 UUID v4 形状（版本位与变体位按规范填）。
fn format_uuid_v4(high: u64, low: u64) -> String {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&high.to_be_bytes());
    bytes[8..].copy_from_slice(&low.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 时钟：只提供 `new Date().toISOString()` 这一个形状。
pub trait Clock {
    fn now_iso(&mut self) -> String;
}

/// 生产用的时钟：系统时间，毫秒精度（与 `toISOString()` 同口径）。
#[derive(Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_iso(&mut self) -> String {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or_default();
        format_iso_millis(millis)
    }
}

/// `new Date(millis).toISOString()`：固定 3 位小数、UTC、`Z` 结尾。
pub fn format_iso_millis(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let rest = millis.rem_euclid(86_400_000);
    // Howard Hinnant 的 civil_from_days：把 Unix 天数换成公历年 / 月 / 日
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };

    let hours = rest / 3_600_000;
    let minutes = (rest % 3_600_000) / 60_000;
    let seconds = (rest % 60_000) / 1000;
    let millis_part = rest % 1000;
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis_part:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_id_drops_dashes_and_keeps_sixteen_units() {
        assert_eq!(
            entry_id_from_uuid("00000001-0000-4000-8000-000000000000"),
            "0000000100004000"
        );
        assert_eq!(entry_id_from_uuid("short"), "short");
    }

    #[test]
    fn iso_timestamps_match_to_iso_string() {
        assert_eq!(format_iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso_millis(1_767_225_600_123),
            "2026-01-01T00:00:00.123Z"
        );
        // 闰年 2 月 29 日
        assert_eq!(
            format_iso_millis(1_709_164_800_000),
            "2024-02-29T00:00:00.000Z"
        );
    }

    #[test]
    fn random_ids_look_like_uuid_v4_and_differ() {
        let mut ids = RandomIds::default();
        let first = ids.next_uuid();
        let second = ids.next_uuid();
        assert_ne!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(first.as_bytes()[14], b'4');
        assert_eq!(ids.next_entry_id().len(), 16);
    }
}
