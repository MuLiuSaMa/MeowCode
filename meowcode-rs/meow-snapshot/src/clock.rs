//! 时钟与回滚 id：Node 端这两样都是不确定量（`Date.now()` / `Math.random()`），
//! 契约回放必须能注入。
//!
//! - [`Clock`] 给 GC 的「journal 是否超过 7 天」、journal 的 `createdAt`、回滚 id 的
//!   时间前缀用；生产实现是 [`SystemClock`]。
//! - [`RewindIds`] 生成 `plan-<base36 毫秒>-<8 位>` 与 `rw-<base36 毫秒>-<8 位>`。
//!   Node 的后缀来自 `Math.random().toString(36).slice(2, 10)`；这里只要求形状与唯一性，
//!   契约测试用脚本化实现回放 Node 录下的同一串值。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 可注入的毫秒时钟（`Date.now()`）。
pub trait Clock {
    fn now_ms(&self) -> i64;
}

/// 生产用时钟。
#[derive(Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or_default()
    }
}

/// 回滚 id 的来源。
pub trait RewindIds {
    /// `plan-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
    fn next_plan_id(&mut self, now_ms: i64) -> String;
    /// `rw-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
    fn next_rewind_id(&mut self, now_ms: i64) -> String;
}

/// 生产用 id：进程内随机种子 + 计数器 + 纳秒。
#[derive(Default)]
pub struct RandomIds {
    state: RandomState,
    counter: AtomicU64,
}

impl RandomIds {
    fn suffix(&self) -> String {
        let count = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let mut hasher = self.state.build_hasher();
        hasher.write_u64(count);
        hasher.write_u128(nanos);
        let value = hasher.finish();
        let encoded = base36_u64(value);
        let mut suffix: String = encoded.chars().rev().take(8).collect();
        while suffix.len() < 8 {
            suffix.push('0');
        }
        suffix
    }
}

impl RewindIds for RandomIds {
    fn next_plan_id(&mut self, now_ms: i64) -> String {
        format!("plan-{}-{}", base36_i64(now_ms), self.suffix())
    }

    fn next_rewind_id(&mut self, now_ms: i64) -> String {
        format!("rw-{}-{}", base36_i64(now_ms), self.suffix())
    }
}

/// `Number.prototype.toString(36)`（非负整数）。
pub fn base36_u64(value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut value = value;
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).expect("base36 只含 ASCII")
}

/// `Date.now().toString(36)`：毫秒时间戳非负；负值按 JS 的 `(-n).toString(36)` 加负号。
pub fn base36_i64(value: i64) -> String {
    if value < 0 {
        format!("-{}", base36_u64(value.unsigned_abs()))
    } else {
        base36_u64(value as u64)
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
    fn iso_timestamps_match_to_iso_string() {
        assert_eq!(format_iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso_millis(1_767_225_600_123),
            "2026-01-01T00:00:00.123Z"
        );
        assert_eq!(
            format_iso_millis(1_709_164_800_000),
            "2024-02-29T00:00:00.000Z"
        );
    }

    #[test]
    fn base36_matches_number_to_string() {
        assert_eq!(base36_i64(0), "0");
        assert_eq!(base36_i64(35), "z");
        assert_eq!(base36_i64(36), "10");
        assert_eq!(base36_i64(1_767_225_600_123), "mjuohs3f");
        assert_eq!(base36_u64(u64::MAX).len(), 13);
    }

    #[test]
    fn random_ids_have_the_node_shape_and_differ() {
        let mut ids = RandomIds::default();
        let first = ids.next_rewind_id(1_767_225_600_123);
        let second = ids.next_rewind_id(1_767_225_600_123);
        let plan = ids.next_plan_id(1_767_225_600_123);
        assert_ne!(first, second);
        assert!(first.starts_with("rw-mjuohs3f-"));
        assert!(plan.starts_with("plan-mjuohs3f-"));
        assert_eq!(first.len(), "rw-".len() + 8 + 1 + 8);
    }
}
