//! meow-loop：回合循环的护栏与预算（对齐 `src/agent/loop-guard.ts`、
//! `src/agent/thinking-budget.ts`、`src/agent/turn-budget.ts`、`src/agent/output-budget.ts`）。
//!
//! 这里全是「纯逻辑 + 计数器」，但每一个数都会改变模型看到的**字节**：多算一次重复就多一条
//! 提醒，提醒文案里少一个词模型就会换策略。因此全链路照 JS 口径复刻：
//! - 数字一律走 `meow_context::js`（`Math.max/min` 的 NaN 传播、`Number::toString` 的排版）；
//! - 字符串长度按 UTF-16 码元计（`String.prototype.length`）；
//! - JS `Map` 的插入序就是 LRU 序，内部用 [`loop_guard::OrderedMap`] 这类有序表复刻
//!   `delete + set` 的「移到末尾」语义，不能换成 `HashMap`；
//! - `JSON.stringify` 的键序、`1e+21` / `-0` 这类格式差异由 `js::stringify` 收口。
//!
//! 四块的分工与 Node 一致：
//! - [`loop_guard`]：连续同参同输出的判重（3/5/8 分级提醒 → 第 9 次硬阻断）、已读区间短路、
//!   跨回合同结果去重；
//! - [`turn_budget`]：回合级 token 记账（缓存命中按 1/10 折算）与 A/B 交替循环窗口；
//! - [`thinking_budget`]：档位 / 显式预算 → `budget_tokens`，含 `max_tokens` 的钳制；
//! - [`output_budget`]：**零逻辑**，直接再导出 `meow-context` 的 `resolve_output_budget`。
//!   Node 的 `output-budget.ts` 已经在那边逐字节对齐，复制第二份只会让两处各自漂移。
//!
//! 契约：`scripts/rust-loop-contract.mjs record` 从 `dist/agent/*.js` 录
//! `fixtures/loop/{cases,expected}.json`，`tests/contract.rs` 重放并把结果按
//! `JSON.stringify` 文本逐字节比对。改了 Node 侧先重录，再看 Rust 是否还绿。
//!
//! 已知偏差（都会被契约用例绕开，写在这里是为了下一批不踩）：
//! - `undefined` 在 JSON 里不可表达：可选入参缺省一律按 `null` / 缺键处理；
//! - 文件版本键：Node 是 `inode:size:mtimeNs`，这里只有 `size:mtimeNs`（`std` 在
//!   Windows 上没有稳定的 inode 接口）。它只在进程内做「变没变」的比较，不参与输出；
//! - `resolveToolPath` 的 `extraRoots` 与 `setAppDataRoot` 注入没有对应物：应用数据目录
//!   按 `~/.meowcode` 现算，附加可信根不参与（loop 的调用点不传）；
//! - **类型错误不进契约**：四个模块的导出在类型正确的入参下都不抛错，Node 会抛
//!   `TypeError` 的几条（`resolveThinkingBudget(null)`、`resolveOutputBudget()`
//!   缺参）在 Rust 里是签名/缺键问题，按「未设置」处理；
//! - 档位与 `reasoningLevels` 里的非字符串值按缺席处理（Node 的类型声明本就只允许
//!   string，真给了别的类型会走进 `indexOf` 的未定义行为）。

pub mod loop_guard;
pub mod output_budget;
pub mod probe;
pub mod stable;
pub mod thinking_budget;
pub mod turn_budget;

pub use loop_guard::{
    CoverageEntry, CoverageSpan, LoopGuard, MAX_COVERAGE_FILES, MAX_READ_RANGES_PER_FILE,
    MIN_PARTIAL_COVERAGE, RESULT_DEDUPE_TURNS, RangeArg, ReadCoverageSnapshot, loop_block_message,
};
pub use stable::{output_fingerprint, stable_args, stable_json};
pub use thinking_budget::{
    MAX_THINKING_BUDGET, MIN_THINKING_BUDGET, THINKING_BUDGET_BY_EFFORT, ThinkingComplexity,
    boost_effort, complexity_boost_steps, effort_budget, floor_effort, resolve_thinking_budget,
    resolve_thinking_policy,
};
pub use turn_budget::{
    ALTERNATING_REPEAT_REMIND, ALTERNATING_WINDOW, CACHE_READ_WEIGHT, TURN_TOKEN_LIMIT_NOTE,
    TurnBudget, alternating_reminder, call_signature,
};
