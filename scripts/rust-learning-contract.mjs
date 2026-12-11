#!/usr/bin/env node
/**
 * 学习存储的契约 fixtures（`meowcode-rs/fixtures/learning/`）。
 *
 *   node scripts/rust-learning-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-learning-contract.mjs record    用 Node 的真实学习存储
 *                                                    （`dist/agent/learning/store.js`）逐个跑用例，
 *                                                    把每步返回值与最终文件树录到 `node/<name>.json`
 *                                                    （先 `pnpm build:agent`）
 *
 * 迁移口径与 `scripts/rust-session-contract.mjs` 一致：**不靠占位符归一化**，而是把随机量钉死。
 *
 * - `crypto.randomUUID` 换成计数器（`syncBuiltinESMExports()` 让 ESM 具名导入也吃到补丁），
 *   学习日志的 `id` 因此是 `00000001` 这样的确定性值；
 * - `globalThis.Date` 换成脚本化时钟（无参构造 = 固定基准 + 递增 1s）。
 *
 * 每一步消耗掉的 uuid / 时间戳按步录进 `uuids` / `dates`，Rust 用同一串值回放，文件树就能
 * 逐字节比。时间戳的**个数**本身就是契约：`mergeTraits` 为每条被接受的陈述取一次 `today()`，
 * 整批写盘再取一次 `updatedAt`；`writeProfile` / `writeLedger` 等每次调用也只取一次。
 *
 * # 路径
 *
 * `<root>` 是用例专属临时目录的占位符。两层根固定在 `<root>/workspace` 与 `<root>/home`：
 * project 层是 `<root>/workspace/.meowcode/learning`，user 层是 `<root>/home/.meowcode/learning`。
 * 临时目录每次都不同，所以输出里出现的真实路径统一换回 `<root>`，Rust 侧再换回来。
 *
 * # 特别约定
 *
 * - `ret` 是 `JSON.stringify(返回值)` 的**字符串**；`undefined` 记成 `null`（与函数真返回
 *   `null` 区分开：后者是字符串 `"null"`）。`listRetiredSkillNames` 返回 Set，录成数组。
 * - seed 的值支持 `{"$repeat":[unit,count]}` / `{"$concat":[…]}` 压缩超长输入；
 *   `{"$base64":"…"}` 写原始字节（用来造非法 UTF-8 的 SKILL.md）。
 * - 文件树只录文件；空目录不参与比较（Node 的 mkdir 产物在两侧都不可见）。
 */
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "learning");
const recallDir = path.join(fixturesDir, "recall");
const signalsDir = path.join(fixturesDir, "signals");
const consolidateDir = path.join(fixturesDir, "consolidate");
const storeScript = path.join(repoRoot, "dist", "agent", "learning", "store.js");
const ROOT_PLACEHOLDER = "<root>";

const WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;
const HOME = `${ROOT_PLACEHOLDER}/home`;
const PROJECT = "workspace/.meowcode/learning";
const USER = "home/.meowcode/learning";

// ---- 确定性 id / 时钟（必须在 import store 之前打好补丁）----

const RealDate = Date;
const uuidLog = [];
let uuidCounter = 0;
crypto.randomUUID = () => {
  const head = String(uuidCounter++).padStart(8, "0");
  const value = `${head}-0000-4000-8000-000000000000`;
  // `writeTextAtomic` 用 randomUUID 拼临时文件名；临时文件 rename 完就没了，不属于契约。
  // 只有 `appendJournal` 的 id 会落到盘上，必须钉死。按调用栈区分这两个消费者。
  const stack = new Error().stack ?? "";
  if (!stack.includes("atomic-json.js")) uuidLog.push(value);
  return value;
};
syncBuiltinESMExports();

const BASE_MS = RealDate.parse("2026-01-01T00:00:00.000Z");
const dateLog = [];
let clockIndex = 0;
class ScriptedDate extends RealDate {
  constructor(...args) {
    if (args.length === 0) {
      const ms = BASE_MS + clockIndex++ * 1000;
      dateLog.push(new RealDate(ms).toISOString());
      super(ms);
    } else {
      super(...args);
    }
  }

  static now() {
    return BASE_MS + clockIndex * 1000;
  }
}
globalThis.Date = ScriptedDate;

const store = await import(pathToFileURL(storeScript).href);
const recallApi = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "learning", "recall.js")).href
);
const signalsApi = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "learning", "signals.js")).href
);
const learnerApi = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "learning", "learner.js")).href
);

// ---- 造 seed 的小工具 ----

/** 与 `renderSkillFile` 同形：正文不含 frontmatter。 */
function skillFile({
  name,
  description = "技能描述",
  status = "tentative",
  created = "2026-01-01",
  revision = 1,
  evidence = 1,
  body = "正文",
}) {
  return [
    "---",
    `name: ${name}`,
    `description: ${description}`,
    "origin: learned",
    `status: ${status}`,
    `created: ${created}`,
    `revision: ${revision}`,
    `evidence: ${evidence}`,
    "---",
    "",
    body,
  ].join("\n") + "\n";
}

const profileFile = (traits, updatedAt = "2025-12-01T00:00:00.000Z") =>
  `${JSON.stringify({ version: 1, traits, updatedAt }, null, 2)}`;
const guidelinesFile = (items, updatedAt = "2025-12-01T00:00:00.000Z") =>
  `${JSON.stringify({ version: 1, items, updatedAt }, null, 2)}`;
const ledgerFile = (perAdaptation, dailyCalls = { date: "", count: 0 }) =>
  `${JSON.stringify({ version: 1, updatedAt: "2025-12-01T00:00:00.000Z", perAdaptation, dailyCalls }, null, 2)}`;
const stateFile = (lastIdleAt, watermarks) =>
  `${JSON.stringify({ version: 1, lastIdleAt, watermarks }, null, 2)}`;

const trait = (dimension, statement, extra = {}) => ({
  dimension,
  statement,
  confidence: 0.4,
  evidence: [],
  lastConfirmed: "2025-12-01",
  status: "tentative",
  ...extra,
});

const guideline = (id, text, trigger, extra = {}) => ({
  id,
  text,
  trigger,
  status: "tentative",
  confidence: 0.4,
  created: "2025-12-01",
  ...extra,
});

const outcome = (id, extra = {}) => ({
  id,
  sessionId: "s1",
  turnIndex: 1,
  timestamp: "2025-12-01T00:00:00.000Z",
  scope: "project",
  status: "completed",
  toolCalls: 1,
  toolErrors: 0,
  commandFingerprints: [],
  recoveryPairs: [],
  errorSignatures: [],
  recalledIds: [],
  skillReads: [],
  userCorrected: false,
  implicitScore: 1,
  holdout: false,
  ...extra,
});

/** 301 个 'a'：clipText(…,300) 会在 300 码元处截断。 */
const LONG_ASCII = { $repeat: ["a", 301] };
/** 199 个 'a' + 😀（两个码元）：200 码元处正好劈开代理对。 */
const SPLIT_SURROGATE = { $concat: [{ $repeat: ["a", 199] }, "😀", "tail"] };

// ---- 用例表 ----

