#!/usr/bin/env node
/**
 * @文件提及与附件引用解析的契约 fixtures（`meowcode-rs/fixtures/mentions/`）。
 *
 *   node scripts/rust-mentions-contract.mjs record   用 Node 的 file-mentions.js 跑矩阵
 *   node scripts/rust-mentions-contract.mjs check    重跑并与 expected.json 比对
 *
 * 只覆盖纯解析那一半（`buildFileMentionContext` 要读文件与 PDF，不在这里）。
 * `mentionPathKey` / `collectAttachmentRoots` 在 Node 里读 `process.platform`，
 * 录制只能钉住本机（win32）一侧；Rust 侧的平台参数是显式的。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "mentions");
const module = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "file-mentions.js")).href
);

const PATHS = [
  "D:\\repo\\a.ts",
  "d:/repo/a.ts",
  "D:/repo//a.ts",
  "/home/me/a.ts",
  "/home/me/../me/a.ts",
  "relative/a.ts",
  "./a.ts",
  "",
  "\\\\server\\share\\a.ts",
  "C:relative",
];

const MENTION_TEXTS = [
  "",
  "@a.ts",
  "see @a.ts and @b.ts",
  "see @a.ts and @a.ts",
  "mail me@example.com",
  "(@a.ts) （@b.ts） ，@c.ts，；@d.ts；、@e.ts、。@f.ts。",
  "@\"with space.ts\" and @plain.ts",
  "trailing @a.ts, and @b.ts; plus @c.ts! and @d.ts?",
  "@a.ts@inner @b.ts",
  "text\n@line-start.ts",
  "@",
  "@ ",
  "@\"unterminated",
  "中文@文件.ts 与 @中文/路径.ts",
  "@a.ts。@b.ts",
  "  @leading-space.ts",
  "@a.ts\t@b.ts",
];

const ATTACHMENT_TEXTS = [
  "",
  "【附件】a.ts · D:/w/a.ts",
  "【附件】a.ts · D:/w/a.ts\n【附件】b.pdf · D:/w/b.pdf",
  "【附件】a.ts · D:/w/a.ts\n【附件】a.ts · D:/w/a.ts",
  "【附件】a.ts · D:/w/a.ts\n\n正文 【附件】c · D:/w/c",
  "正文\n\n【附件】c · D:/w/c",
  "【附件】 · D:/w/a.ts",
  "【附件】a.ts ·",
  "  【附件】a.ts · D:/w/a.ts  ",
  "【附件】a.ts ·  D:/w/a.ts ",
];

const REFERENCE_TEXTS = [
  "",
  "【附件】a.ts · D:/w/a.ts",
  "【附件】a.ts · D:/w/a.ts\n\n正文",
  "【附件】a.ts · D:/w/a.ts\n【技能引用】x · skill-id\n【插件引用】p · plugin-id\n【插件命令】c · cmd\n\n正文",
  "【附件】a.ts/ · D:/w/a.ts\n\n正文",
  "【附件】 · D:/w/a.ts\n\n正文",
  "【技能引用】x · skill\n\n",
  "正文 【附件】a.ts · D:/w/a.ts",
  "\n\n【附件】a.ts · D:/w/a.ts\n\n正文",
  "【附件】a.ts · D:/w/a.ts\n\n",
];

const MESSAGE_SETS = [
  [],
  [{ role: "user", content: "【附件】a.ts · D:/w/a.ts\n\n正文" }],
  [
    { role: "user", content: "【附件】a.ts · D:/w/a.ts\n\n正文" },
    { role: "assistant", content: "【附件】ignored · D:/w/ignored" },
    { role: "user", content: "【附件】A.TS · d:/W/a.ts\n【附件】b.pdf · D:/w/b.pdf\n\n正文" },
    { role: "user", content: [{ type: "text", text: "not a string" }] },
  ],
  [{ role: "user", content: "【附件】rel · relative/a.ts\n\n正文" }],
  [
    {
      role: "user",
      content:
        '注入块 {"path":"D:\\\\w\\\\a.ts"} 与 {"path":"D:/w/a.ts"} 与 {"path":"./rel.ts"}',
    },
  ],
];

const BUDGETS = [undefined, null, 0, -1, Number.NaN, 1, 1_000, 10_000, 39_999, 40_000, 200_000, 1e9];

const cases = [];

for (const value of PATHS) {
  cases.push({ op: "mentionPathKey", value, result: module.mentionPathKey(value) });
}
for (const text of MENTION_TEXTS) {
  cases.push({ op: "extractFileMentions", text, result: module.extractFileMentions(text) });
}
for (const text of ATTACHMENT_TEXTS) {
  cases.push({ op: "extractAttachmentPaths", text, result: module.extractAttachmentPaths(text) });
}
for (const text of REFERENCE_TEXTS) {
  cases.push({ op: "stripReferenceHeader", text, result: module.stripReferenceHeader(text) });
  cases.push({ op: "referenceLabel", text, result: module.referenceLabel(text) });
}
for (const messages of MESSAGE_SETS) {
  cases.push({
    op: "collectAttachmentRoots",
    messages,
    result: module.collectAttachmentRoots(messages),
  });
  cases.push({
    op: "collectInjectedPaths",
    messages,
    result: [...module.collectInjectedPaths(messages)],
  });
}
for (const value of BUDGETS) {
  cases.push({
    op: "mentionTokenBudget",
    value: value === undefined ? null : Number.isNaN(value) ? "NaN" : value,
    result: module.mentionTokenBudget(value),
  });
}

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    JSON.stringify({ cases }, null, 2) + "\n",
    "utf8",
  );
  console.log(
    `recorded ${cases.length} mention cases to meowcode-rs/fixtures/mentions/expected.json`,
  );
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(cases);
  console.log(same ? `${cases.length} cases match` : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
