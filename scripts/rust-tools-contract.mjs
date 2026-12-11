#!/usr/bin/env node
/**
 * 工具定义注册表的契约 fixtures（`meowcode-rs/fixtures/tools/`）。
 *
 *   node scripts/rust-tools-contract.mjs record   从 `dist/agent/tools.js` 导入 `toolDefinitions`，
 *                                                 写 raw 版 `tool-definitions.json`（`JSON.stringify`
 *                                                 原样，无结尾换行，Rust 侧逐字节基准）与美化版
 *                                                 `tool-definitions.pretty.json`（人读）、
 *                                                 `tool-definitions.meta.json`（录制平台/数量/名字）
 *   node scripts/rust-tools-contract.mjs check    把当前 dist 的 `toolDefinitions` 与已录制的 raw
 *                                                 版逐字节比对（漂移时给出首个差异位置）
 *
 * 只录定义（name / description / parameters），执行器不在本契约范围内。
 *
 * 模块级副作用：`tools.ts` 顶层只建空表与常量，真正的副作用都在函数体里；这里动态 import
 * 后只读导出，不调用任何执行器。录制平台是动态字段的一部分：`run_command` 的描述与
 * `command` 字段的说明在非 Windows 上是 POSIX 变体（详见 `meow-tools` crate 文档），
 * 本契约录的是录制平台上的形状。
 */
import { readFile, mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tools");
const toolsModulePath = path.join(repoRoot, "dist", "agent", "tools.js");

/** Node 侧的注册表规模：数量变化必须同步 Rust 侧，避免契约静默漏项。 */
const EXPECTED_TOOL_COUNT = 29;

async function loadToolDefinitions() {
  const module = await import(pathToFileURL(toolsModulePath).href);
  const definitions = module.toolDefinitions;
  if (!Array.isArray(definitions)) {
    throw new Error(`${toolsModulePath} does not export a toolDefinitions array`);
  }
  if (definitions.length !== EXPECTED_TOOL_COUNT) {
    throw new Error(
      `toolDefinitions has ${definitions.length} entries, expected ${EXPECTED_TOOL_COUNT}; ` +
        "update meow-tools and this contract together",
    );
  }
  return definitions;
}

/** 首个差异的字节偏移 + 两侧前后文；录制与校验共用。 */
function describeFirstDifference(expected, actual) {
  const expectedBytes = Buffer.from(expected, "utf8");
  const actualBytes = Buffer.from(actual, "utf8");
  const limit = Math.min(expectedBytes.length, actualBytes.length);
  let offset = 0;
  while (offset < limit && expectedBytes[offset] === actualBytes[offset]) offset += 1;

  // 逐字节偏移可能落在 UTF-8 多字节字符中间：向两侧退到字符边界只影响展示窗口。
  const window = (bytes) => {
    let start = Math.max(0, offset - 60);
    let end = Math.min(bytes.length, offset + 60);
    while (start > 0 && (bytes[start] & 0xc0) === 0x80) start -= 1;
    while (end < bytes.length && (bytes[end] & 0xc0) === 0x80) end += 1;
    return bytes.subarray(start, end).toString("utf8");
  };

  return [
    `first difference at byte ${offset} (expected ${expectedBytes.length} bytes, actual ${actualBytes.length} bytes)`,
    `expected …${window(expectedBytes)}…`,
    `actual   …${window(actualBytes)}…`,
  ].join("\n");
}

async function record() {
  const definitions = await loadToolDefinitions();
  // JSON.stringify 的原始字符串就是契约：两边都比这一串字节，美化版只供人读。
  const raw = JSON.stringify(definitions);
  const names = definitions.map((definition) => definition.function.name);

  await mkdir(fixturesDir, { recursive: true });
  await writeFile(path.join(fixturesDir, "tool-definitions.json"), raw, "utf8");
  await writeFile(
    path.join(fixturesDir, "tool-definitions.pretty.json"),
    `${JSON.stringify(definitions, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    path.join(fixturesDir, "tool-definitions.meta.json"),
    `${JSON.stringify({ platform: process.platform, count: definitions.length, names }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${definitions.length} tool definitions (${raw.length} bytes) to ` +
      path.relative(repoRoot, fixturesDir).split(path.sep).join("/"),
  );
}

async function check() {
  const definitions = await loadToolDefinitions();
  const actual = JSON.stringify(definitions);
  const fixturePath = path.join(fixturesDir, "tool-definitions.json");
  let expected;
  try {
    expected = await readFile(fixturePath, "utf8");
  } catch {
    throw new Error(`${fixturePath} is missing: run \`node scripts/rust-tools-contract.mjs record\``);
  }
  if (expected !== actual) {
    throw new Error(`tool-definitions.json drifted from dist:\n${describeFirstDifference(expected, actual)}`);
  }
  console.log(`tool definitions match the fixture byte for byte (${actual.length} bytes, ${definitions.length} tools)`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-tools-contract.mjs <record|check>");
  process.exitCode = 1;
}
