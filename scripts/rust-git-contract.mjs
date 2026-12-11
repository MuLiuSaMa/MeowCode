#!/usr/bin/env node
/**
 * `/git/*` 路由的契约 fixtures（`meowcode-rs/fixtures/git/`）：status / diff / stage / unstage /
 * discard / commit / branches / log / commit 详情 / pull / push / resolve 共 14 条路由。
 *
 *   node scripts/rust-git-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-git-contract.mjs record   用 Node 服务端逐个跑用例，把响应录到 `node/<name>.json`
 *   node scripts/rust-git-contract.mjs record <name-filter>   只录匹配的几条
 *
 * `/git/commit-message` **不在契约里**：它调 LLM（`runtime.generateCommitMessage`），
 * 不属于本批次接管范围。
 *
 * # 确定性
 *
 * 每个用例在全新临时目录里从零建一个仓库（`<root>/repo`），setup 步骤（git 命令）写进
 * `cases.json`，Node 录制与 Rust 测试执行**同一串命令**，配合固定身份与时间：
 *
 *   GIT_AUTHOR_NAME/EMAIL、GIT_COMMITTER_NAME/EMAIL、GIT_AUTHOR_DATE、GIT_COMMITTER_DATE
 *   （2026-01-02T03:04:05+0000）、GIT_CONFIG_NOSYSTEM=1、HOME/USERPROFILE=<临时目录>
 *
 * 于是两边生成的 commit / blob sha 逐位相同，响应体不需要再做 `<sha>` 归一。
 * 请求里需要的 sha 用 `<sha:HEAD>`、`<sha:HEAD~1>` 占位（两边各自 `git rev-parse` 后替换），
 * 响应文本里的临时目录统一换成 `<root>`（同时替换 `\\` 与 `/` 三种写法）。
 *
 * # 每个用例的形态
 *
 *   { name, files, setup: [{ files?, cwd?, args?, tolerateFailure? }], sessionCwd,
 *     steps: [{ method, path, body? }], expectHooks: ["git_changed", ...], refs }
 *
 * - `files` / setup 里的 `files`：相对 `<root>` 的文件内容（写盘前替换 `<root>`）；
 * - `sessionCwd`：`POST /session/new` 的 cwd（相对 `<root>`），`null` = 不建活动会话；
 * - `expectHooks`：按步骤顺序期望的 `git_changed` 帧（只有写成功才发）；
 * - `refs`：步骤里用 `<sha:REF>` 时需要在录制前 `rev-parse` 的引用。
 *
 * setup 命令的失败默认视为用例写错；预期失败（例如 merge 冲突）标 `tolerateFailure: true`。
 */
import { execFileSync, fork } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "git");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "git-contract-token";
const ROOT_PLACEHOLDER = "<root>";

/** 固定身份与时间：两边得到相同的 commit sha。 */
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

/** 文件步骤的键一律相对用例根目录：`repo/a.txt` 才会落进仓库。 */
const prefixFiles = (dir, map) =>
  Object.fromEntries(Object.entries(map).map(([relative, content]) => [`${dir}/${relative}`, content]));

/** 仓库内的文件步骤（绝大多数用例都写 `repo/`）。 */
const repoFiles = (map) => ({ files: prefixFiles("repo", map) });

const initRepo = () => git(".", ["init", "-q", "-b", "main", "repo"]);
// bare 仓库的 HEAD 要指到 main：否则 clone 出来的工作区是空的、push 会推到 master
const initBare = () => git(".", ["init", "-q", "--bare", "-b", "main", "remote.git"]);
const checkout = (dir, branch) => git(dir, ["switch", "-q", "-c", branch]);
const addAll = (dir = "repo") => git(dir, ["add", "-A"]);
const commit = (dir, message) => git(dir, ["commit", "-q", "-m", message]);

/** 写文件 → `git add -A` → 提交，重复出现的基础动作。 */
const seed = (dir, map, message) => [
  { files: prefixFiles(dir, map) },
  addAll(dir),
  commit(dir, message),
];

const remoteAdd = (dir = "repo") =>
  git(dir, ["remote", "add", "origin", `${ROOT_PLACEHOLDER}/remote.git`]);