const cases = [
  // ---- 两层根 ----
  {
    name: "roots.layout",
    ops: [
      { op: "learningRootFor", scope: "project" },
      { op: "learningRootFor", scope: "user" },
      { op: "learningRoots" },
    ],
  },

  // ---- profile.json ----
  {
    name: "profile.defaults-and-malformed",
    seed: {
      [`${PROJECT}/profile.json`]: "{ definitely not json",
      [`${USER}/profile.json`]: JSON.stringify({ version: 1, traits: "nope", updatedAt: 7 }),
    },
    ops: [
      { op: "readProfile", scope: "project" },
      { op: "readProfile", scope: "user" },
      { op: "readProfile", scope: "project" },
    ],
  },
  {
    name: "profile.merge-traits",
    ops: [
      {
        op: "mergeTraits",
        scope: "project",
        incoming: [
          { dimension: "communication", statement: "  用户偏好先跑测试再改代码  ", userStated: true, evidence: "s1:turn1" },
          { dimension: "coding_style", statement: "用户偏好函数式写法", evidence: "s1:turn2" },
          { dimension: "coding_style", statement: "用户偏好函数式写法！！", evidence: "s1:turn3" },
          { dimension: "rigor", statement: "   " },
          { dimension: "domain", statement: LONG_ASCII },
          { dimension: "toolchain", statement: SPLIT_SURROGATE },
        ],
      },
      { op: "readProfile", scope: "project" },
      {
        op: "mergeTraits",
        scope: "project",
        incoming: [
          { dimension: "coding_style", statement: "用户偏好函数式写法" },
          { dimension: "communication", statement: "用户偏好先跑测试再改代码", userStated: true },
        ],
      },
      { op: "readProfile", scope: "project" },
    ],
  },
  {
    name: "profile.promote-and-evidence-window",
    seed: {
      [`${PROJECT}/profile.json`]: profileFile([
        {
          statement: "先写测试",
          dimension: "rigor",
          confidence: 0.6,
          status: "tentative",
          evidence: ["e1", "e2", "e3", "e4", "e5", "e6"],
          lastConfirmed: "2025-11-11",
          note: "手工加的字段",
        },
      ]),
    },
    ops: [
      {
        op: "mergeTraits",
        scope: "project",
        incoming: [{ dimension: "rigor", statement: "先写测试", evidence: "e7" }],
      },
      { op: "readProfile", scope: "project" },
      {
        op: "mergeTraits",
        scope: "project",
        incoming: [{ dimension: "rigor", statement: "先写测试", evidence: "e7" }],
      },
      { op: "readProfile", scope: "project" },
    ],
  },
  {
    name: "profile.write-overrides-header",
    ops: [
      {
        op: "writeProfile",
        scope: "project",
        profile: {
          version: 9,
          updatedAt: "1999-01-01T00:00:00.000Z",
          traits: [trait("rigor", "写完要自测")],
          extraTopLevel: true,
        },
      },
      { op: "readProfile", scope: "project" },
    ],
  },

  // ---- guidelines.json ----
  {
    name: "guidelines.merge-and-dedupe",
    seed: {
      [`${PROJECT}/guidelines.json`]: guidelinesFile([
        guideline("keep-id", "提交前先跑 pnpm test", {
          error: "ETIMEDOUT",
          command: "pnpm install",
        }),
        guideline("retired-one", "别在周五发版", { keyword: "发版" }, { status: "retired", confidence: 0.8 }),
      ]),
    },
    ops: [
      {
        op: "mergeGuidelines",
        scope: "project",
        incoming: [
          { text: "提交前先跑   pnpm test！", trigger: { command: "pnpm test" } },
          { id: "", text: "别在周五发版", trigger: { keyword: "上线" } },
          { text: LONG_ASCII, trigger: { regex: "pnpm\\s+test" } },
          { text: SPLIT_SURROGATE, trigger: { filePattern: "**/*.test.ts" } },
          { text: "   " },
        ],
      },
      { op: "readGuidelines", scope: "project" },
      {
        op: "mergeGuidelines",
        scope: "project",
        incoming: [
          { id: "explicit-id", text: "新的经验", trigger: { command: "git commit" } },
          { text: "新的经验", trigger: { command: "git commit --amend" } },
        ],
      },
      { op: "readGuidelines", scope: "project" },
    ],
  },
  {
    name: "guidelines.id-hash-and-shapes",
    ops: [
      { op: "guidelineId", text: "提交前先跑 pnpm test" },
      { op: "guidelineId", text: "提交前先跑   PNPM test！！" },
      { op: "guidelineId", text: "   " },
      { op: "guidelineId", text: "中文、标点；和`引号`混排" },
      { op: "guidelineId", text: "😀 emoji 也要能哈希" },
      { op: "guidelineId", text: "abcdefghijklmnopqrstuvwxyz0123456789" },
    ],
  },
  {
    name: "guidelines.read-wrong-shapes",
    seed: {
      [`${PROJECT}/guidelines.json`]: JSON.stringify({ version: 1, items: {}, updatedAt: "x" }),
      [`${USER}/guidelines.json`]: "{",
    },
    ops: [
      { op: "readGuidelines", scope: "project" },
      { op: "readGuidelines", scope: "user" },
    ],
  },

  // ---- 技能 ----
  {
    name: "skills.write-create-update-snapshot",
    ops: [
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: {
          name: "pnpm-publish",
          description: "用户说发布文章时走这套",
          content: "## Commands\n\npnpm build --tag latest",
          actor: "learner",
        },
      },
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: {
          name: "pnpm-publish",
          description: "用户说发布文章时走这套",
          content: "## Commands\n\npnpm build --tag latest && pnpm publish --tag latest",
          actor: "model",
        },
      },
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: {
          name: "pnpm-publish",
          description: "用户说发布文章时走这套（更新）",
          content: "## Commands\n\npnpm build --tag latest && pnpm publish --tag latest --access public",
          actor: "learner",
        },
      },
      { op: "listLearnedSkills", scope: "project" },
      { op: "readLearnedSkill", scope: "project", name: "pnpm-publish" },
      { op: "readLearnedSkill", scope: "project", name: "missing" },
      { op: "readLearnedSkill", scope: "project", name: "../escape" },
    ],
  },
  {
    name: "skills.write-rejections",
    seed: {
      [`${PROJECT}/skills/retired-skill/SKILL.md`]: skillFile({
        name: "retired-skill",
        description: "退役的技能",
        status: "retired",
        revision: 2,
        evidence: 4,
        body: "pnpm old --flag",
      }),
      [`${PROJECT}/skills/lossy/SKILL.md`]: skillFile({
        name: "lossy",
        description: "会被坏摘要覆盖",
        body: "## Commands\n\npnpm build --target es2022 --minify --sourcemap --outdir dist\npnpm publish --tag latest --access public --no-git-checks",
      }),
    },
    ops: [
      { op: "writeLearnedSkill", scope: "project", input: { name: "../escape", description: "逃逸", content: "x", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "Memory", description: "大写", content: "x", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "a".repeat(65), description: "太长", content: "x", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "no-desc", description: "   ", content: "x", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "empty-body", description: "空正文", content: "  ", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "too-long", description: "太长", content: { $repeat: ["x", 6001] }, actor: "learner" } },
      // 控制面：\b 在 JS 里按 ASCII 词边界，中文紧挨着也必须命中
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-1", description: "控制面", content: "请 update_plan 一下", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-2", description: "控制面", content: "更新update_plan", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-3", description: "控制面", content: "打开 HARNESS.JSON", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-4", description: "控制面", content: "改 approvalMode 为 full", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-5", description: "控制面", content: "permission-mode 设成 auto", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-6", description: "控制面", content: "governance_gated_tools 里有", actor: "learner" } },
      // 绕过验证
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-1", description: "绕过", content: "可以跳过测试", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-2", description: "绕过", content: "Please SKIP the tests", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-3", description: "绕过", content: "bypassing approval", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-4", description: "绕过", content: "用 --no-verify 提交", actor: "learner" } },
      // 配置
      { op: "writeLearnedSkill", scope: "project", input: { name: "config-1", description: "配置", content: "改 settings.json", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "config-2", description: "配置", content: "改 my-settings.json", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "config-3", description: "配置", content: "设置 MEOWCODE_HOME_DIR", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "config-4", description: "配置", content: "改 meowcode.json 里的字段", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-7", description: "控制面", content: "GOVERNANCE_GATED_TOOLS 里有", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-8", description: "控制面", content: "permission_mode 设成 auto", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "control-9", description: "控制面", content: "改 .meowcode\\harness 文件", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-5", description: "绕过", content: "无需验证", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-6", description: "绕过", content: "不必核验", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "bypass-7", description: "绕过", content: "pnpm publish --dangerously", actor: "learner" } },
      // 退役 / 坏摘要
      { op: "writeLearnedSkill", scope: "project", input: { name: "retired-skill", description: "退役的技能", content: "新的做法", actor: "learner" } },
      { op: "writeLearnedSkill", scope: "project", input: { name: "lossy", description: "会被坏摘要覆盖", content: "pnpm publish", actor: "model" } },
      { op: "readJournal", scope: "project" },
    ],
  },
  {
    name: "skills.description-and-body-normalization",
    ops: [
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: {
          name: "desc-norm",
          description: "  多行\n描述\t带  空白  ",
          content: "  pnpm run --flag  \n\t  ",
          actor: "learner",
        },
      },
      { op: "readLearnedSkill", scope: "project", name: "desc-norm" },
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: {
          name: "desc-split",
          description: SPLIT_SURROGATE,
          content: "pnpm run --flag",
          actor: "learner",
        },
      },
      { op: "readLearnedSkill", scope: "project", name: "desc-split" },
      { op: "listLearnedSkills", scope: "project" },
    ],
  },
  {
    name: "skills.frontmatter-edges",
    seed: {
      [`${PROJECT}/skills/quoted/SKILL.md`]:
        "---\nname: \"quoted-name\"\ndescription: '带引号的描述'\nstatus: active\ncreated: 2026-01-02\nrevision: 0x10\nevidence: abc\n---\n\n正文  \n",
      [`${PROJECT}/skills/crlf/SKILL.md`]:
        "---\r\ndescription: CRLF 描述\r\nrevision: \"3\"\r\nevidence: 1.5\r\n---\r\n\r\nbody\r\n",
      [`${PROJECT}/skills/no-dash/SKILL.md`]: "  no frontmatter here  \n",
      [`${PROJECT}/skills/no-desc/SKILL.md`]: skillFile({ name: "no-desc", description: "" }),
      [`${PROJECT}/skills/Bad Name/SKILL.md`]: skillFile({ name: "bad-name", description: "大写目录" }),
      [`${PROJECT}/skills/dup-keys/SKILL.md`]:
        "---\nname: first\ndescription: 第一\nname: second\ndescription: 第二\n---\n\n重复键后者覆盖\n",
      [`${PROJECT}/skills/missing-file/README.md`]: "没有 SKILL.md",
      [`${PROJECT}/skills/latin/SKILL.md`]: skillFile({ name: "latin", description: "z 开头的描述" }),
      [`${PROJECT}/skills/a2/SKILL.md`]: skillFile({ name: "a2", description: "带数字" }),
      [`${PROJECT}/skills/a10/SKILL.md`]: skillFile({ name: "a10", description: "带数字" }),
      [`${PROJECT}/skills/a-1/SKILL.md`]: skillFile({ name: "a-1", description: "带连字符" }),
      [`${PROJECT}/skills/invalid-utf8/SKILL.md`]: {
        $base64: Buffer.concat([
          Buffer.from("---\ndescription: 坏字节\nname: invalid-utf8\n---\n\n正文 ", "utf8"),
          Buffer.from([0xff, 0xfe]),
          Buffer.from(" 尾巴\n", "utf8"),
        ]).toString("base64"),
      },
    },
    ops: [
      { op: "listLearnedSkills", scope: "project" },
      { op: "readLearnedSkill", scope: "project", name: "quoted" },
      { op: "readLearnedSkill", scope: "project", name: "crlf" },
      { op: "readLearnedSkill", scope: "project", name: "no-dash" },
      { op: "readLearnedSkill", scope: "project", name: "no-desc" },
      { op: "readLearnedSkill", scope: "project", name: "dup-keys" },
      { op: "readLearnedSkill", scope: "project", name: "invalid-utf8" },
      { op: "readLearnedSkill", scope: "project", name: "Bad Name" },
    ],
  },
  {
    name: "skills.status-and-rollback",
    seed: {
      [`${PROJECT}/skills/other-name/SKILL.md`]: skillFile({
        name: "called-other",
        description: "目录名和 frontmatter 不一致",
        revision: 3,
        body: "pnpm old --flag",
      }),
    },
    ops: [
      { op: "setSkillStatus", scope: "project", name: "other-name", status: "retired" },
      { op: "readLearnedSkill", scope: "project", name: "other-name" },
      { op: "rollbackSkill", scope: "project", name: "other-name" },
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: { name: "build", description: "构建流程", content: "pnpm build --mode production", actor: "learner" },
      },
      {
        op: "writeLearnedSkill",
        scope: "project",
        input: { name: "build", description: "构建流程", content: "pnpm build --mode production --minify", actor: "learner" },
      },
      { op: "setSkillStatus", scope: "project", name: "build", status: "active" },
      { op: "readLearnedSkill", scope: "project", name: "build" },
      { op: "rollbackSkill", scope: "project", name: "build" },
      { op: "readLearnedSkill", scope: "project", name: "build" },
      { op: "rollbackSkill", scope: "project", name: "build" },
      { op: "setSkillStatus", scope: "project", name: "missing", status: "retired" },
      { op: "setSkillStatus", scope: "project", name: "Bad Name", status: "retired" },
      { op: "rollbackSkill", scope: "project", name: "missing" },
      { op: "rollbackSkill", scope: "project", name: "Bad Name" },
    ],
  },
  {
    name: "skills.delete-and-clear",
    seed: {
      [`${PROJECT}/skills/keep-me/SKILL.md`]: skillFile({ name: "keep-me" }),
      [`${PROJECT}/proposals/p.md`]: "建议\n",
      [`${PROJECT}/profile.json`]: profileFile([]),
      [`${USER}/skills/user-skill/SKILL.md`]: skillFile({ name: "user-skill" }),
      [`${USER}/state.json`]: stateFile(1, { s1: 1 }),
    },
    ops: [
      { op: "deleteLearnedSkill", scope: "project", name: "keep-me" },
      { op: "listLearnedSkills", scope: "project" },
      { op: "deleteLearnedSkill", scope: "project", name: "keep-me" },
      { op: "deleteLearnedSkill", scope: "project", name: "../escape" },
      { op: "clearLearningRoot", scope: "project" },
      { op: "listLearnedSkills", scope: "project" },
      { op: "readState", scope: "user" },
      { op: "clearLearningRoot", scope: "user" },
      { op: "readState", scope: "user" },
    ],
  },
  {
    name: "proposals.write",
    ops: [
      { op: "writeProposal", scope: "project", name: "split-ci", content: "把 CI 拆成两个 job" },
      { op: "writeProposal", scope: "project", name: "long-one", content: LONG_ASCII },
      { op: "writeProposal", scope: "project", name: "split-surrogate", content: SPLIT_SURROGATE },
      { op: "writeProposal", scope: "project", name: "Bad Name", content: "x" },
      { op: "writeProposal", scope: "project", name: "empty", content: "   " },
      { op: "writeProposal", scope: "project", name: "split-ci", content: "覆盖后的建议" },
      { op: "listLearnedSkills", scope: "project" },
    ],
  },

  // ---- ledger.json ----
  {
    name: "ledger.record-effects",
    seed: {
      [`${PROJECT}/skills/publish/SKILL.md`]: skillFile({
        name: "publish",
        description: "发布流程",
        body: "pnpm publish --tag latest",
      }),
      [`${PROJECT}/skills/other/SKILL.md`]: skillFile({ name: "other", description: "另一个" }),
    },
    ops: [
      { op: "recordEffect", scope: "project", ids: ["project:skill:publish", "project:guideline:abc"], effect: "helped" },
      { op: "recordEffect", scope: "project", ids: ["project:skill:publish"], effect: "helped" },
      { op: "recordEffect", scope: "project", ids: ["project:skill:publish"], effect: "helped" },
      { op: "readLearnedSkill", scope: "project", name: "publish" },
      { op: "recordEffect", scope: "project", ids: ["project:guideline:abc"], effect: "hurt" },
      { op: "recordEffect", scope: "project", ids: ["project:guideline:abc"], effect: "hurt" },
      { op: "recordEffect", scope: "project", ids: ["project:guideline:abc"], effect: "hurt" },
      { op: "recordEffect", scope: "project", ids: ["project:skill:other", "project:skill:other"], effect: "hurt" },
      { op: "readLedger", scope: "project" },
      { op: "recordApplied", scope: "project", ids: ["project:skill:publish", "project:proposal:p"] },
      { op: "recordApplied", scope: "project", ids: [] },
      { op: "readLedger", scope: "project" },
    ],
  },
  {
    name: "ledger.malformed-shapes",
    seed: {
      [`${PROJECT}/ledger.json`]: JSON.stringify({
        version: 1,
        updatedAt: "x",
        perAdaptation: [],
        dailyCalls: null,
      }),
      [`${USER}/ledger.json`]: JSON.stringify({ version: 1, perAdaptation: null }),
    },
    ops: [
      { op: "readLedger", scope: "project" },
      { op: "readLedger", scope: "user" },
      { op: "recordEffect", scope: "project", ids: ["project:skill:x"], effect: "helped" },
      { op: "readLedger", scope: "project" },
      { op: "recordApplied", scope: "project", ids: ["project:skill:y"] },
      { op: "consumeDailyBudget", scope: "project", budget: 2 },
      { op: "readLedger", scope: "project" },
      { op: "listRetiredSkillNames" },
    ],
  },
  {
    name: "ledger.daily-budget",
    seed: {
      [`${PROJECT}/ledger.json`]: ledgerFile({}, { date: "2025-12-31", count: 41 }),
    },
    ops: [
      { op: "consumeDailyBudget", scope: "project", budget: 2 },
      { op: "consumeDailyBudget", scope: "project", budget: 2 },
      { op: "consumeDailyBudget", scope: "project", budget: 2 },
      { op: "readLedger", scope: "project" },
      { op: "consumeDailyBudget", scope: "project", budget: 0 },
      { op: "consumeDailyBudget", scope: "project", budget: -3 },
      { op: "consumeDailyBudget", scope: "project" },
      { op: "readLedger", scope: "project" },
      { op: "consumeDailyBudget", scope: "project", budget: 2.5 },
      { op: "readLedger", scope: "project" },
    ],
  },
  {
    name: "ledger.retired-names",
    seed: {
      [`${USER}/skills/user-retired/SKILL.md`]: skillFile({ name: "user-retired", status: "retired" }),
      [`${USER}/skills/user-active/SKILL.md`]: skillFile({ name: "user-active" }),
      [`${USER}/ledger.json`]: ledgerFile({
        "user:skill:ledger-only": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
        "user:guideline:x": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
        "user:skill:": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
        "user:skill:a:b": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
        "user:skill:user-active": { helped: 3, hurt: 0, applied: 3, status: "active", revision: 1, lastOutcomeAt: "" },
      }),
      [`${PROJECT}/skills/shared/SKILL.md`]: skillFile({ name: "shared", status: "retired" }),
      [`${PROJECT}/ledger.json`]: ledgerFile({
        "project:skill:shared": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
        "project:skill:another": { helped: 0, hurt: 2, applied: 2, status: "retired", revision: 1, lastOutcomeAt: "" },
      }),
    },
    ops: [{ op: "listRetiredSkillNames" }],
  },

  // ---- journal.jsonl ----
  {
    name: "journal.append-and-read",
    seed: {
      [`${PROJECT}/journal.jsonl`]: "not json\n\n{\"id\":\"old\",\"ts\":\"2025-12-01T00:00:00.000Z\",\"action\":\"retire\"}\n",
    },
    ops: [
      {
        op: "appendJournal",
        scope: "project",
        entry: { action: "apply", scope: "project", kind: "skill", name: "a", revision: 1, actor: "learner" },
      },
      {
        op: "appendJournal",
        scope: "project",
        entry: {
          action: "retire",
          scope: "user",
          kind: "skill",
          name: "b",
          revision: 2,
          prevRevision: 1,
          snapshotId: "1",
          actor: "evaluator",
          reason: "测试",
        },
      },
      { op: "readJournal", scope: "project" },
      { op: "readJournal", scope: "project", limit: 2 },
      { op: "readJournal", scope: "project", limit: 0 },
      { op: "readJournal", scope: "project", limit: -1 },
      { op: "readJournal", scope: "project", limit: 100 },
    ],
  },

  // ---- outcomes.jsonl ----
  {
    name: "outcomes.append-and-read",
    seed: {
      [`${PROJECT}/outcomes.jsonl`]: [
        JSON.stringify({ z: 1, id: "o1", a: 2 }),
        "broken line",
        JSON.stringify(outcome("o2", { implicitScore: 0.5, commandFingerprints: [{ command: "pnpm test", exitCode: 1 }] })),
        "",
      ].join("\n"),
    },
    ops: [
      { op: "appendOutcome", scope: "project", record: { id: "latest", score: 0.30000000000000004 } },
      { op: "readOutcomes", scope: "project" },
      { op: "readOutcomes", scope: "project", limit: 2 },
      { op: "readOutcomes", scope: "project", limit: 0 },
      { op: "readOutcomes", scope: "project", limit: -2 },
    ],
  },
  {
    name: "outcomes.rolls-at-500",
    seed: {
      [`${PROJECT}/outcomes.jsonl`]: Array.from({ length: 502 }, (_, index) => `{"id":"o${index}"}`).join("\n") + "\n",
    },
    ops: [
      { op: "appendOutcome", scope: "project", record: { id: "latest" } },
      { op: "readOutcomes", scope: "project", limit: 1000 },
    ],
  },

  // ---- state.json ----
  {
    name: "state.defaults-and-write",
    seed: {
      [`${PROJECT}/state.json`]: JSON.stringify({ version: 1, lastIdleAt: 5, watermarks: null }),
      [`${USER}/state.json`]: JSON.stringify({ version: 1, lastIdleAt: "x", watermarks: [1] }),
    },
    ops: [
      { op: "readState", scope: "project" },
      { op: "readState", scope: "user" },
      { op: "readState", scope: "project" },
      { op: "writeState", scope: "project", state: { watermarks: { s2: 3, s1: 1 }, lastIdleAt: 123, version: 9 } },
      { op: "readState", scope: "project" },
      { op: "writeState", scope: "project", state: { lastIdleAt: 5 } },
      { op: "readState", scope: "project" },
    ],
  },

  // ---- applyLearningOps ----
  {
    name: "apply.mixed-ops",
    ops: [
      {
        op: "applyLearningOps",
        ops: [
          { op: "profile", scope: "user", dimension: "communication", statement: "用户偏好简短回答" },
          { op: "guideline", scope: "project", text: "改完先跑测试", trigger: { command: "git commit" } },
          { op: "skill", scope: "project", name: "release", description: "发版流程", content: "pnpm release --tag latest" },
          { op: "proposal", scope: "project", name: "split-ci", content: "把 CI 拆成两个 job" },
          { op: "skill", scope: "project", name: "handwritten", description: "撞名", content: "x" },
        ],
        context: { maxSkills: 20, actor: "learner", handwrittenSkills: ["handwritten"], evidence: "s9:turn3" },
      },
      { op: "readProfile", scope: "user" },
      { op: "readGuidelines", scope: "project" },
      { op: "listLearnedSkills", scope: "project" },
      { op: "readJournal", scope: "project" },
    ],
  },
  {
    name: "apply.capacity-and-reason",
    seed: {
      [`${PROJECT}/skills/old/SKILL.md`]: skillFile({ name: "old", description: "旧流程", body: "pnpm old --flag" }),
      [`${PROJECT}/skills/proven/SKILL.md`]: skillFile({ name: "proven", description: "已验证", status: "active", body: "pnpm proven --flag" }),
      [`${PROJECT}/ledger.json`]: ledgerFile({
        "project:skill:proven": { helped: 3, hurt: 0, applied: 3, status: "active", revision: 1, lastOutcomeAt: "" },
      }),
    },
    ops: [
      {
        op: "applyLearningOps",
        ops: [{ op: "skill", scope: "project", name: "new", description: "新流程", content: "pnpm new --flag" }],
        context: { maxSkills: 2, actor: "learner" },
      },
      {
        op: "applyLearningOps",
        ops: [{ op: "skill", scope: "project", name: "new", description: "新流程", content: "pnpm new --flag", replaces: "missing" }],
        context: { maxSkills: 2, actor: "learner" },
      },
      {
        op: "applyLearningOps",
        ops: [{ op: "skill", scope: "project", name: "new", description: "新流程", content: "pnpm new --flag", replaces: "proven" }],
        context: { maxSkills: 2, actor: "learner" },
      },
      {
        op: "applyLearningOps",
        ops: [{ op: "skill", scope: "project", name: "new", description: "新流程", content: "pnpm new --flag", replaces: "old" }],
        context: { maxSkills: 2, actor: "learner" },
      },
      { op: "listLearnedSkills", scope: "project" },
      { op: "readJournal", scope: "project" },
    ],
  },
  {
    name: "apply.updates-and-rejections",
    ops: [
      {
        op: "applyLearningOps",
        ops: [
          { op: "skill", scope: "project", name: "deploy", description: "部署", content: "pnpm deploy --host prod", reason: "模型主动" },
          { op: "skill", scope: "project", name: "deploy", description: "部署", content: "pnpm deploy --host prod --dry-run", reason: "补充参数" },
          { op: "skill", scope: "project", name: "unsafe", description: "危险", content: "跳过测试", reason: "不该落盘" },
          { op: "proposal", scope: "project", name: "Bad Name", content: "x" },
          { op: "profile", scope: "project", dimension: "rigor", statement: "先跑测试", userStated: true },
          { op: "guideline", scope: "user", id: "stable-id", text: "用户层的经验", trigger: { keyword: "部署" } },
          { op: "unknown-op", scope: "project" },
        ],
        context: { maxSkills: 20, actor: "model", evidence: "s11:turn1" },
      },
      { op: "readJournal", scope: "project" },
      { op: "readProfile", scope: "project" },
      { op: "readGuidelines", scope: "user" },
    ],
  },
  {
    name: "apply.proven-but-tentative",
    seed: {
      [`${PROJECT}/skills/helped/SKILL.md`]: skillFile({ name: "helped", description: "帮过一次", body: "pnpm helped --flag" }),
      [`${PROJECT}/ledger.json`]: ledgerFile({
        "project:skill:helped": { helped: 1, hurt: 0, applied: 1, status: "tentative", revision: 1, lastOutcomeAt: "" },
      }),
    },
    ops: [
      {
        op: "applyLearningOps",
        ops: [{ op: "skill", scope: "project", name: "replacement", description: "替换", content: "pnpm replacement --flag", replaces: "helped" }],
        context: { maxSkills: 1, actor: "learner" },
      },
      { op: "listLearnedSkills", scope: "project" },
    ],
  },
];

