#!/usr/bin/env node
/**
 * `/git/commit-message` 的纯函数契约（↔ `src/agent/commit-message.ts`）。
 *
 * 三个导出函数 + 两条失败文案都在 Node 侧直接跑，输入输出逐字节落盘；
 * Rust 的 `meow-server/src/commit_message.rs` 必须逐字节复现。
 *
 *   node scripts/rust-git-message-contract.mjs record   # 重新录制（会覆盖 fixtures）
 *   node scripts/rust-git-message-contract.mjs check    # 只校验 Rust 侧读到的 fixture 自洽
 *
 * fixtures 位置：meowcode-rs/fixtures/git-message/cases.json
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = path.join(root, "meowcode-rs", "fixtures", "git-message");
const mod = await import(pathToFileURL(path.join(root, "dist", "agent", "commit-message.js")).href);

const context = (patchText, statText, subjects) => ({
  recentSubjects: subjects ?? ["feat: alpha", "fix(beta): 修正", "  ", "chore: gamma"],
  statText: statText ?? " src/a.ts | 3 ++-\n package-lock.json | 900 +++++\n dist/x.js | 2 ++\n",
  patchText: patchText ?? "",
});

const twoFilePatch = [
  "diff --git a/package-lock.json b/package-lock.json",
  "@@ -1 +1 @@",
  '-"a"',
  '+"b"',
  "diff --git a/src/a.ts b/src/a.ts",
  "@@ -1,2 +1,3 @@",
  " const x = 1;",
  "+const y = 2;",
  "diff --git a/docs/read me.md b/docs/read me.md",
  "@@ -1 +1 @@",
  "-old",
  "+new",
].join("\n");

const cases = [
  {
    name: "summarize-patch.drops-noise-and-keeps-order",
    kind: "summarizePatch",
    input: twoFilePatch,
  },
  {
    name: "summarize-patch.empty",
    kind: "summarizePatch",
    input: "",
  },
  {
    name: "summarize-patch.only-noise",
    kind: "summarizePatch",
    input: "diff --git a/yarn.lock b/yarn.lock\n@@ -1 +1 @@\n-a\n+b\n",
  },
  {
    name: "prompt.full",
    kind: "buildUserPrompt",
    input: {
      context: context(twoFilePatch),
    },
  },
  {
    name: "prompt.no-staged-diff",
    kind: "buildUserPrompt",
    input: { context: { recentSubjects: [], statText: "", patchText: "" } },
  },
  {
    name: "prompt.noise-only-stat-and-patch",
    kind: "buildUserPrompt",
    input: {
      context: context("diff --git a/pkg/yarn.lock b/pkg/yarn.lock\n@@ -1 +1 @@\n-a\n+b\n"),
    },
  },
  {
    name: "clean.plain",
    kind: "cleanCommitMessage",
    input: "feat: add widget",
  },
  {
    name: "clean.fenced-json",
    kind: "cleanCommitMessage",
    input: '```json\n{"message":"fix(api): handle null"}\n```',
  },
  {
    name: "clean.thinking-block",
    kind: "cleanCommitMessage",
    input: "<THINK>hmm</THINK>\n提交信息：refactor: split module",
  },
  {
    name: "clean.label-and-bullets",
    kind: "cleanCommitMessage",
    input: "Commit message: chore: bump deps\n\n- one  \n- two",
  },
  {
    name: "clean.trailing-period-and-bullet-subject",
    kind: "cleanCommitMessage",
    input: "- feat: ship it.\n\ndetails here",
  },
  {
    name: "clean.empty-after-strip",
    kind: "cleanCommitMessage",
    input: "<THINK>only thinking</THINK>",
  },
  {
    name: "clean.long-subject-clipped",
    kind: "cleanCommitMessage",
    input: `${"甲".repeat(90)}\n\nbody`,
  },
  {
    name: "clean.crlf",
    kind: "cleanCommitMessage",
    input: "fix: crlf\r\n\r\nline one\r\nline two\r\n",
  },
  {
    name: "clean.not-json-brace",
    kind: "cleanCommitMessage",
    input: "{not json",
  },
];

function run(testCase) {
  switch (testCase.kind) {
    case "summarizePatch":
      return mod.summarizePatch(testCase.input);
    case "buildUserPrompt":
      return mod.buildUserPrompt(testCase.input.context);
    case "cleanCommitMessage":
      return mod.cleanCommitMessage(testCase.input);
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
  const payload = { cases: recorded };
  fs.writeFileSync(
    path.join(outDir, "cases.json"),
    `${JSON.stringify(payload, null, 2)}\n`,
  );
  console.log(`recorded ${recorded.length} cases → fixtures/git-message/cases.json`);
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
