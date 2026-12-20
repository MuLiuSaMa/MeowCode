//! 会话历史投影：`GET /session/messages` 的 Rust 版。
//!
//! 对应 Node 端 `SessionStore` 的 8 个投影 getter（`src/agent/session-store.ts`）：
//! `messagesForClient`、`lastCompaction`、`compactionPoints`、`checkpoints`、
//! `turnFileChangeGroups`、`turnDurations`、`usageSamples`、`lastCompactionQuality`。
//! 它们都只是「会话 JSONL 里的条目」的纯函数，所以 Rust 侧读磁盘原样即可重算。
//!
//! 「当前会话」取自 Node 落盘的 `state.json`（`lastSessionFile`）：Node 每次激活会话都会写它。
//! 只服务当前会话还有一层保证——Node 加载会话时补写的恢复条目（比如中断回合的 turn_end）
//! 此时已经在磁盘上，Rust 读到的就是补写之后的文件。
//!
//! 载荷是多态的消息结构（文本、分块、工具调用、思考块……），这里原样透传 JSON，
//! 不建类型：一致性由契约测试守（`meow-server/tests/contract.rs`）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use meow_protocol::SessionMessagesResponse;

/// JS 的数字在 JSON 里是「能写成整数就写成整数」：12.0 输出 `12`。serde 对 f64 会输出 `12.0`，
/// 所以算出来的数值统一经过这里。
fn number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

fn kind(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// 条目里存在这个键就取它的值。JS 侧 `entry.x` 对缺失键给出 undefined、序列化时被省略，
/// 而 JSON `null` 会原样输出——所以「不存在」与「null」要区分。
fn field<'a>(entry: &'a Value, key: &str) -> Option<&'a Value> {
    entry.get(key)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(_) => true,
    }
}

fn text_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// `entry.x ?? 0`：缺失或 null 都是 0。
fn number_or_zero(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

/// `countDiffStats()`：以 `+ ` 开头的行计新增、以 `- ` 开头的行计删除。
fn count_diff_stats(diff: &str) -> (f64, f64) {
    let mut added = 0.0;
    let mut removed = 0.0;
    for line in diff.split('\n') {
        if line.starts_with("+ ") {
            added += 1.0;
        } else if line.starts_with("- ") {
            removed += 1.0;
        }
    }
    (added, removed)
}

// ---- JS 的 Date：会话里的时间戳都是 toISOString() 的产物，只需 ISO 8601 ----

/// 全是 ASCII 数字才解析；非数字、非 ASCII 一律 `None`（对应 JS 的 NaN）。
fn digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Howard Hinnant 的算法：公历日期 → 自 1970-01-01 起的天数
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// `Date.parse()` 的 ISO 8601 子集：`YYYY-MM-DD`、`YYYY-MM-DDTHH:mm:ss[.sss]`，
/// 时区缺省按 UTC（JS 对不带时区的日期时间按本地时间解释；会话里的时间戳一律带 `Z`）。
/// 解析不了返回 `None`，对应 JS 的 NaN。全程按字节比较：输入可能不是合法的日期文本。
fn parse_iso_date(text: &str) -> Option<f64> {
    let bytes = text.trim().as_bytes();
    let split = bytes
        .iter()
        .position(|byte| *byte == b'T' || *byte == b't')
        .unwrap_or(bytes.len());
    let (date, rest) = (
        &bytes[..split],
        if split < bytes.len() {
            &bytes[split + 1..]
        } else {
            &[][..]
        },
    );
    if date.len() != 10 || date[4] != b'-' || date[7] != b'-' {
        return None;
    }
    let year = digits(&date[..4])?;
    let month = digits(&date[5..7])?;
    let day = digits(&date[8..10])?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (mut hour, mut minute, mut second, mut millisecond, mut offset_minutes) =
        (0i64, 0i64, 0i64, 0i64, 0i64);
    if !rest.is_empty() {
        if rest.len() < 8 || rest[2] != b':' || rest[5] != b':' {
            return None;
        }
        hour = digits(&rest[..2])?;
        minute = digits(&rest[3..5])?;
        second = digits(&rest[6..8])?;
        if hour > 24 || minute > 59 || second > 59 {
            return None;
        }
        let mut index = 8;
        if rest.get(index) == Some(&b'.') {
            let start = index + 1;
            let mut end = start;
            while end < rest.len() && rest[end].is_ascii_digit() {
                end += 1;
            }
            let taken = (end - start).min(3);
            if end == start {
                return None;
            }
            // 超过毫秒的精度直接截断，JS 也是丢掉
            millisecond = digits(&rest[start..start + taken])? * 10i64.pow(3 - taken as u32);
            index = end;
        }
        let zone = &rest[index..];
        match zone {
            b"" | b"Z" | b"z" => {}
            [sign, tail @ ..] if *sign == b'+' || *sign == b'-' => {
                let (hours, minutes) = if tail.len() == 5 {
                    if tail[2] != b':' {
                        return None;
                    }
                    (digits(&tail[..2])?, digits(&tail[3..5])?)
                } else if tail.len() == 2 || tail.len() == 4 {
                    (digits(&tail[..2])?, digits(&tail[2..]).unwrap_or(0))
                } else {
                    return None;
                };
                // 本地时间 = UTC + 偏移，所以换回 UTC 要减去偏移
                let signed = hours * 60 + minutes;
                offset_minutes = if *sign == b'-' { signed } else { -signed };
            }
            _ => return None,
        }
    }
    let days = days_from_civil(year, month, day);
    let millis = ((days * 24 + hour) * 60 + minute) * 60_000
        + second * 1_000
        + millisecond
        + offset_minutes * 60_000;
    Some(millis as f64)
}

/// `new Date(ms).toISOString()`：`YYYY-MM-DDTHH:mm:ss.sssZ`，毫秒截断。
///
/// `pub(crate)`：`memory` 模块要用它把 `stat.mtime` 格式化成 Node 那样的 ISO 串。
pub(crate) fn iso_string(milliseconds: f64) -> Option<String> {
    if !milliseconds.is_finite() || milliseconds.abs() >= 8.64e15 {
        return None;
    }
    let truncated = milliseconds.trunc() as i64;
    let (days, millis_of_day) = (
        truncated.div_euclid(86_400_000),
        truncated.rem_euclid(86_400_000),
    );
    let (year, month, day) = civil_from_days(days);
    let (year_prefix, year) = if (0..=9999).contains(&year) {
        (String::new(), year)
    } else {
        // 扩展年份：JS 输出 +010000-… / -000001-…
        (
            if year < 0 {
                "-".to_owned()
            } else {
                "+".to_owned()
            },
            year.abs(),
        )
    };
    Some(format!(
        "{year_prefix}{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        millis_of_day / 3_600_000,
        (millis_of_day / 60_000) % 60,
        (millis_of_day / 1_000) % 60,
        millis_of_day % 1_000
    ))
}

// ---- 投影 ----

fn count_message_index(entry: &Value, message_count: &mut f64) -> bool {
    if kind(entry) == "message" {
        *message_count += 1.0;
        return true;
    }
    false
}

/// 一个回合里按文件累计的改动：文件按首次出现的顺序。
type FileStats<'a> = Vec<(&'a str, f64, f64)>;