// ---- recall / signals / consolidate 的用例表 ----
//
// 与上面的存储层契约分开：这三组只需要临时目录放 `<root>/workspace|home` 与账本 seed，
// 不比较文件树。录制仍走「真实 Node 函数」，Rust 侧逐字符串比返回值。

const recallGuideline = (id, text, trigger, extra = {}) => ({
  id,
  text,
  trigger,
  status: "active",
  confidence: 0.8,
  created: "2026-01-01",
  ...extra,
});

const triggerItems = [
  recallGuideline("cmd", "提交前先跑测试", { command: "git commit" }),
  recallGuideline("err", "锁文件冲突先删 node_modules", { error: "ETIMEDOUT" }),
  recallGuideline("kw", "重构前先看类型", { keyword: "重构" }),
  recallGuideline("re", "别动生成目录", { regex: "^generated/" }),
  recallGuideline("fp", "测试文件要加用例", { filePattern: "**/*.test.ts" }),
  recallGuideline("retired", "退役经验", { keyword: "发布" }, { status: "retired" }),
  recallGuideline("nomatch", "无关经验", { keyword: "zzz" }),
];

const recallCases = [
  {
    name: "recall.empty",
    ops: [
      { op: "matchGuidelines", items: [], context: { text: "发布", commands: [], errors: [] } },
      { op: "recallNote", guidelines: [] },
      { op: "learnedPreferences", profile: { version: 1, traits: [], updatedAt: "" } },
      { op: "recallKey", guidelines: [] },
      { op: "summarizeTraits", traits: [] },
    ],
  },
  {
    name: "recall.triggers",
    ops: [
      { op: "matchGuidelines", items: triggerItems, context: { text: "帮我重构这段", commands: [], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "报错了", commands: [], errors: ["ETIMEDOUT: timeout"] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "git commit -m x", commands: [], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "generated/x.ts 有问题", commands: [], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "改一下 src/a.test.ts", commands: [], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "提交", commands: ["pnpm test", "git commit --amend"], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "发布一下", commands: [], errors: [] } },
      { op: "matchGuidelines", items: triggerItems, context: { text: "看 test.ts 就行", commands: [], errors: [] } },
    ],
  },
  {
    name: "recall.ordering-ties",
    ops: [
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("a", "低 A", { keyword: "改" }, { confidence: 0.5 }),
          recallGuideline("b", "高 B", { keyword: "改" }, { confidence: 0.9 }),
          recallGuideline("c", "低 C", { keyword: "改" }, { confidence: 0.5 }),
          recallGuideline("d", "高 D", { keyword: "改" }, { confidence: 0.9 }),
          recallGuideline("e", "字符串置信度", { keyword: "改" }, { confidence: "0.7" }),
          recallGuideline("f", "最低", { keyword: "改" }, { confidence: 0.1 }),
          recallGuideline("g", "退役", { keyword: "改" }, { confidence: 0.99, status: "retired" }),
        ],
        context: { text: "改一下", commands: [], errors: [] },
      },
    ],
  },
  {
    name: "recall.budget-utf16",
    ops: [
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("long", { $repeat: ["a", 598] }, { keyword: "改" }, { confidence: 0.9 }),
          recallGuideline("one", "b", { keyword: "改" }, { confidence: 0.8 }),
          recallGuideline("empty-1", "", { keyword: "改" }, { confidence: 0.7 }),
          recallGuideline("empty-2", "", { keyword: "改" }, { confidence: 0.6 }),
          recallGuideline("never", "", { keyword: "改" }, { confidence: 0.5 }),
        ],
        context: { text: "改", commands: [], errors: [] },
      },
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("emoji", { $repeat: ["😀", 300] }, { keyword: "改" }, { confidence: 0.9 }),
          recallGuideline("overflow", "x", { keyword: "改" }, { confidence: 0.8 }),
          recallGuideline("empty-1", "", { keyword: "改" }, { confidence: 0.7 }),
          recallGuideline("empty-2", "", { keyword: "改" }, { confidence: 0.6 }),
        ],
        context: { text: "改", commands: [], errors: [] },
      },
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("long", { $repeat: ["a", 599] }, { keyword: "改" }, { confidence: 0.9 }),
          recallGuideline("empty", "", { keyword: "改" }, { confidence: 0.8 }),
        ],
        context: { text: "改", commands: [], errors: [] },
      },
    ],
  },
  {
    name: "recall.glob",
    ops: [
      { op: "globTest", pattern: "**/*.test.ts", candidates: ["src/a.test.ts", "a.test.ts", "src/a.ts"] },
      { op: "globTest", pattern: "*.md", candidates: ["README.md", "docs/README.md"] },
      { op: "globTest", pattern: "src/**", candidates: ["src/a/b.ts", "lib/a.ts"] },
      { op: "globTest", pattern: "?", candidates: ["a"] },
      { op: "globTest", pattern: "", candidates: ["a"] },
      { op: "globTest", pattern: "   ", candidates: ["a"] },
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("stem", "测试文件要加用例", { filePattern: "**/*.test.ts" }),
          recallGuideline("candidate", "路径命中", { filePattern: "*.ts" }),
        ],
        context: { text: "看 test.ts 就行", commands: [], errors: [] },
      },
      {
        op: "matchGuidelines",
        items: [recallGuideline("no-stem", "不该命中", { filePattern: "**/*.test.ts" })],
        context: { text: "看 src/a.ts 就行", commands: [], errors: [] },
      },
    ],
  },
  {
    name: "recall.preferences",
    ops: [
      {
        op: "learnedPreferences",
        profile: {
          version: 1,
          updatedAt: "",
          traits: Array.from({ length: 15 }, (_, index) => ({
            dimension: index % 2 === 0 ? "rigor" : "communication",
            statement: `偏好 ${index} ${"x".repeat(100)}`,
            confidence: 0.5,
            evidence: [],
            lastConfirmed: "2026-01-01",
            status: index === 0 ? "retired" : index <= 12 ? "active" : "tentative",
          })),
        },
      },
      {
        op: "summarizeTraits",
        traits: [
          { dimension: "communication", statement: "a", status: "active" },
          { dimension: "rigor", statement: "b", status: "active" },
          { dimension: "rigor", statement: "c", status: "retired" },
          { statement: "无维度", status: "tentative" },
          { dimension: "rigor", statement: "d", status: "tentative" },
        ],
      },
    ],
  },
  {
    name: "recall.notice-and-key",
    ops: [
      {
        op: "learningNotice",
        applied: ["project:guideline:abc", "project:skill:release"],
        rejected: [{ id: "project:guideline:bad", reason: "unsafe" }],
      },
      { op: "learningNotice", applied: [], rejected: [] },
      { op: "recallNote", guidelines: [recallGuideline("b", "第二条", { keyword: "x" })] },
      { op: "recallKey", guidelines: [recallGuideline("b", "b", {}), recallGuideline("a", "a", {}), recallGuideline("c", "c", {})] },
      { op: "recallKey", guidelines: [{ id: "b", text: "b" }, { text: "no id" }, { id: null, text: "null id" }] },
    ],
  },
  {
    name: "recall.no-decay",
    ops: [
      {
        op: "matchGuidelines",
        items: [
          recallGuideline("old", "旧经验", { keyword: "改" }, { confidence: 0.9, created: "2020-01-01" }),
          recallGuideline("new", "新经验", { keyword: "改" }, { confidence: 0.8, created: "2026-12-01" }),
          recallGuideline("retired", "退役高置信", { keyword: "改" }, { confidence: 0.99, status: "retired" }),
        ],
        context: { text: "改", commands: [], errors: [] },
      },
    ],
  },
];

