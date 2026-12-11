#!/usr/bin/env node
/**
 * 工作流治理运行时的契约 fixtures（`meowcode-rs/fixtures/workflow/`）。
 *
 *   node scripts/rust-workflow-contract.mjs write    生成 `cases.json`（输入用例表）与
 *                                                    `constants.json`（常量快照）
 *   node scripts/rust-workflow-contract.mjs record   逐个用例重放，把每一步的返回值与
 *                                                    运行状态（state/frontier/snapshot/getter）
 *                                                    落到 `node/<name>.json`
 *   node scripts/rust-workflow-contract.mjs check    重跑一遍并与录制逐字节比对，不写盘
 *
 * 先 `pnpm build:agent`（导入 `dist/agent/workflow-runtime.js` 与
 * `dist/agent/harness-document.js`）。
 *
 * 录制的三条约定：
 * - **`expectJson` / `viewJson` 是权威字节**：`JSON.stringify` 的原样输出（键序、数字写法），
 *   Rust 侧拿 `serde_json::to_string` 与之逐字节比较；`expect` / `view` 是同一串字节
 *   `JSON.parse` 回来的可读副本（两者不一致 = 录制脚本有 bug）。
 * - **每一步都录状态**：返回值只覆盖「这一步做了什么」，中间状态（lane 状态、门禁落账、
 *   关账者、修复计数、frontier/snapshot/getter）由 `view()` 在每步之后整体录制，
 *   「并行分支」「中途失败」「重入/恢复」的迁移都能逐帧对照。
 * - **harness 三种来源**：`default` = 不传 options（走标准档种子）、`builtin` = 指定档位种子、
 *   `document` = 内联架构图；Rust 侧用同一份 `fixtures/harness/builtin/seeds.json`
 *   （经 `meow_store::harness_document::builtin_seed`）构造。
 */
import { mkdir, readFile, readdir, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "workflow");
const nodeDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const constantsPath = path.join(fixturesDir, "constants.json");
const runtimePath = path.join(repoRoot, "dist", "agent", "workflow-runtime.js");
const documentPath = path.join(repoRoot, "dist", "agent", "harness-document.js");

/** 用例数：删/漏用例时这里先炸，避免契约静默变窄。 */
const EXPECTED_CASE_COUNT = 19;

// ---------------------------------------------------------------------------
// 架构图与子 Agent 结果的构造
// ---------------------------------------------------------------------------

const node = (id, type, data = {}) => ({ id, type, data: { id, ...data } });
const agentNode = (id = "main", extra = {}) => node(id, "agent", { name: `主 Agent ${id}`, ...extra });
const roleNode = (id, extra = {}) => node(id, "role", { name: `角色-${id}`, role: id, ...extra });
const tierNode = (id, extra = {}) => node(id, "tier", { name: `层级-${id}`, ...extra });
const gateNode = (id, extra = {}) => node(id, "gate", { name: `门禁-${id}`, ...extra });
const edge = (id, source, target, type, order) =>
  order === undefined ? { id, source, target, type } : { id, source, target, type, order };
const doc = (nodes, edges) => ({ version: 1, nodes, edges });

const DEFAULT_HARNESS = { kind: "default" };
const seed = (profile) => ({ kind: "builtin", profile });
const custom = (document) => ({ kind: "document", document });

const child = (overrides = {}) => ({
  status: "completed",
  summary: "did it",
  findings: [],
  checked: ["src/a.ts:1"],
  filesChanged: ["src/a.ts"],
  commands: [],
  blockMissing: false,
  valid: true,
  ...overrides,
});

/** G4 绑 implementer、单门禁的 T1 图：用于失败/阻塞分支。 */
const BLOCK_DOC = doc(
  [tierNode("T1"), gateNode("G4", { name: "实现", onFail: "block" }), roleNode("implementer")],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("g4-implementer", "G4", "implementer", "gate-role"),
  ],
);

