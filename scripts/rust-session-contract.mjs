#!/usr/bin/env node
/**
 * 会话写路径的契约 fixtures（`meowcode-rs/fixtures/session/`）。
 *
 *   node scripts/rust-session-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-session-contract.mjs record   用 Node 的真实 `SessionStore`（`dist/agent/session-store.js`）
 *                                                   逐个跑用例，把每步返回值与最终文件树录到 `node/<name>.json`
 *
 * 与 `scripts/rust-*-contract.mjs` 的分工一样：这一份只管**写**（会话文件、partial、readstate、
 * assets），读路径的契约在 `meow-store` 那边。
 *
 * # 为什么不用占位符归一化
 *
 * 契约要钉住键序、字段有无、换行与末尾换行、CRLF 处理、JSON 数字写法——随机量混在里面就只能靠
 * 「按出现顺序替换占位符」，那会把比较降级成「结构相同」，还会被文件遍历顺序坑到。所以这里直接
 * **把随机量钉死**：
 *
 * - `crypto.randomUUID` 被换成计数器（配合 `syncBuiltinESMExports()` 让 ESM 具名导入也吃到补丁），
 *   `newEntryId()` 因此产出 `0000000100004000` 这样的确定性 id；
 * - `globalThis.Date` 被换成脚本化时钟（无参构造 = 固定基准 + 递增 1s）。
 *
 * 每一步消耗掉的 uuid / 时间戳**按步记录**（`uuids` / `dates`），Rust 侧用同一串值回放，文件树
 * 于是可以逐字节比。索引更新（`close()` 里的 `flushSessionIndex`）也会消耗 uuid，但它落在所在步骤
 * 的窗口里，Rust 那一步不消费的部分直接丢弃即可。
 *
 * # 路径
 *
 * `<root>` 是用例专属临时目录的占位符：出现在 `cwd` / `file` 里时两边各自替换，出现在**输出**
 * （头部行的 `cwd`、错误消息）里时两边各自换回 `<root>`——临时目录每次都不同。
 *
 * # 不录的东西
 *
 * `sessions/index.json`：`flushSessionIndex` / `scheduleIndexUpdate` 不在迁移范围（索引只有一个
 * 写者，归 `meow-store`），它只是 Node 关闭会话时的副产品。
 */
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "session");
const ROOT_PLACEHOLDER = "<root>";
const FILE = "sessions/s.jsonl";
const CWD = `${ROOT_PLACEHOLDER}/workspace`;

// ---- 确定性 id / 时钟（必须在 import SessionStore 之前打好补丁）----

const RealDate = Date;
const uuidLog = [];
let uuidCounter = 0;
crypto.randomUUID = () => {
  const head = String(uuidCounter++).padStart(8, "0");
  const value = `${head}-0000-4000-8000-000000000000`;
  uuidLog.push(value);
  return value;
};
syncBuiltinESMExports();

const BASE_MS = RealDate.parse("2026-01-01T00:00:00.000Z");
const dateLog = [];
let clockIndex = 0;
class ScriptedDate extends RealDate {
  constructor(...args) {
    if (args.length === 0) {
      const ms = BASE_MS + clockIndex++ * 1000;
      dateLog.push(new RealDate(ms).toISOString());
      super(ms);
    } else {
      super(...args);
    }
  }

  static now() {
    return BASE_MS + clockIndex * 1000;
  }
}
globalThis.Date = ScriptedDate;

const { SessionStore, newEntryId } = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "session-store.js")).href
);

// ---- 用例表 ----

/** 超过 64000 码元才会触发截断；用标记展开，免得 cases.json 里躺一条 64KB 的字符串。 */
const LONG_EMOJI = { $concat: ["a", { $repeat: ["\u{1F600}", 32000] }] };
const LONG_ASCII = { $repeat: ["r", 64001] };

