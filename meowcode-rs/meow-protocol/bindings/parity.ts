/**
 * 类型层防漂移：ts-rs 从 Rust 生成的类型，必须与桌面客户端手写的 API 类型互相同形
 * （互为子类型）。任何一边改了字段——改名、改类型、改可选性、把 null 变成可省略——
 * tsc 都会在这里报错。
 *
 * Node 服务端类型已随 Rust 化删除；这里改对照 `desktop/src/api.ts` 与仍保留的
 * 插件宿主类型。会话摘要与搜索类型在客户端是刻意放宽的（字段可缺省），不做同形检查。
 *
 * 检查：pnpm typecheck:protocol
 * 重新生成绑定：UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol
 */
import type {
  HarnessArchitectureSummary,
  MemoryListItem,
  RuleRecord,
  RuleSummary,
} from "../../../desktop/src/api.js";
import type { TokenUsage } from "../../../src/plugin-host/support/types.js";
import type { HarnessArchitectureSummary as RustHarnessArchitectureSummary } from "./HarnessArchitectureSummary.js";
import type { MemoryItem as RustMemoryItem } from "./MemoryItem.js";
import type { RuleRecord as RustRuleRecord } from "./RuleRecord.js";
import type { RuleSummary as RustRuleSummary } from "./RuleSummary.js";
import type { TokenUsage as RustTokenUsage } from "./TokenUsage.js";

/**
 * A 与 B 互为子类型才算同形。注意要落到 `false` 而不是 `never`：
 * `never` 对任何约束都成立，失败会被 `Expect` 静默放过。
 */
type SameShape<A, B> = (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
  ? (<T>() => T extends B ? 1 : 2) extends <T>() => T extends A ? 1 : 2
    ? true
    : false
  : false;
type Expect<T extends true> = T;

export type MemoryItemParity = Expect<SameShape<MemoryListItem, RustMemoryItem>>;
export type RuleSummaryParity = Expect<SameShape<RuleSummary, RustRuleSummary>>;
export type RuleRecordParity = Expect<SameShape<RuleRecord, RustRuleRecord>>;
export type HarnessArchitectureSummaryParity = Expect<
  SameShape<HarnessArchitectureSummary, RustHarnessArchitectureSummary>
>;
export type TokenUsageParity = Expect<SameShape<TokenUsage, RustTokenUsage>>;
