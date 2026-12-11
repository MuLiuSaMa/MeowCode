#!/usr/bin/env node
/**
 * 会话级 git worktree 的契约 fixtures（`meowcode-rs/fixtures/worktree/`）。
 *
 *   node scripts/rust-worktree-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-worktree-contract.mjs record   用 `dist/server/worktree.js` 的真实函数
 *                                                    逐个跑用例，把每一步的返回值/错误、操作后的
 *                                                    git stdout 与目录树录到 `node/<name>.json`
 *   node scripts/rust-worktree-contract.mjs check    重跑 Node 并与已落盘 fixtures 逐字节比对
 *
 * 录制前提：先 `pnpm build:agent`（`dist/server/worktree.js` 是 tsc 产物）。
 *
 * # 确定性
 *
 * 每个用例在全新临时目录里从零建仓库，固定身份与时间：
 *
 *   GIT_AUTHOR_NAME/EMAIL、GIT_COMMITTER_NAME/EMAIL、GIT_AUTHOR_DATE、GIT_COMMITTER_DATE
 *   （2026-01-02T03:04:05+0000）、GIT_CONFIG_NOSYSTEM=1、HOME/USERPROFILE=<root>
 *
 * 于是两边生成的 commit / blob sha 逐位相同。worktree 的 id 含时间戳与随机后缀，两边
 * 必然不同：录制与 Rust 回放把它归一成 `<id:N>`（第 N 次 create）、冲突重试里的失败 id
 * 归一成 `<id>`；`createdAt` 归一成 `<createdAt>`。目录名、分支名、`.git` 指针文件内容里的
 * id 走同一套替换，所以目录树与 `git worktree list` 的 stdout 仍然逐字节可比。
 *
 * # 每个用例的形态
 *
 *   { name, files, setup, steps, probes, sleepAfterStepMs }
 *
 * - `files`：相对 `<root>` 的文件内容（写盘前替换 `<root>`）；
 * - `setup`：`{ files?, cwd?, args?, tolerateFailure? }`，cwd 相对 `<root>`，默认 `.`；
 * - `steps`：
 *   - `{ op: "create", source, worktreesDir, fetchUpstream? }`
 *   - `{ op: "remove", worktree: "<wt:1>" }`
 *   - `{ op: "prune", worktreesDir, maxKeep, referenced: ["<wt:2>"] }`
 * - `probes`：默认是四条只读 git 命令；`[]` 表示该用例不探测；
 * - `sleepAfterStepMs`：create 之间睡一下，保证 `birthtime` 排序与创建顺序一致。
 */
import { spawnSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, readlink, lstat, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "worktree");
const worktreeModule = path.join(repoRoot, "dist", "server", "worktree.js");

const ROOT_PLACEHOLDER = "<root>";
const ID_PATTERN = "[a-z0-9._-]+-\\d{8}-\\d{6}-[0-9a-f]{4}";

const IDENTITY = {
  GIT_AUTHOR_NAME: "Meow Contract",
  GIT_AUTHOR_EMAIL: "contract@meowcode.test",
  GIT_COMMITTER_NAME: "Meow Contract",
  GIT_COMMITTER_EMAIL: "contract@meowcode.test",
  GIT_AUTHOR_DATE: "2026-01-02T03:04:05+0000",
  GIT_COMMITTER_DATE: "2026-01-02T03:04:05+0000",
  GIT_CONFIG_NOSYSTEM: "1",
  GIT_TERMINAL_PROMPT: "0",
};

// ---------------------------------------------------------------------------
// setup 步骤的小工具
// ---------------------------------------------------------------------------

const git = (cwd, args, extra = {}) => ({ cwd, args, ...extra });
const prefixFiles = (dir, map) =>
  Object.fromEntries(Object.entries(map).map(([relative, content]) => [`${dir}/${relative}`, content]));
