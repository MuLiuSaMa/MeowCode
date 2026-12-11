#!/usr/bin/env node
/**
 * `GET /skills` 的契约 fixtures（`meowcode-rs/fixtures/skills/`）。
 *
 *   node scripts/rust-skills-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-skills-contract.mjs record    用 Node 服务端逐个跑用例，把响应录到
 *                                                   `node/<name>.json`（先 `pnpm build:agent`）
 *   node scripts/rust-skills-contract.mjs record skills.icon.svg   只录名字匹配的那几条（调试用）
 *
 * 与磁盘契约（`scripts/rust-disk-contract.mjs`）的区别：这条路由纯读，所以只比 HTTP 响应，
 * 不比请求后的文件树。**响应体是逐字节比的**（`bodyText`）——键序是契约：
 * `{ skills: [{ id, name, description, source, iconUrl? }] }` 里 `iconUrl` 只在有图标时出现。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：技能名同名先到先得，复用会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 query 里时由两边各自替换。
 *
 * 三个发现根（与 `src/server/server.ts` 的 `/skills` 分支同形）：
 *   project  `<root>/workspace/.meowcode/skills`   ← `cwd` 或 `MEOWCODE_WORKSPACE`
 *   user     `<root>/.meowcode/skills`             ← `MEOWCODE_HOME_DIR`
 *   builtin  `<root>/marketplace/builtin-skills`   ← `MEOWCODE_MARKETPLACE_DIR`
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "skills");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "skills-contract-token";
const ROOT_PLACEHOLDER = "<root>";

/** 三个发现根相对 root 的路径。`MEOWCODE_HOME_DIR` 就是 root 本身。 */
const PROJECT = "workspace/.meowcode/skills";
const USER = ".meowcode/skills";
const BUILTIN = "marketplace/builtin-skills";

/** `SKILL.md` 的常规写法：`frontmatter` 是 `---` 之间的原文。 */
const skill = (frontmatter, body = "body") => `---\n${frontmatter}\n---\n${body}`;

/** 255 字节的 PNG 头：base64 之后的填充位由 255 = 0b11111111 决定（三字节一组、不留余数）。 */
const PNG_HEAD = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

