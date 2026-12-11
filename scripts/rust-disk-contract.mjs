#!/usr/bin/env node
/**
 * 磁盘路由的契约 fixtures（`meowcode-rs/fixtures/disk/`）：`/memory`、`/memory/file`、`/rules`、
 * `/rules/file`。
 *
 *   node scripts/rust-disk-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-disk-contract.mjs record    用 Node 服务端逐个跑用例，把响应与
 *                                                 请求后的文件树录到 `node/<name>.json`
 *                                                 （先 `pnpm build:agent`）
 *
 * 与会话契约（`scripts/rust-contract.mjs`）的区别：这里除了比 HTTP 响应，还比**请求之后的
 * 文件树**。写路径（索引同步、同名去重、保留非条目行、frontmatter 折叠）只回
 * `{ success: true }`，只比响应等于没验。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：写用例会改盘，复用会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 query / body / session.cwd 里时由两边各自替换。
 * `mtime` 由文件创建时刻决定，两次运行必然不同，比对前统一换成占位符。
 */
import { fork } from "node:child_process";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "disk");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "disk-contract-token";
const ROOT_PLACEHOLDER = "<root>";

/** 记忆树相对 root 的路径。`MEOWCODE_HOME_DIR` 就是 root 本身，所以 user 层直接是 `.meowcode/memory`。 */
const USER = ".meowcode/memory";
const PROJECT = "workspace/.meowcode/memory";
const RULES = "workspace/.meowcode/rules";
const HARNESS = "workspace/.meowcode/harness";

const index = (lines) => lines.join("\n");
const entry = (name, description) =>
  description ? `- [${name}](${name}.md) — ${description}` : `- [${name}](${name}.md)`;