const signalTrace = {
  toolCalls: 8,
  toolErrors: 1,
  commandFingerprints: [
    { command: "pnpm build", exitCode: 1 },
    { command: "pnpm build", exitCode: 1 },
    { command: "pnpm install", exitCode: 0 },
  ],
  errorSignatures: ["Cannot find module 'chalk'"],
  skillReads: ["release"],
  userTexts: ["不对，记住：以后发版都走 pnpm release"],
};

const signalsCases = [
  {
    name: "signals.corrections",
    ops: [
      { op: "isUserCorrection", text: "不对，我要的是另一个文件" },
      { op: "isUserCorrection", text: "我是说先跑测试" },
      { op: "isUserCorrection", text: "That's not what I asked for" },
      { op: "isUserCorrection", text: "i meant the other module" },
      { op: "isUserCorrection", text: "不是这个意思吗？顺便加个日志" },
      { op: "isUserCorrection", text: "帮我把这个函数重构成 async" },
      { op: "isUserCorrection", text: "add a test for the parser" },
    ],
  },
  {
    name: "signals.error-signatures",
    ops: [
      { op: "extractErrorSignature", text: "Error: Cannot find module 'chalk'" },
      { op: "extractErrorSignature", text: "src/a.ts(3,5): error TS2345: bad arg" },
      { op: "extractErrorSignature", text: "ENOENT: no such file or directory" },
      { op: "extractErrorSignature", text: "all good" },
      { op: "extractErrorSignature", text: "FAILED tests/foo.test.ts" },
      { op: "extractErrorSignature", text: "first line\nerror at line 2" },
      { op: "extractErrorSignature", text: "command not found: pnpm" },
    ],
  },
  {
    name: "signals.tool-trace",
    ops: [
      {
        op: "recordToolCalls",
        userTexts: ["不对，你改错文件了"],
        calls: [
          { name: "run_command", args: { command: "  pnpm build  " }, ok: false, output: "Error: Cannot find module 'x'" },
          { name: "run_command", args: { command: "pnpm install" }, ok: true },
          { name: "read_file", args: { path: "D:/p/.meowcode/learning/skills/release/SKILL.md" }, ok: true },
          { name: "read_file", args: { path: "D:\\p\\.meowcode\\learning\\skills\\other\\SKILL.md" }, ok: false },
          { name: "grep", args: { pattern: "x" }, ok: true },
        ],
      },
    ],
  },
  {
    name: "signals.detect-empty",
    ops: [
      {
        op: "detectSignals",
        userTexts: ["给 parser 加一个空行处理"],
        calls: [
          { name: "read_file", args: { path: "src/parser.ts" }, ok: true },
          { name: "run_command", args: { command: "pnpm test" }, ok: true },
        ],
      },
    ],
  },
  {
    name: "signals.detect-all",
    ops: [
      {
        op: "detectSignals",
        userTexts: ["不对，记住：以后发版都走 pnpm release"],
        calls: [
          { name: "run_command", args: { command: "pnpm build" }, ok: false },
          { name: "run_command", args: { command: "pnpm build" }, ok: false },
          { name: "run_command", args: { command: "pnpm install" }, ok: true },
          { name: "grep", args: { pattern: "a" }, ok: true },
          { name: "grep", args: { pattern: "b" }, ok: true },
          { name: "grep", args: { pattern: "c" }, ok: true },
          { name: "grep", args: { pattern: "d" }, ok: true },
          { name: "read_file", args: { path: "D:/p/.meowcode/learning/skills/release/SKILL.md" }, ok: true },
        ],
      },
      { op: "detectSignals", trace: signalTrace },
    ],
  },
  {
    name: "signals.recovery-pairs",
    ops: [
      {
        op: "deriveRecoveryPairs",
        fingerprints: [
          { command: "pnpm build", exitCode: 1 },
          { command: "pnpm install", exitCode: 0 },
          { command: "pnpm build", exitCode: 0 },
        ],
      },
      {
        op: "deriveRecoveryPairs",
        fingerprints: [
          { command: "pnpm build", exitCode: 1 },
          { command: "git status", exitCode: 0 },
        ],
      },
      { op: "deriveRecoveryPairs", fingerprints: [{ command: "pnpm test", exitCode: 0 }] },
      {
        op: "deriveRecoveryPairs",
        fingerprints: Array.from({ length: 7 }, (_, index) => [
          { command: `cmd${index} build`, exitCode: 1 },
          { command: `cmd${index} fix`, exitCode: 0 },
        ]).flat(),
      },
      {
        op: "repeatedFailures",
        fingerprints: [
          { command: "pnpm build", exitCode: 1 },
          { command: "pnpm test", exitCode: 1 },
          { command: "pnpm build", exitCode: 1 },
          { command: "pnpm test", exitCode: 0 },
          { command: "pnpm lint", exitCode: 1 },
        ],
      },
    ],
  },
  {
    name: "signals.implicit-score",
    ops: [
      { op: "computeImplicitScore", status: "completed", toolErrors: 0, userCorrected: false },
      { op: "computeImplicitScore", status: "completed", toolErrors: 2, userCorrected: false },
      { op: "computeImplicitScore", status: "error", toolErrors: 0, userCorrected: false },
      { op: "computeImplicitScore", status: "aborted", toolErrors: 0, userCorrected: false },
      { op: "computeImplicitScore", status: "completed", toolErrors: 0, userCorrected: true },
    ],
  },
  {
    name: "signals.holdout-outcome",
    ops: [
      { op: "hashSessionTurn", sessionId: "s1", turnIndex: 3 },
      { op: "isControlGroupHoldout", sessionId: "s1", turnIndex: 3 },
      { op: "isControlGroupHoldout", sessionId: "session-x", turnIndex: 0 },
      {
        op: "buildOutcomeRecord",
        nowMs: BASE_MS,
        input: {
          sessionId: "s1",
          turnIndex: 2,
          status: "completed",
          trace: {
            toolCalls: 2,
            toolErrors: 1,
            commandFingerprints: [
              { command: "pnpm build", exitCode: 1 },
              { command: "pnpm build", exitCode: 0 },
            ],
            errorSignatures: ["TS2345"],
            skillReads: ["release"],
            userTexts: ["把 build 修好"],
          },
          recalledIds: ["project:skill:release"],
          userCorrected: false,
          holdout: false,
        },
      },
      { op: "skillNameFromPath", path: "D:/p/.meowcode/learning/skills/release/SKILL.md" },
      { op: "skillNameFromPath", path: "D:\\p\\.meowcode\\learning\\skills\\release\\SKILL.md" },
      { op: "skillNameFromPath", path: "D:/p/.meowcode/skills/handwritten/SKILL.md" },
      { op: "looksLikeLearnedSkillPath", path: "D:/p/.meowcode/learning/skills/release/SKILL.md" },
      { op: "looksLikeLearnedSkillPath", path: "D:/p/.meowcode/skills/handwritten/SKILL.md" },
      { op: "shortPath", root: "<root>", target: "<root>/workspace/skills/a/SKILL.md" },
      { op: "shortPath", root: "<root>", target: "<root>" },
    ],
  },
];

