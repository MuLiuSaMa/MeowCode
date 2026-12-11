//! 循环护栏（↔ `src/agent/loop-guard.ts`）。
//!
//! 三层判定，缺一不可：
//! 1. **连续同参同输出**（[`LoopGuard::note_result`]）：参数键与输出指纹都要相同才累计，
//!    3/5/8 分级提醒；8 次之后由 [`LoopGuard::block_notice`] 在执行前硬阻断。双条件是关键：
//!    edit 之后用相同参数重读同一文件是合法流程（文件变了输出就变），只比参数会误杀。
//! 2. **已读区间短路**：记住「模型真正看过的行范围」，同一文件同一版本再读时给一行占位，
//!    或只回未覆盖的尾部。版本键对不上就整体作废——宁可让模型重读，也不能给过期正文。
//! 3. **跨回合同结果去重**：只对确定性、纯只读、结果体积可观的四个工具生效，且旧结果必须
//!    仍在上下文里逐字可见（被摘要/淘汰的不算）。
//!
//! 状态表的顺序就是行为：JS 用 `Map` 的插入序做 LRU（`delete` 再 `set` 等于移到末尾，
//! `keys().next()` 取最旧）。Rust 的 `HashMap` 没有这个语义，所以这里用有序表复刻，
//! 换成 `HashMap` 会让「淘汰最旧」变成随机淘汰，契约用例会红。

use std::collections::HashSet;

use serde_json::Value;

use meow_context::js;

use crate::probe;
use crate::stable::{output_fingerprint, stable_json};

/// 连续同参同输出的三个阈值：3 次提醒、5 次警告、8 次强提醒。
pub const LOOP_REMIND_AT: usize = 3;
pub const LOOP_WARN_AT: usize = 5;
pub const LOOP_STRONG_REMIND_AT: usize = 8;
/// 每个文件最多保留多少段已读区间（相邻区间会先合并）。
pub const MAX_READ_RANGES_PER_FILE: usize = 8;
/// 已读区间表最多跟踪多少个文件（LRU 淘汰）。
pub const MAX_COVERAGE_FILES: usize = 64;
/// 部分覆盖时，覆盖率达到这个比例才值得只回未覆盖段。
pub const MIN_PARTIAL_COVERAGE: f64 = 0.5;
/// 跨回合结果去重的有效期（回合数）。
pub const RESULT_DEDUPE_TURNS: i64 = 6;
/// 跨回合结果索引上限（LRU）。
const MAX_RESULT_INDEX: usize = 128;
/// JS 的 `Number.MAX_SAFE_INTEGER`：read_many 的「整文件」请求上限。
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// 只有「确定性、纯只读、结果体积可观」的工具参与跨回合去重。
///
/// run_command / run_code 与时间相关，写类工具重跑本身有意义，动态工具副作用未知 ——
/// 一律不进这张表。
const DEDUPE_TOOLS: [&str; 4] = ["list_dir", "glob", "grep", "read_many"];

const LOOP_REMINDER_3: &str = "[meowcode] Note: this exact call (same tool and arguments) has already returned an identical result 3 times in a row. The output is deterministic — repeating it adds nothing. Change the arguments or move on.";
const LOOP_REMINDER_5: &str = "[meowcode] Warning: 5th identical call in a row with identical output. You are in a loop. Use a different tool, different arguments, or summarize what you have and continue the task.";
const LOOP_REMINDER_8: &str = "[meowcode] Warning: this exact call has returned identical output 8+ times in a row. Nothing new can come from repeating it. Change the arguments (different offset/pattern/path), take a different approach, or summarize what you have.";

/// 硬阻断文案：改参数即自然解除（换键重新计数）。
pub fn loop_block_message(tool: &str) -> String {
    format!(
        "[meowcode] Blocked: {tool} has been called with these exact arguments {LOOP_STRONG_REMIND_AT} times in a row, each returning an identical result. Executing it again adds nothing. Change the arguments, use a different tool, or report the wait in your reply instead of re-calling."
    )
}