/// 正在累积的回合：turnId 与它下面各文件的增删行数。
struct TurnAccumulator<'a> {
    turn_id: &'a str,
    stats: FileStats<'a>,
}

/// 按回合聚合的文件改动：turn_start 开新组、file_change 累加、turn_end 定稿。
/// 没有 turn_end 的回合（进程崩溃）不出组。
///
/// 公开给 `meow-core` 的压缩提交复用（`commitCompaction` 的「已读/已改文件」注记要按
/// 最近 3 个回合累加净改动）。
pub fn turn_file_change_groups(entries: &[Value]) -> Vec<Value> {
    let mut checkpoint_by_turn: HashMap<&str, (&Value, bool)> = HashMap::new();
    for entry in entries.iter().filter(|entry| kind(entry) == "checkpoint") {
        if let Some(turn_id) = text_of(field(entry, "turnId")).filter(|id| !id.is_empty()) {
            checkpoint_by_turn.insert(
                turn_id,
                (
                    field(entry, "id").unwrap_or(&Value::Null),
                    truthy(field(entry, "snapshot")),
                ),
            );
        }
    }

    let mut groups = Vec::new();
    let mut message_count = 0.0;
    let mut current: Option<TurnAccumulator<'_>> = None;
    for entry in entries {
        if count_message_index(entry, &mut message_count) {
            continue;
        }
        match kind(entry) {
            "turn_start" => {
                current = Some(TurnAccumulator {
                    turn_id: text_of(field(entry, "turnId")).unwrap_or_default(),
                    stats: Vec::new(),
                });
            }
            "file_change" => {
                let (added, removed) =
                    count_diff_stats(text_of(field(entry, "diff")).unwrap_or_default());
                if let Some(current) = current.as_mut() {
                    let path = text_of(field(entry, "path")).unwrap_or_default();
                    if let Some((_, existing_added, existing_removed)) = current
                        .stats
                        .iter_mut()
                        .find(|(existing, _, _)| *existing == path)
                    {
                        *existing_added += added;
                        *existing_removed += removed;
                    } else {
                        current.stats.push((path, added, removed));
                    }
                }
            }
            "turn_end" => {
                let ended_turn = text_of(field(entry, "turnId")).unwrap_or_default();
                if let Some(TurnAccumulator { turn_id, stats }) = &current
                    && *turn_id == ended_turn
                    && !stats.is_empty()
                {
                    let checkpoint = checkpoint_by_turn.get(ended_turn);
                    let mut group = Map::new();
                    group.insert("turnId".to_owned(), Value::from(ended_turn));
                    group.insert("messageIndex".to_owned(), number(message_count));
                    if let Some((id, _)) = checkpoint {
                        group.insert("checkpointId".to_owned(), (*id).clone());
                    }
                    group.insert(
                        "canRewind".to_owned(),
                        Value::from(checkpoint.is_some_and(|(_, has_snapshot)| *has_snapshot)),
                    );
                    group.insert(
                        "files".to_owned(),
                        Value::Array(
                            stats
                                .iter()
                                .map(|(path, added, removed)| {
                                    let mut file = Map::new();
                                    file.insert("path".to_owned(), Value::from(*path));
                                    file.insert("added".to_owned(), number(*added));
                                    file.insert("removed".to_owned(), number(*removed));
                                    Value::Object(file)
                                })
                                .collect(),
                        ),
                    );
                    groups.push(Value::Object(group));
                }
                current = None;
            }
            _ => {}
        }
    }
    groups
}

