#!/usr/bin/env node
/**
 * 回合循环 ↔ 工作流治理接线的契约（`meowcode-rs/fixtures/governance/workflow/`）。
 *
 *   node scripts/rust-governance-workflow-contract.mjs record   起真实 `AgentRuntime`，
 *                                                              桩掉 `fetch` 回放 SSE 分块，跑完整个回合
 *   node scripts/rust-governance-workflow-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 这一层钉的是「治理真的接进了回合循环」：
 * - `beforeToolCall`：admit 之前 `GOVERNANCE_GATED_TOOLS` 里的变更工具被拦，模型看到
 *   `Tool call not executed: governance gate — …`；门禁拦截不写 `tool_call_started` 日志；
 * - `admit`：虚拟工具直接驱动 `WorkflowRuntime`，准入条目 / `workflow_admitted` /
 *   `workflow_roadmap` 事件；
 * - `afterToolCall`：根侧写文件的观测证据让 T1 的 G4 过关（closer = root）；
 * - `applyChildGate`：reviewer / verifier 子 Agent 完成后按架构图推进 G5 / G6，
 *   门禁条目、`workflow_gate`、`workflow_roadmap`、`child_result` 全链路；
 * - `prepareNextTurn`：run 活跃时下一轮请求尾部注入 `[workflow]\n<frontier>`（ephemeral，
 *   不落会话文件）；run 完成后不再注入。
 *
 * 子 Agent 是真实 runtime（不桩 createSubagentRuntime）：子会话落盘、子回合事件、
 * run_command 观测都按真实路径产出。确定性：`crypto.randomUUID` 换成计数器、
 * `globalThis.Date` 换成脚本化时钟（与 `scripts/rust-governance-turn-contract.mjs` 同一套）。
 */
import crypto from "node:crypto";
import { AsyncLocalStorage } from "node:async_hooks";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "governance", "workflow");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
/** 真实墙钟：脚本化时钟只在 `new Date()` 时前进，轮询超时不能靠它。 */
const REAL_DATE = Date;

const TRACE_ID = "trace-governance-workflow";
const BASE_MS = REAL_DATE.parse("2026-01-01T00:00:00.000Z");

