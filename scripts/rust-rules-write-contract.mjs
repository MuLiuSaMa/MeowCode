#!/usr/bin/env node
/**
 * 规则写路由的契约 fixtures（`meowcode-rs/fixtures/rules-write/`）：`PUT` / `DELETE /rules/file`。
 *
 *   node scripts/rust-rules-write-contract.mjs write        重新生成用例表 `cases.json`
 *   node scripts/rust-rules-write-contract.mjs record       用 Node 服务端逐个跑用例，把响应与
 *                                                           请求后的文件树录到 `node/<name>.json`
 *   node scripts/rust-rules-write-contract.mjs hook-smoke   往 Node 服务端灌一条钩子帧，确认它
 *                                                           不会因为新协议挂掉（旁路没起来时一切照旧）
 *
 * 与 `scripts/rust-disk-contract.mjs` 的关系：那一份覆盖只读规则 + 记忆 + 架构图；这一份只管
 * **写**规则的两条路由，因为它们多一层跨进程失效钩子（`meowcode-rs/meow-server/src/hooks.rs`）。
 *
 * 与会话/磁盘契约一样，除了比 HTTP 响应还比**请求之后的文件树**——写路径只回
 * `{ success: true }`，只比响应等于没验：结尾换行、目录是否被建出来、junction 逃逸有没有被拒，
 * 全都只体现在树上。
 *
 * 钩子这一层两边各验一半：
 *  - Rust 侧（`meow-server/tests/rules_write_contract.rs`）按用例表里的 `expectHooks` 断言帧
 *    确实发出、且失败用例一个帧都不发；
 *  - Node 侧由 `hook-smoke` 确认 `{ type: "hook", kind }` 这条 IPC 消息不会把服务端带崩。
 *    真正的 handler（`applyRustHook`）要 `pnpm build:agent` 之后才在 `dist/` 里，`hook-smoke`
 *    用的是现成的 dist，所以它验的是「不认识这条消息也照旧服务」。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：写用例会改盘，复用会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 query / body / session.cwd 里时由两边各自替换。
 * `mtime` 由文件创建时刻决定，两次运行必然不同，比对前统一换成占位符。
 *
 * **每条用例的目标工作区目录都必须在 `tree` 里存在**（哪怕只有一个无关文件）。工作区整个不
 * 存在时 Node 的 `resolveWithinWorkspace` 放行、Rust 的 `meow-store/src/paths.rs` 拒绝——那是
 * `paths.rs` 里 `is_within_workspace` 的 `canonical` 闭包没做「缺失段向上找祖先」造成的既有偏差，
 * 不属于这一刀的范围，等它修好之后可以再补一条「工作区整个不存在」的用例。
 */
import { fork } from "node:child_process";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "rules-write");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "rules-write-contract-token";
const ROOT_PLACEHOLDER = "<root>";

/** 规则树相对 root 的路径。`MEOWCODE_WORKSPACE` 是 `root/workspace`，所以默认落在这里。 */
const RULES = "workspace/.meowcode/rules";
const OTHER_RULES = "other-workspace/.meowcode/rules";
const SESSION_RULES = "session-workspace/.meowcode/rules";

/** 超过这个字节数 Node 会拒（`MAX_RULE_BYTES`）：只用来造一条拒绝用例，不落盘。 */
const OVERSIZED = "x".repeat(64 * 1024 + 1);

/** 两侧都要跑的用例表。`tree` 是请求前的磁盘树，`session` 造一个「当前会话」。
 *  `expectHooks` 是 Rust 侧要断言的失效钩子帧（Node 侧不发帧，所以它是期望值而不是录制）。 */