/** G1 评审 → G2 复验（前向 loop-to:G3）→ G3 实现：覆盖前向回跳与默认回跳。 */
const LOOP_DOC = doc(
  [
    tierNode("T1"),
    gateNode("G1"),
    gateNode("G2", { name: "复验", onFail: "loop-to:G3" }),
    gateNode("G3"),
    roleNode("reviewer"),
    roleNode("verifier"),
    roleNode("implementer"),
  ],
  [
    edge("t1-g1", "T1", "G1", "tier-gate", 1),
    edge("t1-g2", "T1", "G2", "tier-gate", 2),
    edge("t1-g3", "T1", "G3", "tier-gate", 3),
    edge("g1-reviewer", "G1", "reviewer", "gate-role"),
    edge("g2-verifier", "G2", "verifier", "gate-role"),
    edge("g3-implementer", "G3", "implementer", "gate-role"),
  ],
);

/** 并列 order：门禁顺序由 `id.localeCompare(other, "en")` 决定。 */
const COLLATION_DOC = (() => {
  const ids = ["G10", "G2", "g2", "G-2", "G_2", "G 2", "z-no-order", "a-zero"];
  const gates = ids.map((id) => gateNode(id));
  const edges = ids.map((id) =>
    edge(
      `t1-${id}`,
      "T1",
      id,
      "tier-gate",
      id === "a-zero" ? 0 : id === "z-no-order" ? undefined : 1,
    ),
  );
  const bindings = ids.map((id) => edge(`binding-${id}`, id, "reviewer", "gate-role"));
  return doc([tierNode("T1"), ...gates, roleNode("reviewer")], [...edges, ...bindings]);
})();

/** 角色覆盖（后者整体覆盖前者）、主 Agent 工具/提示词、tier 提示词。 */
const OVERRIDE_DOC = doc(
  [
    agentNode("main", {
      tools: ["read_file", "run_command"],
      systemPrompt: "  你是自定义主 Agent  ",
    }),
    tierNode("T1", { instructions: "所有改动先跑 pnpm test" }),
    tierNode("T2", { instructions: "   " }),
    roleNode("implementer", { systemPrompt: "旧实现者提示", tools: ["write_file"] }),
    node("impl-node", "role", {
      name: "实现副本",
      role: "implementer",
      systemPrompt: "新实现者提示",
      tools: ["edit_file"],
    }),
    roleNode("general", { tools: [] }),
    roleNode("reviewer", { systemPrompt: "只评审" }),
    gateNode("G4", { name: "实现" }),
  ],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("g4-impl-node", "G4", "impl-node", "gate-role"),
  ],
);

/** 换成只读工具的图：验证 `setHarness` 同步刷新覆盖项。 */
const ALT_DOC = doc(
  [
    agentNode("main", { tools: ["read_file", "read_file"] }),
    tierNode("T1"),
    roleNode("reviewer"),
    gateNode("G9", { name: "复核" }),
  ],
  [
    edge("t1-g9", "T1", "G9", "tier-gate", 1),
    edge("g9-reviewer", "G9", "reviewer", "gate-role"),
  ],
);

/** 校验器会拒绝的构造输入：空白提示词 + 非字符串工具项（构造器不校验，照旧推导）。 */
const BLANK_OVERRIDE_DOC = doc(
  [
    agentNode("main", { tools: [], systemPrompt: "   " }),
    tierNode("T1", { instructions: "\u00A0\u3000" }),
    roleNode("implementer", { systemPrompt: "", tools: ["", "read_file", 5] }),
    gateNode("G4"),
  ],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("g4-implementer", "G4", "implementer", "gate-role"),
  ],
);

/** 门禁没有 gate-role 绑定，或绑到了非 role 节点。 */
const UNBOUND_DOC = doc(
  [tierNode("T1"), gateNode("G4"), gateNode("G5"), agentNode()],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("t1-g5", "T1", "G5", "tier-gate", 2),
    edge("g5-main", "G5", "main", "gate-role"),
  ],
);