/// 按回合的运行耗时：首个 turn_start → 末个 turn_end 的墙钟差。
/// interrupted 轮的 turn_end 是下次启动时补写的，改用轮内最后一次活动时间作为终点。
fn turn_durations(entries: &[Value]) -> Vec<Value> {
    let mut start_at: HashMap<&str, f64> = HashMap::new();
    let mut last_activity_at: HashMap<&str, f64> = HashMap::new();
    let mut usage_by_turn: HashMap<&str, [f64; 4]> = HashMap::new();
    let mut groups: Vec<(&str, Value)> = Vec::new();
    let mut open_turn_id: Option<&str> = None;
    let mut message_count = 0.0;

    let timestamp_of = |entry: &Value| -> f64 {
        match field(entry, "timestamp").and_then(Value::as_str) {
            Some(text) => parse_iso_date(text).unwrap_or(f64::NAN),
            None => f64::NAN,
        }
    };

    for entry in entries {
        // 会话头部没有 timestamp；其余条目都有
        let ts = timestamp_of(entry);
        let turn_id = || text_of(field(entry, "turnId")).filter(|id| !id.is_empty());
        if kind(entry) == "usage" {
            // 旧记录没有 source：视为主对话；标题/压缩/建议等不计入回合用量
            let source = field(entry, "source");
            let is_chat = match source {
                None | Some(Value::Null) => true,
                Some(Value::String(value)) => value == "chat",
                Some(_) => false,
            };
            if let Some(id) = turn_id().filter(|_| is_chat) {
                let accumulator = usage_by_turn.entry(id).or_insert([0.0; 4]);
                accumulator[0] += number_or_zero(field(entry, "inputTokens"));
                accumulator[1] += number_or_zero(field(entry, "outputTokens"));
                accumulator[2] += number_or_zero(field(entry, "cacheReadTokens"));
                accumulator[3] += number_or_zero(field(entry, "cacheWriteTokens"));
            }
        }
        if kind(entry) == "turn_end" {
            let Some(ended_turn) = turn_id() else {
                continue;
            };
            let Some(start) = start_at.get(ended_turn) else {
                continue;
            };
            let interrupted = field(entry, "status").and_then(Value::as_str) == Some("interrupted");
            let end = if interrupted {
                last_activity_at
                    .get(ended_turn)
                    .copied()
                    .unwrap_or(f64::NAN)
            } else {
                ts
            };
            let duration = end - start;
            open_turn_id = None;
            if !duration.is_finite() || duration < 0.0 {
                continue;
            }
            let mut group = Map::new();
            group.insert("turnId".to_owned(), Value::from(ended_turn));
            group.insert("messageIndex".to_owned(), number(message_count));
            group.insert("durationMs".to_owned(), number(duration));
            group.insert(
                "status".to_owned(),
                field(entry, "status").cloned().unwrap_or(Value::Null),
            );
            group.insert(
                "endedAt".to_owned(),
                iso_string(end).map(Value::String).unwrap_or(Value::Null),
            );
            if let Some(usage) = usage_by_turn.get(ended_turn) {
                if usage.iter().any(|value| *value != 0.0) {
                    let mut totals = Map::new();
                    totals.insert("inputTokens".to_owned(), number(usage[0]));
                    totals.insert("outputTokens".to_owned(), number(usage[1]));
                    totals.insert("cacheReadTokens".to_owned(), number(usage[2]));
                    totals.insert("cacheWriteTokens".to_owned(), number(usage[3]));
                    totals.insert("totalTokens".to_owned(), number(usage[0] + usage[1]));
                    group.insert("usage".to_owned(), Value::Object(totals));
                }
            }
            let group = Value::Object(group);
            // 同 turnId 可能有多段 turn_end：保留最后一段（首尾差），原地替换
            match groups.iter_mut().find(|(id, _)| *id == ended_turn) {
                Some((_, existing)) => *existing = group,
                None => groups.push((ended_turn, group)),
            }
            continue;
        }
        count_message_index(entry, &mut message_count);
        if kind(entry) == "turn_start" {
            let Some(started_turn) = turn_id() else {
                continue;
            };
            if ts.is_finite() {
                start_at.entry(started_turn).or_insert(ts);
            }
            open_turn_id = Some(started_turn);
            if ts.is_finite() {
                let last = last_activity_at.entry(started_turn).or_insert(ts);
                *last = last.max(ts);
            }
            continue;
        }
        if let Some(open) = open_turn_id {
            if ts.is_finite() {
                let last = last_activity_at.entry(open).or_insert(ts);
                *last = last.max(ts);
            }
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// 所有检查点，按时间线位置；messageIndex 与 messages 对齐（分隔线定位）。
fn checkpoints(entries: &[Value]) -> Vec<Value> {
    let mut points = Vec::new();
    let mut message_count = 0.0;
    for entry in entries {
        if count_message_index(entry, &mut message_count) || kind(entry) != "checkpoint" {
            continue;
        }
        let snapshot = field(entry, "snapshot");
        let mut point = Map::new();
        point.insert(
            "id".to_owned(),
            field(entry, "id").cloned().unwrap_or(Value::Null),
        );
        point.insert(
            "timestamp".to_owned(),
            field(entry, "timestamp").cloned().unwrap_or(Value::Null),
        );
        for key in ["label", "auto", "turnId"] {
            // label / turnId 是真值才带；auto 是「存在才带」（false 也要输出）
            if let Some(value) = field(entry, key) {
                if key == "auto" || truthy(Some(value)) {
                    point.insert(key.to_owned(), value.clone());
                }
            }
        }
        point.insert(
            "fileChanges".to_owned(),
            field(entry, "fileChanges").cloned().unwrap_or(Value::Null),
        );
        point.insert("messageIndex".to_owned(), number(message_count));
        if let Some(snapshot) = snapshot.filter(|value| truthy(Some(value))) {
            point.insert("snapshot".to_owned(), snapshot.clone());
        }
        point.insert("hasSnapshot".to_owned(), Value::from(truthy(snapshot)));
        // `entry.snapshot?.count ?? 0`：没有快照、或 count 缺失 / 为 null，都是 0
        let file_count = snapshot
            .and_then(|value| value.get("count"))
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(Value::from(0));
        point.insert("fileCount".to_owned(), file_count);
        points.push(Value::Object(point));
    }
    points
}

/// 所有压缩点（含未完成/中断的）。旧文件只有 compaction_summary，按摘要条目位置视为已完成。
fn compaction_points(entries: &[Value]) -> Vec<(Option<String>, f64, Value, Option<Value>)> {
    // (id, messageIndex, status, summary)
    let mut points: Vec<(Option<String>, f64, Value, Option<Value>)> = Vec::new();
    let mut started: HashMap<&str, usize> = HashMap::new();
    let mut message_count = 0.0;
    for entry in entries {
        if count_message_index(entry, &mut message_count) {
            continue;
        }
        let compaction_id = || text_of(field(entry, "compactionId")).filter(|id| !id.is_empty());
        match kind(entry) {
            "compaction_started" => {
                let index = points.len();
                let explicit = field(entry, "messageIndex").and_then(Value::as_f64);
                // 配对表借用条目里的 id；点里存一份 owned 的
                let raw_id = compaction_id();
                if let Some(raw) = raw_id {
                    started.insert(raw, index);
                }
                points.push((
                    raw_id.map(ToOwned::to_owned),
                    explicit.unwrap_or(message_count),
                    Value::from("interrupted"),
                    None,
                ));
            }
            "compaction_summary" | "native_compaction" => {
                let summary = field(entry, "summary").cloned();
                let mut attached = false;
                for point in points.iter_mut().rev() {
                    if point.0.is_some() && point.3.is_none() {
                        point.3 = summary.clone();
                        attached = true;
                        break;
                    }
                    if point.3.is_some() {
                        break;
                    }
                }
                if !attached {
                    points.push((None, message_count, Value::from("completed"), summary));
                }
            }
            "compaction_end" => {
                if let Some(index) = compaction_id().and_then(|id| started.get(id)) {
                    points[*index].2 = field(entry, "status").cloned().unwrap_or(Value::Null);
                }
            }
            _ => {}
        }
    }
    points
}

fn last_compaction(points: &[(Option<String>, f64, Value, Option<Value>)]) -> Value {
    for (_, message_index, _, summary) in points.iter().rev() {
        if let Some(summary) = summary {
            let mut point = Map::new();
            point.insert("messageIndex".to_owned(), number(*message_index));
            point.insert("summary".to_owned(), summary.clone());
            return Value::Object(point);
        }
    }
    Value::Null
}

/// 最近的主对话模型调用样本（时间正序）：只收报告过缓存读取的样本，取最后 30 条。
fn usage_samples(entries: &[Value]) -> Vec<Value> {
    let mut samples = Vec::new();
    for entry in entries.iter().filter(|entry| kind(entry) == "usage") {
        // 旧记录没有 source：视为主对话
        let source = field(entry, "source");
        let is_chat = matches!(source, None | Some(Value::Null))
            || source.and_then(Value::as_str) == Some("chat");
        if !is_chat {
            continue;
        }
        let Some(cache_read) = field(entry, "cacheReadTokens").and_then(Value::as_f64) else {
            continue;
        };
        let Some(input) = field(entry, "inputTokens")
            .and_then(Value::as_f64)
            .filter(|value| *value > 0.0)
        else {
            continue;
        };
        let mut sample = Map::new();
        sample.insert("inputTokens".to_owned(), number(input));
        sample.insert(
            "outputTokens".to_owned(),
            number(number_or_zero(field(entry, "outputTokens"))),
        );
        sample.insert("cacheReadTokens".to_owned(), number(cache_read));
        if let Some(rate) = field(entry, "tokensPerSecond").and_then(Value::as_f64) {
            sample.insert("tokensPerSecond".to_owned(), number(rate));
        }
        samples.push(Value::Object(sample));
    }
    let skip = samples.len().saturating_sub(30);
    samples.split_off(skip)
}

fn last_compaction_quality(entries: &[Value]) -> Value {
    entries
        .iter()
        .rev()
        .find(|entry| kind(entry) == "compaction_quality")
        .cloned()
        .unwrap_or(Value::Null)
}

/// `state.json` 里记的最后活动会话：Node 每次激活会话都会写。只认会话目录顶层的 `.jsonl`。
pub fn current_session_file(sessions_dir: &Path) -> Option<PathBuf> {
    let bytes = fs::read(sessions_dir.join("state.json")).ok()?;
    let state: Value = serde_json::from_slice(&bytes).ok()?;
    let last = state.get("lastSessionFile")?.as_str()?;
    let path = Path::new(last);
    let name = path.file_name()?.to_str()?;
    if !name.ends_with(".jsonl") || path.parent()? != sessions_dir {
        return None;
    }
    Some(path.to_path_buf())
}

/// 会话文件读成「投影要用的形态」。消息条目只留一个占位（其余投影靠它数 messageIndex），
/// 消息体本身零拷贝地拼成 JSON 文本：它占会话文件的绝大部分，解析成树再深拷贝是这里
/// 唯一值得避免的开销（实测那样并不比 Node 快）。文件是 JSON.stringify 写的，
/// 原样透传与 Node 解析后重新序列化的结果逐字节相同。
struct SessionLines {
    entries: Vec<Value>,
    messages_json: String,
}

/// 只借不拷：消息体与落盘引用都是输入文本里的切片。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageEntry<'a> {
    #[serde(default, borrow)]
    message: Option<&'a RawValue>,
    #[serde(default, borrow)]
    image_refs: Option<&'a RawValue>,
    #[serde(default, borrow)]
    document_refs: Option<&'a RawValue>,
}

/// 消息对象顶层的内联资产：落盘的条目不带，旧会话 / 内存条目才会带。
#[derive(Deserialize)]
struct InlineAssets<'a> {
    #[serde(default, borrow)]
    images: Option<&'a RawValue>,
    #[serde(default, borrow)]
    documents: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct EntryType<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
}

/// JSON 数组原文是不是非空的。只看开头几个字符，不为它分配。
fn raw_array_non_empty(raw: Option<&RawValue>) -> bool {
    let Some(text) = raw.map(|raw| raw.get().trim()) else {
        return false;
    };
    let mut chars = text.strip_prefix('[').map(|rest| rest.chars());
    match chars.as_mut() {
        Some(chars) => chars.find(|c| !c.is_whitespace()) != Some(']'),
        None => false,
    }
}

/// 需要改写消息对象时的慢路径（只有带内联资产的少量消息会走到）：解析、增删键、重新序列化。
fn rewrite_message(
    raw: &str,
    drop_inline_assets: bool,
    image_refs: Option<&RawValue>,
    document_refs: Option<&RawValue>,
) -> Option<String> {
    let mut message: Value = serde_json::from_str(raw).ok()?;
    let object = message.as_object_mut()?;
    if drop_inline_assets {
        object.remove("images");
        object.remove("documents");
    }
    for (key, refs) in [("imageRefs", image_refs), ("documentRefs", document_refs)] {
        if raw_array_non_empty(refs) {
            let refs: Value = serde_json::from_str(refs?.get()).ok()?;
            object.insert(key.to_owned(), refs);
        }
    }
    Some(message.to_string())
}

/// 一条 message 条目回放时的样子（`messagesForClient` 的逐条版）：
/// 剥掉内联资产的 base64、带上落盘引用。`None` 表示这条不是合法的 message 条目。
fn client_message_json(line: &str) -> Option<String> {
    let entry: MessageEntry = serde_json::from_str(line).ok()?;
    let raw = entry.message?.get();
    if !raw.starts_with('{') {
        // Node 端对非对象的消息会直接抛错；这里原样透传，不让整条历史失败
        return Some(raw.to_owned());
    }
    let assets: InlineAssets = serde_json::from_str(raw).ok()?;
    let drop_inline_assets =
        raw_array_non_empty(assets.images) || raw_array_non_empty(assets.documents);
    let has_refs =
        raw_array_non_empty(entry.image_refs) || raw_array_non_empty(entry.document_refs);
    if !drop_inline_assets && !has_refs {
        return Some(raw.to_owned());
    }
    if !drop_inline_assets {
        // 只追加引用：在右花括号前拼上去，不必解析整条消息
        // inner 是花括号之间的部分（空对象时为空串）
        let inner = &raw[1..raw.len() - 1];
        let separator = if inner.trim().is_empty() { "" } else { "," };
        let mut out = String::with_capacity(raw.len() + 128);
        out.push('{');
        out.push_str(inner);
        out.push_str(separator);
        let mut first = true;
        for (key, refs) in [
            ("imageRefs", entry.image_refs),
            ("documentRefs", entry.document_refs),
        ] {
            if raw_array_non_empty(refs) {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&format!("\"{key}\":{}", refs?.get()));
            }
        }
        out.push('}');
        return Some(out);
    }
    rewrite_message(raw, true, entry.image_refs, entry.document_refs)
}