/// 有序表：`Vec<(key, value)>` 复刻 JS `Map` 的插入序。
///
/// `set` 会先删后插（等于 `Map.delete` + `Map.set` 的「移到末尾」），`first_key` 就是
/// `map.keys().next().value`——LRU 淘汰取的那一项。
#[derive(Debug)]
pub struct OrderedMap<V> {
    entries: Vec<(String, V)>,
}

impl<V> Default for OrderedMap<V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<V> OrderedMap<V> {
    fn get(&self, key: &str) -> Option<&V> {
        self.entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, value)| value)
    }

    fn set(&mut self, key: String, value: V) {
        self.entries.retain(|(entry_key, _)| *entry_key != key);
        self.entries.push((key, value));
    }

    fn remove(&mut self, key: &str) {
        self.entries.retain(|(entry_key, _)| entry_key != key);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn first_key(&self) -> Option<&str> {
        self.entries.first().map(|(key, _)| key.as_str())
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.iter().map(|(_, value)| value)
    }
}

/// 已读区间：`call_ids` 是贡献过这一段的工具结果 id，用来校验「上下文里还看得见」。
#[derive(Debug, Clone, PartialEq)]
pub struct ReadRange {
    pub start: f64,
    pub end: f64,
    pub call_ids: Vec<String>,
}

/// `rememberReadRange` 的入参区间（来自 read_file 实际返回的行范围，不是请求参数）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RangeArg {
    pub start: f64,
    pub end: f64,
    pub total: f64,
}

impl RangeArg {
    /// 从 JSON 对象取 `{start,end,total}`；非对象按「没给」处理。
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(RangeArg {
            start: number_field(object.get("start")),
            end: number_field(object.get("end")),
            total: number_field(object.get("total")),
        })
    }
}

fn number_field(value: Option<&Value>) -> f64 {
    match value {
        None | Some(Value::Null) => f64::NAN,
        Some(value) => js::to_number(value),
    }
}

#[derive(Debug, Clone)]
struct FileCoverage {
    file: String,
    version: String,
    total: f64,
    ranges: Vec<ReadRange>,
}