const cases = [
  // ---- 建会话：头部行 ----
  {
    name: "create.header-minimal",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "flush" },
      { op: "close" },
    ],
  },
  {
    name: "create.header-every-option",
    ops: [
      {
        op: "create",
        file: FILE,
        cwd: CWD,
        options: {
          id: "contract-session",
          parentSessionId: "parent-1",
          rootSessionId: "root-1",
          agentKind: "subagent",
          agentType: "explorer",
          forkedFrom: "fork-1",
          parentCallId: "call-1",
          description: "带全部可选字段的头部",
          worktree: { path: "D:/wt", branch: "meow/x", baseRef: "main" },
          traceId: "trace-1",
          createdAt: new RealDate("2026-03-04T05:06:07.008Z"),
        },
      },
      { op: "close" },
    ],
  },
  {
    name: "create.root-session-id-falls-back-to-parent",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session", parentSessionId: "parent-1" } },
      { op: "close" },
    ],
  },
  {
    name: "create.default-id-and-created-at",
    ops: [{ op: "create", file: FILE, cwd: CWD, options: {} }, { op: "close" }],
  },
  {
    name: "create.rejects-an-existing-file",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "close" },
      { op: "create", file: FILE, cwd: CWD, options: { id: "second" } },
    ],
  },

  // ---- 打开既有会话 / 首次写入前的尾部修复 ----
  {
    name: "load.continues-the-parent-chain",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendTitle", title: "第一版标题" },
      { op: "appendMessage", message: { role: "user", content: "你好" } },
      { op: "close" },
      { op: "load", file: FILE },
      { op: "appendMessage", message: { role: "assistant", content: "在的" } },
      { op: "appendTurnEnd", input: { turnId: "t1", status: "completed" } },
      { op: "close" },
    ],
  },
  {
    name: "load.rejects-a-file-without-a-session-header",
    seed: { [FILE]: '{"type":"title","id":"a","parentId":null,"timestamp":"2026-01-01T00:00:00.000Z","title":"x"}\n' },
    ops: [{ op: "load", file: FILE }],
  },
  {
    name: "load.skips-blank-lines-and-crlf",
    seed: {
      [FILE]:
        '{"type":"session","version":2,"id":"contract-session","cwd":"D:\\\\w","createdAt":"2026-01-01T00:00:00.000Z"}\r\n' +
        "\r\n" +
        '{"type":"title","id":"a","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","title":"旧"}\r\n' +
        "   \n",
    },
    ops: [
      { op: "load", file: FILE },
      { op: "appendTitle", title: "新" },
      { op: "close" },
    ],
  },
  {
    name: "repair.torn-tail-is-backed-up-and-truncated",
    seed: {
      [FILE]:
        '{"type":"session","version":2,"id":"contract-session","cwd":"D:\\\\w","createdAt":"2026-01-01T00:00:00.000Z"}\n' +
        '{"type":"title","id":"a","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","title":"半截',
    },
    ops: [
      { op: "load", file: FILE },
      { op: "appendTitle", title: "接上" },
      { op: "close" },
    ],
  },
  {
    name: "repair.valid-tail-without-newline-gets-one",
    seed: {
      [FILE]:
        '{"type":"session","version":2,"id":"contract-session","cwd":"D:\\\\w","createdAt":"2026-01-01T00:00:00.000Z"}\n' +
        '{"type":"title","id":"a","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","title":"完整"}',
    },
    ops: [
      { op: "load", file: FILE },
      { op: "appendTitle", title: "接上" },
      { op: "close" },
    ],
  },

  // ---- appendMessage：资产 ----
  {
    name: "append.message-plain",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "普通消息" } },
      {
        op: "appendMessage",
        message: { role: "assistant", content: "带 tool_calls", tool_calls: [{ id: "c1", type: "function", function: { name: "read", arguments: "{}" } }] },
      },
      { op: "appendMessage", message: { role: "tool", tool_call_id: "c1", content: "结果" } },
      { op: "close" },
    ],
  },
  {
    name: "append.message-with-inline-assets",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendMessage",
        message: {
          role: "user",
          content: "看图",
          images: [
            { data: "YWJj", mimeType: "image/png", name: "shot.png" },
            { data: "QUJD", mimeType: "image/jpeg" },
          ],
          documents: [{ data: "REVG", mimeType: "application/pdf", name: "doc.pdf" }],
        },
      },
      { op: "close" },
    ],
  },
  {
    name: "append.message-with-unknown-mime-and-null-assets",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendMessage",
        message: {
          role: "user",
          content: "未知类型",
          images: [{ data: "YWJj", mimeType: "image/tiff" }],
        },
      },
      // images: null 不算资产：JSON 里原样保留 `"images":null`
      { op: "appendMessage", message: { role: "user", content: "空的", images: null, documents: [] } },
      { op: "close" },
    ],
  },

  // ---- 回合 / 工具 / 审批 ----
  {
    name: "append.turn-tool-and-approval-events",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendTurnStart",
        input: { turnId: "t1", queueId: "q1", text: "改一下", providerId: "p1", model: "m1", approvalMode: "ask" },
      },
      { op: "appendToolCallStarted", input: { turnId: "t1", callId: "c1", tool: "write_file", input: { path: "a.ts", content: "x" } } },
      {
        op: "appendApprovalRequested",
        input: {
          turnId: "t1",
          callId: "c1",
          tool: "write_file",
          input: { path: "a.ts" },
          diff: "--- a.ts\n+++ a.ts\n",
          risk: "high",
          sandboxEscape: { command: "rm -rf /", detail: "越界" },
        },
      },
      {
        op: "appendApproval",
        callId: "c1",
        tool: "write_file",
        input: { path: "a.ts" },
        approved: false,
        options: { turnId: "t1", reason: "denied" },
      },
      // options 全空：turnId / reason 两个键都不该出现
      { op: "appendApproval", callId: "c2", tool: "read_file", input: undefined, approved: true, options: {} },
      { op: "appendTurnEnd", input: { turnId: "t1", status: "completed" } },
      { op: "appendTurnEnd", input: { turnId: "t2", status: "error", error: "炸了" } },
      { op: "close" },
    ],
  },

  // ---- 队列 / 设置 ----
  {
    name: "append.queue-and-session-settings",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendQueuedPrompt", queueId: "q1", text: "第一条排队" },
      { op: "appendQueuedPrompt", queueId: "q2", text: "第二条排队" },
      { op: "appendQueuedPromptRemoved", queueId: "q2", reason: "steered" },
      {
        op: "appendSessionSettings",
        settings: { approvalMode: "auto", mode: "code", agentProfile: "default", harnessArchitecture: "v2", providerId: "p1", model: "m1", reasoningEffort: "high" },
      },
      { op: "appendSessionSettings", settings: { model: "m2" } },
      { op: "close" },
    ],
  },

  // ---- 压缩家族 ----
  {
    name: "append.compaction-lifecycle-pins-message-index",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "一" } },
      { op: "appendMessage", message: { role: "assistant", content: "二" } },
      { op: "appendCompactionStarted", input: { compactionId: "k1", turnId: "t1", reason: "manual" } },
      { op: "appendCompactionEnd", input: { compactionId: "k1", status: "completed" } },
      { op: "appendMessage", message: { role: "user", content: "三" } },
      // 第二次压缩：messageIndex 必须是 3
      { op: "appendCompactionStarted", input: { compactionId: "k2", reason: "overflow" } },
      { op: "appendCompactionEnd", input: { compactionId: "k2", status: "failed", error: "超时" } },
      {
        op: "appendCompactionQuality",
        input: { compactionId: "k1", baselineCount: 4, rereadPaths: ["a.ts", "b.ts"], windowTurns: 3 },
      },
      { op: "close" },
    ],
  },
  {
    name: "append.compaction-summary-freezes-the-thinking-boundary",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "第一句" } },
      { op: "appendMessage", message: { role: "assistant", content: "回答", anthropic_thinking: [{ type: "thinking", thinking: "…" }] } },
      { op: "appendMessage", message: { role: "user", content: "[plan] 宿主注入的" } },
      { op: "appendMessage", message: { role: "assistant", content: "再回答" } },
      { op: "appendMessage", message: { role: "user", content: "第二句" } },
      // 保留最近 3 条：切点是保留段里最后一个真实 user（注入的那条不算）
      { op: "appendCompactionSummary", summary: "摘要正文", keepRecentMessages: 3 },
      { op: "appendMessage", message: { role: "user", content: "压缩之后" } },
      // keepRecentMessages = 0：两个可选键都不写
      { op: "appendCompactionSummary", summary: "第二次摘要" },
      { op: "close" },
    ],
  },
  {
    name: "append.native-compaction",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "一" } },
      {
        op: "appendNativeCompaction",
        summary: "服务端压过了",
        native: { itemId: "item-1", encrypted: "BASE64==", provider: "openai" },
      },
      { op: "close" },
    ],
  },

  // ---- 观测类条目 ----
  {
    name: "append.observability-entries",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendUsage",
        usage: { inputTokens: 100, uncachedInputTokens: 20, outputTokens: 30, cacheReadTokens: 40, cacheWriteTokens: 5, tokensPerSecond: 12.5, source: "chat", roundId: "r1", turnId: "t1", providerId: "p1", model: "m1" },
      },
      { op: "appendUsage", usage: { inputTokens: 1, source: "title" } },
      { op: "appendMetrics", metrics: { tokensPerSecond: 12.5, responseMs: 1234, firstTokenMs: 210, turnId: "t1", status: "completed" } },
      { op: "appendToolDigests", digests: [{ callId: "c1", digest: "纪要一" }] },
      {
        op: "appendSubagent",
        input: { agentId: "a1", callId: "c2", description: "子任务", agentType: "explorer", background: true, status: "running", startedAt: "2026-01-01T00:00:00.000Z" },
      },
      {
        op: "appendSubagent",
        input: { agentId: "a1", callId: "c2", description: "子任务", status: "completed", startedAt: "2026-01-01T00:00:00.000Z", endedAt: "2026-01-01T00:00:10.000Z", durationMs: 10000, usage: { inputTokens: 1, outputTokens: 2 } },
      },
      { op: "appendContextNote", content: "运行时上下文", source: "plan" },
      // 不传 source：Node 的默认值是 "plan"
      { op: "appendContextNote", content: "默认来源" },
      {
        op: "appendAdmission",
        input: {
          tier: "T1",
          taskShape: "重构",
          lanes: [{ id: "l1", objective: "搬 crate", ownedPaths: ["meow-session"], verificationCommands: ["cargo test"], dependsOn: [] }],
        },
      },
      { op: "appendGateReport", input: { laneId: "l1", gate: "G4", verdict: "pass", agentId: "a1", message: "通过" } },
      {
        op: "appendChildResult",
        input: {
          agentId: "a1",
          callId: "c3",
          role: "implementer",
          payload: { status: "ok", valid: true, summary: "做完了", filesChanged: ["a.ts"], commands: [{ argv: "cargo test", exitCode: 0 }], findingsCount: 0 },
        },
      },
      { op: "close" },
    ],
  },
  {
    name: "append.session-metadata-entries",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendTitle", title: "标题" },
      { op: "appendTitle", title: "改过的标题" },
      { op: "appendPlan", steps: [{ id: "s1", title: "第一步", status: "pending" }], explanation: "先做这个" },
      // explanation 为空串：键不出现
      { op: "appendPlan", steps: [], explanation: "" },
      { op: "appendPlan", steps: [{ id: "s2", title: "第二步", status: "done" }] },
      { op: "appendFileChange", path: "src/a.ts", operation: "edit_file", diff: "--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y\n" },
      { op: "appendRecovery", actions: ["补写 turn_end", "恢复队列"] },
      {
        op: "appendRewind",
        input: { checkpointId: "cp1", mode: "both", journal: "journal.json", derivedSessionId: "d1", sourceSessionId: "s1", fileCount: 2 },
      },
      { op: "close" },
    ],
  },
  {
    name: "append.checkpoint-with-and-without-snapshot",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "一" } },
      { op: "appendCheckpoint", input: { auto: true, turnId: "t1", fileChanges: ["a.ts"] } },
      { op: "appendMessage", message: { role: "assistant", content: "二" } },
      {
        op: "appendCheckpoint",
        input: { label: "手动检查点", auto: false, fileChanges: ["b.ts", "c.ts"] },
        snapshot: { id: "snap-1", count: 2, createdAt: "2026-01-01T00:00:00.000Z" },
      },
      // buildSnapshot 返回 null：snapshot / hasSnapshot / fileCount 的取值要跟着变
      { op: "appendCheckpoint", input: { auto: true, turnId: "t2", fileChanges: [] }, snapshot: null },
      { op: "close" },
    ],
  },
  {
    name: "append.tool-digests-filter-falsy-pairs",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendToolDigests",
        digests: [
          { callId: "c1", digest: "纪要" },
          { callId: "", digest: "没有 callId" },
          { callId: "c2", digest: "" },
          { callId: "c3", digest: "第二条" },
        ],
      },
      // 数组里有 null：Node 在 filter 回调里读属性抛 TypeError
      { op: "appendToolDigests", digests: [null] },
      // 非数组：digests.filter is not a function
      { op: "appendToolDigests", digests: "不是数组" },
      { op: "close" },
    ],
  },
  {
    name: "append.numbers-and-escapes-are-byte-exact",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "appendUsage",
        usage: {
          inputTokens: 1,
          outputTokens: 1e21,
          cacheReadTokens: 1e-7,
          cacheWriteTokens: 0.1 + 0.2,
          tokensPerSecond: 1e-6,
          uncachedInputTokens: 1e20,
          source: "chat",
        },
      },
      { op: "appendMetrics", metrics: { responseMs: 1.0, firstTokenMs: 100, tokensPerSecond: 5e-324 } },
      // 控制字符、引号、反斜杠、DEL、U+2028、孤立代理
      { op: "appendTitle", title: "引号\" 反斜杠\\ \u0000\u0001\b\f\n\r\t\u001f\u007f\u2028\u2029 \ud83d 尾巴" },
      { op: "appendTitle", title: "表情 \u{1F600} 与中文" },
      // 空对象展开：一个键都不加
      { op: "appendUsage", usage: {} },
      // 展开时覆盖已有键：键序不变，值被覆盖
      { op: "appendMetrics", metrics: { type: "覆盖 type", timestamp: "2026-02-02T00:00:00.000Z", responseMs: 1 } },
      { op: "close" },
    ],
  },

  // ---- partial checkpoint ----
  {
    name: "partial.write-read-clear-round-trip",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "readPartial" },
      { op: "clearPartial" },
      { op: "writePartial", input: { turnId: "t1", round: 1, content: "半截文本" } },
      { op: "readPartial" },
      { op: "writePartial", input: { turnId: "t1", round: 2, content: "第二段", reasoning: "思考中" } },
      { op: "readPartial" },
      // reasoning 是空串：键不出现
      { op: "writePartial", input: { turnId: "t1", round: 3, content: "第三段", reasoning: "" } },
      { op: "readPartial" },
      { op: "clearPartial" },
      { op: "readPartial" },
      { op: "close" },
    ],
  },
  {
    name: "partial.truncates-content-and-reasoning-by-utf16-units",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      // 64001 个码元，切在代理对中间：落盘是 \ud83d 孤立代理
      { op: "writePartial", input: { turnId: "t1", round: 1, content: LONG_EMOJI, reasoning: LONG_ASCII } },
      { op: "readPartial" },
      { op: "close" },
    ],
  },
  {
    name: "partial.rejects-non-string-content-and-survives-corruption",
    seed: {
      "sessions/.partial/contract-session.json": "{ 坏掉的 JSON",
    },
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "readPartial" },
      // content 不是字符串：input.content.slice is not a function
      { op: "writePartial", input: { turnId: "t1", round: 1, content: 42 } },
      { op: "readPartial" },
      { op: "close" },
    ],
  },

  // ---- read coverage ----
  {
    name: "readstate.round-trip-and-no-op-writes",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "loadReadCoverage" },
      // 空数组 / 非数组：不落盘
      { op: "saveReadCoverage", snapshot: [] },
      { op: "saveReadCoverage", snapshot: { not: "an array" } },
      { op: "loadReadCoverage" },
      { op: "saveReadCoverage", snapshot: [{ path: "a.ts", ranges: [[1, 20], [30, 40]] }] },
      { op: "loadReadCoverage" },
      { op: "saveReadCoverage", snapshot: [{ path: "b.ts", ranges: [[1, 2]] }, { path: "c.ts", ranges: [] }] },
      { op: "loadReadCoverage" },
      { op: "close" },
    ],
  },
  {
    name: "readstate.corrupt-file-reads-as-null",
    seed: {
      "sessions/.readstate/contract-session.json": "{\"not\":\"an array\"",
    },
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "loadReadCoverage" },
      { op: "close" },
    ],
  },

  // ---- 生命周期 ----
  {
    name: "lifecycle.flush-close-and-appends-after-close",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      { op: "appendMessage", message: { role: "user", content: "一" } },
      { op: "flush" },
      { op: "appendMessage", message: { role: "assistant", content: "二" } },
      { op: "close" },
      // 幂等
      { op: "close" },
      // 关闭后追加：Error: Session store is closed.
      { op: "appendTitle", title: "不该写进去" },
      { op: "appendMessage", message: { role: "user", content: "也不该" } },
      // partial 不看 closed：照样写
      { op: "writePartial", input: { turnId: "t9", round: 1, content: "关闭后的半截" } },
      { op: "readPartial" },
      { op: "close" },
    ],
  },
  {
    name: "new-entry-id-shape",
    ops: [{ op: "newEntryId" }, { op: "newEntryId" }],
  },

  // ---- 并发：写链串行化 ----
  {
    name: "concurrency.appends-are-written-in-call-order",
    ops: [
      { op: "create", file: FILE, cwd: CWD, options: { id: "contract-session" } },
      {
        op: "batch",
        ops: [
          { op: "appendTitle", title: "一" },
          { op: "appendMessage", message: { role: "user", content: "二" } },
          { op: "appendTurnStart", input: { turnId: "t1" } },
          { op: "appendTitle", title: "三" },
          { op: "appendTurnEnd", input: { turnId: "t1", status: "completed" } },
          { op: "appendMessage", message: { role: "assistant", content: "四" } },
        ],
      },
      { op: "close" },
    ],
  },
];

