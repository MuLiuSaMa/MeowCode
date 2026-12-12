// 动态工具注册表：插件 / MCP 注册的自定义工具。
//
// 从 `agent/tools.ts` 抽出，插件宿主（jiti 加载、工具注册、执行）只依赖本模块与
// `tool-contract.ts`，不再反向依赖 `agent/tools.ts` 的整棵执行器树。
// `agent/tools.ts` 仍保留同名导出作为过渡期的统一入口（runtime / 测试从这里取）。
import { estimateToolDefinitionsTokens } from "../plugin-host/support/context.js";
import {
  BUILTIN_TOOL_CONTRACTS,
  builtinToolContract,
  isParallelSafeContract,
  type ToolContract,
} from "../plugin-host/support/tool-contract.js";
import type { ToolDefinition, ToolResult } from "../plugin-host/support/types.js";

/** 插件 / MCP 动态工具拿到的运行选项（内置 runner 已迁 Rust，这里只保留插件用到的字段）。 */
export type ToolRunOptions = {
  signal?: AbortSignal;
  allowOutsideWorkspace?: boolean;
  extraReadRoots?: readonly string[];
  vision?: boolean;
};

export type DynamicTool = {
  definition: ToolDefinition;
  /** true 则每次调用先走审批流（runtime 的 requiresApproval 判定会追加本项） */
  requiresApproval?: boolean;
  /** 并发/只读/超时契约；缺省按「串行、有副作用」保守处理 */
  contract?: ToolContract;
  execute: (input: unknown, workspace: string, options: ToolRunOptions) => Promise<ToolResult>;
};

const dynamicTools = new Map<string, DynamicTool>();
/**
 * 已注销动态工具名（MCP 断线 / 卸载）。会话快照仍保留其 schema，
 * 模型再次调用时给明确原因，而不是含糊的 "Unknown tool"。
 */
const retiredDynamicNames = new Set<string>();
const RETIRED_NAME_CAP = 256;

function rememberRetired(name: string): void {
  retiredDynamicNames.add(name);
  if (retiredDynamicNames.size > RETIRED_NAME_CAP) {
    const oldest = retiredDynamicNames.values().next().value;
    if (oldest !== undefined) retiredDynamicNames.delete(oldest);
  }
}

/** 创作入口永远可见：延迟后模型会以为没有该能力，转而去翻源码。 */
const ALWAYS_VISIBLE_DYNAMIC_TOOLS = new Set([
  "plugin_authoring_guide",
  "create_plugin",
  "create_skill",
]);
/** 单工具注册即冻结的体积上限：超出按档裁剪自身，之后集合增长不改写它。 */
const DYNAMIC_TOOL_MAX_TOKENS = 400;
/** 逐档收缩：工具描述 / 字段描述（0 = 删掉字段描述）。按顺序降档直到落进预算。 */
const DYNAMIC_DESCRIPTION_LEVELS: ReadonlyArray<{ tool: number; property: number }> = [
  { tool: 240, property: 120 },
  { tool: 120, property: 60 },
  { tool: 80, property: 30 },
  { tool: 40, property: 0 },
];

let dynamicToolsRev = 0;
let dynamicDefinitionsCache: {
  version: number;
  tools: ToolDefinition[];
} | null = null;

/** 词边界裁剪；max <= 0 表示直接丢弃。 */
function clipDescription(text: string, max: number): string {
  if (max <= 0) return "";
  const normalized = text.replace(/\s+/g, " ").trim();
  if (normalized.length <= max) return normalized;
  const head = normalized.slice(0, Math.max(0, max - 2));
  const cut = head.lastIndexOf(" ");
  return `${(cut > max * 0.6 ? head.slice(0, cut) : head).trimEnd()} …`;
}

/** 递归重写一个字段节点的描述（保留 type/enum/required 等一切结构）。 */
function rewritePropertyDescriptions(node: unknown, propertyMax: number): unknown {
  if (!node || typeof node !== "object" || Array.isArray(node)) return node;
  const source = node as Record<string, unknown>;
  const out: Record<string, unknown> = { ...source };
  if (typeof source.description === "string") {
    if (propertyMax <= 0) delete out.description;
    else out.description = clipDescription(source.description, propertyMax);
  }
  if (source.properties && typeof source.properties === "object" && !Array.isArray(source.properties)) {
    const nested: Record<string, unknown> = {};
    for (const [name, child] of Object.entries(source.properties as Record<string, unknown>)) {
      nested[name] = rewritePropertyDescriptions(child, propertyMax);
    }
    out.properties = nested;
  }
  if (source.items && typeof source.items === "object") {
    out.items = rewritePropertyDescriptions(source.items, propertyMax);
  }
  return out;
}