/** `data: {…}\n\n` 序列拼接；最后一帧 `[DONE]`。 */
function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function textRound(chunks) {
  return chunks.map((chunk) => ({ choices: [{ delta: { role: "assistant", content: chunk } }] }));
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

function toolCallFrame(id, name, args) {
  return {
    choices: [
      {
        delta: {
          tool_calls: [{ index: 0, id, type: "function", function: { name, arguments: args } }],
        },
      },
    ],
  };
}

const USAGE = (prompt, completion, cached) => ({
  prompt_tokens: prompt,
  completion_tokens: completion,
  total_tokens: prompt + completion,
  ...(cached !== undefined ? { prompt_tokens_details: { cached_tokens: cached } } : {}),
});

/** 评审批次：checked 是评审证据，findings 为空 → G5 过。 */
const REVIEW_REPORT = [
  "Reviewed the widget.",
  "",
  "```json",
  JSON.stringify({
    status: "completed",
    summary: "The widget matches a.txt; no issues found.",
    checked: ["a.txt:1"],
    findings: [],
  }),
  "```",
].join("\n");

/** 终审批次：第二道门禁仍由独立 reviewer 关账（宿主只认 completed + checked + 无 critical）。 */
const SIGN_OFF_REPORT = [
  "Signed off.",
  "",
  "```json",
  JSON.stringify({
    status: "completed",
    summary: "Second independent review of a.txt found no issues.",
    checked: ["a.txt:1"],
    findings: [],
  }),
  "```",
].join("\n");

/** 自定义架构图：T1 走「独立评审 → 终审」两道门禁（不写文件，只靠子 Agent 证据关门）。 */
const HARNESS = {
  version: 1,
  nodes: [
    { id: "main", type: "agent", data: { id: "main", name: "Main" } },
    { id: "T1", type: "tier", data: { id: "T1", name: "单车道", description: "一个聚焦任务" } },
    { id: "G5", type: "gate", data: { id: "G5", name: "独立评审" } },
    { id: "G7", type: "gate", data: { id: "G7", name: "终审", onFail: "loop-to:G5" } },
    { id: "reviewer", type: "role", data: { id: "reviewer", name: "评审", role: "reviewer" } },
    { id: "signoff", type: "role", data: { id: "signoff", name: "终审", role: "reviewer" } },
  ],
  edges: [
    { id: "main-T1", source: "main", target: "T1", type: "agent-tier" },
    { id: "T1-G5", source: "T1", target: "G5", type: "tier-gate", order: 1 },
    { id: "T1-G7", source: "T1", target: "G7", type: "tier-gate", order: 2 },
    { id: "G5-reviewer", source: "G5", target: "reviewer", type: "gate-role" },
    { id: "G7-signoff", source: "G7", target: "signoff", type: "gate-role" },
  ],
  metadata: { description: "契约用例架构图：T1 = 独立评审 → 终审" },
};

const cases = [
  {
    name: "gated-turn",
    title: "Governance turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["task", "admit"],
    governance: "always",
    prompt: "audit the widget",
    approvalMode: "auto",
    contextWindow: 128000,
    maxTokens: 1024,
    harness: HARNESS,
    workspaceFiles: { "a.txt": "hello\n" },
    // 一次门禁拦截（admit 前的 task 派发）→ 准入 → reviewer（G5）→ verifier（G6）→ run 完成
    expectBlockedTool: "task",
    rounds: [
      [
        ...textRound(["Let me dispatch a reviewer."]),
        toolCallFrame(
          "call_blocked",
          "task",
          JSON.stringify({
            description: "Review the widget",
            prompt: "Review the widget.",
            agent_type: "reviewer",
          }),
        ),
        finalFrame("tool_calls", USAGE(1200, 12)),
      ],
      [
        ...textRound(["Admitting the task."]),
        toolCallFrame(
          "call_admit",
          "admit",
          JSON.stringify({ tier: "T1", task_shape: "audit the widget" }),
        ),
        finalFrame("tool_calls", USAGE(1400, 14)),
      ],
      [
        ...textRound(["Dispatching the reviewer."]),
        toolCallFrame(
          "call_review",
          "task",
          JSON.stringify({
            description: "Review the widget",
            prompt: "Review the widget.",
            agent_type: "reviewer",
          }),
        ),
        finalFrame("tool_calls", USAGE(1600, 18)),
      ],
      // reviewer 子 Agent：一轮收尾报告（无工具）
      [...textRound([REVIEW_REPORT]), finalFrame("stop", USAGE(900, 60))],
      [
        ...textRound(["Dispatching the sign-off reviewer."]),
        toolCallFrame(
          "call_signoff",
          "task",
          JSON.stringify({
            description: "Sign off the widget",
            prompt: "Sign off the widget.",
            agent_type: "reviewer",
          }),
        ),
        finalFrame("tool_calls", USAGE(1800, 18)),
      ],
      [...textRound([SIGN_OFF_REPORT]), finalFrame("stop", USAGE(950, 60))],
      [...textRound(["Done."]), finalFrame("stop", USAGE(2400, 5))],
    ],
  },
];

function providerFor(testCase) {
  return {
    id: "p",
    name: "P",
    protocol: "openai-chat-completions",
    baseUrl: "http://localhost/v1",
    apiKey: "contract-key",
    model: "m",
    contextWindow: testCase.contextWindow,
    maxTokens: testCase.maxTokens,
  };
}

// ───────────────────────────── record-one ─────────────────────────────

/** 真实 runtime 起一次回合并把可观测副作用落盘（子进程里跑，见 `record`）。 */
async function recordOne(name) {
  const testCase = cases.find((entry) => entry.name === name);
  if (!testCase) throw new Error(`未知用例：${name}`);

  // 子 Agent 的 runtime 从 env 读回滚快照默认值（父 runtime 显式关掉了）：
  // 统一关掉，否则子会话的 checkpoint 会多一个 snapshot 元数据块。
  process.env.MEOWCODE_REWIND = "0";

  // ---- 确定性 id / 时钟（必须在 import runtime 之前打好补丁）----
  const uuidLog = [];
  let uuidCounter = 0;
  crypto.randomUUID = () => {
    const value = `${String(uuidCounter++).padStart(8, "0")}-0000-4000-8000-000000000000`;
    uuidLog.push(value);
    return value;
  };
  syncBuiltinESMExports();

  const dateLog = [];
  const nowMsLog = [];
  let clockIndex = 0;
  class ScriptedDate extends REAL_DATE {
    constructor(...args) {
      if (args.length === 0) {
        const ms = BASE_MS + clockIndex++ * 1000;
        dateLog.push(new REAL_DATE(ms).toISOString());
        super(ms);
      } else {
        super(...args);
      }
    }

    static now() {
      const value = BASE_MS + clockIndex * 1000;
      nowMsLog.push(value);
      return value;
    }
  }
  globalThis.Date = ScriptedDate;

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-governance-workflow-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  for (const [file, content] of Object.entries(testCase.workspaceFiles ?? {})) {
    await mkdir(path.dirname(path.join(workspace, file)), { recursive: true });
    await writeFile(path.join(workspace, file), content);
  }
  if (testCase.harness) {
    // 旧版单图路径：`loadHarnessDocument("standard")` 的第二候选，runPrompt 开头装载
    await mkdir(path.join(workspace, ".meowcode"), { recursive: true });
    await writeFile(
      path.join(workspace, ".meowcode", "harness.json"),
      JSON.stringify(testCase.harness, null, 2) + "\n",
    );
  }

  // ---- fetch 桩：按用例回放每一轮的分块，并记录请求属于哪个会话（ALS）----
  const owner = new AsyncLocalStorage();
  const requests = [];
  let roundIndex = 0;
  globalThis.fetch = async (url, init) => {
    requests.push({
      url: String(url),
      body: init?.body ? String(init.body) : "",
      agentId: owner.getStore()?.agentId ?? null,
    });
    const frames = testCase.rounds[Math.min(roundIndex, testCase.rounds.length - 1)];
    roundIndex += 1;
    return new Response(sse(frames), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  };

  const { AgentRuntime } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "runtime.js")).href
  );

  // 真实子 Agent：只包一层 ALS，让桩 fetch 知道请求来自哪个子会话。
  const originalCreate = AgentRuntime.prototype.createSubagentRuntime;
  AgentRuntime.prototype.createSubagentRuntime = function (...args) {
    const child = originalCreate.apply(this, args);
    const agentId = args[0]?.agentId;
    const originalPrompt = child.prompt.bind(child);
    child.prompt = (...promptArgs) => owner.run({ agentId }, () => originalPrompt(...promptArgs));
    return child;
  };

  const runtime = new AgentRuntime({
    providers: [providerFor(testCase)],
    sessionsDir,
    homeDir: root,
    workspace,
    systemPrompt: testCase.systemPrompt,
    systemSegments: [],
    injectInstructions: false,
    memory: false,
    distill: false,
    learning: false,
    snapshots: { enabled: false },
    enableTaskTool: true,
    governance: testCase.governance,
    allowedTools: testCase.tools,
  });

  await runtime.newSession(
    workspace,
    testCase.approvalMode ? { approvalMode: testCase.approvalMode } : undefined,
  );
  // 先落标题：跳过首条消息触发的后台标题请求（它会额外消耗一次模型调用与一条事件）
  await runtime.current.appendTitle(testCase.title);
  await runtime.current.flush();

  const events = [];
  runtime.onEvent((event) => events.push(event));

  await runtime.prompt(testCase.prompt);
  // 回合收尾后的落盘（metrics/turn_end/flush）在 finally 里，prompt() 返回即已完成
  await new Promise((resolve) => setTimeout(resolve, 50));

  const requestBodies = requests.map((request) => ({
    url: request.url,
    agentId: request.agentId,
    body: JSON.parse(request.body),
  }));
  if (requests.length !== testCase.rounds.length) {
    if (process.env.DEBUG_GOVERNANCE) {
      for (const [index, request] of requests.entries()) {
        const body = JSON.parse(request.body);
        const last = body.messages[body.messages.length - 1];
        process.stdout.write(
          `  req ${index}: agent=${request.agentId ?? "root"} msgs=${body.messages.length} tools=${(body.tools ?? []).map((t) => t.function.name).join(",")} prev=${JSON.stringify(body.messages[body.messages.length - 2] ?? null).slice(0, 300)} last=${JSON.stringify(last).slice(0, 160)}
`,
        );
      }
    }
    throw new Error(`${name}: 请求次数 ${requests.length} 与回放轮次 ${testCase.rounds.length} 不一致`);
  }
  // 录制即断言：门禁没拦住 / frontier 没注入的 fixture 不许悄悄退化
  const blocked = requestBodies.find((request) =>
    JSON.stringify(request.body.messages).includes("governance gate"),
  );
  if (!blocked) throw new Error(`${name}: 请求里没有出现门禁拦截的 tool 结果`);
  const frontierRequests = requestBodies.filter((request) => {
    const messages = request.body.messages;
    const last = messages[messages.length - 1];
    return last?.role === "user" && String(last.content).startsWith("[workflow]");
  });
  if (frontierRequests.length !== 2) {
    throw new Error(`${name}: 注入 frontier 的轮次有 ${frontierRequests.length} 次（期望 2：准入后、G5 后）`);
  }
  const finalRequest = requestBodies[requestBodies.length - 1];
  const finalLast = finalRequest.body.messages[finalRequest.body.messages.length - 1];
  if (finalLast?.role === "user" && String(finalLast.content).startsWith("[workflow]")) {
    throw new Error(`${name}: run 已完成，最后一轮不应再追加 frontier`);
  }

  const sessionFile = runtime.current.filePath;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  const sessionText = substitute(await readFile(sessionFile, "utf8"));

  const subagentSessions = [];
  for (const file of await listFiles(sessionsDir)) {
    if (!file.startsWith("subagents/") || !file.endsWith(".jsonl")) continue;
    const content = substitute(await readFile(path.join(sessionsDir, file), "utf8"));
    const header = JSON.parse(content.split("\n")[0]);
    subagentSessions.push({ id: header.id, agentType: header.agentType, file, content });
  }

  const workspaceAfter = {};
  for (const file of await listFiles(workspace)) {
    if (file.startsWith(".meowcode/")) continue;
    workspaceAfter[file] = await readFile(path.join(workspace, file), "utf8");
  }

  const fixture = {
    name: testCase.name,
    traceId: TRACE_ID,
    events: events.map((event) => substitute(JSON.stringify(event))),
    requests: requestBodies.map((request) => ({
      url: substitute(request.url),
      agentId: request.agentId,
      body: substitute(JSON.stringify(request.body)),
    })),
    sessionFile: sessionText,
    subagentSessions,
    workspace: workspaceAfter,
    uuids: [...uuidLog],
    dates: [...dateLog],
    nowMs: [...nowMsLog],
    consumed: { uuids: uuidCounter, dates: clockIndex, nowMs: nowMsLog.length },
  };
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    path.join(nodeFixturesDir, `${testCase.name}.json`),
    JSON.stringify(fixture, null, 2) + "\n",
  );

  await runtime.close?.().catch(() => undefined);
  await rm(root, { recursive: true, force: true });
  process.exit(0);
}