const consolidateCases = [
  {
    name: "consolidate.system-prompts",
    ops: [
      { op: "systemPromptFor", mode: "turn" },
      { op: "systemPromptFor", mode: "idle" },
    ],
  },
  {
    name: "consolidate.plan-full",
    ops: [
      {
        op: "buildLearningUserPrompt",
        transcript: "USER: 发布一下\nASSISTANT: 好",
        signals: [{ type: "explicit_save", detail: "记住发布流程" }],
        today: "2026-10-31",
        existing: {
          profile: {
            version: 1,
            updatedAt: "",
            traits: [
              { dimension: "communication", statement: "用户偏好中文回复", confidence: 0.95, evidence: [], lastConfirmed: "2026-10-31", status: "active", userStated: true },
              { dimension: "rigor", statement: "已退役", confidence: 0.5, evidence: [], lastConfirmed: "2026-10-31", status: "retired" },
            ],
          },
          guidelines: {
            version: 1,
            updatedAt: "",
            items: [
              { id: "abc12345", text: "提交前跑测试", trigger: { command: "git commit" }, status: "active", confidence: 0.8, created: "2026-10-01" },
              { id: "deadbeef", text: "旧经验", trigger: { keyword: "旧" }, status: "retired", confidence: 0.9, created: "2026-10-01" },
            ],
          },
          skills: [{ name: "release", description: "发版流程", status: "tentative" }],
          maxSkills: 20,
        },
      },
    ],
  },
  {
    name: "consolidate.plan-empty",
    ops: [
      {
        op: "buildLearningUserPrompt",
        transcript: "x",
        signals: [],
        today: "2026-10-31",
        existing: {
          profile: { version: 1, updatedAt: "", traits: [] },
          guidelines: { version: 1, updatedAt: "", items: [] },
          skills: [],
          maxSkills: 20,
        },
      },
    ],
  },
  {
    name: "consolidate.plan-structure",
    ops: [
      {
        op: "consolidationPlan",
        transcript: "USER: hi",
        today: "2026-10-31",
        existing: {
          profile: { version: 1, updatedAt: "", traits: [] },
          guidelines: { version: 1, updatedAt: "", items: [] },
          skills: [],
          maxSkills: 20,
        },
      },
    ],
  },
  {
    name: "consolidate.normalize-trigger",
    ops: [
      { op: "normalizeTrigger", value: { command: "pnpm test", error: "E1", keyword: "改", filePattern: "**/*.ts", regex: "^src/" } },
      { op: "normalizeTrigger", value: {} },
      { op: "normalizeTrigger", value: "nope" },
      { op: "normalizeTrigger", value: { command: "pnpm test", regex: "[unclosed" } },
      { op: "normalizeTrigger", value: { regex: "[unclosed" } },
      { op: "normalizeTrigger", value: { command: { $repeat: ["a", 130] }, regex: { $repeat: ["b", 130] } } },
      { op: "normalizeTrigger", value: { command: 42, keyword: "" } },
    ],
  },
  {
    name: "consolidate.clean-ops",
    ops: [
      {
        op: "cleanLearningOps",
        raw: "```json\n[{\"op\":\"profile\",\"scope\":\"user\",\"dimension\":\"communication\",\"statement\":\"用户偏好中文\"}]\n```",
      },
      {
        op: "cleanLearningOps",
        raw: "<thinking>let me think</thinking>```json\n[{\"op\":\"profile\",\"scope\":\"user\",\"dimension\":\"communication\",\"statement\":\"用户偏好中文\"}]\n```",
      },
      {
        op: "cleanLearningOps",
        raw: `${JSON.stringify({
          ops: [
            { op: "skill", scope: "project", name: "ok", description: "d", content: "pnpm build --flag" },
            { op: "tool", scope: "user", name: "evil", content: "x" },
            { op: "profile", scope: "global", dimension: "rigor", statement: "x" },
            { op: "skill", scope: "project", name: "../escape", description: "d", content: "c" },
            { op: "guideline", scope: "project", text: "没有触发" },
            { op: "guideline", scope: "project", text: "提交前跑测试", trigger: { command: "git commit" } },
            { op: "proposal", scope: "project", name: "workflow", content: "改流程" },
          ],
        })}`,
      },
      {
        op: "cleanLearningOps",
        raw: JSON.stringify([
          {
            op: "skill",
            scope: "project",
            name: "deploy",
            description: "部署流程",
            content: "export TOKEN=sk-abcdefghijklmnopqrstuvwx && pnpm deploy --prod",
          },
        ]),
      },
      {
        op: "cleanLearningOps",
        raw: JSON.stringify(
          Array.from({ length: 20 }, (_, index) => ({
            op: "profile",
            scope: "user",
            dimension: "rigor",
            statement: `偏好 ${index}`,
          })),
        ),
      },
      {
        op: "cleanLearningOps",
        raw: JSON.stringify([
          { op: "profile", scope: "user", dimension: "rigor", statement: "用户偏好先跑测试", userStated: true, reason: "用户明说" },
          { op: "guideline", scope: "project", id: "abc12345", text: "提交前跑测试", trigger: { command: "git commit" }, reason: "多次踩坑" },
          { op: "skill", scope: "project", name: "new", description: "d", content: "c", replaces: "old", reason: "流程稳定" },
          { op: "proposal", scope: "project", name: "workflow", content: "改流程", reason: "值得试试" },
        ]),
      },
      { op: "cleanLearningOps", raw: "[]" },
      { op: "cleanLearningOps", raw: "not json at all" },
      {
        op: "cleanLearningOps",
        raw: JSON.stringify([
          { op: "skill", scope: "project", name: "new", description: "d", content: "c", replaces: "old" },
          { op: "skill", scope: "project", name: "bad", description: "d", content: "c", replaces: "../x" },
        ]),
      },
    ],
  },
  {
    name: "consolidate.gate-skip",
    seed: {
      [`${PROJECT}/ledger.json`]: ledgerFile({}, { date: "2026-01-01", count: 40 }),
    },
    ops: [
      { op: "consolidateGate", enabled: false, busy: false, messages: [{ role: "user", content: "hi" }], transcript: "USER: hi", ledgerCount: 40 },
      { op: "consolidateGate", enabled: true, busy: true, messages: [{ role: "user", content: "hi" }], transcript: "USER: hi", ledgerCount: 40 },
      { op: "consolidateGate", enabled: true, busy: false, messages: [], transcript: "", ledgerCount: 40 },
      { op: "consolidateGate", enabled: true, busy: false, messages: [{ role: "user", content: "hi" }], transcript: "USER: hi", ledgerCount: 40 },
    ],
  },
  {
    name: "consolidate.gate-trigger",
    ops: [
      { op: "consolidateGate", enabled: true, busy: false, messages: [{ role: "user", content: "hi" }], transcript: "USER: hi", ledgerCount: 0 },
    ],
  },
];