function rewriteDefinitionDescriptions(
  definition: ToolDefinition,
  toolMax: number,
  propertyMax: number,
): ToolDefinition {
  const parameters = definition.function.parameters as Record<string, unknown> | undefined;
  const properties = parameters?.properties;
  const nextProperties: Record<string, unknown> = {};
  if (properties && typeof properties === "object" && !Array.isArray(properties)) {
    for (const [name, value] of Object.entries(properties as Record<string, unknown>)) {
      nextProperties[name] = rewritePropertyDescriptions(value, propertyMax);
    }
  }
  return {
    ...definition,
    function: {
      ...definition.function,
      description: clipDescription(definition.function.description, toolMax),
      parameters: {
        type: "object",
        properties: properties ? nextProperties : definition.function.parameters.properties,
        ...(definition.function.parameters.required
          ? { required: definition.function.parameters.required }
          : {}),
        ...(definition.function.parameters.additionalProperties !== undefined
          ? { additionalProperties: definition.function.parameters.additionalProperties }
          : {}),
      },
    },
  };
}

/**
 * 注册即冻结：只按该工具自身体积裁剪（原始定义 ≤ 上限则逐字保留），
 * 集合后续增长不会再改写它的定义字节 —— 已发送的描述换字节 = 缓存前缀整段失效。
 */
function fitDynamicDefinition(definition: ToolDefinition, capTokens: number): ToolDefinition {
  let current = definition;
  for (const { tool, property } of DYNAMIC_DESCRIPTION_LEVELS) {
    if (estimateToolDefinitionsTokens([current]) <= capTokens) return current;
    current = rewriteDefinitionDescriptions(current, tool, property);
  }
  return current;
}

// 内置契约表的键就是静态工具名集合（`task` / `update_plan` / `admit` 也在表里）；
// `browser_` 前缀另行拦截。与原来从 `toolDefinitions` 数组取名字等价。
const RESERVED_DYNAMIC_TOOL_NAMES = new Set<string>([
  ...Object.keys(BUILTIN_TOOL_CONTRACTS),
  "task",
  "update_plan",
  "admit",
]);

function isReservedDynamicToolName(name: string): boolean {
  return RESERVED_DYNAMIC_TOOL_NAMES.has(name) || name.startsWith("browser_");
}

/** 注册动态工具；重名或保留名返回 false。保留名 = 内置工具名 + browser_ 前缀 + task/update_plan。 */
export function registerDynamicTool(name: string, tool: DynamicTool): { ok: boolean; error?: string } {
  if (isReservedDynamicToolName(name)) {
    return { ok: false, error: `"${name}" is a reserved tool name` };
  }
  if (dynamicTools.has(name)) {
    return { ok: false, error: `tool "${name}" is already registered` };
  }
  dynamicTools.set(name, {
    ...tool,
    definition: fitDynamicDefinition(tool.definition, DYNAMIC_TOOL_MAX_TOKENS),
  });
  retiredDynamicNames.delete(name);
  dynamicToolsRev += 1;
  dynamicDefinitionsCache = null;
  return { ok: true };
}

export function unregisterDynamicTool(name: string): void {
  if (dynamicTools.delete(name)) {
    unpinDynamicTool(name);
    dynamicToolsRev += 1;
    dynamicDefinitionsCache = null;
    rememberRetired(name);
  }
}

/** 工具契约查询：动态工具优先（MCP 的 readOnlyHint 等），否则回落到内置表。 */
export function toolContractOf(name: string): ToolContract | undefined {
  return dynamicTools.get(name)?.contract ?? builtinToolContract(name);
}

/** 并发资格：只有 readOnly && parallelSafe 的契约才允许进 agent-loop 的并发批。 */
export function isToolParallelSafe(name: string): boolean {
  return isParallelSafeContract(toolContractOf(name));
}

/** 自动模式下被延迟展示的动态工具：注册在册、可按名调用，但 schema 不进 tools 段。 */
const deferredDynamicTools = new Set<string>();
/** tool_search 命中后被固定展示的工具（会话生命周期内保持可见，FIFO 淘汰最旧）。 */
const pinnedDynamicTools: string[] = [];
const PINNED_DYNAMIC_TOOL_MAX = 8;

/**
 * 把 tool_search 命中的延迟工具固定回可见区（下轮请求 schema 随目录追加，缓存安全）。
 * 返回 true 表示发生了实际提升。
 */
export function promoteDynamicTool(name: string): boolean {
  if (!dynamicTools.has(name)) return false;
  if (pinnedDynamicTools.includes(name)) return false;
  pinnedDynamicTools.push(name);
  if (pinnedDynamicTools.length > PINNED_DYNAMIC_TOOL_MAX) {
    const evicted = pinnedDynamicTools.shift();
    if (evicted !== undefined && !dynamicTools.has(evicted)) {
      // 被顶掉又已卸载的工具顺手清出固定表
    }
  }
  dynamicToolsRev += 1;
  dynamicDefinitionsCache = null;
  return true;
}

/** 动态工具卸载时同步清固定表。 */
function unpinDynamicTool(name: string): void {
  const index = pinnedDynamicTools.indexOf(name);
  if (index >= 0) pinnedDynamicTools.splice(index, 1);
}