const cases = [
  // ---- 空与缺目录 ----
  {
    name: "skills.list.empty",
    tree: {},
  },
  {
    name: "skills.list.empty-dirs",
    dirs: [PROJECT, USER, BUILTIN],
    tree: {},
  },
  {
    name: "skills.list.missing-skill-dir-is-skipped",
    dirs: [USER],
    tree: {
      [`${USER}/only-user/SKILL.md`]: skill("name: only-user\ndescription: 只有用户层"),
    },
  },

  // ---- frontmatter 字段 ----
  {
    name: "skills.list.frontmatter-fields",
    tree: {
      [`${PROJECT}/alpha/SKILL.md`]: skill("name: alpha\ndescription: Alpha skill", "alpha body"),
      [`${PROJECT}/nodesc/SKILL.md`]: skill("name: nodesc", "body"),
      [`${USER}/beta/SKILL.md`]: skill("description: Beta skill\nalways: true", "beta body"),
      [`${BUILTIN}/maker/SKILL.md`]: skill("name: maker\ndescription: builtin maker"),
    },
  },
  {
    name: "skills.list.name-falls-back-to-the-directory-name",
    tree: {
      [`${PROJECT}/dirname/SKILL.md`]: skill("description: desc only"),
      [`${PROJECT}/withname/SKILL.md`]: skill("name: real-name\ndescription: d"),
    },
  },
  {
    name: "skills.list.empty-name-falls-back-to-the-directory-name",
    tree: {
      [`${PROJECT}/emptyname/SKILL.md`]: skill("name:\ndescription: d"),
      [`${PROJECT}/blankname/SKILL.md`]: skill("name:   \ndescription: d"),
    },
  },
  {
    name: "skills.list.missing-and-empty-descriptions-are-listed",
    tree: {
      [`${PROJECT}/nodesc/SKILL.md`]: skill("name: nodesc"),
      [`${PROJECT}/emptydesc/SKILL.md`]: skill("name: emptydesc\ndescription:"),
      [`${PROJECT}/spacedesc/SKILL.md`]: skill("name: spacedesc\ndescription:    "),
      [`${PROJECT}/ok/SKILL.md`]: skill("name: ok\ndescription: 有描述"),
    },
  },
  {
    name: "skills.list.id-is-the-directory-name-not-the-frontmatter-name",
    tree: {
      [`${PROJECT}/dir-id/SKILL.md`]: skill("name: frontmatter-name\ndescription: d"),
      [`${PROJECT}/中文目录/SKILL.md`]: skill("name: cjk-name\ndescription: d"),
    },
  },

  // ---- 三个根的遮蔽关系 ----
  {
    name: "skills.list.project-shadows-user",
    tree: {
      [`${PROJECT}/alpha/SKILL.md`]: skill("name: alpha\ndescription: project alpha"),
      [`${USER}/alpha/SKILL.md`]: skill("name: alpha\ndescription: user alpha"),
      [`${USER}/beta/SKILL.md`]: skill("name: beta\ndescription: user beta"),
    },
  },
  {
    name: "skills.list.user-shadows-builtin",
    tree: {
      [`${USER}/maker/SKILL.md`]: skill("name: maker\ndescription: user maker"),
      [`${BUILTIN}/maker/SKILL.md`]: skill("name: maker\ndescription: builtin maker"),
      [`${BUILTIN}/only-builtin/SKILL.md`]: skill("name: only-builtin\ndescription: builtin only"),
    },
  },
  {
    name: "skills.list.project-shadows-builtin",
    tree: {
      [`${PROJECT}/maker/SKILL.md`]: skill("name: maker\ndescription: project maker"),
      [`${BUILTIN}/maker/SKILL.md`]: skill("name: maker\ndescription: builtin maker"),
    },
  },
  {
    name: "skills.list.same-name-in-one-root-is-first-come-first-served",
    tree: {
      // 同名不同目录：谁先被 readdir 读到谁赢（NTFS 按名字序，Node 与 Rust 走同一个 Win32 枚举）
      [`${PROJECT}/aaa-dir/SKILL.md`]: skill("name: shared\ndescription: from aaa-dir"),
      [`${PROJECT}/bbb-dir/SKILL.md`]: skill("name: shared\ndescription: from bbb-dir"),
      [`${PROJECT}/ccc-dir/SKILL.md`]: skill("name: shared\ndescription: from ccc-dir"),
    },
  },

  // ---- 非技能条目 ----
  {
    name: "skills.list.skips-files-and-directories-without-skill-md",
    tree: {
      [`${PROJECT}/ok/SKILL.md`]: skill("name: ok\ndescription: 有效"),
      [`${PROJECT}/loose.md`]: skill("name: loose\ndescription: 是个文件不是目录"),
      [`${PROJECT}/readme.txt`]: "不是技能",
      [`${PROJECT}/inner/SKILL.md/keep.md`]: "SKILL.md 是个目录",
    },
    dirs: [`${PROJECT}/empty-dir`],
  },

  // ---- 排序：三级 Unicode 排序（`localeCompare(b, "en")`）----
  {
    name: "skills.sort.case-is-the-third-level",
    tree: {
      [`${PROJECT}/d-lower/SKILL.md`]: skill("name: alpha\ndescription: d"),
      [`${PROJECT}/d-upper/SKILL.md`]: skill("name: Alpha\ndescription: d"),
      [`${PROJECT}/d-caps/SKILL.md`]: skill("name: ALPHA\ndescription: d"),
      [`${PROJECT}/d-beta/SKILL.md`]: skill("name: beta\ndescription: d"),
      [`${PROJECT}/d-mixed/SKILL.md`]: skill("name: aLpHa\ndescription: d"),
    },
  },
  {
    name: "skills.sort.diacritics-are-the-second-level",
    tree: {
      [`${PROJECT}/s1/SKILL.md`]: skill("name: resume\ndescription: d"),
      [`${PROJECT}/s2/SKILL.md`]: skill("name: résumé\ndescription: d"),
      [`${PROJECT}/s3/SKILL.md`]: skill("name: reśume\ndescription: d"),
      [`${PROJECT}/s4/SKILL.md`]: skill("name: Resumé\ndescription: d"),
      [`${PROJECT}/s5/SKILL.md`]: skill("name: RESUME\ndescription: d"),
      [`${PROJECT}/s6/SKILL.md`]: skill("name: über\ndescription: d"),
      [`${PROJECT}/s7/SKILL.md`]: skill("name: uber\ndescription: d"),
    },
  },
  {
    name: "skills.sort.punctuation-and-digits",
    tree: {
      [`${PROJECT}/p1/SKILL.md`]: skill("name: a_b\ndescription: d"),
      [`${PROJECT}/p2/SKILL.md`]: skill("name: a-b\ndescription: d"),
      [`${PROJECT}/p3/SKILL.md`]: skill("name: a b\ndescription: d"),
      [`${PROJECT}/p4/SKILL.md`]: skill("name: a.b\ndescription: d"),
      [`${PROJECT}/p5/SKILL.md`]: skill("name: a1\ndescription: d"),
      [`${PROJECT}/p6/SKILL.md`]: skill("name: a10\ndescription: d"),
      [`${PROJECT}/p7/SKILL.md`]: skill("name: a2\ndescription: d"),
      [`${PROJECT}/p8/SKILL.md`]: skill("name: ab\ndescription: d"),
      [`${PROJECT}/p9/SKILL.md`]: skill("name: _leading\ndescription: d"),
      [`${PROJECT}/p10/SKILL.md`]: skill("name: -leading\ndescription: d"),
      [`${PROJECT}/p11/SKILL.md`]: skill("name: ~tilde\ndescription: d"),
      [`${PROJECT}/p12/SKILL.md`]: skill("name: 0\ndescription: d"),
    },
  },
  {
    name: "skills.sort.cjk-sorts-after-latin",
    tree: {
      [`${PROJECT}/c1/SKILL.md`]: skill("name: zebra\ndescription: d"),
      [`${PROJECT}/c2/SKILL.md`]: skill("name: Ünicode\ndescription: d"),
      [`${PROJECT}/c3/SKILL.md`]: skill("name: 中文\ndescription: d"),
      [`${PROJECT}/c4/SKILL.md`]: skill("name: 日本語\ndescription: d"),
      [`${PROJECT}/c5/SKILL.md`]: skill("name: 한글\ndescription: d"),
      [`${PROJECT}/c6/SKILL.md`]: skill("name: 中文技能\ndescription: d"),
      [`${PROJECT}/c7/SKILL.md`]: skill("name: mixed 中文\ndescription: d"),
    },
  },
  {
    name: "skills.sort.canonically-equivalent-names-tie-and-stay-stable",
    tree: {
      // 两个名字规范等价（预组合 vs 分解），localeCompare 给 0：稳定排序必须保住发现顺序。
      // 放进两个不同的根，顺序就不依赖 readdir。名字用转义写死，免得编辑器把两种写法归一。
      [`${PROJECT}/tie-project/SKILL.md`]: skill("name: caf\u00e9\ndescription: 预组合"),
      [`${USER}/tie-user/SKILL.md`]: skill("name: cafe\u0301\ndescription: 分解"),
      [`${PROJECT}/plain/SKILL.md`]: skill("name: cafe\ndescription: 无重音"),
    },
  },
  {
    name: "skills.sort.mixed-script-and-symbols",
    tree: {
      [`${PROJECT}/m1/SKILL.md`]: skill("name: a\ndescription: d"),
      [`${PROJECT}/m2/SKILL.md`]: skill("name: A\ndescription: d"),
      [`${PROJECT}/m3/SKILL.md`]: skill("name: z\ndescription: d"),
      [`${PROJECT}/m4/SKILL.md`]: skill("name: Z\ndescription: d"),
      [`${PROJECT}/m5/SKILL.md`]: skill("name: ß\ndescription: d"),
      [`${PROJECT}/m6/SKILL.md`]: skill("name: ss\ndescription: d"),
      [`${PROJECT}/m7/SKILL.md`]: skill("name: skill-中文-01\ndescription: d"),
      [`${PROJECT}/m8/SKILL.md`]: skill("name: skill_中文_02\ndescription: d"),
      [`${PROJECT}/m9/SKILL.md`]: skill("name: skill 中文 03\ndescription: d"),
    },
  },

  // ---- frontmatter 解析 ----
  {
    name: "skills.frontmatter.no-fence-is-all-body",
    tree: {
      [`${PROJECT}/plain/SKILL.md`]: "没有 frontmatter 的手工文件\nname: ignored\ndescription: ignored",
    },
  },
  {
    name: "skills.frontmatter.unterminated-fence-is-all-body",
    tree: {
      // `---\n---` 里的 `\n---` 在下标 3，`indexOf(…, 4)` 找不到闭合符
      [`${PROJECT}/unterminated/SKILL.md`]: "---\n---\nname: ignored\ndescription: ignored",
      [`${PROJECT}/open/SKILL.md`]: "---\nname: ignored\ndescription: ignored",
    },
  },
  {
    name: "skills.frontmatter.crlf-line-endings",
    tree: {
      [`${PROJECT}/crlf/SKILL.md`]:
        "---\r\nname: crlf\r\ndescription: CRLF 换行\r\n---\r\n\r\n正文\r\n",
    },
  },
  {
    name: "skills.frontmatter.quotes-and-inner-whitespace",
    tree: {
      [`${PROJECT}/q1/SKILL.md`]: skill('name: "quoted"\ndescription: "  spaced  "'),
      [`${PROJECT}/q2/SKILL.md`]: skill("name: 'single'\ndescription: 'a'"),
      [`${PROJECT}/q3/SKILL.md`]: skill('name: "a"b"\ndescription: a"'),
      [`${PROJECT}/q4/SKILL.md`]: skill('name: ""\ndescription: ""'),
      [`${PROJECT}/q5/SKILL.md`]: skill('name: "\ndescription: "'),
    },
  },
  {
    name: "skills.frontmatter.key-case-and-duplicate-keys",
    tree: {
      [`${PROJECT}/k1/SKILL.md`]: skill("Name: upper\nDESCRIPTION: 描述"),
      [`${PROJECT}/k2/SKILL.md`]: skill("name: first\ndescription: 第一次\nname: second\ndescription: 第二次"),
      [`${PROJECT}/k3/SKILL.md`]: skill("na me-x: 带空格的键不匹配\nname: ok\ndescription: d"),
    },
  },
  {
    name: "skills.frontmatter.non-matching-lines-are-ignored",
    tree: {
      [`${PROJECT}/n1/SKILL.md`]: skill(
        [
          "- 列表项",
          "没有冒号",
          "1digit: 值",
          " spaced: 值",
          "",
          "name: ok",
          "description: d",
          "# 注释",
        ].join("\n"),
      ),
    },
  },
  {
    name: "skills.frontmatter.lone-carriage-return-in-a-value-drops-the-line",
    tree: {
      // `.` 不匹配 `\r`，`$` 又只认串尾 → 这一行整体匹配不上
      [`${PROJECT}/cr/SKILL.md`]: "---\nname: kept\ndescription: a\rb\n---\nbody",
    },
  },
  {
    name: "skills.frontmatter.blank-header-and-extra-fences",
    tree: {
      [`${PROJECT}/b1/SKILL.md`]: "---\n\n\n---\n\n正文",
      [`${PROJECT}/b2/SKILL.md`]: "---\nname: b2\ndescription: d\n---\n---\n正文里的分隔线",
      [`${PROJECT}/b3/SKILL.md`]: "---   \nname: b3\ndescription: d\n---\n",
    },
  },
  {
    name: "skills.frontmatter.invalid-utf8-becomes-replacement-characters",
    tree: {},
    binaries: {
      [`${PROJECT}/broken/SKILL.md`]: Buffer.from(
        "---\nname: broken\ndescription: a\xffb\n---\n",
        "latin1",
      ).toString("hex"),
    },
  },

  // ---- 图标 base64 ----
  {
    name: "skills.icon.svg",
    tree: {
      [`${PROJECT}/svg/SKILL.md`]: skill("name: svg\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/svg/icon.svg`]: Buffer.from("<svg xmlns='http://www.w3.org/2000/svg'/>").toString("hex"),
    },
  },
  {
    name: "skills.icon.svg-wins-over-png",
    tree: {
      [`${PROJECT}/both/SKILL.md`]: skill("name: both\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/both/icon.svg`]: Buffer.from("svg").toString("hex"),
      [`${PROJECT}/both/icon.png`]: PNG_HEAD.toString("hex"),
    },
  },
  {
    name: "skills.icon.empty-svg-falls-through-to-png",
    tree: {
      [`${PROJECT}/emptysvg/SKILL.md`]: skill("name: emptysvg\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/emptysvg/icon.svg`]: "",
      [`${PROJECT}/emptysvg/icon.png`]: PNG_HEAD.toString("hex"),
    },
  },
  {
    name: "skills.icon.oversized-svg-falls-through-to-png",
    tree: {
      [`${PROJECT}/bigsvg/SKILL.md`]: skill("name: bigsvg\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/bigsvg/icon.svg`]: [0x78, 64 * 1024 + 1],
      [`${PROJECT}/bigsvg/icon.png`]: PNG_HEAD.toString("hex"),
    },
  },
  {
    name: "skills.icon.oversized-only-has-no-icon-url",
    tree: {
      [`${PROJECT}/toobig/SKILL.md`]: skill("name: toobig\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/toobig/icon.svg`]: [0x78, 64 * 1024 + 1],
      [`${PROJECT}/toobig/icon.png`]: [0x79, 64 * 1024 + 1],
    },
  },
  {
    name: "skills.icon.exactly-64-kib-is-accepted",
    tree: {
      [`${PROJECT}/exact/SKILL.md`]: skill("name: exact\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/exact/icon.png`]: [0x7a, 64 * 1024],
    },
  },
  {
    name: "skills.icon.missing",
    tree: {
      [`${PROJECT}/noicon/SKILL.md`]: skill("name: noicon\ndescription: d"),
      [`${PROJECT}/other/SKILL.md`]: skill("name: other\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/noicon/icon.gif`]: Buffer.from("gif").toString("hex"),
      [`${PROJECT}/other/ICON.SVG`]: Buffer.from("upper").toString("hex"),
    },
  },
  {
    name: "skills.icon.base64-padding-for-one-two-and-three-byte-files",
    tree: {
      [`${PROJECT}/one/SKILL.md`]: skill("name: one\ndescription: d"),
      [`${PROJECT}/two/SKILL.md`]: skill("name: two\ndescription: d"),
      [`${PROJECT}/three/SKILL.md`]: skill("name: three\ndescription: d"),
      [`${PROJECT}/binary/SKILL.md`]: skill("name: binary\ndescription: d"),
    },
    binaries: {
      [`${PROJECT}/one/icon.png`]: Buffer.from([0xff]).toString("hex"),
      [`${PROJECT}/two/icon.png`]: Buffer.from([0xff, 0xfe]).toString("hex"),
      [`${PROJECT}/three/icon.png`]: Buffer.from([0xff, 0xfe, 0xfd]).toString("hex"),
      [`${PROJECT}/binary/icon.svg`]: Buffer.from([0x00, 0x01, 0x7f, 0x80, 0xff]).toString("hex"),
    },
  },

  // ---- cwd ----
  {
    name: "skills.cwd.query-selects-the-project-layer",
    query: { cwd: `${ROOT_PLACEHOLDER}/other-workspace` },
    tree: {
      [`${PROJECT}/default/SKILL.md`]: skill("name: default\ndescription: 默认工作区"),
      "other-workspace/.meowcode/skills/other/SKILL.md": skill("name: other\ndescription: 另一个工作区"),
      [`${USER}/shared/SKILL.md`]: skill("name: shared\ndescription: user 层"),
    },
  },
  {
    name: "skills.cwd.empty-falls-back-to-the-workspace",
    query: { cwd: "" },
    tree: {
      [`${PROJECT}/default/SKILL.md`]: skill("name: default\ndescription: 默认工作区"),
      "other-workspace/.meowcode/skills/other/SKILL.md": skill("name: other\ndescription: 另一个工作区"),
    },
  },
  {
    name: "skills.cwd.whitespace-falls-back-to-the-workspace",
    query: { cwd: "   " },
    tree: {
      [`${PROJECT}/default/SKILL.md`]: skill("name: default\ndescription: 默认工作区"),
    },
  },
  {
    name: "skills.cwd.missing-directory-is-an-empty-list",
    query: { cwd: `${ROOT_PLACEHOLDER}/nowhere` },
    tree: {
      [`${USER}/shared/SKILL.md`]: skill("name: shared\ndescription: user 层"),
    },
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
  console.log(`wrote ${cases.length} skills cases to meowcode-rs/fixtures/skills/cases.json`);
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
    // 内置技能根：两边都从这个变量推 `builtinSkillsDir()`，不落到 Node 的 import.meta.url 回退
    MEOWCODE_MARKETPLACE_DIR: path.join(root, "marketplace"),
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

/** `binaries` 的值：十六进制字符串，或 `[字节, 重复次数]`。 */
function binaryBytes(value) {
  if (typeof value === "string") return Buffer.from(value, "hex");
  const [byte, count] = value;
  return Buffer.alloc(count, byte);
}

async function materialize(root, testCase) {
  for (const relative of testCase.dirs ?? []) {
    await mkdir(path.join(root, relative), { recursive: true });
  }
  for (const [relative, content] of Object.entries(testCase.tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
  for (const [relative, value] of Object.entries(testCase.binaries ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, binaryBytes(value));
  }
}

/** 响应里不该出现临时目录（`/skills` 的响应体只有 id/name/description/source/iconUrl）。 */
function assertNoRootLeak(text, root, name) {
  if (text.includes(root) || text.includes(root.replace(/\\/g, "\\\\"))) {
    throw new Error(`${name}: the response leaks the temporary root, add a placeholder`);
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
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-skills-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase);

      const server = startNodeServer(buildEnv(root, TOKEN));
      const baseUrl = await server.ready;

      const query = testCase.query
        ? `?${new URLSearchParams(
            Object.fromEntries(
              Object.entries(testCase.query).map(([key, value]) => [
                key,
                String(value).split(ROOT_PLACEHOLDER).join(root),
              ]),
            ),
          ).toString()}`
        : "";
      const response = await fetch(`${baseUrl}/skills${query}`, {
        headers: { authorization: `Bearer ${TOKEN}` },
      });
      const text = await response.text();
      assertNoRootLeak(text, root, testCase.name);
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(
          {
            status: response.status,
            contentType: response.headers.get("content-type"),
            cacheControl: response.headers.get("cache-control"),
            // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
            bodyText: text,
            body: text ? JSON.parse(text) : null,
          },
          null,
          2,
        )}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      console.log(`recorded ${testCase.name}`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${selected.length} skills cases from the Node server to meowcode-rs/fixtures/skills/node`);
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-skills-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