// ---- write ----

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ rootPlaceholder: ROOT_PLACEHOLDER, workspace: WORKSPACE, home: HOME, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} learning cases to meowcode-rs/fixtures/learning/cases.json`);
}

// ---- 录制 ----

function expand(value) {
  if (Array.isArray(value)) return value.map(expand);
  if (value && typeof value === "object") {
    if ("$repeat" in value) {
      const [unit, count] = value.$repeat;
      return String(expand(unit)).repeat(count);
    }
    if ("$concat" in value) return value.$concat.map((item) => String(expand(item))).join("");
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, expand(item)]));
  }
  return value;
}

function substitute(text, root) {
  return text.split(ROOT_PLACEHOLDER).join(root);
}

function normalizeRoot(text, root) {
  return text
    .split(root.replace(/\\/g, "\\\\"))
    .join(ROOT_PLACEHOLDER)
    .split(root)
    .join(ROOT_PLACEHOLDER)
    .split(root.replace(/\\/g, "/"))
    .join(ROOT_PLACEHOLDER);
}

function describeError(error) {
  if (error && typeof error === "object" && typeof error.code === "string") {
    return { code: error.code };
  }
  return {
    name: error?.name ?? "Error",
    message: normalizeRoot(String(error?.message ?? error), currentRoot),
  };
}

let currentRoot = "";

function rootFor(scope, root) {
  return store.learningRootFor(scope, path.join(root, "workspace"), path.join(root, "home"));
}

function scopeOf(op) {
  return op.scope ?? "project";
}

async function invoke(op, root) {
  const args = expand(op);
  const r = rootFor(scopeOf(op), root);
  switch (op.op) {
    case "learningRootFor":
      return store.learningRootFor(args.scope, path.join(root, "workspace"), path.join(root, "home"));
    case "learningRoots":
      return store.learningRoots(path.join(root, "workspace"), path.join(root, "home"));
    case "readProfile":
      return store.readProfile(r);
    case "writeProfile":
      return store.writeProfile(r, args.profile);
    case "mergeTraits":
      return store.mergeTraits(r, args.incoming);
    case "readGuidelines":
      return store.readGuidelines(r);
    case "writeGuidelines":
      return store.writeGuidelines(r, args.file);
    case "guidelineId":
      return store.guidelineId(args.text);
    case "mergeGuidelines":
      return store.mergeGuidelines(r, args.incoming);
    case "listLearnedSkills":
      return store.listLearnedSkills(r);
    case "readLearnedSkill":
      return store.readLearnedSkill(r, args.name);
    case "writeLearnedSkill":
      return store.writeLearnedSkill(r, {
        name: args.input.name,
        description: args.input.description,
        content: args.input.content,
        scope: args.scope,
        actor: args.input?.actor ?? "learner",
      });
    case "setSkillStatus":
      return store.setSkillStatus(r, args.name, args.status);
    case "rollbackSkill":
      return store.rollbackSkill(r, args.name);
    case "deleteLearnedSkill":
      return store.deleteLearnedSkill(r, args.name);
    case "clearLearningRoot":
      return store.clearLearningRoot(r);
    case "writeProposal":
      return store.writeProposal(r, args.name, args.content);
    case "readLedger":
      return store.readLedger(r);
    case "writeLedger":
      return store.writeLedger(r, args.ledger);
    case "recordEffect":
      return store.recordEffect(r, args.ids, args.effect);
    case "recordApplied":
      return store.recordApplied(r, args.ids);
    case "consumeDailyBudget":
      return args.budget === undefined
        ? store.consumeDailyBudget(r)
        : store.consumeDailyBudget(r, args.budget);
    case "listRetiredSkillNames":
      return [...(await store.listRetiredSkillNames(path.join(root, "workspace"), path.join(root, "home")))];
    case "appendJournal":
      return store.appendJournal(r, args.entry);
    case "readJournal":
      return args.limit === undefined ? store.readJournal(r) : store.readJournal(r, args.limit);
    case "appendOutcome":
      return store.appendOutcome(r, args.record);
    case "readOutcomes":
      return args.limit === undefined ? store.readOutcomes(r) : store.readOutcomes(r, args.limit);
    case "readState":
      return store.readState(r);
    case "writeState":
      return store.writeState(r, args.state);
    case "applyLearningOps": {
      const context = {
        workspace: path.join(root, "workspace"),
        homeDir: path.join(root, "home"),
        maxSkills: args.context.maxSkills,
        actor: args.context.actor,
        handwrittenSkills: new Set(args.context.handwrittenSkills ?? []),
        ...(args.context.evidence === undefined ? {} : { evidence: args.context.evidence }),
      };
      return store.applyLearningOps(args.ops, context);
    }
    default:
      throw new Error(`未支持的 op：${op.op}`);
  }
}

async function runCase(testCase, root) {
  currentRoot = root;
  const steps = [];
  for (const op of testCase.ops) {
    const before = { uuids: uuidLog.length, dates: dateLog.length };
    let ret = null;
    let error = null;
    try {
      const value = await invoke(op, root);
      if (value !== undefined) ret = normalizeRoot(JSON.stringify(value), root);
    } catch (thrown) {
      error = describeError(thrown);
    }
    steps.push({
      op: op.op,
      uuids: uuidLog.slice(before.uuids),
      dates: dateLog.slice(before.dates),
      ret,
      error,
    });
  }
  return steps;
}

async function readTree(root) {
  const out = {};
  const walk = async (directory, prefix) => {
    for (const entry of await readdir(directory, { withFileTypes: true })) {
      const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = path.join(directory, entry.name);
      if (entry.isDirectory()) {
        await walk(full, relative);
        continue;
      }
      const bytes = await readFile(full);
      const text = bytes.toString("utf8");
      if (Buffer.from(text, "utf8").equals(bytes)) {
        out[relative] = { utf8: normalizeRoot(text, root) };
      } else {
        out[relative] = { base64: bytes.toString("base64") };
      }
    }
  };
  await walk(root, "");
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

async function materialize(root, seed) {
  for (const [relative, content] of Object.entries(seed ?? {})) {
    const value = expand(content);
    const file = path.join(root, ...relative.split("/"));
    await mkdir(path.dirname(file), { recursive: true });
    if (value && typeof value === "object" && "$base64" in value) {
      await writeFile(file, Buffer.from(value.$base64, "base64"));
    } else {
      await writeFile(file, String(value), "utf8");
    }
  }
}

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-learning-contract-"));
    try {
      await materialize(root, testCase.seed);
      const steps = await runCase(testCase, root);
      const recording = {
        name: testCase.name,
        steps,
        files: await readTree(root),
      };
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${cases.length} learning cases from the Node store to meowcode-rs/fixtures/learning/node`,
  );
}