fn read_entries(path: &Path) -> Option<SessionLines> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let mut entries = Vec::new();
    let mut messages_json = String::from("[");
    let mut first_message = true;
    let placeholder = Value::Object(Map::from_iter([(
        "type".to_owned(),
        Value::from("message"),
    )]));
    // 撕裂/坏行静默跳过；Node 端要求第一条成功解析的条目是会话头，否则整个文件无效
    for line in content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry_type) = serde_json::from_str::<EntryType>(line) else {
            continue;
        };
        if entry_type.kind == Some("message") {
            if let Some(message) = client_message_json(line) {
                if !first_message {
                    messages_json.push(',');
                }
                first_message = false;
                messages_json.push_str(&message);
                entries.push(placeholder.clone());
                continue;
            }
        }
        // 其余条目（会话头、回合、检查点、用量……）本来就小，照常解析成树
        if let Ok(entry) = serde_json::from_str::<Value>(line) {
            entries.push(entry);
        }
    }
    messages_json.push(']');
    if entries.first().is_none_or(|entry| kind(entry) != "session") {
        return None;
    }
    Some(SessionLines {
        entries,
        messages_json,
    })
}

/// 从会话文件重算 `/session/messages` 的响应，直接产出 JSON 文本。文件不是合法会话时返回 `None`。
pub fn project(path: &Path) -> Option<String> {
    let lines = read_entries(path)?;
    let entries = &lines.entries;
    let points = compaction_points(entries);
    // 输出时去掉内部用来配对的 id：由 compaction_started 开出的点键序是 messageIndex, status, summary
    let compactions = points
        .iter()
        .map(|(id, message_index, status, summary)| {
            let mut point = Map::new();
            point.insert("messageIndex".to_owned(), number(*message_index));
            if id.is_none() {
                if let Some(summary) = summary {
                    point.insert("summary".to_owned(), summary.clone());
                }
            }
            point.insert("status".to_owned(), status.clone());
            if id.is_some() {
                if let Some(summary) = summary {
                    point.insert("summary".to_owned(), summary.clone());
                }
            }
            Value::Object(point)
        })
        .collect::<Vec<_>>();
    let rest = SessionMessagesResponse {
        messages: Vec::new(),
        compaction: last_compaction(&points),
        compactions,
        checkpoints: checkpoints(entries),
        turn_changes: turn_file_change_groups(entries),
        turn_durations: turn_durations(entries),
        usage_samples: usage_samples(entries),
        compaction_quality: last_compaction_quality(entries),
    };

    let mut out = String::with_capacity(lines.messages_json.len() + 4_096);
    out.push_str("{\"messages\":");
    out.push_str(&lines.messages_json);
    // 其余字段小且数量固定：逐个序列化再拼接，保证键序与 Node 的输出顺序一致
    for (key, value) in [
        ("compaction", serde_json::to_string(&rest.compaction).ok()?),
        (
            "compactions",
            serde_json::to_string(&rest.compactions).ok()?,
        ),
        (
            "checkpoints",
            serde_json::to_string(&rest.checkpoints).ok()?,
        ),
        (
            "turnChanges",
            serde_json::to_string(&rest.turn_changes).ok()?,
        ),
        (
            "turnDurations",
            serde_json::to_string(&rest.turn_durations).ok()?,
        ),
        (
            "usageSamples",
            serde_json::to_string(&rest.usage_samples).ok()?,
        ),
        (
            "compactionQuality",
            serde_json::to_string(&rest.compaction_quality).ok()?,
        ),
    ] {
        out.push_str(",\"");
        out.push_str(key);
        out.push_str("\":");
        out.push_str(&value);
    }
    out.push('}');
    Some(out)
}