const cases = [
  // ---- PUT：成功 ----
  {
    name: "rules.file.write.creates-file",
    method: "PUT",
    path: "/rules/file",
    body: { name: "fresh", content: "# 新规则\n正文" },
    tree: { [`${RULES}/other.md`]: "# 别的\n" },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.overwrites-existing",
    method: "PUT",
    path: "/rules/file",
    body: { name: "note", content: "# 改过了\n" },
    tree: {
      [`${RULES}/note.md`]: "# 旧内容\n旧正文\n",
      [`${RULES}/keep.md`]: "# 留下\n",
    },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.appends-trailing-newline",
    method: "PUT",
    path: "/rules/file",
    body: { name: "nonewline", content: "没有结尾换行" },
    tree: { [`${RULES}/other.md`]: "# 别的\n" },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.creates-the-rules-directory",
    method: "PUT",
    path: "/rules/file",
    body: { name: "first", content: "# 第一条\n" },
    // .meowcode 在、rules/ 不在：写要自己把目录建出来
    tree: { "workspace/.meowcode/other/keep.txt": "x" },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.keeps-frontmatter",
    method: "PUT",
    path: "/rules/file",
    body: { name: "meta", content: "---\npriority: 3\nenabled: true\n---\n# 带 frontmatter\n" },
    tree: { [`${RULES}/other.md`]: "# 别的\n" },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.body-cwd-selects-the-workspace",
    method: "PUT",
    path: "/rules/file",
    body: {
      name: "via-body",
      content: "# 通过 body 指定 cwd\n",
      cwd: `${ROOT_PLACEHOLDER}/other-workspace`,
    },
    tree: {
      [`${RULES}/default.md`]: "# 默认工作区\n",
      [`${OTHER_RULES}/existing.md`]: "# 另一个工作区里已有的\n",
    },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.write.uses-the-current-session",
    method: "PUT",
    path: "/rules/file",
    body: { name: "from-session", content: "# 写在当前会话的工作区\n" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: {
      [`${RULES}/default.md`]: "# 默认工作区\n",
      [`${SESSION_RULES}/existing.md`]: "# 会话工作区里已有的\n",
    },
    expectHooks: ["instructions_changed"],
  },

  // ---- PUT：拒绝（一个帧都不该发）----
  {
    name: "rules.file.write.invalid-name",
    method: "PUT",
    path: "/rules/file",
    body: { name: "Bad Name", content: "x" },
    tree: {},
    expectHooks: [],
  },
  {
    name: "rules.file.write.missing-name",
    method: "PUT",
    path: "/rules/file",
    body: { content: "x" },
    tree: {},
    expectHooks: [],
  },
  {
    name: "rules.file.write.content-not-a-string",
    method: "PUT",
    path: "/rules/file",
    body: { name: "note", content: 42 },
    tree: {},
    expectHooks: [],
  },
  {
    name: "rules.file.write.content-missing",
    method: "PUT",
    path: "/rules/file",
    body: { name: "note" },
    tree: {},
    expectHooks: [],
  },
  {
    name: "rules.file.write.too-large",
    method: "PUT",
    path: "/rules/file",
    body: { name: "big", content: OVERSIZED },
    tree: { [`${RULES}/keep.md`]: "# 留下\n" },
    expectHooks: [],
  },
  {
    name: "rules.file.write.junction-escape",
    method: "PUT",
    path: "/rules/file",
    body: { name: "leaked", content: "# 不该被写进去\n" },
    junction: { link: RULES, target: "outside-rules" },
    tree: { "outside-rules/existing.md": "# 已经在外面\n" },
    expectHooks: [],
  },

  // ---- DELETE ----
  {
    name: "rules.file.delete.removes-file",
    method: "DELETE",
    path: "/rules/file",
    query: { name: "note" },
    tree: {
      [`${RULES}/note.md`]: "# 要删的\n",
      [`${RULES}/keep.md`]: "# 留下\n",
    },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.delete.missing",
    method: "DELETE",
    path: "/rules/file",
    query: { name: "nope" },
    tree: { [`${RULES}/other.md`]: "# 别的\n" },
    expectHooks: [],
  },
  {
    name: "rules.file.delete.invalid-name",
    method: "DELETE",
    path: "/rules/file",
    query: { name: "Bad Name" },
    tree: { [`${RULES}/note.md`]: "# 不该动\n" },
    expectHooks: [],
  },
  {
    name: "rules.file.delete.missing-name",
    method: "DELETE",
    path: "/rules/file",
    tree: { [`${RULES}/note.md`]: "# 不该动\n" },
    expectHooks: [],
  },
  {
    name: "rules.file.delete.uses-the-current-session",
    method: "DELETE",
    path: "/rules/file",
    query: { name: "from-session" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: { [`${SESSION_RULES}/from-session.md`]: "# 来自当前会话\n" },
    expectHooks: ["instructions_changed"],
  },
  {
    name: "rules.file.delete.junction-escape",
    method: "DELETE",
    path: "/rules/file",
    query: { name: "leaked" },
    junction: { link: RULES, target: "outside-rules" },
    tree: { "outside-rules/leaked.md": "# 不该被删掉\n" },
    expectHooks: [],
  },
];

// ---- write ----

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} rules-write cases to meowcode-rs/fixtures/rules-write/cases.json`);
}

// ---- record / hook-smoke 共用 ----

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
function buildEnv(root, token) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: root,
    USERPROFILE: root,
    HOME: root,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: "",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
  };
}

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
    const timer = setTimeout(() => reject(new Error(`Agent server not ready in 20s\n${stderr}`)), 20_000);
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

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree)) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

/** 造一个「当前会话」：会话文件 + state.json，Node 启动时会 restore 它。 */
async function materializeSession(root, session) {
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  const cwd = session.cwd.split(ROOT_PLACEHOLDER).join(root);
  const file = path.join(sessionsDir, session.file);
  await writeFile(
    file,
    `${JSON.stringify({
      type: "session",
      version: 1,
      id: "contract-session",
      cwd,
      createdAt: "2026-01-01T00:00:00.000Z",
    })}\n`,
    "utf8",
  );
  await writeFile(
    path.join(sessionsDir, "state.json"),
    JSON.stringify({ version: 1, lastSessionFile: file, updatedAt: "2026-01-01T00:00:00.000Z" }),
    "utf8",
  );
}

/** 把 `link` 换成指向 `target` 的目录链接：Windows 用 junction（不需要特权）。 */
async function materializeJunction(root, junction) {
  const link = path.join(root, junction.link);
  const target = path.join(root, junction.target);
  await mkdir(path.dirname(link), { recursive: true });
  if (process.platform === "win32") {
    execFileSync("cmd.exe", ["/d", "/s", "/c", "mklink", "/J", link, target]);
  } else {
    await symlink(target, link, "dir");
  }
}

/** 只看几层 `.meowcode` 与被链接出去的目录：会话目录与 worktrees 不属于磁盘契约。 */
async function readTree(root) {
  const out = {};
  const scopes = [
    ".meowcode",
    "workspace/.meowcode",
    "other-workspace/.meowcode",
    "session-workspace/.meowcode",
    "outside-rules",
  ];
  for (const scope of scopes) {
    const base = path.join(root, scope);
    let entries;
    try {
      entries = await readdir(base, { withFileTypes: true });
    } catch {
      continue;
    }
    const walk = async (dir, prefix) => {
      for (const item of await readdir(dir, { withFileTypes: true })) {
        const relative = `${prefix}/${item.name}`;
        const full = path.join(dir, item.name);
        // junction / 符号链接：Dirent.isDirectory() 是 false，必须 stat 一下才知道指向目录
        let isDir = item.isDirectory();
        if (item.isSymbolicLink()) {
          try {
            isDir = (await stat(full)).isDirectory();
          } catch {
            isDir = false;
          }
        }
        if (isDir) await walk(full, relative);
        else out[relative] = await readFile(full, "utf8");
      }
    };
    await walk(base, scope);
  }
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

/** `mtime` 由文件创建时刻决定，两次运行必然不同：换成占位符再比。
 *  只替换字符串——文件读不到时 Node 回的是 `null`，那个区分必须保留下来一起比。
 *  响应里的 `workspace` 是绝对路径，root 每次都不同：同样换成占位符。 */
function normalizeBody(value, root) {
  if (Array.isArray(value)) return value.map((item) => normalizeBody(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [
        key,
        key === "mtime" && typeof item === "string" ? "<mtime>" : normalizeBody(item, root),
      ]),
    );
  }
  if (typeof value === "string" && value.startsWith(root)) {
    return ROOT_PLACEHOLDER + value.slice(root.length);
  }
  return value;
}

const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

/** 在对象里替换占位符，替换完再序列化：Windows 路径的反斜杠不能裸着进 JSON 字符串。 */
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

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-rules-write-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.tree ?? {});
      if (testCase.junction) await materializeJunction(root, testCase.junction);
      if (testCase.session) await materializeSession(root, testCase.session);

      const server = startNodeServer(buildEnv(root, TOKEN));
      const baseUrl = await server.ready;

      const query = testCase.query
        ? `?${new URLSearchParams(
            Object.fromEntries(
              Object.entries(testCase.query).map(([key, value]) => [key, substitute(String(value), root)]),
            ),
          ).toString()}`
        : "";
      const init = {
        method: testCase.method,
        headers: { authorization: `Bearer ${TOKEN}` },
      };
      if (testCase.body) {
        init.headers["content-type"] = "application/json";
        init.body = JSON.stringify(substituteDeep(testCase.body, root));
      }
      const response = await fetch(`${baseUrl}${testCase.path}${query}`, init);
      const text = await response.text();
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(
          {
            status: response.status,
            contentType: response.headers.get("content-type"),
            cacheControl: response.headers.get("cache-control"),
            body: normalizeBody(text ? JSON.parse(text) : null, root),
            tree: await readTree(root),
          },
          null,
          2,
        )}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${cases.length} rules-write cases from the Node server to meowcode-rs/fixtures/rules-write/node`);
}

