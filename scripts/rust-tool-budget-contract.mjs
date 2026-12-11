#!/usr/bin/env node
/**
 * 工具输出 token 预算裁剪的契约 fixtures（`meowcode-rs/fixtures/tool-budget/`）。
 *
 *   node scripts/rust-tool-budget-contract.mjs record   用 Node 的 tool-budget.js 跑矩阵并写 expected.json
 *   node scripts/rust-tool-budget-contract.mjs check    重跑并与 expected.json 比对
 *
 * 数字按 f64 精确比对（0.25 累加在二进制里精确；这里不靠文本，避免 `12` vs `12.0` 的写法差异），
 * 文本逐字节比（含 surrogate pair 的边界）。
 */
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-budget");

const TEXTS = [
  "",
  "abc",
  "中文中文",
  "a😀b",
  "😀😀😀",
  "x".repeat(50),
  "中".repeat(30) + "x".repeat(30),
  "line1\nline2\nline3",
  "😀".repeat(10) + "中".repeat(10),
  "mixed 中a文😀b tail",
];
const BUDGETS = [0, 0.25, 0.5, 1, 2, 5, 10, 100, -1];
const HEAD_RATIOS = [undefined, 0, 0.25, 0.5, 1, 1.5, -1];
/** 自定义省略标记：与 Rust 侧的 `note` 闭包同一口径（数字按 JS 的 String(number)）。 */
const CUSTOM_NOTE = (omitted, total) => `NOTE ${omitted} / ${total}`;

function buildCases() {
  const cases = [];
  for (const text of TEXTS) {
    for (const budget of BUDGETS) {
      cases.push({ op: "head", text, budget });
      cases.push({ op: "tail", text, budget });
      for (const headRatio of HEAD_RATIOS) {
        cases.push({ op: "truncate", text, budget, headRatio });
        cases.push({ op: "truncate-note", text, budget, headRatio });
      }
    }
  }
  return cases;
}

async function runAll(module) {
  return buildCases().map((testCase) => {
    const { op, text, budget, headRatio } = testCase;
    if (op === "head") return { ...testCase, result: module.sliceHeadToTokens(text, budget) };
    if (op === "tail") return { ...testCase, result: module.sliceTailToTokens(text, budget) };
    const options = {
      ...(headRatio === undefined ? {} : { headRatio }),
      ...(op === "truncate-note" ? { note: CUSTOM_NOTE } : {}),
    };
    return { ...testCase, result: module.truncateToTokens(text, budget, options) };
  });
}

const module = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "tool-budget.js")).href
);
const results = await runAll(module);
const command = process.argv[2] ?? "record";

if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    JSON.stringify({ cases: results }, null, 2) + "\n",
    "utf8",
  );
  console.log(`recorded ${results.length} tool-budget cases to meowcode-rs/fixtures/tool-budget/expected.json`);
} else if (command === "check") {
  const { readFile } = await import("node:fs/promises");
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(results);
  console.log(same ? `${results.length} cases match` : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
