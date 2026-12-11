#!/usr/bin/env node
/**
 * 内置角色 / 主 Agent 档位注册表的契约 fixtures（`meowcode-rs/fixtures/agents/`）。
 *
 *   node scripts/rust-agents-contract.mjs record   从 `dist/agent/agent-definition.js` 与
 *                                                  `dist/agent/agent-profiles.js` 导入全部导出，
 *                                                  把注册表 / 集合 / 提示词 / 标签 / 函数在
 *                                                  若干输入下的返回值 / `/agent-definitions`
 *                                                  载荷录成 `agents-contract.json`（`JSON.stringify`
 *                                                  原样，无结尾换行，Rust 侧逐字节基准）、
 *                                                  `agents-contract.pretty.json`（人读）与
 *                                                  `agents-contract.meta.json`（录制平台 / 规模）
 *   node scripts/rust-agents-contract.mjs check    重新跑一遍并与录制逐字节比对（改了 Node 语义时用）
 *
 * 先 `pnpm build:agent`（`dist/` 是 `tsc` 产物）。
 *
 * 录制的三条约定：
 * - **集合录成数组**：`ReadonlySet` 遍历序 = 插入序，`JSON.stringify` 会把 Set 变成 `{}`，
 *   所以这里显式展开成数组，Rust 侧按序比对；
 * - **原型链继承键也要录**：`BUILTIN_AGENTS` / `AGENT_PROFILES` 是普通对象字面量，
 *   `definitionFor("toString")` 返回的是 `Object.prototype.toString`（`??` 只在 nullish 时回落），
 *   `isAgentRole("constructor")` 为 true。这不是可以「顺手修掉」的噪声——它就是 Node 的行为；
 * - **平台变体按参数录**：`baseSystemPromptFor` / `minimalSystemPromptFor` 用显式 platform
 *   参数录制（win32 / linux / darwin / freebsd / 空串），不靠改 `process.platform`，
 *   免得把 `$SHELL` 探测结果（依赖录制机）混进 fixtures。
 *
 * 非有限数字（NaN / Infinity）无法进 JSON：它们只通过 `readSubagentLimitsFromEnv` 的
 * **env 文本**用例覆盖（`{"standard":1e400}` 经 `JSON.parse` 得到 Infinity）。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "agents");
const definitionModulePath = path.join(repoRoot, "dist", "agent", "agent-definition.js");
const profilesModulePath = path.join(repoRoot, "dist", "agent", "agent-profiles.js");
const toolsModulePath = path.join(repoRoot, "dist", "agent", "tools.js");

/** Node 侧规模：数量变化必须同步 Rust 侧，避免契约静默漏项。 */
const EXPECTED_ROLE_COUNT = 13;
const EXPECTED_PROFILE_COUNT = 3;
const EXPECTED_TOOL_COUNT = 29;

async function loadModules() {
  const definitions = await import(pathToFileURL(definitionModulePath).href);
  const profiles = await import(pathToFileURL(profilesModulePath).href);
  const tools = await import(pathToFileURL(toolsModulePath).href);
  if (!definitions.BUILTIN_AGENTS || !profiles.AGENT_PROFILES || !Array.isArray(tools.toolDefinitions)) {
    throw new Error("dist/agent does not export the expected registries");
  }
  if (Object.keys(definitions.BUILTIN_AGENTS).length !== EXPECTED_ROLE_COUNT) {
    throw new Error(`BUILTIN_AGENTS has ${Object.keys(definitions.BUILTIN_AGENTS).length} entries`);
  }
  if (Object.keys(profiles.AGENT_PROFILES).length !== EXPECTED_PROFILE_COUNT) {
    throw new Error(`AGENT_PROFILES has ${Object.keys(profiles.AGENT_PROFILES).length} entries`);
  }
  if (tools.toolDefinitions.length !== EXPECTED_TOOL_COUNT) {
    throw new Error(`toolDefinitions has ${tools.toolDefinitions.length} entries`);
  }
  return { definitions, profiles, tools };
}

/**
 * POSIX 变体的档位说明：`AGENT_PROFILES.minimal.description` 在模块加载时按 `process.platform`
 * 求值，所以用一次性覆盖 + 带 query 的重新 import 取到另一条分支。
 * 只录 `description`——同一实例里的 `MINIMAL_SYSTEM_PROMPT` 会走 `$SHELL` 探测（依赖录制机），
 * 那段由 `minimalSystemPromptFor(platform)` 的显式参数用例覆盖。
 */