/** 两侧都要跑的用例表。`tree` 是请求前的磁盘树，`session` 造一个「当前会话」。 */
const cases = [
  // ---- 记忆 ----
  {
    name: "memory.list.empty",
    method: "GET",
    path: "/memory",
    tree: {},
  },
  {
    name: "memory.list.both-scopes",
    method: "GET",
    path: "/memory",
    tree: {
      [`${USER}/MEMORY.md`]: index([
        "# 记忆索引",
        "",
        entry("user-pref", "用户偏好"),
        entry("dup", "第一次出现"),
        entry("dup", "同名重复行"),
      ]),
      [`${USER}/user-pref.md`]: "---\ndescription: 来自文件\ncreated: 2026-01-02\ntype: user\n---\n正文",
      [`${USER}/orphan.md`]: "没有 frontmatter 的手工文件",
      [`${PROJECT}/MEMORY.md`]: index([entry("proj-note", "项目笔记")]),
      [`${PROJECT}/proj-note.md`]: "---\ndescription: 项目笔记\n---\n",
    },
  },
  {
    name: "memory.list.skips-invalid-names-and-the-index-itself",
    method: "GET",
    path: "/memory",
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("ok", "有效")]),
      [`${USER}/ok.md`]: "---\ndescription: 有效\n---\n",
      [`${USER}/memory.md`]: "不该出现",
      [`${USER}/Bad Name.md`]: "不该出现",
      [`${USER}/notes.txt`]: "不该出现",
    },
  },
  {
    name: "memory.list.cwd-selects-the-project-layer",
    method: "GET",
    path: "/memory",
    query: { cwd: `${ROOT_PLACEHOLDER}/other-workspace` },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("shared", "user 层")]),
      [`${USER}/shared.md`]: "---\ndescription: user 层\n---\n",
      [`${PROJECT}/MEMORY.md`]: index([entry("default-ws", "默认工作区")]),
      [`${PROJECT}/default-ws.md`]: "---\ndescription: 默认工作区\n---\n",
      "other-workspace/.meowcode/memory/MEMORY.md": index([entry("other-ws", "另一个工作区")]),
      "other-workspace/.meowcode/memory/other-ws.md": "---\ndescription: 另一个工作区\n---\n",
    },
  },
  {
    name: "memory.file.read",
    method: "GET",
    path: "/memory/file",
    query: { scope: "user", name: "note" },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("note", "索引里的描述")]),
      [`${USER}/note.md`]: '---\ndescription: "带引号的描述"\ntype: feedback\ncreated: 2026-03-04\n---\n正文\n',
    },
  },
  {
    name: "memory.file.read.missing",
    method: "GET",
    path: "/memory/file",
    query: { scope: "project", name: "nope" },
    tree: { [`${PROJECT}/MEMORY.md`]: index([entry("other", "别的")]) },
  },
  {
    name: "memory.file.read.invalid-scope",
    method: "GET",
    path: "/memory/file",
    query: { scope: "team", name: "note" },
    tree: {},
  },
  {
    name: "memory.file.read.invalid-name",
    method: "GET",
    path: "/memory/file",
    query: { scope: "user", name: "Bad Name" },
    tree: {},
  },
  {
    name: "memory.file.read.missing-name",
    method: "GET",
    path: "/memory/file",
    query: { scope: "user" },
    tree: {},
  },
  {
    name: "memory.file.write.creates-file-and-index",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "fresh", content: "---\ndescription: 新条目\ncreated: 2026-05-06\n---\n正文" },
    tree: {},
  },
  {
    name: "memory.file.write.replaces-existing-index-entry",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "note", content: "---\ndescription: 改过了\n---\n正文\n" },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("note", "旧描述"), entry("keep", "保留")]),
      [`${USER}/note.md`]: "---\ndescription: 旧描述\n---\n",
      [`${USER}/keep.md`]: "---\ndescription: 保留\n---\n",
    },
  },
  {
    name: "memory.file.write.dedupes-repeated-index-lines",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "dup", content: "---\ndescription: 唯一一行\n---\n" },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("dup", "第一行"), entry("dup", "第二行"), entry("dup", "第三行")]),
    },
  },
  {
    name: "memory.file.write.preserves-non-entry-lines",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "added", content: "---\ndescription: 新增\n---\n" },
    tree: {
      [`${USER}/MEMORY.md`]: index(["# 标题", "", entry("a", "甲"), "", "结尾说明", ""]),
    },
  },
  {
    name: "memory.file.write.no-frontmatter-has-no-description",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "project", name: "plain", content: "只有正文，没有 frontmatter" },
    tree: {},
  },
  {
    name: "memory.file.write.folds-description-whitespace",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "folded", content: "---\ndescription: 第一段\t第二段   第三段\n---\n" },
    tree: {},
  },
  {
    name: "memory.file.write.caps-description-at-200-units",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "long", content: `---\ndescription: ${"x".repeat(500)}\n---\n` },
    tree: {},
  },
  {
    name: "memory.file.write.unknown-type-is-dropped",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "typed", content: "---\ndescription: d\ntype: nonsense\n---\n" },
    tree: {},
  },
  {
    name: "memory.file.write.appends-trailing-newline",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "nonewline", content: "---\ndescription: d\n---\n没有结尾换行" },
    tree: {},
  },
  {
    name: "memory.file.write.invalid-scope",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "team", name: "note", content: "x" },
    tree: {},
  },
  {
    name: "memory.file.write.invalid-name",
    method: "PUT",
    path: "/memory/file",
    body: { scope: "user", name: "Bad Name", content: "x" },
    tree: {},
  },
  {
    name: "memory.file.write.body-cwd-selects-the-project-layer",
    method: "PUT",
    path: "/memory/file",
    body: {
      scope: "project",
      name: "via-body",
      content: "---\ndescription: 通过 body 指定 cwd\n---\n",
      cwd: `${ROOT_PLACEHOLDER}/other-workspace`,
    },
    tree: {},
  },
  {
    name: "memory.file.delete.removes-file-and-index-line",
    method: "DELETE",
    path: "/memory/file",
    query: { scope: "user", name: "gone" },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("gone", "要删的"), entry("stay", "留下")]),
      [`${USER}/gone.md`]: "---\ndescription: 要删的\n---\n",
      [`${USER}/stay.md`]: "---\ndescription: 留下\n---\n",
    },
  },
  {
    name: "memory.file.delete.missing",
    method: "DELETE",
    path: "/memory/file",
    query: { scope: "user", name: "nope" },
    tree: { [`${USER}/MEMORY.md`]: index([entry("other", "别的")]) },
  },
  {
    name: "memory.file.delete.invalid-name",
    method: "DELETE",
    path: "/memory/file",
    query: { scope: "user", name: "memory" },
    tree: {},
  },
  {
    name: "memory.clear.user",
    method: "DELETE",
    path: "/memory",
    query: { scope: "user" },
    tree: {
      [`${USER}/MEMORY.md`]: index([entry("a", "甲"), entry("b", "乙")]),
      [`${USER}/a.md`]: "x",
      [`${USER}/b.md`]: "x",
      [`${USER}/notes.txt`]: "保留我",
      [`${USER}/Bad Name.md`]: "保留我",
    },
  },
  {
    name: "memory.clear.project",
    method: "DELETE",
    path: "/memory",
    query: { scope: "project" },
    tree: {
      [`${PROJECT}/MEMORY.md`]: index([entry("p", "项目")]),
      [`${PROJECT}/p.md`]: "x",
      [`${USER}/MEMORY.md`]: index([entry("u", "user 层不该被动")]),
      [`${USER}/u.md`]: "x",
    },
  },
  {
    name: "memory.clear.invalid-scope",
    method: "DELETE",
    path: "/memory",
    query: { scope: "all" },
    tree: {},
  },

  // ---- 规则 ----
  {
    name: "rules.list.empty",
    method: "GET",
    path: "/rules",
    tree: {},
  },
  {
    name: "rules.list.sorted-with-titles",
    method: "GET",
    path: "/rules",
    tree: {
      [`${RULES}/beta.md`]: "# Beta 标题\n正文",
      [`${RULES}/alpha.md`]: "正文\n## Alpha 次级\n",
      [`${RULES}/a-b.md`]: "# 连字符",
      [`${RULES}/ab.md`]: "# 无连字符",
    },
  },
  {
    name: "rules.list.skips-invalid-names-non-md-and-directories",
    method: "GET",
    path: "/rules",
    tree: {
      [`${RULES}/ok.md`]: "# 有效",
      [`${RULES}/Bad Name.md`]: "# 跳过",
      [`${RULES}/notes.txt`]: "跳过",
      [`${RULES}/sub.md/inner.md`]: "# 子目录里的文件",
    },
  },
  {
    name: "rules.list.title-falls-back-to-the-file-name",
    method: "GET",
    path: "/rules",
    tree: {
      [`${RULES}/no-heading.md`]: "只有正文，没有标题",
      [`${RULES}/seven-hashes.md`]: "####### 七个井号不算标题",
      [`${RULES}/tight.md`]: "#紧凑不算标题",
    },
  },
  {
    name: "rules.list.title-capped-at-120-units",
    method: "GET",
    path: "/rules",
    tree: { [`${RULES}/long.md`]: `# ${"x".repeat(300)}` },
  },
  {
    name: "rules.list.title-keeps-inner-whitespace",
    method: "GET",
    path: "/rules",
    tree: { [`${RULES}/inner.md`]: "## A  B" },
  },
  {
    name: "rules.list.cwd-query-wins",
    method: "GET",
    path: "/rules",
    query: { cwd: `${ROOT_PLACEHOLDER}/other-workspace` },
    tree: {
      [`${RULES}/default.md`]: "# 默认工作区",
      "other-workspace/.meowcode/rules/other.md": "# 另一个工作区",
    },
  },
  {
    name: "rules.list.falls-back-to-the-current-session",
    method: "GET",
    path: "/rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: {
      [`${RULES}/default.md`]: "# 默认工作区",
      "session-workspace/.meowcode/rules/from-session.md": "# 来自当前会话",
    },
  },
  {
    name: "rules.list.falls-back-to-the-workspace-without-a-session",
    method: "GET",
    path: "/rules",
    tree: { [`${RULES}/default.md`]: "# 默认工作区" },
  },
  {
    name: "rules.file.read",
    method: "GET",
    path: "/rules/file",
    query: { name: "note" },
    tree: { [`${RULES}/note.md`]: "# 标题\n正文\n" },
  },
  {
    name: "rules.file.read.missing",
    method: "GET",
    path: "/rules/file",
    query: { name: "nope" },
    tree: { [`${RULES}/other.md`]: "# 别的" },
  },
  {
    name: "rules.file.read.invalid-name",
    method: "GET",
    path: "/rules/file",
    query: { name: "Bad Name" },
    tree: {},
  },
  {
    name: "rules.file.read.missing-name",
    method: "GET",
    path: "/rules/file",
    tree: {},
  },
  {
    name: "rules.file.read.uses-the-current-session",
    method: "GET",
    path: "/rules/file",
    query: { name: "from-session" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: { "session-workspace/.meowcode/rules/from-session.md": "# 来自当前会话" },
  },
  {
    name: "rules.junction-escape",
    method: "GET",
    path: "/rules/file",
    query: { name: "leaked" },
    junction: { link: RULES, target: "outside-rules" },
    tree: { "outside-rules/leaked.md": "# 不该被读到" },
  },

  // ---- 主 Agent 架构图 ----
  {
    name: "harness.list.builtins-only",
    method: "GET",
    path: "/harness/list",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "harness.list.custom-sorted-numerically",
    method: "GET",
    path: "/harness/list",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${HARNESS}/custom-10.json`]: '{"metadata":{"name":"十"}}',
      [`${HARNESS}/custom-2.json`]: '{"metadata":{"name":"二"}}',
      [`${HARNESS}/custom-1.json`]: '{"metadata":{"name":"一"}}',
    },
  },
  {
    name: "harness.list.skips-builtins-invalid-ids-and-non-json",
    method: "GET",
    path: "/harness/list",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      // 内置三档在目录里也出现：不能再列一遍
      [`${HARNESS}/standard.json`]: '{"metadata":{"name":"不该出现"}}',
      [`${HARNESS}/Bad Name.json`]: "{}",
      [`${HARNESS}/notes.txt`]: "{}",
      [`${HARNESS}/ok.json`]: '{"metadata":{"name":"  有效  "}}',
    },
  },
  {
    name: "harness.list.corrupt-files-have-null-names",
    method: "GET",
    path: "/harness/list",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${HARNESS}/broken.json`]: "not json",
      [`${HARNESS}/no-meta.json`]: "{}",
      [`${HARNESS}/blank-name.json`]: '{"metadata":{"name":"   "}}',
    },
  },
  {
    name: "harness.list.uses-the-current-session",
    method: "GET",
    path: "/harness/list",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: { "session-workspace/.meowcode/harness/custom-1.json": '{"metadata":{"name":"来自会话"}}' },
  },
  {
    name: "harness.list.without-a-session-or-workspace",
    method: "GET",
    path: "/harness/list",
    tree: {},
  },
  {
    name: "harness.delete.custom",
    method: "DELETE",
    path: "/harness/architecture",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace`, id: "custom-1" },
    tree: {
      [`${HARNESS}/custom-1.json`]: '{"metadata":{"name":"要删的"}}',
      [`${HARNESS}/custom-2.json`]: '{"metadata":{"name":"留下"}}',
    },
  },
  {
    name: "harness.delete.missing",
    method: "DELETE",
    path: "/harness/architecture",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace`, id: "custom-9" },
    tree: { [`${HARNESS}/custom-1.json`]: "{}" },
  },
  {
    name: "harness.delete.builtin-is-refused",
    method: "DELETE",
    path: "/harness/architecture",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace`, id: "standard" },
    tree: { [`${HARNESS}/standard.json`]: "{}" },
  },
  {
    name: "harness.delete.invalid-id",
    method: "DELETE",
    path: "/harness/architecture",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace`, id: "Bad Name" },
    tree: {},
  },
  {
    name: "harness.delete.without-a-session-or-workspace",
    method: "DELETE",
    path: "/harness/architecture",
    query: { id: "custom-1" },
    tree: {},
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
  console.log(`wrote ${cases.length} disk cases to meowcode-rs/fixtures/disk/cases.json`);
}

// ---- record ----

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
  return { child, ready, exited };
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
  const scopes = [".meowcode", "workspace/.meowcode", "other-workspace/.meowcode", "session-workspace/.meowcode", "outside-rules"];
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
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-disk-"));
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
  console.log(`recorded ${cases.length} disk cases from the Node server to meowcode-rs/fixtures/disk/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-disk-contract.mjs <write|record>");
  process.exitCode = 1;
}