/// 可落盘的已读区间快照：只保留恢复所需的字段（callId/回合号是进程内概念）。
#[derive(Debug, Clone, PartialEq)]
pub struct CoverageEntry {
    pub file: String,
    pub version: String,
    pub total: f64,
    pub ranges: Vec<CoverageSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoverageSpan {
    pub start: f64,
    pub end: f64,
}

impl CoverageEntry {
    /// 从 `exportCoverage()` 的 JSON 形状（`{file,version,total,ranges:[{start,end}]}`）还原。
    ///
    /// 缺字段按 `undefined` 处理：`file` / `version` 缺省是空串（`restoreCoverage` 会跳过），
    /// `total` 缺省是 NaN（`Math.max(1, NaN)` = NaN，与 Node 一致）。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object();
        let text = |key: &str| {
            object
                .and_then(|object| object.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let total = number_field(object.and_then(|object| object.get("total")));
        let ranges = object
            .and_then(|object| object.get("ranges"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        let range = item.as_object();
                        CoverageSpan {
                            start: number_field(range.and_then(|range| range.get("start"))),
                            end: number_field(range.and_then(|range| range.get("end"))),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        CoverageEntry {
            file: text("file"),
            version: text("version"),
            total,
            ranges,
        }
    }
}

/// 导出快照：与 Node 的 `ReadCoverageSnapshot` 同名同形。
pub type ReadCoverageSnapshot = Vec<CoverageEntry>;

#[derive(Debug, Clone)]
struct LoopState {
    key: String,
    output_hash: String,
    count: usize,
}

#[derive(Debug, Clone)]
struct ResultEntry {
    hash: String,
    turn: i64,
    call_id: String,
    length: usize,
}

/// 一次读取请求展开后的窗口：请求区间在文件末尾收敛，避免把不存在的行算成「没读到」。
struct ReadWindow {
    target: String,
    requested: CoverageSpan,
    ranges: Vec<ReadRange>,
    total: f64,
}

/// 循环守卫：循环判重（按会话）+ 已读区间短路 + 跨回合同结果去重。
///
/// 每 runtime 一个实例；跨回合由调用方 [`LoopGuard::reset`]，进程重启后状态自然为空即自动失效。
#[derive(Debug, Default)]
pub struct LoopGuard {
    states: std::collections::HashMap<String, LoopState>,
    coverage: OrderedMap<FileCoverage>,
    results: OrderedMap<ResultEntry>,
    /// 回合序号：由 reset 推进，用于「跨回合」判定的时间基准。
    turn_seq: i64,
}

impl LoopGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 会话切换/进程内状态回收时清空读覆盖与结果索引。
    pub fn clear_read_versions(&mut self) {
        self.coverage = OrderedMap::default();
        self.results = OrderedMap::default();
    }

    /// 导出已读区间快照（落盘用）。
    ///
    /// 顺序就是 `Map` 的插入序：`restoreCoverage` 依此重建 LRU 次序。
    pub fn export_coverage(&self) -> ReadCoverageSnapshot {
        self.coverage
            .values()
            .map(|entry| CoverageEntry {
                file: entry.file.clone(),
                version: entry.version.clone(),
                total: entry.total,
                ranges: entry
                    .ranges
                    .iter()
                    .map(|range| CoverageSpan {
                        start: range.start,
                        end: range.end,
                    })
                    .collect(),
            })
            .collect()
    }

    /// 恢复已读区间。版本键对不上的直接丢弃：文件在进程外改过，旧区间不再成立，
    /// 宁可让模型重读也不要给出过期正文。
    pub fn restore_coverage(&mut self, snapshot: &[CoverageEntry]) {
        for entry in snapshot {
            if entry.file.is_empty() || entry.version.is_empty() || entry.ranges.is_empty() {
                continue;
            }
            let version = probe::capture_version(std::path::Path::new(&entry.file));
            if version != entry.version {
                continue;
            }
            let key = file_key(std::path::Path::new(&entry.file));
            self.coverage.set(
                key,
                FileCoverage {
                    file: entry.file.clone(),
                    version,
                    // `Math.max(1, undefined)` 是 NaN，照抄而不是「兜底成 1」。
                    total: js::max(1.0, entry.total),
                    ranges: entry
                        .ranges
                        .iter()
                        .map(|range| ReadRange {
                            start: range.start,
                            end: range.end,
                            call_ids: Vec::new(),
                        })
                        .collect(),
                },
            );
            self.evict_coverage();
        }
    }

    /// 每回合开始时清空循环检测状态：跨回合的相同调用不算循环。
    pub fn reset(&mut self, session_id: &str) {
        self.states.remove(session_id);
        self.turn_seq += 1;
    }

    /// 执行后登记：参数键与输出指纹都相同才累计。返回要附加到工具结果的提醒
    /// （未达阈值返回空串）。占位符/错误结果同样计数 —— 反复同参数失败也是循环。
    pub fn note_result(
        &mut self,
        session_id: &str,
        tool: &str,
        input: &Value,
        output: &str,
    ) -> String {
        let key = format!("{tool}:{}", stable_json(input));
        let fingerprint = output_fingerprint(output);
        if let Some(state) = self.states.get_mut(session_id) {
            if state.key == key && state.output_hash == fingerprint {
                state.count += 1;
                // 阈值是「≥」而不是「=」：4 次仍然是 3 档的提醒，6/7 次仍然是 5 档。
                if state.count >= LOOP_STRONG_REMIND_AT {
                    return LOOP_REMINDER_8.to_owned();
                }
                if state.count >= LOOP_WARN_AT {
                    return LOOP_REMINDER_5.to_owned();
                }
                if state.count >= LOOP_REMIND_AT {
                    return LOOP_REMINDER_3.to_owned();
                }
                return String::new();
            }
        }
        self.states.insert(
            session_id.to_owned(),
            LoopState {
                key,
                output_hash: fingerprint,
                count: 1,
            },
        );
        String::new()
    }

    /// 执行前硬阻断检查：同参调用已连续拿到 ≥8 次相同输出后，下一次同参调用
    /// 直接以工具错误返回、不再执行 —— 提醒压不住的死循环到此为止。
    ///
    /// 改参数即自然解除（换键重新计数）；文件变过则输出指纹必变，合法重读不受影响。
    pub fn block_notice(&self, session_id: &str, tool: &str, input: &Value) -> Option<String> {
        let key = format!("{tool}:{}", stable_json(input));
        let state = self.states.get(session_id)?;
        if state.key == key && state.count >= LOOP_STRONG_REMIND_AT {
            return Some(loop_block_message(tool));
        }
        None
    }

    /// 读取成功后登记「模型看过这一版、这一段」。
    pub fn remember_read_range(
        &mut self,
        cwd: &str,
        call_id: &str,
        input: &Value,
        range: Option<RangeArg>,
        allow_outside_workspace: bool,
    ) {
        let target = path_arg(input);
        if target.is_empty() {
            return;
        }
        self.remember_read_range_at(cwd, call_id, &target, range, allow_outside_workspace);
    }

    /// 同 `rememberReadRange`，但直接收路径（read_many 一次读多个文件时逐条登记）。
    pub fn remember_read_range_at(
        &mut self,
        cwd: &str,
        call_id: &str,
        target: &str,
        range: Option<RangeArg>,
        allow_outside_workspace: bool,
    ) {
        let Some(range) = range else {
            return;
        };
        // `range.end < range.start` 在 NaN 参与时为 false，Node 会照常往下走，这里同样只拦真反序。
        if target.is_empty() || range.end < range.start {
            return;
        }
        let Ok(file) = probe::resolve_tool_path(cwd, target, allow_outside_workspace) else {
            // 路径解析失败不影响读取结果。
            return;
        };
        let version = probe::capture_version(&file);
        if version == "absent" {
            return;
        }
        let key = file_key(&file);
        let existing = self.coverage.get(&key).cloned();
        // 文件变过：旧区间全部作废，从这一段重新开始记。
        let same_version = existing
            .as_ref()
            .is_some_and(|entry| entry.version == version);
        let mut ranges = if same_version {
            existing.map(|entry| entry.ranges).unwrap_or_default()
        } else {
            Vec::new()
        };
        ranges.push(ReadRange {
            start: range.start,
            end: range.end,
            call_ids: vec![call_id.to_owned()],
        });
        let mut merged = merge_ranges(ranges);
        if merged.len() > MAX_READ_RANGES_PER_FILE {
            let drop = merged.len() - MAX_READ_RANGES_PER_FILE;
            merged.drain(..drop);
        }
        self.coverage.set(
            key,
            FileCoverage {
                file: file.to_string_lossy().into_owned(),
                version,
                total: js::max(1.0, range.total),
                ranges: merged,
            },
        );
        self.evict_coverage();
    }

    /// 该文件是否已被本会话完整读过且没有变化（read_many 用它省掉整段正文）。
    pub fn fully_covered(
        &self,
        cwd: &str,
        messages: &[Value],
        target: &str,
        allow_outside_workspace: bool,
    ) -> bool {
        // read_many 没有 offset/limit：请求区间按整文件算（1..Number.MAX_SAFE_INTEGER）。
        let Some(window) =
            self.read_window_for(cwd, target, allow_outside_workspace, 1.0, MAX_SAFE_INTEGER)
        else {
            return false;
        };
        let visible = visible_call_ids(messages);
        window.ranges.iter().any(|range| {
            range.start <= 1.0
                && range.end >= window.total
                && range.call_ids.iter().all(|id| visible.contains(id))
        })
    }

    /// 完全覆盖短路：请求区间已被之前的读取完整覆盖，且文件版本未变、
    /// 贡献区间的结果仍在上下文里逐字可见 —— 直接给占位，不重发正文。
    pub fn repeated_read_stub(
        &self,
        cwd: &str,
        messages: &[Value],
        call: &Value,
        input: &Value,
        allow_outside_workspace: bool,
    ) -> Option<String> {
        if function_name(call) != Some("read_file") {
            return None;
        }
        let window = self.read_window(cwd, input, allow_outside_workspace)?;
        let visible = visible_call_ids(messages);
        let hit = window.ranges.iter().find(|range| {
            range.call_ids.iter().all(|id| visible.contains(id))
                && range.start <= window.requested.start
                && range.end >= window.requested.end
        });
        hit?;
        Some(format!(
            "Unchanged since your earlier read of {} (lines {}-{}). Refer to that result instead; use a different offset/limit if you need another part.",
            window.target,
            js::number_to_string(window.requested.start),
            js::number_to_string(window.requested.end)
        ))
    }

    /// 部分覆盖：请求区间的前半段已经读过时，只回未覆盖的尾部。
    /// 先执行后裁剪 —— 执行很便宜，贵的是把重复正文塞进历史。
    /// 返回 `None` 表示不需要裁剪（覆盖不足一半，或输出不是可识别的行号形态）。
    pub fn trim_covered_read_prefix(
        &self,
        cwd: &str,
        messages: &[Value],
        input: &Value,
        output: &str,
        allow_outside_workspace: bool,
    ) -> Option<String> {
        let window = self.read_window(cwd, input, allow_outside_workspace)?;
        let visible = visible_call_ids(messages);
        let covering = window.ranges.iter().find(|range| {
            range.call_ids.iter().all(|id| visible.contains(id))
                && range.start <= window.requested.start
                && range.end > window.requested.start
        })?;
        let covered_end = js::min(covering.end, window.requested.end - 1.0);
        let covered = covered_end - window.requested.start + 1.0;
        let total = window.requested.end - window.requested.start + 1.0;
        if covered <= 0.0 || covered / total < MIN_PARTIAL_COVERAGE {
            return None;
        }

        let mut kept: Vec<&str> = Vec::new();
        let mut dropped = 0usize;
        for line in output.split('\n') {
            if let Some(number) = parse_line_number(line) {
                if number >= window.requested.start && number <= covered_end {
                    dropped += 1;
                    continue;
                }
            }
            kept.push(line);
        }
        if dropped == 0 {
            return None;
        }
        Some(format!(
            "[Lines {}-{} unchanged since your earlier read — omitted here.]\n{}",
            js::number_to_string(window.requested.start),
            js::number_to_string(covered_end),
            kept.join("\n")
        ))
    }

    /// 跨回合结果去重：同工具、同参数、同输出指纹，且旧结果仍在上下文里可见时，
    /// 用一行占位替代整段结果。命中后不刷新时间窗口，避免「一直命中一直续命」。
    pub fn dedupe_repeated_result(
        &mut self,
        tool: &str,
        input: &Value,
        output: &str,
        call_id: &str,
        messages: &[Value],
    ) -> Option<String> {
        if !DEDUPE_TOOLS.contains(&tool) {
            return None;
        }
        let key = format!("{tool}:{}", stable_json(input));
        let hash = output_fingerprint(output);
        let visible = visible_call_ids(messages);
        let hit = self.results.get(&key).and_then(|entry| {
            (entry.hash == hash
                && self.turn_seq - entry.turn <= RESULT_DEDUPE_TURNS
                && visible.contains(&entry.call_id))
            .then(|| {
                format!(
                    "Identical to your {tool} result from an earlier turn (same arguments, {} chars, byte-for-byte identical). Nothing changed — reuse that result instead of repeating the call.",
                    entry.length
                )
            })
        });
        if hit.is_some() {
            return hit;
        }
        self.results.set(
            key,
            ResultEntry {
                hash,
                turn: self.turn_seq,
                call_id: call_id.to_owned(),
                length: meow_store::js::utf16_len(output),
            },
        );
        while self.results.len() > MAX_RESULT_INDEX {
            let Some(oldest) = self.results.first_key().map(str::to_owned) else {
                break;
            };
            self.results.remove(&oldest);
        }
        None
    }

    /// 解析路径、校验版本、算出请求区间；任一环节不成立就返回 `None`（退回正常读取）。
    fn read_window(
        &self,
        cwd: &str,
        input: &Value,
        allow_outside_workspace: bool,
    ) -> Option<ReadWindow> {
        let target = path_arg(input);
        if target.is_empty() {
            return None;
        }
        let start = clamped_positive(input.get("offset"), 1.0, 1.0);
        let limit = clamped_positive(input.get("limit"), 400.0, 400.0);
        self.read_window_for(cwd, &target, allow_outside_workspace, start, limit)
    }

    /// `readWindow` 的路径版：read_many 没有 offset/limit，默认按整文件（1..total）请求。
    fn read_window_for(
        &self,
        cwd: &str,
        target: &str,
        allow_outside_workspace: bool,
        start: f64,
        limit: f64,
    ) -> Option<ReadWindow> {
        if target.is_empty() {
            return None;
        }
        let file = probe::resolve_tool_path(cwd, target, allow_outside_workspace).ok()?;
        let entry = self.coverage.get(&file_key(&file))?.clone();
        // 文件被改过（含 Agent 自己的编辑）：之前的读取不再代表当前内容。
        let current = probe::capture_version(&file);
        if current == "absent" || current != entry.version {
            return None;
        }
        if !same_file_path(&file, &entry.file) {
            return None;
        }
        let end = js::min(start + limit - 1.0, js::max(entry.total, start));
        Some(ReadWindow {
            target: target.to_owned(),
            requested: CoverageSpan { start, end },
            ranges: entry.ranges,
            total: entry.total,
        })
    }

    /// `while (size > MAX_COVERAGE_FILES) delete oldest`。
    fn evict_coverage(&mut self) {
        while self.coverage.len() > MAX_COVERAGE_FILES {
            let Some(oldest) = self.coverage.first_key().map(str::to_owned) else {
                break;
            };
            self.coverage.remove(&oldest);
        }
    }
}

/// 合并重叠或相邻区间；保留每段的贡献 callId（用于可见性校验）。
fn merge_ranges(ranges: Vec<ReadRange>) -> Vec<ReadRange> {
    let mut sorted = ranges;
    // JS 的比较器是 `start 差 || end 差`，NaN 差会被排序当成 0；`unwrap_or(Equal)` 同义。
    sorted.sort_by(|left, right| {
        let by_start = left
            .start
            .partial_cmp(&right.start)
            .unwrap_or(std::cmp::Ordering::Equal);
        if by_start == std::cmp::Ordering::Equal {
            left.end
                .partial_cmp(&right.end)
                .unwrap_or(std::cmp::Ordering::Equal)
        } else {
            by_start
        }
    });
    let mut merged: Vec<ReadRange> = Vec::new();
    for range in sorted {
        if let Some(last) = merged.last_mut() {
            // 相邻（差 1 行以内）也算一段：连续读 1-100、101-200 之后应能一次全覆盖。
            if range.start <= last.end + 1.0 {
                last.end = js::max(last.end, range.end);
                for call_id in range.call_ids {
                    if !last.call_ids.contains(&call_id) {
                        last.call_ids.push(call_id);
                    }
                }
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// `args.path`：只有字符串才参与，且要 trim（模型偶尔会带首尾空白）。
fn path_arg(input: &Value) -> String {
    match input.get("path").and_then(Value::as_str) {
        Some(text) => meow_store::js::trim_js(text).to_owned(),
        None => String::new(),
    }
}

/// `Math.max(1, Number(value ?? nullish) || falsy_default)`。
///
/// 两层默认值要分开：`offset ?? 1` 缺省取 1，`Number(...) || 1` 再把 0 / NaN 拉回 1；
/// limit 的第二层是 400。丢掉任何一层，`offset: 0` 与 `offset: "abc"` 会得到不同窗口。
fn clamped_positive(value: Option<&Value>, nullish_default: f64, falsy_default: f64) -> f64 {
    let number = match value {
        None | Some(Value::Null) => nullish_default,
        Some(value) => js::to_number(value),
    };
    let number = if number == 0.0 || number.is_nan() {
        falsy_default
    } else {
        number
    };
    js::max(1.0, number)
}

/// `call.function.name`。
fn function_name(call: &Value) -> Option<&str> {
    call.get("function")?.get("name")?.as_str()
}

/// 已读区间表的键：解析后的真实路径（win32 小写）。
fn file_key(file: &std::path::Path) -> String {
    let text = file.to_string_lossy();
    match meow_store::js::resolve_path(&text) {
        Some(resolved) => {
            if cfg!(windows) {
                resolved.to_lowercase()
            } else {
                resolved
            }
        }
        None => text.into_owned(),
    }
}

/// Windows 路径大小写不敏感；其余平台按原样比较。
fn same_file_path(left: &std::path::Path, right: &str) -> bool {
    meow_store::js::same_path(&left.to_string_lossy(), right)
}

/// 上下文里仍然「逐字可见」的工具结果 callId。
///
/// 被淘汰成占位符或被摘要替换的结果不能再作为「你之前读过」的依据。
fn visible_call_ids(messages: &[Value]) -> HashSet<String> {
    let mut visible = HashSet::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        if content.contains("output elided:") || content.starts_with("[summarized]") {
            continue;
        }
        if let Some(call_id) = message.get("tool_call_id").and_then(Value::as_str) {
            visible.insert(call_id.to_owned());
        }
    }
    visible
}

/// `/^(\d+): /` 的行号行：返回行号。
///
/// `\d` 在 JS 里只认 ASCII 数字，Rust 的 `is_ascii_digit` 同义；`Number("00012")` 与
/// `parse::<f64>()` 都给出 12。
fn parse_line_number(line: &str) -> Option<f64> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == 0 || !line[index..].starts_with(": ") {
        return None;
    }
    line[..index].parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_joins_adjacent_and_overlapping_ranges() {
        let ranges = vec![
            ReadRange {
                start: 101.0,
                end: 200.0,
                call_ids: vec!["c2".to_owned()],
            },
            ReadRange {
                start: 1.0,
                end: 100.0,
                call_ids: vec!["c1".to_owned()],
            },
        ];
        let merged = merge_ranges(ranges);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].start, merged[0].end), (1.0, 200.0));
        assert_eq!(merged[0].call_ids, vec!["c1".to_owned(), "c2".to_owned()]);
    }

    #[test]
    fn only_adjacent_ranges_merge() {
        // 1-10 与 11-20 恰好接上（11 <= 10 + 1）→ 一段。
        let touching = vec![
            ReadRange {
                start: 1.0,
                end: 10.0,
                call_ids: vec![],
            },
            ReadRange {
                start: 11.0,
                end: 20.0,
                call_ids: vec![],
            },
        ];
        assert_eq!(merge_ranges(touching).len(), 1);
        // 中间缺了第 11 行 → 不能合并（否则会把没读过的行算成已读）。
        let gap = vec![
            ReadRange {
                start: 1.0,
                end: 10.0,
                call_ids: vec![],
            },
            ReadRange {
                start: 12.0,
                end: 20.0,
                call_ids: vec![],
            },
        ];
        assert_eq!(merge_ranges(gap).len(), 2);
    }

    #[test]
    fn the_window_defaults_and_zero_fallbacks_follow_javascript() {
        let input = json!({});
        assert_eq!(clamped_positive(input.get("offset"), 1.0, 1.0), 1.0);
        assert_eq!(clamped_positive(input.get("limit"), 400.0, 400.0), 400.0);
        let zero = json!({"offset": 0, "limit": 0});
        assert_eq!(clamped_positive(zero.get("offset"), 1.0, 1.0), 1.0);
        assert_eq!(clamped_positive(zero.get("limit"), 400.0, 400.0), 400.0);
        let text = json!({"offset": "100"});
        assert_eq!(clamped_positive(text.get("offset"), 1.0, 1.0), 100.0);
        let broken = json!({"offset": "abc"});
        assert_eq!(clamped_positive(broken.get("offset"), 1.0, 1.0), 1.0);
    }

    #[test]
    fn line_numbers_need_digits_and_a_space() {
        assert_eq!(parse_line_number("12: x"), Some(12.0));
        assert_eq!(parse_line_number("0012: x"), Some(12.0));
        assert_eq!(parse_line_number("12:x"), None);
        assert_eq!(parse_line_number(" 12: x"), None);
        assert_eq!(parse_line_number(""), None);
    }
}