async function loadPosixProfileDescription() {
  const original = process.platform;
  Object.defineProperty(process, "platform", { value: "linux", configurable: true });
  try {
    const module = await import(`${pathToFileURL(profilesModulePath).href}?platform=posix`);
    return module.AGENT_PROFILES.minimal.description;
  } finally {
    Object.defineProperty(process, "platform", { value: original, configurable: true });
  }
}

/** Set → 插入序数组；其余值原样（键序 = 对象字面量序）。 */
function serializeRecord(record) {
  const out = {};
  for (const [key, value] of Object.entries(record)) {
    out[key] = value instanceof Set ? [...value] : value;
  }
  return out;
}

/** 合成角色（覆盖注册表里不存在的 writeDenied / 空集合组合）。 */
function syntheticDefinition(overrides = {}) {
  return {
    name: "synthetic",
    description: "契约用合成角色",
    systemPrompt: "synthetic",
    ...overrides,
  };
}

/** 合成档位（覆盖空工具集合 / null 工具集合）。 */
function syntheticProfile(overrides = {}) {
  return {
    id: "standard",
    name: "契约用合成档位",
    tagline: "synthetic",
    description: "synthetic",
    prompt: "synthetic",
    roles: ["general"],
    tools: null,
    maxSubagents: 1,
    maxSubagentDepth: 1,
    ...overrides,
  };
}

/** 首个差异的字节偏移 + 两侧前后文；录制与校验共用。 */
function describeFirstDifference(expected, actual) {
  const expectedBytes = Buffer.from(expected, "utf8");
  const actualBytes = Buffer.from(actual, "utf8");
  const limit = Math.min(expectedBytes.length, actualBytes.length);
  let offset = 0;
  while (offset < limit && expectedBytes[offset] === actualBytes[offset]) offset += 1;

  // 逐字节偏移可能落在 UTF-8 多字节字符中间：向两侧退到字符边界只影响展示窗口。
  const window = (bytes) => {
    let start = Math.max(0, offset - 60);
    let end = Math.min(bytes.length, offset + 60);
    while (start > 0 && (bytes[start] & 0xc0) === 0x80) start -= 1;
    while (end < bytes.length && (bytes[end] & 0xc0) === 0x80) end += 1;
    return bytes.subarray(start, end).toString("utf8");
  };

  return [
    `first difference at byte ${offset} (expected ${expectedBytes.length} bytes, actual ${actualBytes.length} bytes)`,
    `expected …${window(expectedBytes)}…`,
    `actual   …${window(actualBytes)}…`,
  ].join("\n");
}

// ---------------------------------------------------------------------------
// 用例输入
// ---------------------------------------------------------------------------

/** `Object.prototype` 上的继承键：`in` 为真、`??` 不回落。 */
const INHERITED_KEYS = [
  "constructor",
  "__defineGetter__",
  "__defineSetter__",
  "hasOwnProperty",
  "__lookupGetter__",
  "__lookupSetter__",
  "isPrototypeOf",
  "propertyIsEnumerable",
  "toString",
  "valueOf",
  "toLocaleString",
  "__proto__",
];

/** 未知 / 脏字符串输入。 */
const UNKNOWN_NAMES = [
  "",
  " ",
  "general ",
  " general",
  "GENERAL",
  "General",
  "unknown",
  "task",
  "admit",
  "0",
  "null",
  "undefined",
  "depth_prober",
];

/** `isAgentRole` / `isAgentProfile` 的非字符串输入（Node 入参是 `unknown`）。 */
const NON_STRING_INPUTS = [
  { label: "null", value: null },
  { label: "undefined", value: undefined },
  { label: "0", value: 0 },
  { label: "1", value: 1 },
  { label: "true", value: true },
  { label: "false", value: false },
  { label: "{}", value: {} },
  { label: "[]", value: [] },
  { label: '["general"]', value: ["general"] },
  { label: '{"standard":1}', value: { standard: 1 } },
];

/** `roleDeniesTool` / `profileAllowsTool` 的工具名：写类、只读、编排通道、未知、空串。 */
const TOOL_NAMES = [
  "write_file",
  "edit_file",
  "multi_edit",
  "apply_patch",
  "delete_file",
  "move_file",
  "run_code",
  "run_command",
  "read_file",
  "list_dir",
  "task",
  "admit",
  "git",
  "unknown_tool",
  "",
  "TASK",
  "Write_File",
];

