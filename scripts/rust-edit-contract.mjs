#!/usr/bin/env node
/**
 * 读文件切片与 diff 渲染的契约 fixtures（`meowcode-rs/fixtures/edit/`）。
 *
 *   node scripts/rust-edit-contract.mjs record   用 Node 的 read-slice / diff / context 跑矩阵
 *   node scripts/rust-edit-contract.mjs check    重跑并与 expected.json 比对
 *
 * cost 变体里的 `tokens` 直接用 Node 的 `estimateTokens`（@文件注入的真实口径），
 * Rust 侧对应 `meow_context::estimate_tokens`。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "edit");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const { sliceLinesForModel } = await load("dist/agent/read-slice.js");
const { countDiffStats, renderDiff, renderChangeSnippet } = await load("dist/agent/diff.js");
const { estimateTokens } = await load("dist/agent/context.js");

const COSTS = {
  len: undefined,
  quarter: (text) => Math.ceil(text.length / 4),
  one: () => 1,
  tokens: (text) => estimateTokens(text),
};

const CONTENTS = [
  "",
  "a",
  "a\nb\nc",
  "a\r\nb\r\nc",
  "a\nb\n",
  "中文\n内容\n第三行",
  "x".repeat(300),
  "x".repeat(300) + "\nsecond",
  Array.from({ length: 40 }, (_, index) => `line ${index + 1}`).join("\n"),
  "😀\n😀😀\n中😀文",
];
const BUDGETS = [0, 5, 100, -5];
const STARTS = [undefined, 2, 1_000, 0];
const MAX_LINES = [undefined, 1, 0];
const OMIT_NOTES = [false, true];

const PAIRS = [
  { target: "a.ts", before: "", after: "" },
  { target: "a.ts", before: "same\n", after: "same\n" },
  { target: "a.ts", before: "", after: "hello\n" },
  { target: "a.ts", before: "a\n", after: "b" },
  { target: "a.ts", before: "1\n2\n3\n4\n5\n6\n7\n8\n9\n", after: "1\n2\n3\n4\nX\n6\n7\n8\n9\n" },
  { target: "dir/b.ts", before: "a\r\nb\r\n", after: "a\r\nc\r\n" },
  { target: "中文.ts", before: "中文\n旧\n", after: "中文\n新\n" },
  {
    target: "big.ts",
    before: Array.from({ length: 1_900 }, (_, index) => `a${index}`).join("\n"),
    after: Array.from({ length: 1_900 }, (_, index) => `b${index}`).join("\n"),
  },
  {
    target: "huge.ts",
    before: Array.from({ length: 3_000 }, (_, index) => `l${index}`).join("\n"),
    after: Array.from({ length: 3_000 }, (_, index) => `r${index}`).join("\n"),
  },
  { target: "emoji.ts", before: "😀\n😀\n", after: "😀\n😃\n" },
];

const DIFF_TEXTS = [
  "",
  "--- a/x\n+++ b/x\n@@\n- old\n+ new\n",
  "--- a/x\n+++ b/x\n@@\n  ctx\n- old\n+ new\n... [diff truncated]\n",
  "+ leading plus\n- leading minus\n",
  "++ double\n-- double\n",
  "\\ No newline at end of file\n",
  "... [3 more diff lines]\n+ a\n- b\n",
];

const cases = [];
// 大文本只存一份，用例按索引引用（否则 expected.json 会膨胀到 10MB）
const contents = CONTENTS;
const pairs = PAIRS;
const diffs = DIFF_TEXTS;

for (let contentIndex = 0; contentIndex < contents.length; contentIndex += 1) {
  const content = contents[contentIndex];
  for (const budget of BUDGETS) {
    for (const start of STARTS) {
      for (const maxLines of MAX_LINES) {
        for (const omitNotes of OMIT_NOTES) {
          for (const [costName, cost] of Object.entries(COSTS)) {
            const options = {
              budget,
              ...(cost === undefined ? {} : { cost }),
              ...(start === undefined ? {} : { start }),
              ...(maxLines === undefined ? {} : { maxLines }),
              ...(omitNotes ? { omitNotes: true } : {}),
            };
            cases.push({
              op: "slice",
              contentIndex,
              budget,
              start: start ?? null,
              maxLines: maxLines ?? null,
              omitNotes,
              cost: costName,
              result: sliceLinesForModel(content, options),
            });
          }
        }
      }
    }
  }
}

for (let diffIndex = 0; diffIndex < diffs.length; diffIndex += 1) {
  cases.push({ op: "countDiffStats", diffIndex, result: countDiffStats(diffs[diffIndex]) });
}

for (let pairIndex = 0; pairIndex < pairs.length; pairIndex += 1) {
  const pair = pairs[pairIndex];
  cases.push({
    op: "renderDiff",
    pairIndex,
    result: renderDiff(pair.target, pair.before, pair.after),
  });
  for (const maxLines of [undefined, 1, 0, 5, 1_000]) {
    cases.push({
      op: "renderChangeSnippet",
      pairIndex,
      maxLines: maxLines ?? null,
      result:
        maxLines === undefined
          ? renderChangeSnippet(pair.target, pair.before, pair.after)
          : renderChangeSnippet(pair.target, pair.before, pair.after, maxLines),
    });
  }
}

const command = process.argv[2] ?? "record";
const payload = { contents, pairs, diffs, cases };
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    JSON.stringify(payload, null, 2) + "\n",
    "utf8",
  );
  console.log(`recorded ${cases.length} edit cases to meowcode-rs/fixtures/edit/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(cases);
  console.log(same ? `${cases.length} cases match` : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