const HARNESS_A = doc(
  [tierNode("T1"), gateNode("G4", { name: "实现" }), roleNode("implementer")],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("g4-implementer", "G4", "implementer", "gate-role"),
  ],
);

const HARNESS_B = doc(
  [
    tierNode("T1"),
    gateNode("G4", { name: "实现" }),
    gateNode("G5", { name: "评审" }),
    roleNode("implementer"),
    roleNode("reviewer"),
  ],
  [
    edge("t1-g4", "T1", "G4", "tier-gate", 1),
    edge("t1-g5", "T1", "G5", "tier-gate", 2),
    edge("g4-implementer", "G4", "implementer", "gate-role"),
    edge("g5-reviewer", "G5", "reviewer", "gate-role"),
  ],
);

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

function cases() {
  return [
    {
      name: "t1-happy-path",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "add feature X" } },
        // G4 绑 implementer，reviewer 提前申请只会拿到 verdict none。
        { op: "gate", input: { role: "reviewer", agentId: "r1", childResult: child({ filesChanged: [] }) } },
        { op: "root-mutation", input: { path: "src/a.ts" } },
        { op: "gate", input: { role: "reviewer", agentId: "r1", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            role: "verifier",
            agentId: "v1",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        { op: "role-override", input: { name: "implementer" } },
        // 已完成的 run 允许重新 admit（needsAdmission 仍为 false）。
        { op: "admit", input: { tier: "T1", task_shape: "second task" } },
        { op: "reset", input: {} },
      ],
    },
    {
      name: "t1-verdicts-and-independence",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "gate semantics" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        { op: "gate", input: { role: "reviewer", agentId: "i1", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            role: "reviewer",
            agentId: "r1",
            childResult: child({
              filesChanged: [],
              findings: [{ severity: "critical", message: "breaks everything", location: "a.ts:1" }],
            }),
          },
        },
        { op: "root-mutation", input: { path: "src/a.ts" } },
        {
          op: "gate",
          input: {
            role: "reviewer",
            agentId: "r2",
            childResult: child({ filesChanged: [], findings: [{ severity: "major", message: "smell" }] }),
          },
        },
        {
          op: "gate",
          input: { role: "verifier", agentId: "v1", childResult: child({ filesChanged: [], commands: [] }) },
        },
        { op: "gate", input: { role: "implementer", agentId: "i2", childResult: child() } },
        { op: "gate", input: { role: "reviewer", agentId: "r2", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            role: "verifier",
            agentId: "v1",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
      ],
    },
    {
      name: "t1-fail-closed-repair-limit",
      harness: DEFAULT_HARNESS,
      maxRepairs: 1,
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "repair budget" } },
        { op: "root-mutation", input: { path: "src/a.ts" } },
        {
          op: "gate",
          input: {
            role: "reviewer",
            agentId: "r1",
            childResult: child({ filesChanged: [], valid: false, invalidReason: "EMPTY_SUMMARY" }),
          },
        },
        { op: "root-mutation", input: { path: "src/a.ts" } },
        {
          op: "gate",
          input: {
            role: "reviewer",
            agentId: "r2",
            childResult: child({ filesChanged: [], valid: false, invalidReason: "" }),
          },
        },
        { op: "gate", input: { role: "reviewer", agentId: "r3", childResult: child({ filesChanged: [] }) } },
        { op: "admit", input: { tier: "T1", task_shape: "next" } },
        { op: "reset", input: {} },
      ],
    },
    {
      name: "t1-block-onfail",
      harness: custom(BLOCK_DOC),
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "blocked gate" } },
        {
          op: "gate",
          input: { role: "implementer", agentId: "i1", childResult: child({ filesChanged: [] }) },
        },
        { op: "gate", input: { role: "implementer", agentId: "i2", childResult: child() } },
      ],
    },
    {
      name: "t1-note-root-mutation-edges",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "root-mutation", input: { path: "a.ts" } },
        { op: "admit", input: { tier: "T1", task_shape: "root evidence" } },
        { op: "root-mutation", input: { path: "a.ts" } },
        // 下一道门禁绑 reviewer：根侧改动不再算证据。
        { op: "root-mutation", input: { path: "a.ts" } },
        { op: "gate", input: { role: "reviewer", agentId: "r1", childResult: child({ filesChanged: [] }) } },
        { op: "root-mutation", input: { path: "a.ts" } },
        {
          op: "gate",
          input: {
            role: "verifier",
            agentId: "v1",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        { op: "root-mutation", input: { path: "a.ts" } },
        { op: "gate", input: { role: "verifier", agentId: "v2", childResult: child() } },
      ],
    },
    {
      name: "t0-no-gates",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "admit", input: { tier: "T0", task_shape: `  ${"x".repeat(210)}  ` } },
        { op: "admit", input: { tier: "T0", task_shape: "second" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        { op: "reset", input: {} },
      ],
    },
    {
      name: "t2-parallel-lanes",
      harness: DEFAULT_HARNESS,
      steps: [
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "parallel work",
            lanes: [
              { id: "core", objective: "core changes", owned_paths: ["src/core"], verification_commands: ["pnpm test"] },
              { id: "docs", objective: "docs", depends_on: ["core"] },
              { id: "ui", objective: "ui" },
            ],
          },
        },
        { op: "gate", input: { laneId: "docs", role: "implementer", agentId: "d0", childResult: child() } },
        { op: "gate", input: { role: "implementer", agentId: "i0", childResult: child() } },
        { op: "gate", input: { laneId: "ghost", role: "implementer", agentId: "i0", childResult: child() } },
        { op: "gate", input: { laneId: "core", role: "implementer", agentId: "i1", childResult: child() } },
        { op: "gate", input: { laneId: "core", role: "reviewer", agentId: "r1", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            laneId: "core",
            role: "verifier",
            agentId: "v1",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        { op: "gate", input: { laneId: "core", role: "implementer", agentId: "i2", childResult: child() } },
        { op: "gate", input: { laneId: "ui", role: "implementer", agentId: "i3", childResult: child() } },
        { op: "gate", input: { laneId: "ui", role: "reviewer", agentId: "r3", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            laneId: "ui",
            role: "verifier",
            agentId: "v3",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm build", exitCode: 0 }] }),
          },
        },
        { op: "gate", input: { laneId: "docs", role: "implementer", agentId: "i4", childResult: child() } },
        { op: "gate", input: { laneId: "docs", role: "reviewer", agentId: "r4", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            laneId: "docs",
            role: "verifier",
            agentId: "v4",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        { op: "root-mutation", input: { path: "docs/readme.md" } },
        { op: "gate", input: { laneId: "docs", role: "implementer", agentId: "i5", childResult: child() } },
      ],
    },
    {
      name: "t2-lane-validation",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "admit", input: { tier: "T2", task_shape: "x" } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: {} } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [null] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "-bad", objective: "x" }] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "has space", objective: "x" }] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "x".repeat(42), objective: "x" }] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "a", objective: "   " }] } },
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "x",
            lanes: [
              { id: "a", objective: "x" },
              { id: "a", objective: "y" },
            ],
          },
        },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "a", objective: "x", depends_on: ["ghost"] }] } },
        { op: "admit", input: { tier: "T2", task_shape: "x", lanes: [{ id: "a", objective: "x", depends_on: ["a"] }] } },
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "x",
            lanes: [
              { id: "a", objective: "x", depends_on: ["b"] },
              { id: "b", objective: "y", depends_on: ["a"] },
            ],
          },
        },
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "overlap",
            lanes: [
              { id: "a", objective: "x", owned_paths: ["src/Shared.ts"] },
              { id: "b", objective: "y", owned_paths: ["src\\shared.ts\\"] },
            ],
          },
        },
        { op: "admit", input: { tier: "T1", task_shape: "x", lanes: [{ id: "a", objective: "x" }] } },
        { op: "admit", input: { tier: "T2", task_shape: "ok", lanes: [{ id: "a", objective: "x" }] } },
      ],
    },
    {
      name: "t2-six-lane-cap",
      harness: DEFAULT_HARNESS,
      steps: [
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "six lanes",
            lanes: [
              {
                id: "a",
                objective: "a".repeat(130),
                owned_paths: [1, null, " src/a.ts ", "   ", "", "x".repeat(305)],
                verification_commands: Array.from({ length: 14 }, (_, index) => `cmd-${index}`),
              },
              { id: "b", objective: "b", depends_on: ["a"] },
              { id: "c", objective: "c" },
              { id: "d", objective: "d", depends_on: ["c"] },
              { id: "e", objective: "e" },
              { id: "f", objective: "f" },
              { id: "!", objective: "ignored past the cap" },
            ],
          },
        },
        { op: "gate", input: { laneId: "d", role: "implementer", agentId: "d0", childResult: child() } },
        { op: "gate", input: { laneId: "a", role: "implementer", agentId: "ia", childResult: child() } },
        { op: "gate", input: { laneId: "a", role: "reviewer", agentId: "ra", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            laneId: "a",
            role: "verifier",
            agentId: "va",
            childResult: child({ filesChanged: [], commands: [{ argv: "cmd-0", exitCode: 0 }] }),
          },
        },
      ],
    },
    {
      name: "t2-blocked-mix",
      harness: DEFAULT_HARNESS,
      maxRepairs: 0,
      steps: [
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "stall mix",
            lanes: [
              { id: "x", objective: "x" },
              { id: "y", objective: "y" },
            ],
          },
        },
        { op: "gate", input: { laneId: "x", role: "implementer", agentId: "ix", childResult: child({ filesChanged: [] }) } },
        { op: "gate", input: { laneId: "x", role: "implementer", agentId: "ix2", childResult: child() } },
        { op: "gate", input: { laneId: "y", role: "implementer", agentId: "iy", childResult: child() } },
        { op: "gate", input: { laneId: "y", role: "reviewer", agentId: "rx", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: {
            laneId: "y",
            role: "verifier",
            agentId: "vy",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
      ],
    },
    {
      name: "minimal-seed-no-gates",
      harness: seed("minimal"),
      steps: [
        {
          op: "admit",
          input: {
            tier: "T2",
            task_shape: "lanes ignored",
            lanes: [
              { id: "a", objective: "x" },
              { id: "a", objective: "y" },
            ],
          },
        },
        { op: "admit", input: { tier: "T1", task_shape: "lane check skipped", lanes: [{ id: "!" }] } },
        { op: "admit", input: { tier: "T0", task_shape: "trivial" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        { op: "reset", input: {} },
      ],
    },
    {
      name: "complex-seed-order",
      harness: seed("complex"),
      steps: [
        {
          op: "admit",
          input: { tier: "T2", task_shape: "metis", lanes: [{ id: "a", objective: "all gates" }] },
        },
        {
          op: "gate",
          input: { laneId: "a", role: "verifier", agentId: "g0a", childResult: child({ filesChanged: [], commands: [] }) },
        },
        {
          op: "gate",
          input: {
            laneId: "a",
            role: "verifier",
            agentId: "g0b",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        { op: "gate", input: { laneId: "a", role: "planner", agentId: "p1", childResult: child() } },
        {
          op: "gate",
          input: {
            laneId: "a",
            role: "scoper",
            agentId: "s1",
            childResult: child({ findings: [{ severity: "minor", message: "narrow the surface" }] }),
          },
        },
        { op: "gate", input: { laneId: "a", role: "depth-prober", agentId: "d1", childResult: child() } },
        { op: "gate", input: { laneId: "a", role: "implementer", agentId: "i1", childResult: child() } },
        {
          op: "gate",
          input: {
            laneId: "a",
            role: "reviewer",
            agentId: "r1",
            childResult: child({
              filesChanged: [],
              findings: [{ severity: "critical", message: "implementation is wrong" }],
            }),
          },
        },
        { op: "gate", input: { laneId: "a", role: "implementer", agentId: "i2", childResult: child() } },
      ],
    },
    {
      name: "custom-collation-order",
      harness: custom(COLLATION_DOC),
      steps: [{ op: "admit", input: { tier: "T1", task_shape: "collation" } }],
    },
    {
      name: "custom-tier-and-overrides",
      harness: custom(OVERRIDE_DOC),
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: `  ${"x".repeat(250)}  ` } },
        { op: "role-override", input: { name: "implementer" } },
        { op: "role-override", input: { name: "general" } },
        { op: "role-override", input: { name: "impl-node" } },
        { op: "role-override", input: { name: "reviewer" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        {
          op: "admit",
          input: { tier: "T2", task_shape: "t2 has no gates", lanes: [{ id: "a", objective: "x" }] },
        },
        { op: "set-harness", input: { document: ALT_DOC } },
        { op: "role-override", input: { name: "implementer" } },
        { op: "admit", input: { tier: "T1", task_shape: "alt graph" } },
      ],
    },
    {
      name: "custom-role-overrides-blank",
      harness: custom(BLANK_OVERRIDE_DOC),
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "blank overrides" } },
        { op: "role-override", input: { name: "implementer" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
      ],
    },
    {
      name: "custom-unbound-gates",
      harness: custom(UNBOUND_DOC),
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "unbound" } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        { op: "admit", input: { tier: "T0", task_shape: "trivial" } },
      ],
    },
    {
      name: "custom-loop-and-reset",
      harness: custom(LOOP_DOC),
      steps: [
        { op: "admit", input: { tier: "T1", task_shape: "loops" } },
        { op: "gate", input: { role: "reviewer", agentId: "r1", childResult: child({ filesChanged: [] }) } },
        {
          op: "gate",
          input: { role: "verifier", agentId: "v1", childResult: child({ filesChanged: [], commands: [] }) },
        },
        {
          op: "gate",
          input: {
            role: "verifier",
            agentId: "v2",
            childResult: child({ filesChanged: [], commands: [{ argv: "pnpm test", exitCode: 0 }] }),
          },
        },
        {
          op: "gate",
          input: { role: "implementer", agentId: "i1", childResult: child({ filesChanged: [] }) },
        },
      ],
    },
    {
      name: "invalid-harness-set",
      harness: custom(HARNESS_A),
      steps: [
        { op: "set-harness", input: { document: { ...HARNESS_A, version: 2 } } },
        { op: "set-harness", input: { document: { ...HARNESS_A, nodes: "nope" } } },
        { op: "set-harness", input: { document: { ...HARNESS_A, nodes: [...HARNESS_A.nodes, { ...HARNESS_A.nodes[1] }] } } },
        {
          op: "set-harness",
          input: { document: { ...HARNESS_A, nodes: [...HARNESS_A.nodes, roleNode("wizard")] } },
        },
        {
          op: "set-harness",
          input: {
            document: {
              ...HARNESS_A,
              nodes: HARNESS_A.nodes.map((item) =>
                item.id === "G4" ? { ...item, data: { ...item.data, onFail: "loop-to:ghost" } } : item,
              ),
            },
          },
        },
        {
          op: "set-harness",
          input: {
            document: {
              ...HARNESS_A,
              edges: [...HARNESS_A.edges, edge("ghost", "ghost", "G4", "tier-gate")],
            },
          },
        },
        {
          op: "set-harness",
          input: {
            document: {
              ...HARNESS_A,
              edges: HARNESS_A.edges.map((item) =>
                item.id === "t1-g4" ? { ...item, order: "one" } : item,
              ),
            },
          },
        },
        { op: "set-harness", input: { document: null } },
        { op: "admit", input: { tier: "T1", task_shape: "old graph" } },
        { op: "set-harness", input: { document: HARNESS_B } },
        { op: "gate", input: { role: "implementer", agentId: "i1", childResult: child() } },
        { op: "set-harness", input: { document: HARNESS_B } },
        { op: "admit", input: { tier: "T1", task_shape: "new graph" } },
        { op: "reset", input: {} },
      ],
    },
    {
      name: "invalid-admit-inputs",
      harness: DEFAULT_HARNESS,
      steps: [
        { op: "admit", input: {} },
        { op: "admit", input: { tier: "T9", task_shape: "x" } },
        { op: "admit", input: { tier: 5, task_shape: "x" } },
        { op: "admit", input: { tier: "T1" } },
        { op: "admit", input: { tier: "T1", task_shape: "   " } },
        { op: "admit", input: { tier: "T1", task_shape: "\u00A0\u3000\uFEFF" } },
        { op: "admit", input: { tier: "T1", task_shape: 5 } },
        { op: "admit", input: null },
        { op: "admit", input: { tier: "T1", task_shape: "ok", lanes: [] } },
        { op: "admit", input: { tier: "T1", task_shape: "ok", lanes: null } },
        { op: "admit", input: { tier: "T1", task_shape: "again" } },
      ],
    },
  ];
}

