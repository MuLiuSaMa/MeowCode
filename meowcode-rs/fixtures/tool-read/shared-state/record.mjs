#!/usr/bin/env node
/**
 * 「读状态表跨工具共享」的契约录制：`meowcode-rs/fixtures/tool-read/shared-state/`
 *
 *   node meowcode-rs/fixtures/tool-read/shared-state/record.mjs
 *
 * 用 Node 真实的 `executeTool` 跑多步序列，把每一步 `{ok, output}` 与序列之后的文件树
 * 录到 `node/<name>.json`。序列里可以夹外部改动（`{"op":"write"}`：直接落盘，不经过工具）
 * ——这正是 stale 提示要识别的那一档。
 *
 * 三个序列：
 *  1. `read_file` → 外部改文件 → `edit_file`：编辑必须带 stale 提示；
 *  2. `write_file` → `edit_file`：写工具刷新过登记，编辑不带提示；
 *  3. `read_file` → 外部改文件 → `write_file` → `edit_file`：写工具把登记刷成新版本，
 *     编辑同样不带提示（证明 `recordWrite` 真的清掉了 stale，而不只是「从没读过」）。
 *
 * Rust 侧 `meow-core/tests/tools.rs` 按同样的顺序经过 `ReadOnlyRunner` / `WriteRunner` 重放。
 */
import { promises as fs } from "node:fs";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "..", "..", "..", "..");
const casesPath = path.join(here, "cases.json");
const recordingsDir = path.join(here, "node");
const ROOT_PLACEHOLDER = "<root>";

const { executeTool } = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "tools.js")).href
);

const b64 = (text) => Buffer.from(text, "utf8").toString("base64");
const LF_SRC = "alpha\nbeta\ngamma\ndelta\n";

const cases = [
  {
    name: "read-then-external-change-then-edit",
    tree: { files: { "a.txt": b64(LF_SRC) } },
    steps: [
      { op: "call", tool: "read_file", input: { path: "a.txt" } },
      { op: "write", path: "a.txt", base64: b64(`${LF_SRC}// touched externally\n`) },
      {
        op: "call",
        tool: "edit_file",
        input: { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
      },
    ],
  },
  {
    name: "write-then-edit",
    tree: { files: { "a.txt": b64(LF_SRC) } },
    steps: [
      {
        op: "call",
        tool: "write_file",
        input: { path: "a.txt", content: "alpha\nbeta\ngamma\n" },
      },
      {
        op: "call",
        tool: "edit_file",
        input: { path: "a.txt", oldString: "beta", newString: "BETA" },
      },
    ],
  },
  {
    name: "read-then-external-change-then-write-then-edit",
    tree: { files: { "a.txt": b64(LF_SRC) } },
    steps: [
      { op: "call", tool: "read_file", input: { path: "a.txt" } },
      { op: "write", path: "a.txt", base64: b64(`${LF_SRC}// touched externally\n`) },
      {
        op: "call",
        tool: "write_file",
        input: { path: "a.txt", content: "one\ntwo\nthree\n" },
      },
      {
        op: "call",
        tool: "edit_file",
        input: { path: "a.txt", oldString: "two", newString: "TWO" },
      },
    ],
  },
];

/** 录制里出现的绝对路径统一换成 `<root>`（io 错误文案可能带路径）。 */
const normalize = (text, root) => text.split(root).join(ROOT_PLACEHOLDER);

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree.files ?? {})) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    await writeFile(target, Buffer.from(content, "base64"));
  }
}

/** 序列之后的文件树：相对路径 → 原始字节的 base64。 */
async function readTree(root) {
  const files = {};
  const walk = async (dir, prefix) => {
    for (const entry of await readdir(dir, { withFileTypes: true })) {
      const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
      const absolute = path.join(dir, entry.name);
      if (entry.isDirectory()) await walk(absolute, relative);
      else if (entry.isFile()) files[relative] = (await fs.readFile(absolute)).toString("base64");
    }
  };
  await walk(root, "");
  return files;
}

const table = { rootPlaceholder: ROOT_PLACEHOLDER, cases };
await writeFile(casesPath, `${JSON.stringify(table, null, 2)}\n`, "utf8");

await rm(recordingsDir, { recursive: true, force: true });
await mkdir(recordingsDir, { recursive: true });

const base = await mkdtemp(path.join(os.tmpdir(), "meow-shared-state-"));
try {
  for (const testCase of cases) {
    const holder = path.join(base, testCase.name);
    const root = path.join(holder, "ws");
    await mkdir(root, { recursive: true });
    const realRoot = await fs.realpath(root);
    try {
      await materialize(realRoot, testCase.tree);
      const calls = [];
      for (const step of testCase.steps) {
        if (step.op === "write") {
          const target = path.join(realRoot, step.path);
          await mkdir(path.dirname(target), { recursive: true });
          await writeFile(target, Buffer.from(step.base64, "base64"));
          continue;
        }
        if (step.op !== "call") throw new Error(`${testCase.name}: 未知步骤 ${step.op}`);
        const result = await executeTool(step.tool, step.input, realRoot, {
          allowOutsideWorkspace: false,
        });
        calls.push({
          tool: step.tool,
          ok: result.ok,
          output: normalize(result.output, realRoot),
        });
      }
      await writeFile(
        path.join(recordingsDir, `${testCase.name}.json`),
        `${JSON.stringify({ name: testCase.name, calls, files: await readTree(realRoot) }, null, 2)}\n`,
        "utf8",
      );
    } finally {
      await rm(holder, { recursive: true, force: true });
    }
  }
} finally {
  await rm(base, { recursive: true, force: true });
}

console.log(`wrote ${cases.length} shared-state cases into ${path.relative(repoRoot, here)}`);