/** 平台参数：显式传参录制，不动 `process.platform`。 */
const PLATFORMS = ["win32", "linux", "darwin", "freebsd", ""];

/** `normalizeSubagentLimits` 的脏输入（只收 JSON 能表示的值；非有限数字走 env 文本用例）。 */
const LIMIT_INPUTS = [
  { label: "undefined", value: undefined },
  { label: "null", value: null },
  { label: "0", value: 0 },
  { label: "1", value: 1 },
  { label: "-1", value: -1 },
  { label: "0.5", value: 0.5 },
  { label: '""', value: "" },
  { label: '"str"', value: "str" },
  { label: '"{\\"standard\\":3}"', value: '{"standard":3}' },
  { label: "true", value: true },
  { label: "false", value: false },
  { label: "[]", value: [] },
  { label: '["standard"]', value: ["standard"] },
  { label: "[1,2]", value: [1, 2] },
  { label: "{}", value: {} },
  { label: '{"standard":3}', value: { standard: 3 } },
  { label: '{"standard":3.9}', value: { standard: 3.9 } },
  { label: '{"standard":-5}', value: { standard: -5 } },
  { label: '{"standard":0}', value: { standard: 0 } },
  { label: '{"standard":11}', value: { standard: 11 } },
  { label: '{"standard":1e21}', value: { standard: 1e21 } },
  { label: '{"standard":1e308}', value: { standard: 1e308 } },
  { label: '{"standard":1.999999}', value: { standard: 1.999999 } },
  { label: '{"standard":0.9999999999}', value: { standard: 0.9999999999 } },
  { label: '{"standard":1e-320}', value: { standard: 1e-320 } },
  { label: '{"standard":-0}', value: { standard: -0 } },
  { label: '{"standard":5.5}', value: { standard: 5.5 } },
  { label: '{"standard":"3"}', value: { standard: "3" } },
  { label: '{"standard":null}', value: { standard: null } },
  { label: '{"standard":true}', value: { standard: true } },
  { label: '{"standard":{}}', value: { standard: {} } },
  { label: '{"standard":[]}', value: { standard: [] } },
  { label: '{"minimal":5,"standard":1}', value: { minimal: 5, standard: 1 } },
  { label: '{"minimal":10,"complex":1,"standard":5}', value: { minimal: 10, complex: 1, standard: 5 } },
  { label: '{"complex":2}', value: { complex: 2 } },
  { label: '{"standard":2,"extra":99}', value: { standard: 2, extra: 99 } },
  { label: '{"STANDARD":3}', value: { STANDARD: 3 } },
  {
    label: '{"standard":12345678901234567890}',
    value: { standard: 12345678901234567890 },
  },
];

/** `readSubagentLimitsFromEnv` 的假 env（null = 未设置）。 */
const ENV_INPUTS = [
  { label: "unset", env: null },
  { label: "empty", env: "" },
  { label: "whitespace", env: "   " },
  { label: "{}", env: "{}" },
  { label: "null", env: "null" },
  { label: "[]", env: "[]" },
  { label: "[1,2]", env: "[1,2]" },
  { label: "3", env: "3" },
  { label: '"str"', env: '"str"' },
  { label: "true", env: "true" },
  { label: "false", env: "false" },
  { label: "not json", env: "not json" },
  { label: "{standard:3}", env: "{standard:3}" },
  { label: "truncated", env: '{"standard":3' },
  { label: '{"standard":3}', env: '{"standard":3}' },
  { label: '{"standard":3.9}', env: '{"standard":3.9}' },
  { label: '{"standard":-5}', env: '{"standard":-5}' },
  { label: '{"standard":0}', env: '{"standard":0}' },
  { label: '{"standard":11}', env: '{"standard":11}' },
  { label: '{"standard":1e21}', env: '{"standard":1e21}' },
  { label: '{"standard":1e308}', env: '{"standard":1e308}' },
  { label: '{"standard":1e400}', env: '{"standard":1e400}' },
  { label: '{"standard":-1e400}', env: '{"standard":-1e400}' },
  { label: '{"standard":1e400,"minimal":3}', env: '{"standard":1e400,"minimal":3}' },
  { label: '{"standard":"3"}', env: '{"standard":"3"}' },
  { label: '{"standard":null}', env: '{"standard":null}' },
  { label: '{"standard":true}', env: '{"standard":true}' },
  { label: '{"standard":{}}', env: '{"standard":{}}' },
  { label: '{"standard":[]}', env: '{"standard":[]}' },
  { label: '{"minimal":5,"standard":1}', env: '{"minimal":5,"standard":1}' },
  { label: '{"standard":99,"minimal":0}', env: '{"standard":99,"minimal":0}' },
  { label: '{"standard":2,"extra":99}', env: '{"standard":2,"extra":99}' },
  { label: '{"standard":1e-320}', env: '{"standard":1e-320}' },
  { label: '{"standard":12345678901234567890}', env: '{"standard":12345678901234567890}' },
  { label: '{"standard":123456789012345678901234567890}', env: '{"standard":123456789012345678901234567890}' },
  { label: 'padded {"standard":4}', env: '  {"standard":4}\n' },
];

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------

