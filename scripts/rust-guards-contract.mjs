#!/usr/bin/env node
/**
 * 循环护栏的纯函数契约（↔ `src/agent/turn-budget.ts`、`src/agent/loop-guard.ts`）。
 *
 * 常量、`callSignature`、`alternatingReminder`、`loopBlockMessage` 与
 * `TurnBudget` / `LoopGuard` 的场景回放都在 Node 侧直接跑，输入输出逐字节落盘；
 * Rust 的 `meow-core/src/guards.rs` 必须逐字节复现（`meow-core/tests/guards.rs`）。
 *
 *   node scripts/rust-guards-contract.mjs record   # 重新录制（会覆盖 fixtures）
 *   node scripts/rust-guards-contract.mjs check    # 只校验 fixture 与 Node 自洽
 *
 * fixtures 位置：meowcode-rs/fixtures/guards/cases.json
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = path.join(root, "meowcode-rs", "fixtures", "guards");
const budgetMod = await import(
  pathToFileURL(path.join(root, "dist", "agent", "turn-budget.js")).href
);
const loopMod = await import(
  pathToFileURL(path.join(root, "dist", "agent", "loop-guard.js")).href
);

const cases = [
  { name: "constants", kind: "constants", input: {} },
  {
    name: "signature.key-order-does-not-matter",
    kind: "callSignature",
    input: { tool: "grep", raw: '{"pattern":"x","path":"src"}' },
  },
  {
    name: "signature.reordered-keys",
    kind: "callSignature",
    input: { tool: "grep", raw: '{"path":"src","pattern":"x"}' },
  },
  {
    name: "signature.empty-args",
    kind: "callSignature",
    input: { tool: "list_dir", raw: "" },
  },
  {
    name: "signature.invalid-json",
    kind: "callSignature",
    input: { tool: "bash", raw: "  {not json  " },
  },
  {
    name: "signature.nested-and-unicode",
    kind: "callSignature",
    input: {
      tool: "read_many",
      raw: '{"files":[{"path":"a.ts","limit":20},null,true,1.5,"中文"],"name":"木 流"}',
    },
  },
  {
    name: "signature.no-colon-in-tool",
    kind: "callSignature",
    input: { tool: "", raw: "{}" },
  },
  { name: "remind.three", kind: "alternatingReminder", input: { tool: "grep", count: 3 } },
  { name: "remind.seven", kind: "alternatingReminder", input: { tool: "read_file", count: 7 } },
  { name: "block.read_file", kind: "loopBlockMessage", input: { tool: "read_file" } },
  {
    name: "budget.unlimited-never-stops",
    kind: "budgetScene",
    input: {
      maxTokens: null,
      ops: [
        { op: "beginRound" },
        { op: "recordUsage", inputTokens: 900000, outputTokens: 50000 },
        { op: "beginRound" },
        { op: "used" },
      ],
    },
  },
  {
    name: "budget.limit-stops-and-cache-weight",
    kind: "budgetScene",
    input: {
      maxTokens: 1000,
      ops: [
        { op: "beginRound" },
        { op: "recordUsage", inputTokens: 800, outputTokens: 100, cacheReadTokens: 700 },
        { op: "used" },
        { op: "beginRound" },
        { op: "recordUsage", inputTokens: 200, outputTokens: 0 },
        { op: "used" },
        { op: "beginRound" },
      ],
    },
  },
  {
    name: "budget.missing-usage-fields",
    kind: "budgetScene",
    input: {
      maxTokens: 10,
      ops: [
        { op: "recordUsage", outputTokens: 3 },
        { op: "used" },
        { op: "recordUsage", inputTokens: 0, outputTokens: 2 },
        { op: "used" },
        { op: "beginRound" },
      ],
    },
  },
  {
    name: "budget.rebase-only-lowers",
    kind: "budgetScene",
    input: {
      maxTokens: 100,
      ops: [
        { op: "recordUsage", inputTokens: 60, outputTokens: 20 },
        { op: "used" },
        { op: "rebase", used: 500 },
        { op: "used" },
        { op: "rebase", used: 12.8 },
        { op: "used" },
        { op: "rebase", used: -1 },
        { op: "used" },
        { op: "beginRound" },
      ],
    },
  },
  {
    name: "budget.alternating-a-b-a-b",
    kind: "budgetScene",
    input: {
      maxTokens: null,
      ops: [
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "read_file:{\"path\":\"x\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "read_file:{\"path\":\"x\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "read_file:{\"path\":\"x\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
      ],
    },
  },
  {
    name: "budget.mutating-clears-window",
    kind: "budgetScene",
    input: {
      maxTokens: null,
      ops: [
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "read_file:{\"path\":\"x\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "edit_file:{\"path\":\"x\"}", mutating: true },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "read_file:{\"path\":\"x\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
      ],
    },
  },
  {
    name: "budget.consecutive-signature-is-not-alternating",
    kind: "budgetScene",
    input: {
      maxTokens: null,
      ops: [
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
        { op: "observe", sig: "grep:{\"pattern\":\"a\"}", mutating: false },
      ],
    },
  },
  {
    name: "budget.window-drops-old-signatures",
    kind: "budgetScene",
    input: {
      maxTokens: null,
      ops: Array.from({ length: 30 }, (_, index) => ({
        op: "observe",
        sig: index % 2 === 0 ? "grep:{\"pattern\":\"a\"}" : `grep:{"pattern":"p${index}"}`,
        mutating: false,
      })),
    },
  },
  {
    name: "loop.three-then-five-then-eight",
    kind: "loopScene",
    input: {
      ops: [
        { op: "reset", session: "s1" },
        ...Array.from({ length: 9 }, () => ({
          op: "note",
          session: "s1",
          tool: "read_file",
          input: { path: "a.ts", offset: 1 },
          output: "1: alpha\n2: beta\n",
        })),
      ],
    },
  },
  {
    name: "loop.different-output-resets-count",
    kind: "loopScene",
    input: {
      ops: [
        { op: "reset", session: "s1" },
        { op: "note", session: "s1", tool: "read_file", input: { path: "a.ts" }, output: "v1" },
        { op: "note", session: "s1", tool: "read_file", input: { path: "a.ts" }, output: "v1" },
        { op: "note", session: "s1", tool: "read_file", input: { path: "a.ts" }, output: "v2" },
        { op: "note", session: "s1", tool: "read_file", input: { path: "a.ts" }, output: "v2" },
        { op: "note", session: "s1", tool: "read_file", input: { path: "a.ts" }, output: "v2" },
      ],
    },
  },
  {
    name: "loop.block-after-eight",
    kind: "loopScene",
    input: {
      ops: [
        { op: "reset", session: "s1" },
        ...Array.from({ length: 8 }, () => ({
          op: "note",
          session: "s1",
          tool: "grep",
          input: { pattern: "TODO", path: "." },
          output: "src/a.ts:1:TODO\n",
        })),
        { op: "block", session: "s1", tool: "grep", input: { path: ".", pattern: "TODO" } },
        { op: "block", session: "s1", tool: "grep", input: { pattern: "FIXME", path: "." } },
      ],
    },
  },
  {
    name: "loop.reset-separates-turns",
    kind: "loopScene",
    input: {
      ops: [
        { op: "reset", session: "s1" },
        { op: "note", session: "s1", tool: "glob", input: { pattern: "*.ts" }, output: "a.ts" },
        { op: "note", session: "s1", tool: "glob", input: { pattern: "*.ts" }, output: "a.ts" },
        { op: "note", session: "s1", tool: "glob", input: { pattern: "*.ts" }, output: "a.ts" },
        { op: "reset", session: "s1" },
        { op: "note", session: "s1", tool: "glob", input: { pattern: "*.ts" }, output: "a.ts" },
        { op: "block", session: "s1", tool: "glob", input: { pattern: "*.ts" } },
      ],
    },
  },
  {
    name: "loop.sessions-are-independent",
    kind: "loopScene",
    input: {
      ops: [
        { op: "reset", session: "s1" },
        { op: "reset", session: "s2" },
        { op: "note", session: "s1", tool: "list_dir", input: { path: "." }, output: "x" },
        { op: "note", session: "s1", tool: "list_dir", input: { path: "." }, output: "x" },
        { op: "note", session: "s1", tool: "list_dir", input: { path: "." }, output: "x" },
        { op: "note", session: "s2", tool: "list_dir", input: { path: "." }, output: "x" },
        { op: "block", session: "s2", tool: "list_dir", input: { path: "." } },
      ],
    },
  },
];

function runBudgetScene(input) {
  const budget = new budgetMod.TurnBudget(
    input.maxTokens === null ? {} : { maxTokens: input.maxTokens },
  );
  return input.ops.map((step) => {
    switch (step.op) {
      case "beginRound": {
        const gate = budget.beginRound();
        return gate.stop ?? null;
      }
      case "recordUsage": {
        const usage = {};
        if ("inputTokens" in step) usage.inputTokens = step.inputTokens;
        if ("outputTokens" in step) usage.outputTokens = step.outputTokens;
        if ("cacheReadTokens" in step) usage.cacheReadTokens = step.cacheReadTokens;
        budget.recordUsage(usage);
        return budget.usedTokens;
      }
      case "rebase": {
        budget.rebase(step.used);
        return budget.usedTokens;
      }
      case "observe": {
        const verdict = budget.observeCall(step.sig, step.mutating);
        return verdict.reminder ?? null;
      }
      case "used":
        return budget.usedTokens;
      default:
        throw new Error(`unknown budget op ${step.op}`);
    }
  });
}

function runLoopScene(input) {
  const guard = new loopMod.LoopGuard();
  return input.ops.map((step) => {
    switch (step.op) {
      case "reset":
        guard.reset(step.session);
        return null;
      case "note": {
        const reminder = guard.noteResult(step.session, step.tool, step.input, step.output);
        return reminder === "" ? null : reminder;
      }
      case "block":
        return guard.blockNotice(step.session, step.tool, step.input);
      default:
        throw new Error(`unknown loop op ${step.op}`);
    }
  });
}

function run(testCase) {
  switch (testCase.kind) {
    case "constants":
      return {
        ALTERNATING_WINDOW: budgetMod.ALTERNATING_WINDOW,
        CACHE_READ_WEIGHT: budgetMod.CACHE_READ_WEIGHT,
        ALTERNATING_REPEAT_REMIND: budgetMod.ALTERNATING_REPEAT_REMIND,
        TURN_TOKEN_LIMIT_NOTE: budgetMod.TURN_TOKEN_LIMIT_NOTE,
        LOOP_REMIND_AT: loopMod.LOOP_REMIND_AT,
        LOOP_WARN_AT: loopMod.LOOP_WARN_AT,
        LOOP_STRONG_REMIND_AT: loopMod.LOOP_STRONG_REMIND_AT,
        RESULT_DEDUPE_TURNS: loopMod.RESULT_DEDUPE_TURNS,
        MIN_PARTIAL_COVERAGE: loopMod.MIN_PARTIAL_COVERAGE,
      };
    case "callSignature":
      return budgetMod.callSignature(testCase.input.tool, testCase.input.raw);
    case "alternatingReminder":
      return budgetMod.alternatingReminder(testCase.input.tool, testCase.input.count);
    case "loopBlockMessage":
      return loopMod.loopBlockMessage(testCase.input.tool);
    case "budgetScene":
      return runBudgetScene(testCase.input);
    case "loopScene":
      return runLoopScene(testCase.input);
    default:
      throw new Error(`unknown kind ${testCase.kind}`);
  }
}

function record() {
  const recorded = cases.map((testCase) => ({
    name: testCase.name,
    kind: testCase.kind,
    input: testCase.input,
    output: run(testCase),
  }));
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(
    path.join(outDir, "cases.json"),
    `${JSON.stringify({ cases: recorded }, null, 2)}\n`,
  );
  console.log(`recorded ${recorded.length} cases → fixtures/guards/cases.json`);
}

function check() {
  const file = path.join(outDir, "cases.json");
  const payload = JSON.parse(fs.readFileSync(file, "utf8"));
  let drifted = 0;
  for (const testCase of payload.cases) {
    const actual = run(testCase);
    if (JSON.stringify(actual) !== JSON.stringify(testCase.output)) {
      drifted += 1;
      console.error(`stale: ${testCase.name}`);
      console.error(`  recorded: ${JSON.stringify(testCase.output)}`);
      console.error(`  actual:   ${JSON.stringify(actual)}`);
    }
  }
  if (drifted > 0) {
    console.error(`${drifted} case(s) drifted — rerun with \`record\``);
    process.exit(1);
  }
  console.log(`checked ${payload.cases.length} cases — fixtures match Node`);
}

const mode = process.argv[2] ?? "check";
if (mode === "record") record();
else if (mode === "check") check();
else {
  console.error(`unknown mode ${mode}`);
  process.exit(1);
}
