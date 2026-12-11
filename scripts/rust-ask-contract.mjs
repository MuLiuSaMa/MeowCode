#!/usr/bin/env node
/**
 * `ask_user` 题目归一化的契约 fixtures（`meowcode-rs/fixtures/ask/`）。
 *
 *   node scripts/rust-ask-contract.mjs record   用 Node 的 ask-questions.js 跑矩阵
 *   node scripts/rust-ask-contract.mjs check    重跑并与 expected.json 比对
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "ask");
const module = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "ask-questions.js")).href
);

const RAW_OPTIONS = [
  "plain",
  "  padded  ",
  "",
  "   ",
  "x".repeat(200),
  "中文".repeat(80),
  42,
  0,
  -1.5,
  1e21,
  true,
  false,
  null,
  undefined,
  ["a"],
  {},
  { label: "L" },
  { label: "   ", text: "T" },
  { text: "T", title: "Ti" },
  { title: "Ti", value: "V" },
  { value: "V", option: "O" },
  { option: "O", name: "N" },
  { name: "N" },
  { label: 5 },
  { label: true },
  { label: null },
  { description: "D" },
  { description: "  D  ", detail: "X" },
  { detail: "X", hint: "H" },
  { hint: "H", desc: "De" },
  { desc: "De", note: "N" },
  { note: "N", explanation: "E" },
  { explanation: "E" },
  { description: 7 },
  { label: "L", description: "D" },
];
const LIMITS = [undefined, 120, 200, 5, 0, 1_000];

const QUESTION_INPUTS = [
  {},
  { question: "legacy?", options: ["yes", "no"] },
  { question: "   ", options: ["yes"] },
  { question: 5, options: ["yes"] },
  { questions: "nope" },
  { questions: [] },
  { questions: [null, 5, "text", { question: "ok" }] },
  {
    questions: [
      { question: " Q1 ", options: ["a", { label: "b", description: "d" }, { nope: 1 }, 5, true] },
      { question: "Q2", options: "not-array" },
      { question: "Q3", options: [] },
      { question: "Q4" },
      { question: "Q5" },
    ],
  },
  {
    questions: [
      {
        question: "long",
        options: [{ label: "x".repeat(300), description: "y".repeat(400) }],
      },
    ],
  },
  { question: "legacy-with-object-options", options: [{ label: "L", description: "D" }] },
  { question: "legacy", questions: [{ question: "array-wins", options: ["z"] }] },
  { questions: [{ question: "q".repeat(600), options: ["a"] }] },
];

const cases = [];
for (const raw of RAW_OPTIONS) {
  for (const limit of LIMITS) {
    cases.push({
      op: "askOptionLabel",
      raw: raw === undefined ? null : raw,
      limit: limit ?? null,
      result: limit === undefined ? module.askOptionLabel(raw) : module.askOptionLabel(raw, limit),
    });
    cases.push({
      op: "askOptionDescription",
      raw: raw === undefined ? null : raw,
      limit: limit ?? null,
      result:
        limit === undefined
          ? module.askOptionDescription(raw)
          : module.askOptionDescription(raw, limit),
    });
  }
}
for (const input of QUESTION_INPUTS) {
  cases.push({ op: "normalizeAskQuestions", input, result: module.normalizeAskQuestions(input) });
}

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    JSON.stringify({ cases }, null, 2) + "\n",
    "utf8",
  );
  console.log(`recorded ${cases.length} ask cases to meowcode-rs/fixtures/ask/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(cases);
  console.log(same ? `${cases.length} cases match` : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