// ---------------------------------------------------------------------------
// 重放与录制
// ---------------------------------------------------------------------------

/** 两步之后仍然成立的状态视图；`state` / `snapshot` 是 Node 的原始形状。 */
function view(workflow) {
  return {
    needsAdmission: workflow.needsAdmission,
    active: workflow.active,
    stalled: workflow.stalled,
    shouldContinue: workflow.shouldContinue,
    rootAgentTools: workflow.rootAgentTools ? [...workflow.rootAgentTools] : null,
    rootAgentPrompt: workflow.rootAgentPrompt,
    frontier: workflow.frontier(),
    state: workflow.state,
    snapshot: workflow.snapshot(),
  };
}

function runStep(workflow, step) {
  switch (step.op) {
    case "admit":
      return workflow.admit(step.input);
    case "gate":
      return workflow.applyChildGate(step.input);
    case "root-mutation":
      return workflow.noteRootMutation(step.input.path);
    case "set-harness":
      return workflow.setHarness(step.input.document);
    case "reset":
      workflow.reset();
      return undefined;
    case "role-override":
      return workflow.roleOverride(step.input.name);
    default:
      throw new Error(`unknown op "${step.op}"`);
  }
}

function buildRuntime(modules, definition) {
  const options = {};
  if (definition.maxRepairs !== undefined) options.maxRepairs = definition.maxRepairs;
  if (definition.harness.kind === "builtin") {
    options.harness = modules.document.builtinHarnessSeed(definition.harness.profile);
  } else if (definition.harness.kind === "document") {
    options.harness = definition.harness.document;
  } else if (definition.harness.kind !== "default") {
    throw new Error(`unknown harness kind "${definition.harness.kind}"`);
  }
  return new modules.runtime.WorkflowRuntime(options);
}