/**
 * 往 Node 服务端灌钩子帧，确认它照旧服务。
 *
 * 旁路没接上 / 主进程没转发 / 帧到了但 handler 不认识——这三种情况都不能让 Node 挂掉。
 * 断言的是：三条帧（两条认识的 + 一条不认识的 kind）发出去之后，服务端仍然活着并且
 * 还能正常回 `/rules`。真正的 handler 要 `pnpm build:agent` 之后才在 dist 里。
 */
async function hookSmoke() {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-rules-hook-"));
  try {
    await mkdir(path.join(root, "sessions"), { recursive: true });
    const server = startNodeServer(buildEnv(root, TOKEN));
    const baseUrl = await server.ready;

    for (const kind of ["instructions_changed", "harness_changed", "plugins_changed", "not_a_kind"]) {
      server.child.send({ type: "hook", kind }, () => undefined);
    }
    // 给 handler 一点时间跑（plugins_changed 是异步的）
    await new Promise((resolve) => setTimeout(resolve, 500));

    const response = await fetch(`${baseUrl}/rules`, {
      headers: { authorization: `Bearer ${TOKEN}` },
    });
    if (response.status !== 200) {
      throw new Error(`Node server stopped answering after hook frames: HTTP ${response.status}`);
    }
    if (server.child.exitCode !== null) {
      throw new Error(`Node server exited after hook frames (code ${server.child.exitCode})`);
    }
    server.child.send({ type: "shutdown" }, () => undefined);
    await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    console.log("hook frames accepted: the Node server keeps serving /rules after them");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else if (command === "hook-smoke") {
  await hookSmoke();
} else {
  console.error("usage: node scripts/rust-rules-write-contract.mjs <write|record|hook-smoke>");
  process.exitCode = 1;
}