/** 当前被延迟展示的动态工具名（诊断 / tool_search 兜底列表用）。 */
export function deferredDynamicToolNames(): string[] {
  return [...deferredDynamicTools].sort();
}

/** 某个工具是否处于「延迟展示」状态（tool_search 打分用）。 */
export function isDynamicToolDeferred(name: string): boolean {
  return deferredDynamicTools.has(name);
}

/**
 * 动态工具定义：**按名字升序**输出，并套用单工具描述治理。
 *
 * 排序是为了缓存前缀稳定 —— MCP server 并发 connect 的完成顺序不稳定，
 * 按注册顺序输出会让 tools 断点（缓存断点）在每次重连后整段失效。
 *
 * 自动模式下其余 MCP/插件工具转入 deferred（仍在册、可调用，schema 不发）。
 * tool_search 命中的工具固定回可见区，下轮经 reconcileToolCatalog 以「新增」
 * 追加到目录末尾，不破坏缓存前缀。
 */
export function listDynamicToolDefinitions(): ToolDefinition[] {
  const cached = dynamicDefinitionsCache;
  if (cached && cached.version === dynamicToolsRev) return cached.tools;
  const sorted = [...dynamicTools.keys()].sort();
  const visible: ToolDefinition[] = [];
  for (const name of sorted) {
    const definition = dynamicTools.get(name)!.definition;
    if (ALWAYS_VISIBLE_DYNAMIC_TOOLS.has(name) || pinnedDynamicTools.includes(name)) {
      visible.push(definition);
    } else {
      deferredDynamicTools.add(name);
    }
  }
  for (const name of deferredDynamicTools) {
    if (!dynamicTools.has(name) || visible.some((def) => def.function.name === name)) {
      deferredDynamicTools.delete(name);
    }
  }
  dynamicDefinitionsCache = {
    version: dynamicToolsRev,
    tools: visible,
  };
  return visible;
}

/** 动态工具注册表版本：runtime 用它判断是否需要重建原始工具表。 */
export function dynamicToolsVersion(): number {
  return dynamicToolsRev;
}

export function hasDynamicTool(name: string): boolean {
  return dynamicTools.has(name);
}

/** 全部已注册动态工具名（含 deferred；内部接口给 Rust 主路判执行归属用）。 */
export function listDynamicToolNames(): string[] {
  return [...dynamicTools.keys()].sort();
}

export function isDynamicToolRequiringApproval(name: string): boolean {
  return dynamicTools.get(name)?.requiresApproval === true;
}

/** 已注销（MCP 断线 / 卸载）的工具名：调用时给明确原因而不是 `Unknown tool`。 */
export function isRetiredDynamicTool(name: string): boolean {
  return retiredDynamicNames.has(name);
}

/** 遍历全部已注册动态工具（tool_search 打分用）。 */
export function dynamicToolEntries(): IterableIterator<[string, DynamicTool]> {
  return dynamicTools.entries();
}

/**
 * 动态工具（MCP/插件）的宿主级超时：它们接收 AbortSignal，所以可以真中断。
 * 内置工具不经过这里——超时由各自实现负责，避免写操作被「假失败真写入」。
 */
export async function executeDynamicTool(
  name: string,
  dynamic: DynamicTool,
  input: unknown,
  workspace: string,
  options: ToolRunOptions,
): Promise<ToolResult> {
  const timeoutMs = dynamic.contract?.timeoutMs;
  if (!timeoutMs || timeoutMs <= 0) return dynamic.execute(input, workspace, options);

  const controller = new AbortController();
  const parent = options.signal;
  const onParentAbort = () => controller.abort(parent?.reason);
  if (parent) {
    if (parent.aborted) controller.abort(parent.reason);
    else parent.addEventListener("abort", onParentAbort, { once: true });
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  let timedOut = false;
  try {
    return await Promise.race([
      dynamic.execute(input, workspace, { ...options, signal: controller.signal }),
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
          timedOut = true;
          const error = new Error(`${name} timed out after ${timeoutMs}ms`);
          controller.abort(error);
          reject(error);
        }, timeoutMs);
      }),
    ]);
  } catch (error) {
    if (timedOut) {
      return { ok: false, output: `${name} timed out after ${timeoutMs}ms` };
    }
    throw error;
  } finally {
    if (timer) clearTimeout(timer);
    if (parent) parent.removeEventListener("abort", onParentAbort);
  }
}

/** 执行入口：查注册表 → 带超时执行；未注册返回 undefined。 */
export async function runRegisteredDynamicTool(
  name: string,
  input: unknown,
  workspace: string,
  options: ToolRunOptions,
): Promise<ToolResult | undefined> {
  const dynamic = dynamicTools.get(name);
  if (!dynamic) return undefined;
  return executeDynamicTool(name, dynamic, input, workspace, options);
}