/** 返回可读副本 + 权威字节；两者必须对应同一串 JSON。 */
function capture(value) {
  const json = JSON.stringify(value === undefined ? null : value);
  return { value: JSON.parse(json), json };
}

function recordCase(modules, definition) {
  const workflow = buildRuntime(modules, definition);
  const steps = definition.steps.map((step) => {
    const result = capture(runStep(workflow, step));
    const state = capture(view(workflow));
    return {
      op: step.op,
      input: step.input ?? null,
      expect: result.value,
      expectJson: result.json,
      view: state.value,
      viewJson: state.json,
    };
  });
  return {
    name: definition.name,
    harness: definition.harness,
    maxRepairs: definition.maxRepairs ?? null,
    steps,
  };
}

async function loadModules() {
  const runtime = await import(pathToFileURL(runtimePath).href);
  const document = await import(pathToFileURL(documentPath).href);
  for (const name of [
    "WorkflowRuntime",
    "GOVERNANCE_GATED_TOOLS",
    "MAIN_LANE_ID",
    "DEFAULT_MAX_REPAIRS",
  ]) {
    if (runtime[name] === undefined) {
      throw new Error(`dist/agent/workflow-runtime.js does not export ${name}`);
    }
  }
  if (typeof document.builtinHarnessSeed !== "function") {
    throw new Error("dist/agent/harness-document.js does not export builtinHarnessSeed");
  }
  return { runtime, document };
}

