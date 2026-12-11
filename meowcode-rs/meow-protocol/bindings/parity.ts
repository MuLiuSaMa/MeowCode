/**
 * 类型层防漂移：ts-rs 从 Rust 生成的类型，必须与 Node 端手写的线上类型互相同形
 * （互为子类型）。任何一边改了字段——改名、改类型、改可选性、把 null 变成可省略——
 * tsc 都会在这里报错。
 *
 * 检查：pnpm typecheck:protocol
 * 重新生成绑定：UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol
 */
import type { SessionSummary } from "../../../src/agent/session-store.js";
import type {
  SearchSnippet,
  SessionSearchHit,
  SearchResult,
} from "../../../src/agent/session-search.js";
import type { MemoryItem } from "../../../src/agent/memory.js";
import type { RuleRecord, RuleSummary } from "../../../src/agent/rules.js";
import type { HarnessArchitectureSummary } from "../../../src/agent/harness-document.js";
import type { TokenUsage } from "../../../src/agent/types.js";
import type { SearchResult as RustSearchResult } from "./SearchResult.js";
import type { SearchSnippet as RustSearchSnippet } from "./SearchSnippet.js";
import type { SessionSearchHit as RustSessionSearchHit } from "./SessionSearchHit.js";
import type { SessionSummary as RustSessionSummary } from "./SessionSummary.js";
import type { MemoryItem as RustMemoryItem } from "./MemoryItem.js";
import type { RuleRecord as RustRuleRecord } from "./RuleRecord.js";
import type { RuleSummary as RustRuleSummary } from "./RuleSummary.js";
import type { HarnessArchitectureSummary as RustHarnessArchitectureSummary } from "./HarnessArchitectureSummary.js";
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

export type SessionSummaryParity = Expect<SameShape<SessionSummary, RustSessionSummary>>;
export type SearchSnippetParity = Expect<SameShape<SearchSnippet, RustSearchSnippet>>;
export type SessionSearchHitParity = Expect<SameShape<SessionSearchHit, RustSessionSearchHit>>;
export type SearchResultParity = Expect<SameShape<SearchResult, RustSearchResult>>;
export type MemoryItemParity = Expect<SameShape<MemoryItem, RustMemoryItem>>;
export type RuleSummaryParity = Expect<SameShape<RuleSummary, RustRuleSummary>>;
export type RuleRecordParity = Expect<SameShape<RuleRecord, RustRuleRecord>>;
export type HarnessArchitectureSummaryParity = Expect<
  SameShape<HarnessArchitectureSummary, RustHarnessArchitectureSummary>
>;
export type TokenUsageParity = Expect<SameShape<TokenUsage, RustTokenUsage>>;