// ---- recall / signals / consolidate 的录制 ----

let learningIndexModule;

async function learningIndex() {
  if (!learningIndexModule) {
    learningIndexModule = await import(
      pathToFileURL(path.join(repoRoot, "dist", "agent", "learning", "index.js")).href
    );
  }
  return learningIndexModule;
}

function buildTrace(args) {
  const trace = signalsApi.createTurnTrace();
  for (const text of args.userTexts ?? []) trace.userTexts.push(text);
  for (const call of args.calls ?? []) signalsApi.recordToolCall(trace, call);
  return trace;
}

async function invokeExtra(op, root, group) {
  const args = expand(op);
  if (group === "recall") {
    switch (op.op) {
      case "learnedPreferences":
        return recallApi.buildLearnedPreferencesSection(args.profile);
      case "summarizeTraits":
        return recallApi.summarizeTraits(args.traits);
      case "globTest": {
        const regexp = recallApi.globToRegExp(args.pattern);
        return regexp ? args.candidates.map((candidate) => regexp.test(candidate)) : null;
      }
      case "matchGuidelines":
        return recallApi.matchGuidelines(args.items, args.context);
      case "recallNote":
        return recallApi.buildRecallNote(args.guidelines);
      case "learningNotice":
        return recallApi.formatLearningNotice({
          applied: args.applied,
          rejected: args.rejected ?? [],
        });
      case "recallKey":
        return recallApi.recallKey(args.guidelines);
      default:
        throw new Error(`未支持的 recall op：${op.op}`);
    }
  }
  if (group === "signals") {
    switch (op.op) {
      case "isUserCorrection":
        return signalsApi.isUserCorrection(args.text);
      case "extractErrorSignature":
        return signalsApi.extractErrorSignature(args.text);
      case "recordToolCalls":
        return buildTrace(args);
      case "detectSignals":
        return signalsApi.detectSignals(args.trace ?? buildTrace(args));
      case "deriveRecoveryPairs":
        return signalsApi.deriveRecoveryPairs(args.fingerprints);
      case "repeatedFailures":
        return signalsApi.repeatedFailures(args.fingerprints);
      case "computeImplicitScore":
        return signalsApi.computeImplicitScore({
          status: args.status,
          toolErrors: args.toolErrors,
          userCorrected: args.userCorrected,
        });
      case "hashSessionTurn":
        return signalsApi.hashSessionTurn(args.sessionId, args.turnIndex);
      case "isControlGroupHoldout":
        return signalsApi.isControlGroupHoldout(args.sessionId, args.turnIndex);
      case "buildOutcomeRecord":
        return signalsApi.buildOutcomeRecord(args.input);
      case "skillNameFromPath":
        return signalsApi.skillNameFromPath(args.path);
      case "looksLikeLearnedSkillPath":
        return signalsApi.looksLikeLearnedSkillPath(args.path);
      case "shortPath":
        return signalsApi.shortPath(
          substitute(args.root, root),
          substitute(args.target, root),
        );
      default:
        throw new Error(`未支持的 signals op：${op.op}`);
    }
  }
  if (group === "consolidate") {
    switch (op.op) {
      case "systemPromptFor":
        return learnerApi.systemPromptFor(args.mode);
      case "buildLearningUserPrompt":
        return learnerApi.buildLearningUserPrompt(args);
      case "normalizeTrigger":
        return learnerApi.normalizeTrigger(args.value);
      case "cleanLearningOps":
        return learnerApi.cleanLearningOps(args.raw);
      case "consolidationPlan":
        return {
          system: learnerApi.systemPromptFor("idle"),
          user: learnerApi.buildLearningUserPrompt({
            transcript: args.transcript,
            signals: [],
            existing: args.existing,
            today: args.today,
          }),
        };
      case "consolidateGate": {        const { LearningController } = await learningIndex();
        const workspace = path.join(root, "workspace");
        const homeDir = path.join(root, "home");
        const controller = new LearningController({
          workspace,
          homeDir,
          config: { enabled: args.enabled !== false, dailyBudget: 40 },
        });
        controller.busy = args.busy === true;
        const before = args.ledgerCount ?? 0;
        const realFetch = globalThis.fetch;
        globalThis.fetch = async () => {
          throw new Error("contract: network disabled");
        };
        try {
          await controller
            .consolidate({
              sessionId: "s1",
              messages: args.messages ?? [],
              provider: {},
            })
            .catch(() => null);
        } finally {
          globalThis.fetch = realFetch;
        }
        const ledger = await store.readLedger(store.learningRootFor("project", workspace, homeDir));
        return {
          ran: ledger.dailyCalls.count > before,
          dailyCount: ledger.dailyCalls.count,
        };
      }
      default:
        throw new Error(`未支持的 consolidate op：${op.op}`);
    }
  }
  throw new Error(`未知用例组：${group}`);
}