/// 当前会话的历史（JSON 文本）；没有活动会话或会话文件不可用时返回 `None`。
pub fn history(sessions_dir: &Path) -> Option<String> {
    project(&current_session_file(sessions_dir)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(value: serde_json::Value) -> Value {
        value
    }

    fn header() -> Value {
        serde_json::json!({ "type": "session", "version": 1, "id": "s", "cwd": "D:/w", "createdAt": "2026-01-01T00:00:00.000Z" })
    }

    #[test]
    fn iso_dates_round_trip_like_javascript() {
        // 2026-01-01T00:00:00Z = 1767225600000；再加 1 天 3 小时 4 分 5.678 秒
        assert_eq!(
            parse_iso_date("2026-01-02T03:04:05.678Z"),
            Some(1_767_323_045_678.0)
        );
        assert_eq!(
            parse_iso_date("2026-01-02T03:04:05Z"),
            parse_iso_date("2026-01-02T03:04:05.000Z")
        );
        assert_eq!(
            parse_iso_date("2026-01-02T03:04:05"),
            parse_iso_date("2026-01-02T03:04:05Z")
        );
        assert_eq!(
            parse_iso_date("2026-01-02T05:04:05+02:00"),
            parse_iso_date("2026-01-02T03:04:05Z")
        );
        assert_eq!(
            parse_iso_date("2026-01-02T01:04:05-0200"),
            parse_iso_date("2026-01-02T03:04:05Z")
        );
        assert_eq!(
            parse_iso_date("2026-01-02"),
            parse_iso_date("2026-01-02T00:00:00Z")
        );
        assert_eq!(parse_iso_date("not a date"), None);
        assert_eq!(parse_iso_date("2026-13-02T00:00:00Z"), None);
        assert_eq!(parse_iso_date("2026-01-02T00:00:60Z"), None);
        // 非 ASCII 输入不能 panic
        assert_eq!(parse_iso_date("2026-年-02T00:00:00Z"), None);
        assert_eq!(
            iso_string(1_767_323_045_678.9).as_deref(),
            Some("2026-01-02T03:04:05.678Z")
        );
        assert_eq!(iso_string(0.0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(iso_string(f64::NAN), None);
    }

    #[test]
    fn inline_assets_are_stripped_but_empty_arrays_and_refs_stay() {
        let render = |line: &str| {
            serde_json::from_str::<Value>(&client_message_json(line).unwrap()).unwrap()
        };
        // 内联资产剥掉 base64，落盘引用补到末尾
        assert_eq!(
            render(
                r#"{"type":"message","message":{"role":"user","content":"hi","images":[{"data":"AAAA"}],"documents":[]},"imageRefs":[{"file":"s/a.png"}]}"#
            ),
            serde_json::json!({ "role": "user", "content": "hi", "imageRefs": [{ "file": "s/a.png" }] })
        );
        // 空数组不算资产：原样保留
        assert_eq!(
            render(r#"{"type":"message","message":{"role":"user","content":"none","images":[]}}"#),
            serde_json::json!({ "role": "user", "content": "none", "images": [] })
        );
        // 空引用不追加
        assert_eq!(
            render(
                r#"{"type":"message","message":{"role":"assistant","content":"ok"},"imageRefs":[]}"#
            ),
            serde_json::json!({ "role": "assistant", "content": "ok" })
        );
        // 只追加引用时走拼接快路径：正文逐字节来自文件
        assert_eq!(
            client_message_json(r#"{"type":"message","message":{"role":"tool","content":"x"},"documentRefs":[{"file":"s/d.pdf"}]}"#)
                .as_deref(),
            Some(r#"{"role":"tool","content":"x","documentRefs":[{"file":"s/d.pdf"}]}"#)
        );
        // 空对象上追加引用不能多出逗号
        assert_eq!(
            client_message_json(r#"{"type":"message","message":{},"imageRefs":[1]}"#).as_deref(),
            Some(r#"{"imageRefs":[1]}"#)
        );
        // 没有任何需要改写的：原文透传，转义序列也原样
        assert_eq!(
            client_message_json(r#"{"type":"message","message":{"role":"user","content":"a\nb"}}"#)
                .as_deref(),
            Some(r#"{"role":"user","content":"a\nb"}"#)
        );
        // 不是 message 条目
        assert!(client_message_json(r#"{"type":"usage"}"#).is_none());
    }

    #[test]
    fn turn_groups_need_a_matching_turn_end() {
        let entries = [
            header(),
            entry(
                serde_json::json!({ "type": "turn_start", "turnId": "t1", "timestamp": "2026-01-01T00:00:00.000Z" }),
            ),
            entry(
                serde_json::json!({ "type": "message", "message": { "role": "user", "content": "a" } }),
            ),
            entry(
                serde_json::json!({ "type": "file_change", "path": "a.ts", "diff": "+ x\n- y\n+ z" }),
            ),
            entry(
                serde_json::json!({ "type": "checkpoint", "id": "cp1", "turnId": "t1", "snapshot": { "count": 2 } }),
            ),
            entry(serde_json::json!({ "type": "file_change", "path": "a.ts", "diff": "+ w" })),
            entry(
                serde_json::json!({ "type": "turn_end", "turnId": "t1", "status": "completed", "timestamp": "2026-01-01T00:00:30.000Z" }),
            ),
            // 崩溃未收尾的回合：不出组
            entry(
                serde_json::json!({ "type": "turn_start", "turnId": "t2", "timestamp": "2026-01-01T00:01:00.000Z" }),
            ),
            entry(serde_json::json!({ "type": "file_change", "path": "b.ts", "diff": "+ q" })),
        ];
        let groups = turn_file_change_groups(&entries);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["messageIndex"], 1);
        assert_eq!(groups[0]["checkpointId"], "cp1");
        assert_eq!(groups[0]["canRewind"], true);
        // 同一回合里对同一文件的两次改动累加：(2 新增 1 删除) + (1 新增)
        assert_eq!(
            groups[0]["files"],
            serde_json::json!([{ "path": "a.ts", "added": 3, "removed": 1 }])
        );
        let durations = turn_durations(&entries);
        assert_eq!(durations[0]["durationMs"], 30_000);
        assert_eq!(durations[0]["endedAt"], "2026-01-01T00:00:30.000Z");
        assert_eq!(durations.len(), 1);
    }

    #[test]
    fn interrupted_turns_end_at_their_last_activity() {
        let entries = [
            header(),
            entry(
                serde_json::json!({ "type": "turn_start", "turnId": "t1", "timestamp": "2026-01-01T00:00:00.000Z" }),
            ),
            entry(
                serde_json::json!({ "type": "usage", "turnId": "t1", "inputTokens": 10, "outputTokens": 2.5, "cacheReadTokens": 0, "source": "title" }),
            ),
            entry(
                serde_json::json!({ "type": "usage", "turnId": "t1", "inputTokens": 100, "outputTokens": 40, "cacheReadTokens": 64, "tokensPerSecond": 12.34 }),
            ),
            entry(
                serde_json::json!({ "type": "message", "message": { "role": "assistant", "content": "partial" }, "timestamp": "2026-01-01T00:00:09.500Z" }),
            ),
            // 下次启动时补写的 turn_end：不能把停机时间算进去
            entry(
                serde_json::json!({ "type": "turn_end", "turnId": "t1", "status": "interrupted", "timestamp": "2026-01-02T00:00:00.000Z" }),
            ),
        ];
        let durations = turn_durations(&entries);
        assert_eq!(durations.len(), 1);
        assert_eq!(durations[0]["durationMs"], 9_500);
        assert_eq!(durations[0]["endedAt"], "2026-01-01T00:00:09.500Z");
        // 非主对话的用量不计入
        assert_eq!(
            durations[0]["usage"],
            serde_json::json!({ "inputTokens": 100, "outputTokens": 40, "cacheReadTokens": 64, "cacheWriteTokens": 0, "totalTokens": 140 })
        );
        let samples = usage_samples(&entries);
        assert_eq!(
            Value::Array(samples),
            serde_json::json!([{ "inputTokens": 100, "outputTokens": 40, "cacheReadTokens": 64, "tokensPerSecond": 12.34 }])
        );
    }

    #[test]
    fn compaction_points_pair_started_with_summary_and_end() {
        let entries = [
            header(),
            entry(serde_json::json!({ "type": "compaction_summary", "summary": "old style" })),
            entry(
                serde_json::json!({ "type": "message", "message": { "role": "user", "content": "a" } }),
            ),
            entry(
                serde_json::json!({ "type": "message", "message": { "role": "user", "content": "b" } }),
            ),
            entry(
                serde_json::json!({ "type": "compaction_started", "compactionId": "c1", "messageIndex": 2 }),
            ),
            entry(serde_json::json!({ "type": "compaction_summary", "summary": "new style" })),
            entry(
                serde_json::json!({ "type": "compaction_end", "compactionId": "c1", "status": "completed" }),
            ),
            entry(serde_json::json!({ "type": "compaction_started", "compactionId": "c2" })),
            entry(
                serde_json::json!({ "type": "compaction_quality", "compactionId": "c1", "rereadPaths": ["a.ts"] }),
            ),
        ];
        let points = compaction_points(&entries);
        assert_eq!(
            last_compaction(&points),
            serde_json::json!({ "messageIndex": 2, "summary": "new style" })
        );
        assert_eq!(points[2].2, "interrupted");
        assert_eq!(points[2].0.as_deref(), Some("c2"));
    }

    #[test]
    fn checkpoints_follow_the_node_key_order() {
        let entries = [
            header(),
            entry(
                serde_json::json!({ "type": "checkpoint", "id": "cp1", "timestamp": "2026-01-01T00:00:00.000Z", "auto": true, "fileChanges": [{ "path": "a" }], "label": "before edit" }),
            ),
            entry(
                serde_json::json!({ "type": "message", "message": { "role": "user", "content": "a" } }),
            ),
            entry(
                serde_json::json!({ "type": "checkpoint", "id": "cp2", "timestamp": "2026-01-01T00:00:01.000Z", "fileChanges": [], "snapshot": { "count": 3 }, "turnId": "t1" }),
            ),
        ];
        let points = checkpoints(&entries);
        assert_eq!(
            points[0].to_string(),
            r#"{"id":"cp1","timestamp":"2026-01-01T00:00:00.000Z","label":"before edit","auto":true,"fileChanges":[{"path":"a"}],"messageIndex":0,"hasSnapshot":false,"fileCount":0}"#
        );
        assert_eq!(
            points[1].to_string(),
            r#"{"id":"cp2","timestamp":"2026-01-01T00:00:01.000Z","turnId":"t1","fileChanges":[],"messageIndex":1,"snapshot":{"count":3},"hasSnapshot":true,"fileCount":3}"#
        );
    }

    #[test]
    fn current_session_comes_from_state_json_and_must_be_a_top_level_session() {
        let dir = std::env::temp_dir().join(format!("meow-history-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("side")).unwrap();
        assert!(history(&dir).is_none());
        fs::write(
            dir.join("a.jsonl"),
            format!(
                "{}\n{}\n",
                header(),
                r#"{"type":"message","message":{"role":"user","content":"hi"}}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.join("state.json"),
            r#"{"version":1,"lastSessionFile":"nowhere.jsonl"}"#,
        )
        .unwrap();
        assert!(history(&dir).is_none());
        // 侧会话目录里的文件不算当前会话
        fs::write(dir.join("side").join("s.jsonl"), format!("{}\n", header())).unwrap();
        fs::write(
            dir.join("state.json"),
            serde_json::json!({ "version": 1, "lastSessionFile": dir.join("side").join("s.jsonl") }).to_string(),
        )
        .unwrap();
        assert!(history(&dir).is_none());
        fs::write(
            dir.join("state.json"),
            serde_json::json!({ "version": 1, "lastSessionFile": dir.join("a.jsonl") }).to_string(),
        )
        .unwrap();
        let history: Value = serde_json::from_str(&history(&dir).unwrap()).unwrap();
        assert_eq!(history["messages"].as_array().unwrap().len(), 1);
        assert_eq!(history["compaction"], Value::Null);
        assert_eq!(history["usageSamples"], serde_json::json!([]));
        let _ = fs::remove_dir_all(&dir);
    }
}
