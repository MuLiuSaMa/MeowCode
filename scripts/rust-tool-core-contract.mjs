#!/usr/bin/env node
/**
 * 工具层共享基元的契约 fixtures（`meowcode-rs/fixtures/tool-core/`）：
 * `src/agent/tool-contract.ts`（每工具契约）与 `src/agent/tool-output.ts`（输出落盘与清理）。
 *
 *   node scripts/rust-tool-core-contract.mjs record   用 Node 录契约表与落盘行为
 *   node scripts/rust-tool-core-contract.mjs check    重跑并与 expected.json 比对
 *
 * 落盘文件名带时间戳与随机后缀，录制时归一化成 `<stamp>` / `<id>` 占位符；
 * 真正要钉的是「返回的相对路径形状、文件内容、7 天清理行为」。
 */
import { mkdir, mkdtemp, readFile, rm, stat, utimes, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-core");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const contract = await load("dist/agent/tool-contract.js");
const output = await load("dist/agent/tool-output.js");

const NAMES = [
  ...Object.keys(contract.BUILTIN_TOOL_CONTRACTS),
  "unknown_tool",
  "read_file",
];

const normalize = (relative) =>
  relative
    .replace(/\d{4}-\d{2}-\d{2}T[\d-]+Z/, "<stamp>")
    .replace(/-[0-9a-f]{8}\.log$/, "-<id>.log");

async function recordPersist() {
  const workspace = await mkdtemp(path.join(os.tmpdir(), "meow-tool-core-"));
  try {
    const textPath = await output.persistToolOutput(workspace, "grep", "hello\n");
    const textFile = path.join(workspace, ...textPath.split("/"));
    const textContent = await readFile(textFile, "utf8");

    const binary = Buffer.from([0, 159, 146, 150]);
    const binaryPath = await output.persistToolOutputBytes(workspace, "mcp", binary);
    const binaryFile = path.join(workspace, ...binaryPath.split("/"));
    const binaryContent = (await readFile(binaryFile)).toString("base64");

    // 清理：放一个 8 天前的文件，再落一次盘应把它清掉
    const dir = path.join(workspace, ".meowcode", "tool-output");
    const old = path.join(dir, "old.log");
    await writeFile(old, "x");
    const eightDaysAgo = new Date(Date.now() - 8 * 24 * 60 * 60 * 1000);
    await utimes(old, eightDaysAgo, eightDaysAgo);
    const fresh = path.join(dir, "fresh.log");
    await writeFile(fresh, "y");
    await output.sweepToolOutput(workspace);
    const oldGone = !(await stat(old).then(() => true).catch(() => false));
    const freshKept = await stat(fresh).then(() => true).catch(() => false);

    // 目录不存在时 sweep 不抛
    const empty = await mkdtemp(path.join(os.tmpdir(), "meow-tool-core-empty-"));
    await output.sweepToolOutput(empty);
    await rm(empty, { recursive: true, force: true });

    return {
      textPath: normalize(textPath),
      textContent,
      binaryPath: normalize(binaryPath),
      binaryContent,
      oldGone,
      freshKept,
    };
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
}

const expected = {
  constants: {
    toolOutputDir: output.TOOL_OUTPUT_DIR.split(path.sep).join("/"),
    retentionMs: output.TOOL_OUTPUT_RETENTION_MS,
    readManyMaxPaths: contract.READ_MANY_MAX_PATHS,
  },
  contractsText: JSON.stringify(contract.BUILTIN_TOOL_CONTRACTS),
  contracts: NAMES.map((name) => ({
    name,
    contract: contract.builtinToolContract(name) ?? null,
    args: contract.builtinToolArgs(name) ?? null,
    parallelSafe: contract.isParallelSafeContract(contract.builtinToolContract(name)),
  })),
  parallelSafeUndefined: contract.isParallelSafeContract(undefined),
  persist: await recordPersist(),
};

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    `${JSON.stringify(expected, null, 2)}\n`,
    "utf8",
  );
  console.log(`recorded tool-core contract to meowcode-rs/fixtures/tool-core/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored) === JSON.stringify(expected);
  console.log(same ? "tool-core recordings match Node" : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