const repoFiles = (map) => ({ files: prefixFiles("repo", map) });
const initRepo = () => git(".", ["init", "-q", "-b", "main", "repo"]);
const initBare = () => git(".", ["init", "-q", "--bare", "-b", "main", "remote.git"]);
const addAll = (dir = "repo") => git(dir, ["add", "-A"]);
const commit = (dir, message) => git(dir, ["commit", "-q", "-m", message]);
const seed = (dir, map, message) => [
  { files: prefixFiles(dir, map) },
  addAll(dir),
  commit(dir, message),
];

const base = () => [initRepo(), ...seed("repo", { "README.md": "# repo\n" }, "init")];
const upstreamBase = () => [
  ...base(),
  initBare(),
  git("repo", ["remote", "add", "origin", `${ROOT_PLACEHOLDER}/remote.git`]),
  git("repo", ["push", "-q", "-u", "origin", "main"]),
];

const DEFAULT_PROBES = [
  { cwd: "repo", args: ["worktree", "list", "--porcelain"] },
  { cwd: "repo", args: ["branch", "--list", "--format=%(refname:short)"] },
  { cwd: "repo", args: ["status", "--porcelain=v1", "--untracked-files=normal"] },
  { cwd: "repo", args: ["for-each-ref", "--format=%(refname)", "refs/meowcode-backup/"] },
];

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const cases = [
  {
    name: "create.root",
    setup: base(),
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees" }],
  },
  {
    name: "create.subdirectory",
    setup: [
      initRepo(),
      ...seed(
        "repo",
        { "packages/app/index.ts": "export const a = 1;\n", "README.md": "# repo\n" },
        "init",
      ),
    ],
    steps: [{ op: "create", source: "repo/packages/app", worktreesDir: "worktrees" }],
  },
  {
    name: "create.dirty-main",
    setup: [...base(), repoFiles({ "uncommitted.txt": "not in worktree\n" })],
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees" }],
  },
  {
    name: "create.node-modules",
    setup: [
      ...base(),
      { files: { "repo/.gitignore": "node_modules/\n" } },
      addAll(),
      commit("repo", "ignore node_modules"),
      repoFiles({ "node_modules/left-pad/index.js": "module.exports = 1;\n" }),
    ],
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees" }],
  },
  {
    name: "create.no-commits",
    setup: [initRepo()],
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees" }],
  },
  {
    name: "create.not-a-repo",
    files: { "plain/note.txt": "not a repo\n" },
    steps: [{ op: "create", source: "plain", worktreesDir: "worktrees" }],
    probes: [],
  },
  {
    name: "create.missing-path",
    steps: [{ op: "create", source: "missing", worktreesDir: "worktrees" }],
    probes: [],
  },
  {
    name: "create.file-path",
    files: { "plain.txt": "a file\n" },
    steps: [{ op: "create", source: "plain.txt", worktreesDir: "worktrees" }],
    probes: [],
  },
  {
    name: "create.fetch-upstream",
    setup: upstreamBase(),
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees", fetchUpstream: true }],
  },
  {
    name: "create.fetch-upstream-ahead",
    setup: [
      ...upstreamBase(),
      git(".", ["clone", "-q", `${ROOT_PLACEHOLDER}/remote.git`, "other"]),
      ...seed("other", { "README.md": "# upstream\n" }, "upstream"),
      git("other", ["push", "-q", "origin", "main"]),
    ],
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees", fetchUpstream: true }],
  },
  {
    name: "create.collision-exhausts-retries",
    setup: [
      ...base(),
      { files: { "repo/.git/worktrees": "not a directory\n" } },
    ],
    steps: [{ op: "create", source: "repo", worktreesDir: "worktrees" }],
  },
  {
    name: "remove.rollback",
    setup: base(),
    steps: [
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "remove", worktree: "<wt:1>" },
    ],
  },
  {
    name: "prune.under-limit",
    setup: base(),
    steps: [
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "prune", worktreesDir: "worktrees", maxKeep: 5, referenced: [] },
    ],
    sleepAfterStepMs: 30,
  },
  {
    name: "prune.missing-dir",
    steps: [{ op: "prune", worktreesDir: "worktrees", maxKeep: 1, referenced: [] }],
    probes: [],
  },
  {
    name: "prune.ignores-non-worktrees",
    files: {
      "worktrees/plain/keep.txt": "keep\n",
      "worktrees/loose.txt": "keep\n",
    },
    steps: [{ op: "prune", worktreesDir: "worktrees", maxKeep: 1, referenced: [] }],
    probes: [],
  },
  {
    name: "prune.keeps-referenced-and-dirty",
    setup: base(),
    steps: [
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "write", path: "<wt:3>/dirty.txt", content: "keep me\n" },
      {
        op: "prune",
        worktreesDir: "worktrees",
        maxKeep: 1,
        referenced: ["<wt:2>"],
      },
    ],
    sleepAfterStepMs: 30,
  },
  {
    name: "prune.node-modules-is-not-dirty",
    setup: [
      ...base(),
      { files: { "repo/.gitignore": "node_modules/\n" } },
      addAll(),
      commit("repo", "ignore node_modules"),
      repoFiles({ "node_modules/left-pad/index.js": "module.exports = 1;\n" }),
    ],
    steps: [
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "prune", worktreesDir: "worktrees", maxKeep: 1, referenced: ["<wt:2>"] },
    ],
    sleepAfterStepMs: 30,
  },
  {
    name: "prune.broken-worktree-fails",
    files: {
      "worktrees/broken/.git": `gitdir: ${ROOT_PLACEHOLDER}/repo/.git/worktrees/ghost\n`,
    },
    setup: base(),
    steps: [
      { op: "create", source: "repo", worktreesDir: "worktrees" },
      { op: "prune", worktreesDir: "worktrees", maxKeep: 1, referenced: [] },
    ],
    sleepAfterStepMs: 30,
  },
];

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      {
        rootPlaceholder: ROOT_PLACEHOLDER,
        idPattern: ID_PATTERN,
        cases: cases.map((testCase) => ({
          name: testCase.name,
          ...(testCase.files ? { files: testCase.files } : {}),
          setup: testCase.setup ?? [],
          steps: testCase.steps,
          probes: testCase.probes ?? DEFAULT_PROBES,
          ...(testCase.sleepAfterStepMs ? { sleepAfterStepMs: testCase.sleepAfterStepMs } : {}),
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} worktree cases to meowcode-rs/fixtures/worktree/cases.json`);
}

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------

function substitute(text, root) {
  return String(text).split(ROOT_PLACEHOLDER).join(root);
}

function substituteDeep(value, root) {
  if (typeof value === "string") return substitute(value, root);
  if (Array.isArray(value)) return value.map((item) => substituteDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substituteDeep(item, root)]),
    );
  }
  return value;
}

function gitEnv(root) {
  return {
    ...process.env,
    ...IDENTITY,
    HOME: root,
    USERPROFILE: root,
  };
}

function runGitRaw(root, cwd, args, tolerateFailure = false) {
  const result = spawnSync(
    "git",
    ["--no-pager", "-c", "core.quotepath=false", ...args],
    { cwd: path.resolve(root, cwd), env: gitEnv(root), encoding: "utf8" },
  );
  if (!tolerateFailure && result.status !== 0) {
    throw new Error(
      `git ${args.join(" ")} failed (${result.status}) in ${cwd}: ${result.stderr}`,
    );
  }
  return { code: result.status ?? -1, stdout: result.stdout ?? "", stderr: result.stderr ?? "" };
}

async function materialize(root, files = {}) {
  for (const [relative, content] of Object.entries(files)) {
    const file = path.resolve(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, substitute(content, root), "utf8");
  }
}

function runSetup(root, testCase) {
  for (const step of testCase.setup ?? []) {
    if (step.files) {
      for (const [relative, content] of Object.entries(step.files)) {
        const file = path.resolve(root, relative);
        mkdirSync(path.dirname(file), { recursive: true });
        writeFileSync(file, substitute(content, root), "utf8");
      }
      continue;
    }
    const args = substituteDeep(step.args ?? [], root);
    runGitRaw(root, step.cwd ?? ".", args, step.tolerateFailure === true);
  }
}

function knownIds(ctx) {
  return ctx.ids
    .slice()
    .sort((left, right) => right.concrete.length - left.concrete.length);
}

function normalizeText(text, ctx) {
  let out = String(text);
  for (const { concrete, label } of knownIds(ctx)) {
    out = out.split(concrete).join(label);
  }
  out = out.split(ctx.root).join(ROOT_PLACEHOLDER);
  out = out.split(ctx.root.split("\\").join("/")).join(ROOT_PLACEHOLDER);
  out = out.replace(new RegExp(ID_PATTERN, "g"), "<id>");
  return out;
}

function normalizeValue(value, ctx) {
  if (typeof value === "string") return normalizeText(value, ctx);
  if (Array.isArray(value)) return value.map((item) => normalizeValue(item, ctx));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      out[key] = key === "createdAt" ? "<createdAt>" : normalizeValue(item, ctx);
    }
    return out;
  }
  return value;
}

async function treeOf(dir, ctx) {
  try {
    await readdir(dir);
  } catch {
    return null;
  }
  const rows = [];
  async function walk(base, relativeBase) {
    const listing = await readdir(base, { withFileTypes: true });
    for (const entry of listing) {
      const relative = relativeBase ? `${relativeBase}/${entry.name}` : entry.name;
      const full = path.join(base, entry.name);
      const info = await lstat(full);
      const key = normalizeText(relative, ctx);
      if (info.isSymbolicLink()) {
        rows.push({ path: key, value: `link:${normalizeText(await readlink(full), ctx)}` });
      } else if (info.isDirectory()) {
        rows.push({ path: key, value: "dir" });
        await walk(full, relative);
      } else {
        rows.push({
          path: key,
          value: `file:${normalizeText(await readFile(full, "utf8"), ctx)}`,
        });
      }
    }
  }
  await walk(dir, "");
  rows.sort((left, right) => (left.path < right.path ? -1 : left.path > right.path ? 1 : 0));
  return rows;
}

function worktreeValue(worktree) {
  return {
    sourceCwd: worktree.sourceCwd,
    repoRoot: worktree.repoRoot,
    path: worktree.path,
    branch: worktree.branch,
    baseSha: worktree.baseSha,
    createdAt: worktree.createdAt,
  };
}

function errorValue(error) {
  const value = {
    code: error.code ?? "git_failed",
    message: String(error.message ?? error),
  };
  if (error.detail !== undefined) value.detail = error.detail;
  return value;
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-worktree-contract-"));
  const ctx = { root, ids: [] };
  const createResults = [];
  try {
    await materialize(root, testCase.files);
    runSetup(root, testCase);
    Object.assign(process.env, IDENTITY, { HOME: root, USERPROFILE: root });

    const { createSessionWorktree, pruneSessionWorktrees, removeSessionWorktree } = await import(
      pathToFileURL(worktreeModule).href
    );
    const steps = [];
    let worktreesDir = path.join(root, "worktrees");

    for (const step of testCase.steps) {
      let recorded;
      if (step.op === "create") {
        const source = path.resolve(root, substitute(step.source, root));
        const dir = path.resolve(root, substitute(step.worktreesDir, root));
        worktreesDir = dir;
        try {
          const created = await createSessionWorktree(source, dir, {
            fetchUpstream: step.fetchUpstream === true,
          });
          ctx.ids.push({
            concrete: path.basename(created.worktree.path),
            label: `<id:${ctx.ids.length + 1}>`,
          });
          createResults.push(created);
          recorded = {
            result: {
              worktree: worktreeValue(created.worktree),
              cwd: created.cwd,
              dirty: created.dirty,
            },
          };
        } catch (error) {
          recorded = { error: errorValue(error) };
        }
      } else if (step.op === "remove") {
        const target = createResults[Number(step.worktree.match(/<wt:(\d+)>/)?.[1]) - 1];
        if (!target) throw new Error(`unknown worktree placeholder ${step.worktree}`);
        await removeSessionWorktree(target.worktree);
        recorded = { result: null };
      } else if (step.op === "prune") {
        const dir = path.resolve(root, substitute(step.worktreesDir, root));
        worktreesDir = dir;
        const referencedPaths = new Set(
          (step.referenced ?? []).map((item) => {
            const index = Number(item.match(/<wt:(\d+)>/)?.[1]) - 1;
            const target = createResults[index];
            if (!target) throw new Error(`unknown worktree placeholder ${item}`);
            return target.worktree.path;
          }),
        );
        const result = await pruneSessionWorktrees({
          worktreesDir: dir,
          maxKeep: step.maxKeep,
          referencedPaths,
        });
        recorded = { result: { ...result } };
      } else if (step.op === "write") {
        const file = path.resolve(
          root,
          substitute(step.path, root).replace(/<wt:(\d+)>/g, (_, index) => {
            const target = createResults[Number(index) - 1];
            if (!target) throw new Error(`unknown worktree placeholder <wt:${index}>`);
            return target.worktree.path;
          }),
        );
        await mkdir(path.dirname(file), { recursive: true });
        await writeFile(file, step.content, "utf8");
        recorded = { result: null };
      } else {
        throw new Error(`unknown step op ${step.op}`);
      }
      steps.push(normalizeValue(recorded, ctx));
      if (testCase.sleepAfterStepMs) {
        await new Promise((resolve) => setTimeout(resolve, testCase.sleepAfterStepMs));
      }
    }

    const probes = [];
    for (const probe of testCase.probes ?? DEFAULT_PROBES) {
      const args = substituteDeep(probe.args, root);
      const { code, stdout } = runGitRaw(root, probe.cwd, args, true);
      probes.push({
        cwd: probe.cwd,
        args,
        code,
        stdout: normalizeText(stdout, ctx),
      });
    }

    return {
      steps,
      probes,
      tree: await treeOf(worktreesDir, ctx),
    };
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record(filter) {
  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  if (selected.length === 0) {
    console.error(`no case matches ${filter}`);
    process.exitCode = 1;
    return;
  }
  const recordings = path.join(fixturesDir, "node");
  if (!filter) await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of selected) {
    const recording = await recordCase(testCase);
    await writeFile(
      path.join(recordings, `${testCase.name}.json`),
      `${JSON.stringify(recording, null, 2)}\n`,
      "utf8",
    );
    console.log(`recorded ${testCase.name}`);
  }
  console.log(
    `recorded ${selected.length} worktree cases from Node to meowcode-rs/fixtures/worktree/node`,
  );
}

async function check(filter) {
  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  const failures = [];
  for (const testCase of selected) {
    const expectedPath = path.join(fixturesDir, "node", `${testCase.name}.json`);
    const expected = await readFile(expectedPath, "utf8").catch(() => null);
    if (expected === null) {
      failures.push(`${testCase.name}: fixture missing (${expectedPath})`);
      continue;
    }
    const actual = `${JSON.stringify(await recordCase(testCase), null, 2)}\n`;
    if (actual !== expected) failures.push(`${testCase.name}: recording drifted`);
  }
  if (failures.length > 0) {
    console.error(`worktree contract drifted:\n${failures.join("\n")}`);
    process.exitCode = 1;
    return;
  }
  console.log(`checked ${selected.length} worktree cases against Node`);
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else if (command === "check") {
  await check(filter);
} else {
  console.error("usage: node scripts/rust-worktree-contract.mjs <write|record|check> [name-filter]");
  process.exitCode = 1;
}