function validateCases(table) {
  if (table.length !== EXPECTED_CASE_COUNT) {
    throw new Error(`expected ${EXPECTED_CASE_COUNT} cases, got ${table.length}`);
  }
  const names = new Set();
  for (const definition of table) {
    if (!/^[a-z0-9][a-z0-9-]*$/.test(definition.name)) {
      throw new Error(`case name must be file-name safe: "${definition.name}"`);
    }
    if (names.has(definition.name)) {
      throw new Error(`duplicate case name "${definition.name}"`);
    }
    names.add(definition.name);
    if (!Array.isArray(definition.steps) || definition.steps.length === 0) {
      throw new Error(`case "${definition.name}" has no steps`);
    }
  }
}

const pretty = (value) => `${JSON.stringify(value, null, 2)}\n`;

function constants(modules) {
  return {
    mainLaneId: modules.runtime.MAIN_LANE_ID,
    defaultMaxRepairs: modules.runtime.DEFAULT_MAX_REPAIRS,
    gatedTools: [...modules.runtime.GOVERNANCE_GATED_TOOLS],
  };
}

async function writeCommand() {
  const modules = await loadModules();
  const table = cases();
  validateCases(table);
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(casesPath, pretty(table));
  await writeFile(constantsPath, pretty(constants(modules)));
  console.log(`wrote ${table.length} cases → ${path.relative(repoRoot, casesPath)}`);
}