const pushUpstream = (dir = "repo") => git(dir, ["push", "-q", "-u", "origin", "main"]);
const cloneOther = () => git(".", ["clone", "-q", `${ROOT_PLACEHOLDER}/remote.git`, "other"]);

/** 冲突现场：main 与 side 改同一行，merge 停在冲突态。 */
const conflictSetup = () => [
  initRepo(),
  ...seed("repo", { "conflict.txt": "base\n" }, "base"),
  checkout("repo", "side"),
  ...seed("repo", { "conflict.txt": "side\n" }, "side"),
  git("repo", ["switch", "-q", "main"]),
  ...seed("repo", { "conflict.txt": "main\n" }, "main"),
  git("repo", ["merge", "-q", "side"], { tolerateFailure: true }),
];

/** 干净的单提交仓库。 */
const base = () => [initRepo(), ...seed("repo", { "README.md": "# repo\n" }, "init")];

/** 已连好 remote、main 已建立上游的仓库。 */
const upstreamBase = () => [...base(), initBare(), remoteAdd(), pushUpstream()];

const writeHooks = (count) => Array(count).fill("git_changed");

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const cases = [
  // ---- GET /git/status ----
  {
    name: "status.clean",
    setup: base(),
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.mixed",
    setup: [
      initRepo(),
      ...seed("repo", { "README.md": "# repo\n", "src/a.txt": "one\n" }, "init"),
      repoFiles({ "src/a.txt": "one\ntwo\n", "src/b.txt": "brand new\n", "notes.txt": "hello\n" }),
      addAll(),
      repoFiles({ "README.md": "" }),
      git("repo", ["rm", "-q", "-f", "README.md"]),
      // 暂存之后再改一次：同一文件会同时出现在 staged 与 unstaged 两组
      repoFiles({ "src/a.txt": "one\ntwo\nthree\n" }),
    ],
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.rename",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\ntwo\n" }, "init"),
      git("repo", ["mv", "a.txt", "b.txt"]),
      repoFiles({ "b.txt": "one\ntwo\nthree\n" }),
    ],
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.binary",
    setup: [
      initRepo(),
      ...seed("repo", { "blob.bin": "\u0000\u0001\u0002old" }, "init"),
      repoFiles({ "blob.bin": "\u0000\u0001\u0002new" }),
    ],
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.conflicted",
    setup: conflictSetup(),
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.not-a-repo",
    files: { "repo/placeholder.txt": "not a repository\n" },
    setup: [],
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.detached",
    setup: [...base(), git("repo", ["checkout", "-q", "--detach"])],
    steps: [{ method: "GET", path: "/git/status" }],
  },
  {
    name: "status.upstream-ahead-behind",
    setup: [
      ...upstreamBase(),
      cloneOther(),
      ...seed("other", { "other.txt": "remote side\n" }, "remote"),
      git("other", ["push", "-q"]),
      // fetch 之后 origin/main 才更新，status 才会报 behind 1
      git("repo", ["fetch", "-q", "origin"]),
      ...seed("repo", { "local.txt": "local side\n" }, "local"),
    ],
    steps: [{ method: "GET", path: "/git/status" }],
  },

  // ---- GET /git/diff ----
  {
    name: "diff.worktree",
    setup: [...base(), repoFiles({ "README.md": "# repo\nchanged\n" })],
    steps: [{ method: "GET", path: "/git/diff" }],
  },
  {
    name: "diff.index",
    setup: [...base(), repoFiles({ "README.md": "# repo\nchanged\n" }), addAll()],
    steps: [{ method: "GET", path: "/git/diff?scope=index" }],
  },
  {
    name: "diff.commit",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n" }, "first"),
      ...seed("repo", { "a.txt": "one\ntwo\n" }, "second"),
    ],
    steps: [{ method: "GET", path: "/git/diff?scope=commit&sha=<sha:HEAD>" }],
  },
  {
    name: "diff.single-file",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n", "b.txt": "keep\n" }, "init"),
      repoFiles({ "a.txt": "one\ntwo\n", "b.txt": "keep\nchanged\n" }),
    ],
    steps: [{ method: "GET", path: "/git/diff?path=a.txt" }],
  },
  {
    name: "diff.untracked",
    setup: [...base(), repoFiles({ "fresh.txt": "first line\nsecond line\n" })],
    steps: [{ method: "GET", path: "/git/diff?path=fresh.txt" }],
  },
  {
    name: "diff.untracked-binary",
    setup: [...base(), repoFiles({ "fresh.bin": "\u0000\u0001binary" })],
    steps: [{ method: "GET", path: "/git/diff?path=fresh.bin" }],
  },
  {
    name: "diff.rename-index",
    setup: [
      initRepo(),
      ...seed("repo", { "old.txt": "one\ntwo\nthree\n" }, "init"),
      git("repo", ["mv", "old.txt", "new.txt"]),
      repoFiles({ "new.txt": "one\ntwo\nthree\nfour\n" }),
      addAll(),
    ],
    steps: [{ method: "GET", path: "/git/diff?scope=index" }],
  },
  {
    name: "diff.errors",
    setup: base(),
    steps: [
      { method: "GET", path: "/git/diff?scope=bogus" },
      { method: "GET", path: "/git/diff?scope=commit&sha=abc" },
      { method: "GET", path: "/git/diff?scope=commit" },
      { method: "GET", path: "/git/diff?path=%20%20" },
    ],
  },
  {
    name: "diff.not-a-repo",
    files: { "repo/placeholder.txt": "not a repository\n" },
    setup: [],
    steps: [{ method: "GET", path: "/git/diff" }],
  },

  // ---- POST /git/stage ----
  {
    name: "stage.paths",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n", "notes.txt": "hello\n" }),
    ],
    steps: [
      { method: "POST", path: "/git/stage", body: { paths: ["README.md"] } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "stage.all",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n", "notes.txt": "hello\n" }),
    ],
    steps: [
      { method: "POST", path: "/git/stage", body: { all: true } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "stage.errors",
    setup: base(),
    steps: [
      { method: "POST", path: "/git/stage", body: {} },
      { method: "POST", path: "/git/stage", body: { paths: "README.md" } },
      { method: "POST", path: "/git/stage", body: { paths: [] } },
      { method: "POST", path: "/git/stage", body: { paths: [5] } },
      { method: "POST", path: "/git/stage", body: { paths: ["../escape.txt"] } },
      { method: "POST", path: "/git/stage", body: { paths: ["C:/absolute.txt"] } },
    ],
    expectHooks: [],
  },
  {
    name: "stage.too-many-paths",
    setup: base(),
    steps: [
      {
        method: "POST",
        path: "/git/stage",
        body: { paths: Array.from({ length: 2_001 }, (_value, index) => `f${index}.txt`) },
      },
    ],
    expectHooks: [],
  },
  {
    name: "stage.from-subdir",
    sessionCwd: "repo/sub",
    setup: [
      initRepo(),
      ...seed("repo", { "README.md": "# repo\n", "sub/keep.txt": "keep\n" }, "init"),
      repoFiles({ "README.md": "# repo\nchanged\n" }),
    ],
    steps: [
      { method: "POST", path: "/git/stage", body: { paths: ["README.md"] } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },

  // ---- POST /git/unstage ----
  {
    name: "unstage.paths",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n", "notes.txt": "hello\n" }),
      addAll(),
    ],
    steps: [
      { method: "POST", path: "/git/unstage", body: { paths: ["README.md"] } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "unstage.all",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n", "notes.txt": "hello\n" }),
      addAll(),
    ],
    steps: [
      { method: "POST", path: "/git/unstage", body: { all: true } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "unstage.unborn-head",
    setup: [initRepo(), repoFiles({ "a.txt": "one\n" }), addAll()],
    steps: [
      { method: "POST", path: "/git/unstage", body: { paths: ["a.txt"] } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "unstage.all-unborn-head",
    setup: [initRepo(), repoFiles({ "a.txt": "one\n" }), addAll()],
    steps: [
      { method: "POST", path: "/git/unstage", body: { all: true } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },

  // ---- POST /git/discard ----
  {
    name: "discard.tracked-and-untracked",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n", "notes.txt": "hello\n" }),
    ],
    steps: [
      {
        method: "POST",
        path: "/git/discard",
        body: { paths: ["README.md", "notes.txt"] },
      },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "discard.untracked-dir",
    setup: [...base(), repoFiles({ "tmp/a.txt": "temporary\n" })],
    steps: [
      { method: "POST", path: "/git/discard", body: { paths: ["tmp/a.txt"] } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "discard.outside-workspace",
    sessionCwd: "repo/sub",
    setup: [
      initRepo(),
      ...seed("repo", { "README.md": "# repo\n", "sub/keep.txt": "keep\n" }, "init"),
      repoFiles({ "README.md": "# repo\nchanged\n" }),
    ],
    steps: [
      { method: "POST", path: "/git/discard", body: { paths: ["README.md"] } },
    ],
    expectHooks: [],
  },
  {
    name: "discard.errors",
    setup: base(),
    steps: [
      { method: "POST", path: "/git/discard", body: {} },
      { method: "POST", path: "/git/discard", body: { paths: ["../escape.txt"] } },
    ],
    expectHooks: [],
  },

  // ---- POST /git/commit ----
  {
    name: "commit.success",
    setup: [
      ...base(),
      repoFiles({ "README.md": "# repo\nchanged\n" }),
      addAll(),
    ],
    steps: [
      { method: "POST", path: "/git/commit", body: { message: "feat: change readme" } },
      { method: "GET", path: "/git/status" },
      { method: "GET", path: "/git/log" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "commit.multiline",
    setup: [...base(), repoFiles({ "a.txt": "one\n" }), addAll()],
    steps: [
      {
        method: "POST",
        path: "/git/commit",
        body: { message: "subject line\n\nbody first\nbody second\n" },
      },
      { method: "GET", path: "/git/log" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "commit.errors",
    setup: base(),
    steps: [
      { method: "POST", path: "/git/commit", body: {} },
      { method: "POST", path: "/git/commit", body: { message: 5 } },
      { method: "POST", path: "/git/commit", body: { message: "" } },
      { method: "POST", path: "/git/commit", body: { message: "   " } },
      { method: "POST", path: "/git/commit", body: { message: "x".repeat(8_001) } },
      { method: "POST", path: "/git/commit", body: { message: "nothing staged" } },
    ],
    expectHooks: [],
  },

  // ---- GET /git/branches ----
  {
    name: "branches.list",
    setup: [
      ...upstreamBase(),
      checkout("repo", "feature/x"),
      ...seed("repo", { "feature.txt": "feature\n" }, "feature"),
      git("repo", ["switch", "-q", "main"]),
    ],
    steps: [{ method: "GET", path: "/git/branches" }],
  },
  {
    // `localeCompare` 的默认 locale 对大小写混排敏感：`main` 必须落在 `Zeta` 前面
    // （按码位序会反过来）。Rust 用 ICU 的 en 排序复刻。
    name: "branches.list-mixed-case",
    setup: [
      ...upstreamBase(),
      checkout("repo", "Zeta"),
      checkout("repo", "alpha"),
      checkout("repo", "Beta"),
      git("repo", ["switch", "-q", "main"]),
    ],
    steps: [{ method: "GET", path: "/git/branches" }],
  },
  {
    name: "branches.switch",
    setup: [...base(), checkout("repo", "feature"), git("repo", ["switch", "-q", "main"])],
    steps: [
      { method: "POST", path: "/git/branches/switch", body: { name: "feature" } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "branches.switch-stash",
    setup: [
      ...base(),
      checkout("repo", "feature"),
      ...seed("repo", { "feature.txt": "feature\n" }, "feature"),
      git("repo", ["switch", "-q", "main"]),
      repoFiles({ "README.md": "# repo\nlocal change\n", "scratch.txt": "untracked\n" }),
    ],
    steps: [
      {
        method: "POST",
        path: "/git/branches/switch",
        body: { name: "feature", stash: true },
      },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "branches.switch-force",
    setup: [
      ...base(),
      checkout("repo", "feature"),
      ...seed("repo", { "README.md": "# repo\nfeature version\n" }, "feature"),
      git("repo", ["switch", "-q", "main"]),
      repoFiles({ "README.md": "# repo\nlocal change\n" }),
    ],
    steps: [
      {
        method: "POST",
        path: "/git/branches/switch",
        body: { name: "feature", force: true },
      },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "branches.switch-dirty",
    setup: [
      ...base(),
      checkout("repo", "feature"),
      ...seed("repo", { "README.md": "# repo\nfeature version\n" }, "feature"),
      git("repo", ["switch", "-q", "main"]),
      repoFiles({ "README.md": "# repo\nlocal change\n" }),
    ],
    steps: [
      { method: "POST", path: "/git/branches/switch", body: { name: "feature" } },
    ],
    expectHooks: [],
  },
  {
    name: "branches.create",
    setup: base(),
    steps: [
      {
        method: "POST",
        path: "/git/branches/create",
        body: { name: "feature/x" },
      },
      { method: "GET", path: "/git/branches" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "branches.create-start-point",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n" }, "first"),
      ...seed("repo", { "a.txt": "one\ntwo\n" }, "second"),
    ],
    steps: [
      {
        method: "POST",
        path: "/git/branches/create",
        body: { name: "topic", startPoint: "HEAD~1" },
      },
      { method: "GET", path: "/git/branches" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "branches.errors",
    setup: [...base(), checkout("repo", "feature"), git("repo", ["switch", "-q", "main"])],
    steps: [
      { method: "POST", path: "/git/branches/switch", body: {} },
      { method: "POST", path: "/git/branches/switch", body: { name: "   " } },
      { method: "POST", path: "/git/branches/switch", body: { name: "ghost" } },
      { method: "POST", path: "/git/branches/create", body: {} },
      { method: "POST", path: "/git/branches/create", body: { name: "bad name" } },
      {
        method: "POST",
        path: "/git/branches/create",
        body: { name: "feature" },
      },
      {
        method: "POST",
        path: "/git/branches/create",
        body: { name: "topic", startPoint: "abc" },
      },
    ],
    expectHooks: [],
  },

  // ---- GET /git/log ----
  {
    name: "log.default",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n" }, "first"),
      ...seed("repo", { "b.txt": "two\n" }, "second"),
      ...seed("repo", { "c.txt": "three\n" }, "third"),
    ],
    steps: [{ method: "GET", path: "/git/log" }],
  },
  {
    name: "log.limit-and-skip",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n" }, "first"),
      ...seed("repo", { "b.txt": "two\n" }, "second"),
      ...seed("repo", { "c.txt": "three\n" }, "third"),
    ],
    steps: [
      { method: "GET", path: "/git/log?limit=2" },
      { method: "GET", path: "/git/log?skip=2" },
      { method: "GET", path: "/git/log?limit=2&skip=1" },
    ],
  },
  {
    name: "log.coercions",
    setup: [
      initRepo(),
      ...seed("repo", { "a.txt": "one\n" }, "first"),
      ...seed("repo", { "b.txt": "two\n" }, "second"),
    ],
    steps: [
      { method: "GET", path: "/git/log?limit=abc&skip=xyz" },
      { method: "GET", path: "/git/log?limit=-5&skip=-1" },
      { method: "GET", path: "/git/log?limit=999" },
      { method: "GET", path: "/git/log?limit=1.9&skip=0.5" },
    ],
  },
  {
    name: "log.empty-repo",
    setup: [initRepo()],
    steps: [
      { method: "GET", path: "/git/log" },
      { method: "GET", path: "/git/log?skip=1" },
    ],
  },

  // ---- GET /git/commit ----
  {
    name: "commit.detail",
    setup: [
      initRepo(),
      ...seed("repo", { "old.txt": "one\ntwo\nthree\n" }, "first"),
      git("repo", ["mv", "old.txt", "new.txt"]),
      repoFiles({ "new.txt": "one\ntwo\nthree\nfour\n" }),
      addAll(),
      // 带 body 的提交：`%b` 里的多行要原样进响应
      git("repo", ["commit", "-q", "-m", "rename and edit", "-m", "body first\nbody second"]),
    ],
    steps: [{ method: "GET", path: "/git/commit?sha=<sha:HEAD>" }],
    refs: ["HEAD"],
  },
  {
    name: "commit.detail-errors",
    setup: base(),
    steps: [
      { method: "GET", path: "/git/commit" },
      { method: "GET", path: "/git/commit?sha=" },
      { method: "GET", path: "/git/commit?sha=zzz" },
      {
        method: "GET",
        path: "/git/commit?sha=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
      },
    ],
  },

  // ---- POST /git/pull & /git/push ----
  {
    name: "push.set-upstream",
    setup: [...base(), initBare(), remoteAdd()],
    steps: [
      { method: "POST", path: "/git/push", body: {} },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "push.normal",
    setup: [
      ...upstreamBase(),
      ...seed("repo", { "local.txt": "local\n" }, "local"),
    ],
    steps: [
      { method: "POST", path: "/git/push", body: {} },
      { method: "GET", path: "/git/status" },
      // setUpstream 只是个摆设：有上游时 Node 完全不看它
      { method: "POST", path: "/git/push", body: { setUpstream: true } },
    ],
    expectHooks: writeHooks(2),
  },
  {
    name: "push.no-origin",
    setup: base(),
    steps: [{ method: "POST", path: "/git/push", body: {} }],
    expectHooks: [],
  },
  {
    name: "push.detached",
    setup: [...base(), git("repo", ["checkout", "-q", "--detach"])],
    steps: [{ method: "POST", path: "/git/push", body: {} }],
    expectHooks: [],
  },
  {
    name: "push.force",
    setup: [
      ...upstreamBase(),
      cloneOther(),
      ...seed("other", { "other.txt": "remote side\n" }, "remote"),
      git("other", ["push", "-q"]),
      git("repo", ["fetch", "-q", "origin"]),
      ...seed("repo", { "local.txt": "local\n" }, "local"),
    ],
    steps: [
      { method: "POST", path: "/git/push", body: { force: true } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "push.force-stale",
    setup: [
      ...upstreamBase(),
      cloneOther(),
      ...seed("other", { "other.txt": "remote side\n" }, "remote"),
      git("other", ["push", "-q"]),
      ...seed("repo", { "local.txt": "local\n" }, "local"),
    ],
    steps: [{ method: "POST", path: "/git/push", body: { force: true } }],
    expectHooks: [],
  },
  {
    name: "pull.up-to-date",
    setup: upstreamBase(),
    steps: [
      { method: "POST", path: "/git/pull" },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "pull.fast-forward",
    setup: [
      ...upstreamBase(),
      cloneOther(),
      ...seed("other", { "other.txt": "remote side\n" }, "remote"),
      git("other", ["push", "-q"]),
    ],
    steps: [
      { method: "POST", path: "/git/pull" },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "pull.errors",
    setup: base(),
    steps: [{ method: "POST", path: "/git/pull" }],
    expectHooks: [],
  },
  {
    name: "pull.diverged",
    setup: [
      ...upstreamBase(),
      cloneOther(),
      ...seed("other", { "other.txt": "remote side\n" }, "remote"),
      git("other", ["push", "-q"]),
      ...seed("repo", { "local.txt": "local\n" }, "local"),
    ],
    steps: [{ method: "POST", path: "/git/pull" }],
    expectHooks: [],
  },

  // ---- POST /git/resolve ----
  {
    name: "resolve.mark",
    setup: conflictSetup(),
    steps: [
      { method: "POST", path: "/git/resolve", body: { path: "conflict.txt" } },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "resolve.ours",
    setup: conflictSetup(),
    steps: [
      {
        method: "POST",
        path: "/git/resolve",
        body: { path: "conflict.txt", side: "ours" },
      },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "resolve.theirs",
    setup: conflictSetup(),
    steps: [
      {
        method: "POST",
        path: "/git/resolve",
        body: { path: "conflict.txt", side: "theirs" },
      },
      { method: "GET", path: "/git/status" },
    ],
    expectHooks: writeHooks(1),
  },
  {
    name: "resolve.errors",
    setup: base(),
    steps: [
      { method: "POST", path: "/git/resolve", body: {} },
      { method: "POST", path: "/git/resolve", body: { path: "   " } },
      {
        method: "POST",
        path: "/git/resolve",
        body: { path: "README.md", side: "both" },
      },
      {
        method: "POST",
        path: "/git/resolve",
        body: { path: "../escape.txt", side: "mark" },
      },
    ],
    expectHooks: [],
  },
  {
    name: "resolve.outside-workspace",
    sessionCwd: "repo/sub",
    setup: [
      ...conflictSetup(),
      repoFiles({ "sub/keep.txt": "keep\n" }),
    ],
    steps: [
      {
        method: "POST",
        path: "/git/resolve",
        body: { path: "conflict.txt", side: "mark" },
      },
    ],
    expectHooks: [],
  },

  // ---- 没有活动会话 ----
  {
    name: "no-session",
    sessionCwd: null,
    files: { "repo/placeholder.txt": "no session\n" },
    setup: [],
    steps: [
      { method: "GET", path: "/git/status" },
      { method: "POST", path: "/git/stage", body: { all: true } },
      { method: "GET", path: "/git/branches" },
    ],
  },
];

// ---------------------------------------------------------------------------
// 环境
// ---------------------------------------------------------------------------

function stripMeowcodeEnv() {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return env;
}

/** setup 命令与 Node 服务端里的 git 共用同一套身份/时间/隔离配置。 */
function setupEnv(root) {
  return {
    ...stripMeowcodeEnv(),
    ...IDENTITY,
    HOME: root,
    USERPROFILE: root,
  };
}

function buildServerEnv(root) {
  return {
    ...stripMeowcodeEnv(),
    ...IDENTITY,
    HOME: root,
    USERPROFILE: root,
    MEOWCODE_HOME_DIR: root,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
  };
}

// ---------------------------------------------------------------------------
// 占位符
// ---------------------------------------------------------------------------

const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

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

/** 响应文本 → `<root>`：JSON 里的反斜杠是双写的，三种写法都要换。 */
function normalizeText(text, root) {
  return text
    .split(root.replaceAll("\\", "\\\\"))
    .join(ROOT_PLACEHOLDER)
    .split(root.replaceAll("\\", "/"))
    .join(ROOT_PLACEHOLDER)
    .split(root)
    .join(ROOT_PLACEHOLDER);
}

/** 从用例的 path / body 里扫出所有 `<sha:REF>`，只 rev-parse 用到的引用。 */
function requiredRefs(testCase) {
  const refs = new Set(testCase.refs ?? []);
  const scan = (value) => {
    if (typeof value === "string") {
      for (const match of value.matchAll(REF_TOKEN)) refs.add(match[1]);
    } else if (Array.isArray(value)) {
      value.forEach(scan);
    } else if (value && typeof value === "object") {
      Object.values(value).forEach(scan);
    }
  };
  for (const step of testCase.steps) {
    scan(step.path);
    scan(step.body);
  }
  return [...refs];
}

function resolveRefs(root, refs) {
  const map = new Map();
  for (const ref of refs ?? []) {
    const sha = execFileSync("git", ["rev-parse", ref], {
      cwd: path.join(root, "repo"),
      env: setupEnv(root),
      encoding: "utf8",
    }).trim();
    map.set(ref, sha);
  }
  return map;
}

const REF_TOKEN = /<sha:([^>]+)>/g;

function substituteRefs(text, refs) {
  return text.replace(REF_TOKEN, (_match, ref) => {
    if (!refs.has(ref)) throw new Error(`unknown sha ref <sha:${ref}> in ${text}`);
    return refs.get(ref);
  });
}

function substituteRefsDeep(value, root, refs) {
  const substituted = substituteDeep(value, root);
  if (typeof substituted === "string") return substituteRefs(substituted, refs);
  if (Array.isArray(substituted)) {
    return substituted.map((item) => substituteRefsDeep(item, root, refs));
  }
  if (substituted && typeof substituted === "object") {
    return Object.fromEntries(
      Object.entries(substituted).map(([key, item]) => [
        key,
        substituteRefsDeep(item, root, refs),
      ]),
    );
  }
  return substituted;
}

// ---------------------------------------------------------------------------
// 仓库与 setup
// ---------------------------------------------------------------------------

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, substitute(content, root), "utf8");
  }
}

function runSetup(root, testCase) {
  for (const step of testCase.setup ?? []) {
    if (step.files) {
      for (const [relative, content] of Object.entries(step.files)) {
        const file = path.join(root, relative);
        mkdirSync(path.dirname(file), { recursive: true });
        writeFileSync(file, substitute(content, root));
      }
    }
    if (step.args) {
      const cwd = !step.cwd || step.cwd === "." ? root : path.join(root, step.cwd);
      const args = step.args.map((arg) => substitute(arg, root));
      try {
        execFileSync("git", args, {
          cwd,
          env: setupEnv(root),
          stdio: ["ignore", "pipe", "pipe"],
        });
      } catch (error) {
        if (!step.tolerateFailure) {
          throw new Error(
            `setup step failed in ${testCase.name}: git ${args.join(" ")} (cwd ${cwd}) status=${error.status}\nstdout: ${error.stdout ?? ""}\nstderr: ${error.stderr ?? ""}`,
          );
        }
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Node 服务端
// ---------------------------------------------------------------------------

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
  });
  let stderr = "";
  child.stdout.resume();
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4_000);
  });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`Agent server not ready in 60s\n${stderr}`)),
      60_000,
    );
    child.on("message", (message) => {
      if (message?.type !== "ready" || !message.url) return;
      clearTimeout(timer);
      resolve(message.url);
    });
    void exited.then((code) => {
      clearTimeout(timer);
      reject(new Error(`Agent server exited before ready (${code})\n${stderr}`));
    });
  });
  return { child, ready, exited, stderr: () => stderr };
}

async function shutdown(server) {
  server.child.send({ type: "shutdown" }, () => undefined);
  await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
  if (server.child.exitCode === null && server.child.signalCode === null) {
    try {
      execFileSync("taskkill", ["/T", "/F", "/PID", String(server.child.pid)], {
        stdio: "ignore",
      });
    } catch {
      /* 已经退出了 */
    }
  }
}

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      {
        token: TOKEN,
        rootPlaceholder: ROOT_PLACEHOLDER,
        identity: IDENTITY,
        cases: cases.map((testCase) => ({
          name: testCase.name,
          files: testCase.files ?? {},
          setup: testCase.setup ?? [],
          ...(testCase.sessionCwd === null ? { sessionCwd: null } : {}),
          ...(testCase.sessionCwd && testCase.sessionCwd !== "repo"
            ? { sessionCwd: testCase.sessionCwd }
            : {}),
          steps: testCase.steps,
          expectHooks: testCase.expectHooks ?? [],
          ...(testCase.refs ? { refs: testCase.refs } : {}),
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `wrote ${cases.length} git cases to meowcode-rs/fixtures/git/cases.json`,
  );
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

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
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-git-contract-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.files);
      runSetup(root, testCase);
      const refs = resolveRefs(root, requiredRefs(testCase));

      const server = startNodeServer(buildServerEnv(root));
      const baseUrl = await server.ready;

      if (testCase.sessionCwd !== null) {
        const sessionCwd = substitute(
          path.join(root, testCase.sessionCwd ?? "repo"),
          root,
        );
        const response = await fetch(`${baseUrl}/session/new`, {
          method: "POST",
          headers: {
            authorization: `Bearer ${TOKEN}`,
            "content-type": "application/json",
          },
          body: JSON.stringify({ cwd: sessionCwd }),
          signal: AbortSignal.timeout(60_000),
        });
        if (!response.ok) {
          throw new Error(
            `POST /session/new failed (${response.status}): ${await response.text()}`,
          );
        }
      }

      const responses = [];
      for (const step of testCase.steps) {
        const requestPath = substituteRefs(substitute(step.path, root), refs);
        const init = {
          method: step.method,
          headers: { authorization: `Bearer ${TOKEN}` },
          signal: AbortSignal.timeout(120_000),
        };
        if (step.body !== undefined) {
          init.headers["content-type"] = "application/json";
          init.body = JSON.stringify(substituteRefsDeep(step.body, root, refs));
        }
        const response = await fetch(`${baseUrl}${requestPath}`, init);
        const text = await response.text();
        responses.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
          bodyText: normalizeText(text, root),
        });
      }

      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(
          {
            responses,
            shas: Object.fromEntries(refs),
          },
          null,
          2,
        )}\n`,
        "utf8",
      );
      await shutdown(server);
      console.log(`recorded ${testCase.name}`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${selected.length} git cases from the Node server to meowcode-rs/fixtures/git/node`,
  );
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-git-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