function describeLookup(result, registry, input, keyName) {
  if (typeof result === "function") {
    return { kind: "inherited", typeof: "function", name: result.name };
  }
  if (result === Object.prototype) {
    return { kind: "inherited", typeof: "object", name: null };
  }
  if (registry[input] === result) {
    return { kind: "own", matched: true, [keyName]: input };
  }
  return { kind: "own", matched: false, [keyName]: result[keyName] };
}

async function buildPayload() {
  const { definitions: d, profiles: p, tools: t } = await loadModules();
  const roleNames = d.AGENT_ROLE_NAMES;

  // ---- definitionFor：全部角色 + 未知 + 原型链继承键 ----
  const definitionForCases = [
    ...roleNames,
    ...UNKNOWN_NAMES,
    ...INHERITED_KEYS,
  ].map((input) => ({
    input,
    ...describeLookup(d.definitionFor(input), d.BUILTIN_AGENTS, input, "name"),
  }));

  // ---- isAgentRole ----
  const isAgentRoleCases = [
    ...roleNames.map((name) => ({ label: name, value: name })),
    ...UNKNOWN_NAMES.map((name) => ({ label: JSON.stringify(name), value: name })),
    ...INHERITED_KEYS.map((name) => ({ label: name, value: name })),
    ...NON_STRING_INPUTS,
  ].map((entry) => ({ label: entry.label, input: entry.value ?? null, result: d.isAgentRole(entry.value) }));

  // ---- roleDeniesTool：全部角色 × 全部工具 + 合成定义 ----
  const roleDeniesToolCases = [];
  for (const name of roleNames) {
    const definition = d.BUILTIN_AGENTS[name];
    for (const tool of TOOL_NAMES) {
      roleDeniesToolCases.push({
        label: `${name} × ${JSON.stringify(tool)}`,
        role: name,
        tool,
        result: d.roleDeniesTool(definition, tool),
      });
    }
  }
  const syntheticDefinitions = [
    { label: "writeDenied:true", definition: syntheticDefinition({ writeDenied: true }) },
    { label: "writeDenied:false", definition: syntheticDefinition({ writeDenied: false }) },
    { label: "writeDenied 缺省", definition: syntheticDefinition() },
    {
      label: "writeDenied:true + 空工具集合",
      definition: syntheticDefinition({ writeDenied: true, tools: new Set() }),
    },
    {
      label: "writeDenied:true + 只读工具集合",
      definition: syntheticDefinition({ writeDenied: true, tools: new Set(["read_file", "run_code"]) }),
    },
    {
      label: "writeDenied:true + 含写类工具的集合",
      definition: syntheticDefinition({ writeDenied: true, tools: new Set(["write_file", "read_file"]) }),
    },
  ];
  for (const entry of syntheticDefinitions) {
    for (const tool of TOOL_NAMES) {
      roleDeniesToolCases.push({
        label: `${entry.label} × ${JSON.stringify(tool)}`,
        definition: serializeRecord(entry.definition),
        tool,
        result: d.roleDeniesTool(entry.definition, tool),
      });
    }
  }

  // ---- profileAllowsTool：全部档位 × 全部工具 + 合成档位 ----
  const profileAllowsToolCases = [];
  for (const id of p.AGENT_PROFILE_IDS) {
    const profile = p.AGENT_PROFILES[id];
    for (const tool of TOOL_NAMES) {
      profileAllowsToolCases.push({
        label: `${id} × ${JSON.stringify(tool)}`,
        profileId: id,
        tool,
        result: p.profileAllowsTool(profile, tool),
      });
    }
  }
  const syntheticProfiles = [
    { label: "tools:null", profile: syntheticProfile({ tools: null }) },
    { label: "tools:空集合", profile: syntheticProfile({ tools: new Set() }) },
    {
      label: "tools:{read_file}",
      profile: syntheticProfile({ tools: new Set(["read_file"]) }),
    },
    {
      label: "tools:{read_file,run_command}",
      profile: syntheticProfile({ tools: new Set(["read_file", "run_command"]) }),
    },
  ];
  for (const entry of syntheticProfiles) {
    for (const tool of TOOL_NAMES) {
      profileAllowsToolCases.push({
        label: `${entry.label} × ${JSON.stringify(tool)}`,
        profile: serializeRecord(entry.profile),
        tool,
        result: p.profileAllowsTool(entry.profile, tool),
      });
    }
  }

  // ---- isAgentProfile / normalizeAgentProfile ----
  const profileValueInputs = [
    ...p.AGENT_PROFILE_IDS.map((id) => ({ label: id, value: id })),
    ...UNKNOWN_NAMES.map((name) => ({ label: JSON.stringify(name), value: name })),
    ...INHERITED_KEYS.map((name) => ({ label: name, value: name })),
    ...NON_STRING_INPUTS,
  ];
  const isAgentProfileCases = profileValueInputs.map((entry) => ({
    label: entry.label,
    input: entry.value ?? null,
    result: p.isAgentProfile(entry.value),
  }));
  const normalizeAgentProfileCases = profileValueInputs.map((entry) => ({
    label: entry.label,
    input: entry.value ?? null,
    result: p.normalizeAgentProfile(entry.value),
  }));

  // ---- agentProfileFor：全部档位 + 未知 + 原型链继承键 ----
  const agentProfileForCases = [
    ...p.AGENT_PROFILE_IDS,
    ...UNKNOWN_NAMES,
    ...INHERITED_KEYS,
  ].map((input) => ({
    input,
    ...describeLookup(p.agentProfileFor(input), p.AGENT_PROFILES, input, "id"),
  }));

  // ---- normalizeSubagentLimits ----
  const normalizeSubagentLimitsCases = LIMIT_INPUTS.map((entry) => ({
    label: entry.label,
    input: entry.value ?? null,
    output: p.normalizeSubagentLimits(entry.value),
  }));

  // ---- readSubagentLimitsFromEnv（假 env 注入，逐条改写 process.env） ----
  const savedEnv = process.env.MEOWCODE_AGENT_LIMITS;
  const envCases = [];
  for (const entry of ENV_INPUTS) {
    if (entry.env === null) delete process.env.MEOWCODE_AGENT_LIMITS;
    else process.env.MEOWCODE_AGENT_LIMITS = entry.env;
    envCases.push({
      label: entry.label,
      env: entry.env,
      output: p.readSubagentLimitsFromEnv(),
    });
  }
  if (savedEnv === undefined) delete process.env.MEOWCODE_AGENT_LIMITS;
  else process.env.MEOWCODE_AGENT_LIMITS = savedEnv;

  // ---- /agent-definitions 载荷（逐行照抄 server.ts 的路由体） ----
  const routeDefinitions = roleNames.map((name) => {
    const definition = d.BUILTIN_AGENTS[name];
    return {
      name,
      description: definition.description,
      tools: definition.tools ? [...definition.tools].sort() : null,
      readOnly: definition.readOnly === true,
      expectedGates: definition.expectedGates ?? [],
      injectInstructions: definition.injectInstructions !== false,
      systemPrompt: definition.systemPrompt,
    };
  });
  const routeProfiles = p.AGENT_PROFILE_IDS.map((id) => {
    const profile = p.AGENT_PROFILES[id];
    return {
      id,
      name: profile.name,
      tagline: profile.tagline,
      description: profile.description,
      roles: [...profile.roles],
      tools: profile.tools ? [...profile.tools].sort() : null,
      maxSubagents: profile.maxSubagents,
      prompt: profile.prompt,
    };
  });

  const payload = {
    builtinAgents: Object.fromEntries(
      roleNames.map((name) => [name, serializeRecord(d.BUILTIN_AGENTS[name])]),
    ),
    exploreTools: [...d.EXPLORE_TOOLS],
    verifierTools: [...d.VERIFIER_TOOLS],
    writeTools: [...d.WRITE_TOOLS],
    roleNames: [...roleNames],
    defaultAgentTypes: [...d.DEFAULT_AGENT_TYPES],
    roleLabels: { ...d.AGENT_ROLE_LABELS },
    roleHints: { ...d.AGENT_ROLE_HINTS },
    definitionFor: definitionForCases,
    isAgentRole: isAgentRoleCases,
    roleDeniesTool: roleDeniesToolCases,
    agentProfiles: Object.fromEntries(
      p.AGENT_PROFILE_IDS.map((id) => [id, serializeRecord(p.AGENT_PROFILES[id])]),
    ),
    agentProfilesPosix: {
      minimalDescription: await loadPosixProfileDescription(),
    },
    agentProfileIds: [...p.AGENT_PROFILE_IDS],
    profileAlwaysAllowedTools: [...p.PROFILE_ALWAYS_ALLOWED_TOOLS],
    maxSubagentsPerTurn: p.MAX_SUBAGENTS_PER_TURN,
    maxBackgroundSubagents: p.MAX_BACKGROUND_SUBAGENTS,
    baseSystemPrompt: p.BASE_SYSTEM_PROMPT,
    minimalSystemPrompt: p.MINIMAL_SYSTEM_PROMPT,
    complexSystemPrompt: p.COMPLEX_SYSTEM_PROMPT,
    baseSystemPromptFor: Object.fromEntries(
      PLATFORMS.map((platform) => [platform, p.baseSystemPromptFor(platform)]),
    ),
    minimalSystemPromptFor: Object.fromEntries(
      PLATFORMS.map((platform) => [platform, p.minimalSystemPromptFor(platform)]),
    ),
    isAgentProfile: isAgentProfileCases,
    normalizeAgentProfile: normalizeAgentProfileCases,
    agentProfileFor: agentProfileForCases,
    profileAllowsTool: profileAllowsToolCases,
    normalizeSubagentLimits: normalizeSubagentLimitsCases,
    readSubagentLimitsFromEnv: envCases,
    agentDefinitionsRoute: {
      definitions: routeDefinitions,
      profiles: routeProfiles,
      tools: t.toolDefinitions.map((definition) => definition.function.name),
    },
  };

  return {
    payload,
    meta: {
      platform: process.platform,
      roleCount: roleNames.length,
      profileCount: p.AGENT_PROFILE_IDS.length,
      toolCount: t.toolDefinitions.length,
      caseCounts: {
        definitionFor: definitionForCases.length,
        isAgentRole: isAgentRoleCases.length,
        roleDeniesTool: roleDeniesToolCases.length,
        isAgentProfile: isAgentProfileCases.length,
        normalizeAgentProfile: normalizeAgentProfileCases.length,
        agentProfileFor: agentProfileForCases.length,
        profileAllowsTool: profileAllowsToolCases.length,
        normalizeSubagentLimits: normalizeSubagentLimitsCases.length,
        readSubagentLimitsFromEnv: envCases.length,
      },
    },
  };
}