async function recordCommand() {
  const modules = await loadModules();
  const table = cases();
  validateCases(table);
  await mkdir(nodeDir, { recursive: true });
  await writeFile(casesPath, pretty(table));
  await writeFile(constantsPath, pretty(constants(modules)));
  const expected = new Set(table.map((definition) => `${definition.name}.json`));
  for (const entry of await readdir(nodeDir)) {
    if (entry.endsWith(".json") && !expected.has(entry)) {
      await rm(path.join(nodeDir, entry));
    }
  }
  for (const definition of table) {
    const recording = recordCase(modules, definition);
    await writeFile(path.join(nodeDir, `${definition.name}.json`), pretty(recording));
  }
  console.log(`recorded ${table.length} cases → ${path.relative(repoRoot, nodeDir)}`);
}

async function checkCommand() {
  const modules = await loadModules();
  const table = cases();
  validateCases(table);
  const problems = [];
  const expectText = async (file, text) => {
    let actual = null;
    try {
      actual = await readFile(file, "utf8");
    } catch {
      problems.push(`${path.relative(repoRoot, file)} is missing`);
      return;
    }
    if (actual !== text) problems.push(`${path.relative(repoRoot, file)} is out of date`);
  };
  await expectText(casesPath, pretty(table));
  await expectText(constantsPath, pretty(constants(modules)));
  const expected = new Set(table.map((definition) => `${definition.name}.json`));
  for (const entry of await readdir(nodeDir)) {
    if (entry.endsWith(".json") && !expected.has(entry)) {
      problems.push(`${path.relative(repoRoot, nodeDir)}/${entry} is stale`);
    }
  }
  for (const definition of table) {
    const file = path.join(nodeDir, `${definition.name}.json`);
    await expectText(file, pretty(recordCase(modules, definition)));
  }
  if (problems.length > 0) {
    for (const problem of problems) console.error(`- ${problem}`);
    process.exitCode = 1;
    return;
  }
  console.log(`checked ${table.length} cases — fixtures match Node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeCommand();
} else if (command === "record") {
  await recordCommand();
} else if (command === "check") {
  await checkCommand();
} else {
  console.error("usage: node scripts/rust-workflow-contract.mjs <write|record|check>");
  process.exitCode = 2;
}