async function listFiles(dir, prefix = "") {
  const found = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) found.push(...(await listFiles(path.join(dir, entry.name), relative)));
    else found.push(relative);
  }
  return found.sort();
}

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  const serializable = cases.map((testCase) => ({
    ...testCase,
    provider: providerFor(testCase),
  }));
  await writeFile(
    casesPath,
    JSON.stringify(
      { generatedBy: "scripts/rust-governance-workflow-contract.mjs", cases: serializable },
      null,
      2,
    ) + "\n",
  );
  for (const testCase of cases) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 录制失败`);
    process.stdout.write(`recorded ${testCase.name}\n`);
  }
} else if (command === "check") {
  let mismatched = 0;
  for (const testCase of cases) {
    const target = path.join(nodeFixturesDir, `${testCase.name}.json`);
    let recorded;
    try {
      recorded = await readFile(target, "utf8");
    } catch {
      throw new Error(`缺少 ${target}，先跑 record`);
    }
    const before = recorded;
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 重跑失败`);
    const after = await readFile(target, "utf8");
    if (after !== before) {
      mismatched += 1;
      process.stderr.write(`用例 ${testCase.name} 与录制不一致\n`);
    }
    await writeFile(target, before);
  }
  if (mismatched) process.exit(1);
  process.stdout.write("governance workflow contract ok\n");
} else if (command === "record-admit") {
  // admit 工具定义的逐字节契约（`tools.ts` 的 `admitToolDefinition` 纯导出，
  // 不跑回合——与治理回合 fixture 互不影响）。
  const { admitToolDefinition } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "tools.js")).href
  );
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "admit-definition.json"),
    JSON.stringify(admitToolDefinition) + "\n",
  );
  process.stdout.write("recorded admit-definition.json\n");
} else {
  process.stderr.write(
    "用法：node scripts/rust-governance-workflow-contract.mjs record|check|record-admit\n",
  );
  process.exit(2);
}