async function record() {
  const { payload, meta } = await buildPayload();
  const raw = JSON.stringify(payload);
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(path.join(fixturesDir, "agents-contract.json"), raw, "utf8");
  await writeFile(
    path.join(fixturesDir, "agents-contract.pretty.json"),
    `${JSON.stringify(payload, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    path.join(fixturesDir, "agents-contract.meta.json"),
    `${JSON.stringify(meta, null, 2)}\n`,
    "utf8",
  );
  const cases = Object.values(meta.caseCounts).reduce((sum, count) => sum + count, 0);
  console.log(
    `recorded ${meta.roleCount} roles / ${meta.profileCount} profiles / ${cases} function cases ` +
      `(${raw.length} bytes) to ${path.relative(repoRoot, fixturesDir).split(path.sep).join("/")}`,
  );
}

async function check() {
  const { payload } = await buildPayload();
  const actual = JSON.stringify(payload);
  const fixturePath = path.join(fixturesDir, "agents-contract.json");
  let expected;
  try {
    expected = await readFile(fixturePath, "utf8");
  } catch {
    throw new Error(`${fixturePath} is missing: run \`node scripts/rust-agents-contract.mjs record\``);
  }
  if (expected !== actual) {
    throw new Error(`agents-contract.json drifted from dist:\n${describeFirstDifference(expected, actual)}`);
  }
  console.log(`agent registries match the fixture byte for byte (${actual.length} bytes)`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-agents-contract.mjs <record|check>");
  process.exitCode = 1;
}