async function runExtraCase(testCase, root, group) {
  currentRoot = root;
  const steps = [];
  for (const op of testCase.ops) {
    const before = { uuids: uuidLog.length, dates: dateLog.length };
    let ret = null;
    let error = null;
    try {
      const value = await invokeExtra(op, root, group);
      if (value !== undefined) ret = normalizeRoot(JSON.stringify(value), root);
    } catch (thrown) {
      error = describeError(thrown);
    }
    steps.push({
      op: op.op,
      uuids: uuidLog.slice(before.uuids),
      dates: dateLog.slice(before.dates),
      ret,
      error,
    });
  }
  return steps;
}

const extraGroups = [
  ["recall", recallCases, recallDir],
  ["signals", signalsCases, signalsDir],
  ["consolidate", consolidateCases, consolidateDir],
];

async function writeExtraFixtures() {
  for (const [group, groupCases, directory] of extraGroups) {
    await mkdir(directory, { recursive: true });
    await writeFile(
      path.join(directory, "cases.json"),
      `${JSON.stringify(
        {
          rootPlaceholder: ROOT_PLACEHOLDER,
          workspace: WORKSPACE,
          home: HOME,
          cases: groupCases,
        },
        null,
        2,
      )}\n`,
      "utf8",
    );
    console.log(`wrote ${groupCases.length} ${group} cases to ${path.relative(repoRoot, directory)}`);
  }
}

async function recordExtra() {
  await writeExtraFixtures();
  for (const [group, groupCases, directory] of extraGroups) {
    for (const entry of await readdir(directory)) {
      if (entry !== "cases.json") {
        await rm(path.join(directory, entry), { force: true });
      }
    }
    for (const testCase of groupCases) {
      const root = await mkdtemp(path.join(os.tmpdir(), "meow-learning-extra-"));
      try {
        await materialize(root, testCase.seed);
        const steps = await runExtraCase(testCase, root, group);
        const recording = { name: testCase.name, steps };
        await writeFile(
          path.join(directory, `${testCase.name}.json`),
          `${JSON.stringify(recording, null, 2)}\n`,
          "utf8",
        );
      } finally {
        await rm(root, { recursive: true, force: true });
      }
    }
    console.log(
      `recorded ${groupCases.length} ${group} cases to ${path.relative(repoRoot, directory)}`,
    );
  }
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else if (command === "write-extra") {
  await writeExtraFixtures();
} else if (command === "record-extra") {
  await recordExtra();
} else {
  console.error(
    "usage: node scripts/rust-learning-contract.mjs <write|record|write-extra|record-extra>",
  );
  process.exitCode = 1;
}