// ---- write ----

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ rootPlaceholder: ROOT_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} session cases to meowcode-rs/fixtures/session/cases.json`);
}

// ---- record ----

/** `{"$repeat": [unit, count]}` / `{"$concat": [...]}`：两边各自展开，cases.json 才不会躺一条 64KB 字符串。 */
function expand(value) {
  if (Array.isArray(value)) return value.map(expand);
  // Date 不能按普通对象展开（Object.entries(new Date()) 是空的），原样返回
  if (value instanceof RealDate) return value;
  if (value && typeof value === "object") {
    if ("$repeat" in value) {
      const [unit, count] = value.$repeat;
      return String(expand(unit)).repeat(count);
    }
    if ("$concat" in value) return value.$concat.map((item) => String(expand(item))).join("");
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, expand(item)]));
  }
  return value;
}

function substitute(text, root) {
  return text.split(ROOT_PLACEHOLDER).join(root);
}

function describeError(error) {
  if (error && typeof error === "object" && typeof error.code === "string") {
    return { code: error.code };
  }
  return {
    name: error?.name ?? "Error",
    message: String(error?.message ?? error),
  };
}

async function invoke(store, op, root) {
  const args = expand(op);
  switch (op.op) {
    case "newEntryId":
      return newEntryId();
    case "create": {
      const options = { ...(args.options ?? {}) };
      if (typeof options.createdAt === "string") options.createdAt = new RealDate(options.createdAt);
      const created = await SessionStore.create(
        path.join(root, args.file),
        substitute(args.cwd, root),
        options,
      );
      return created;
    }
    case "load":
      return SessionStore.load(path.join(root, args.file));
    case "appendMessage":
      return store.appendMessage(args.message);
    case "appendTurnStart":
      return store.appendTurnStart(args.input);
    case "appendTurnEnd":
      return store.appendTurnEnd(args.input);
    case "appendToolCallStarted":
      return store.appendToolCallStarted(args.input);
    case "appendApprovalRequested":
      return store.appendApprovalRequested(args.input);
    case "appendApproval":
      return store.appendApproval(args.callId, args.tool, args.input, args.approved, args.options ?? {});
    case "appendQueuedPrompt":
      return store.appendQueuedPrompt(args.queueId, args.text);
    case "appendQueuedPromptRemoved":
      return store.appendQueuedPromptRemoved(args.queueId, args.reason);
    case "appendSessionSettings":
      return store.appendSessionSettings(args.settings);
    case "appendCompactionStarted":
      return store.appendCompactionStarted(args.input);
    case "appendCompactionEnd":
      return store.appendCompactionEnd(args.input);
    case "appendCompactionQuality":
      return store.appendCompactionQuality(args.input);
    case "appendCompactionSummary":
      return args.keepRecentMessages === undefined
        ? store.appendCompactionSummary(args.summary)
        : store.appendCompactionSummary(args.summary, args.keepRecentMessages);
    case "appendNativeCompaction":
      return store.appendNativeCompaction(args.summary, args.native);
    case "appendRecovery":
      return store.appendRecovery(args.actions);
    case "appendTitle":
      return store.appendTitle(args.title);
    case "appendFileChange":
      return store.appendFileChange(args.path, args.operation, args.diff);
    case "appendCheckpoint":
      return store.appendCheckpoint(
        args.input,
        args.snapshot === undefined ? undefined : async () => args.snapshot,
      );
    case "appendRewind":
      return store.appendRewind(args.input);
    case "appendPlan":
      return args.explanation === undefined
        ? store.appendPlan(args.steps)
        : store.appendPlan(args.steps, args.explanation);
    case "appendUsage":
      return store.appendUsage(args.usage);
    case "appendMetrics":
      return store.appendMetrics(args.metrics);
    case "appendToolDigests":
      return store.appendToolDigests(args.digests);
    case "appendSubagent":
      return store.appendSubagent(args.input);
    case "appendContextNote":
      return args.source === undefined
        ? store.appendContextNote(args.content)
        : store.appendContextNote(args.content, args.source);
    case "appendAdmission":
      return store.appendAdmission(args.input);
    case "appendGateReport":
      return store.appendGateReport(args.input);
    case "appendChildResult":
      return store.appendChildResult(args.input);
    case "writePartial":
      return store.writePartial(args.input);
    case "readPartial":
      return store.readPartial();
    case "clearPartial":
      return store.clearPartial();
    case "saveReadCoverage":
      return store.saveReadCoverage(args.snapshot);
    case "loadReadCoverage":
      return store.loadReadCoverage();
    case "flush":
      return store.flush();
    case "close":
      return store.close();
    default:
      throw new Error(`unknown op: ${op.op}`);
  }
}

/** 一步的结果：`create` / `load` 返回的是 store 本身（无法序列化），退化成 `store.id`。 */
function serializeReturn(op, value) {
  if (value === undefined) return null;
  if (op.op === "create" || op.op === "load") return JSON.stringify(value.id);
  return JSON.stringify(value);
}

async function runCase(testCase, root) {
  let store = null;
  const steps = [];
  for (const op of testCase.ops) {
    const before = { uuids: uuidLog.length, dates: dateLog.length };
    let ret = null;
    let error = null;
    if (op.op === "batch") {
      const results = await Promise.all(
        op.ops.map(async (inner) => {
          try {
            return {
              op: inner.op,
              ret: serializeReturn(inner.op, await invoke(store, inner, root)),
              error: null,
            };
          } catch (thrown) {
            return { op: inner.op, ret: null, error: describeError(thrown) };
          }
        }),
      );
      steps.push({
        op: "batch",
        uuids: uuidLog.slice(before.uuids),
        dates: dateLog.slice(before.dates),
        results,
      });
      continue;
    }

    try {
      const value = await invoke(store, op, root);
      if (op.op === "create" || op.op === "load") store = value;
      ret = serializeReturn(op, value);
    } catch (thrown) {
      error = describeError(thrown);
    }
    steps.push({
      op: op.op,
      uuids: uuidLog.slice(before.uuids),
      dates: dateLog.slice(before.dates),
      ret,
      error,
    });
  }
  return steps;
}

function normalizeRoot(text, root) {
  // 落盘内容里的路径是 JSON 转义过的（`C:\\Users\\...`），错误消息里是原始路径
  return text
    .split(root.replace(/\\/g, "\\\\"))
    .join(ROOT_PLACEHOLDER)
    .split(root)
    .join(ROOT_PLACEHOLDER)
    .split(root.replace(/\\/g, "/"))
    .join(ROOT_PLACEHOLDER);
}

async function readTree(root) {
  const out = {};
  const walk = async (directory, prefix) => {
    for (const entry of await readdir(directory, { withFileTypes: true })) {
      const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = path.join(directory, entry.name);
      if (entry.isDirectory()) {
        await walk(full, relative);
        continue;
      }
      // 索引只有一个写者（meow-store）：Node 的 close() 顺带刷出来的 index.json 不属于本契约
      if (relative === "sessions/index.json") continue;
      const bytes = await readFile(full);
      const text = bytes.toString("utf8");
      if (Buffer.from(text, "utf8").equals(bytes)) {
        out[relative] = { utf8: normalizeRoot(text, root) };
      } else {
        out[relative] = { base64: bytes.toString("base64") };
      }
    }
  };
  await walk(root, "");
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

async function materialize(root, seed) {
  for (const [relative, content] of Object.entries(seed ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-session-contract-"));
    try {
      await materialize(root, testCase.seed);
      const steps = await runCase(testCase, root);
      // 录制期自检：每一步消耗的 uuid 数量必须和 Node 的实现对得上，录错了比不录更糟
      for (const step of steps) {
        if (step.op === "create" && step.error === null && step.uuids.length > 1) {
          throw new Error(`${testCase.name}: create 一步消耗了 ${step.uuids.length} 个 uuid`);
        }
      }
      const recording = {
        name: testCase.name,
        steps: steps.map((step) => ({
          ...step,
          ret: typeof step.ret === "string" ? normalizeRoot(step.ret, root) : step.ret,
          error: step.error
            ? {
                ...step.error,
                ...(step.error.message
                  ? { message: normalizeRoot(step.error.message, root) }
                  : {}),
              }
            : null,
          ...(step.results
            ? {
                results: step.results.map((result) => ({
                  ...result,
                  ret: typeof result.ret === "string" ? normalizeRoot(result.ret, root) : result.ret,
                })),
              }
            : {}),
        })),
        files: await readTree(root),
      };
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${cases.length} session cases from the Node SessionStore to meowcode-rs/fixtures/session/node`,
  );
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-session-contract.mjs <write|record>");
  process.exitCode = 1;
}
