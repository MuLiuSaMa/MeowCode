#!/usr/bin/env node
/**
 * 网络层的契约 fixtures（`meowcode-rs/fixtures/net/`）。
 *
 *   node scripts/rust-net-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-net-contract.mjs record   用 Node 的 http / proxy / anthropic / responses
 *                                               跑每个用例，把结果录到 `node/<name>.json`
 *                                               （先 `pnpm build:agent`）
 *
 * 不发真实请求：`fetch` 被桩掉，只回放脚本里的状态码 / 失败文本 / 分块。
 *
 * 录的是**判定**，不是请求体：请求体逐字节一致已经由 `rust-provider-contract.mjs` 覆盖，
 * 这里只记「每一具请求长什么样」（断点个数、有没有 thinking / context_management /
 * previous_response_id、store），这样降级阶梯走没走、走到哪一级可以直接对着比。
 */
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "net");

const AUTH_STYLES = [undefined, "bearer", "api-key", "bedrock-api-key", "none"];
const FALLBACKS = ["x-api-key", "bearer"];

const baseProvider = {
  id: "contract",
  name: "Contract",
  protocol: "openai-chat-completions",
  baseUrl: "https://api.example.com/v1",
  model: "contract-model",
  contextWindow: 128_000,
};

const anthropicProvider = {
  id: "gw",
  name: "Gateway",
  protocol: "anthropic-messages",
  baseUrl: "https://api.anthropic.com",
  model: "claude-sonnet-4-5",
};

const responsesProvider = {
  id: "contract",
  name: "Contract",
  protocol: "openai-responses",
  baseUrl: "https://api.openai.com/v1",
  model: "gpt-5",
};

/** 一具出站请求体的「形状签名」：够区分降级阶梯的每一级。 */
function signature(body) {
  const text = JSON.stringify(body ?? {});
  return {
    cacheControl: (text.match(/"cache_control"/g) || []).length,
    thinking: Object.prototype.hasOwnProperty.call(body ?? {}, "thinking"),
    contextManagement: Object.prototype.hasOwnProperty.call(body ?? {}, "context_management"),
    previousResponseId: Object.prototype.hasOwnProperty.call(body ?? {}, "previous_response_id"),
    store: body?.store ?? null,
  };
}

const toolDef = (name) => ({
  type: "function",
  function: { name, description: `${name} 的说明`, parameters: { type: "object" } },
});

/** 两侧都要跑的用例表。 */
const cases = [
  // ---- buildAuthHeaders ----
  ...AUTH_STYLES.flatMap((authStyle) =>
    FALLBACKS.map((fallback) => ({
      name: `auth.${authStyle ?? "default"}-${fallback}`,
      kind: "auth",
      apiKey: "sk-test",
      authStyle,
      fallback,
    })),
  ),
  { name: "auth.no-key", kind: "auth", apiKey: undefined, authStyle: "bearer", fallback: "bearer" },
  { name: "auth.empty-key", kind: "auth", apiKey: "", authStyle: "bearer", fallback: "bearer" },

  // ---- mergeExtraHeaders ----
  {
    name: "merge.no-extra",
    kind: "merge",
    base: { "content-type": "application/json", "x-api-key": "old" },
  },
  {
    name: "merge.override-and-append",
    kind: "merge",
    base: { "content-type": "application/json", "x-api-key": "old" },
    extra: { "x-api-key": "new", "x-extra": "1" },
  },
  {
    name: "merge.case-sensitive",
    kind: "merge",
    base: { "x-api-key": "old" },
    extra: { "X-API-Key": "new" },
  },
  {
    name: "merge.empty-extra",
    kind: "merge",
    base: { "x-api-key": "old" },
    extra: {},
  },

  // ---- isRetryableStatus ----
  ...[200, 201, 204, 299, 301, 400, 401, 403, 404, 408, 409, 422, 429, 500, 501, 502, 503, 504, 505, 529, 599].map(
    (status) => ({ name: `retryable.${status}`, kind: "retryable", status }),
  ),

  // ---- parseRetryAfter（只录确定性的：数字 + 已经过去的 HTTP 日期）----
  // `legacyDateParse` = V8 的 legacy `Date.parse` 认得、但根本不是合法 Retry-After 的输入。
  // Rust 侧只实现 HTTP-date 的三种写法 + 时区缩写 + 数字偏移，这里明确记成已知偏差。
  ...[
    "2",
    "0",
    "1.5",
    " 3 ",
    "1e1",
    ".5",
    "5.",
    "-5",
    "   ",
    "0x10",
    "0b101",
    "0o17",
    "abc",
    { value: "1 2", legacyDateParse: true },
    "1_000",
    "0x",
    "1e",
    ".",
    "-0x10",
    "12abc",
    "Infinity",
    "",
    "Sun, 06 Nov 1994 08:49:37 GMT",
    "Sunday, 06-Nov-94 08:49:37 GMT",
    "Sun Nov  6 08:49:37 1994",
    "Sun, 06 Nov 1994 08:49:37 PST",
    "Sun, 06 Nov 1994 08:49:37 EST",
    "Sun, 06 Nov 1994 08:49:37 +0800",
    "Sun, 06 Nov 1994 08:49:37 XYZ",
  ].map((entry, index) => ({
    name: `retryAfter.${index}`,
    kind: "retryAfter",
    ...(typeof entry === "string" ? { value: entry } : entry),
  })),
  { name: "retryAfter.null", kind: "retryAfter", value: null },

  // ---- proxy ----
  ...[
    "127.0.0.1:7890",
    "  http://proxy.local:8080/  ",
    "http://proxy.local:80",
    "https://proxy.local:443",
    "http://user:pass@proxy.local:8080",
    "http://proxy.local:8080/path/",
    "socks5://proxy.local:1080",
    "http://not a url",
    "http://:8080",
    "",
    "   ",
  ].map((raw, index) => ({ name: `proxy.normalize.${index}`, kind: "proxyNormalize", raw })),
  ...[
    { target: "http://localhost:11434/v1", noProxy: "localhost" },
    { target: "http://api.local/v1", noProxy: ".local" },
    { target: "http://api.local/v1", noProxy: "api.local:8080" },
    { target: "http://anything/v1", noProxy: "*" },
    { target: "http://api.example.com/v1", noProxy: "local" },
    { target: "http://api.example.com/v1", noProxy: "" },
    { target: "not a url", noProxy: "localhost" },
  ].map((entry, index) => ({ name: `proxy.bypass.${index}`, kind: "proxyBypass", ...entry })),
  ...[
    { config: { mode: "direct", url: "" }, env: {}, target: "http://localhost/v1" },
    {
      config: { mode: "manual", url: "manual-proxy:7890" },
      env: { HTTPS_PROXY: "http://env-proxy:8080" },
      target: null,
    },
    {
      config: { mode: "system", url: "" },
      env: { HTTPS_PROXY: "http://env-proxy:8080", NO_PROXY: "localhost,127.0.0.1" },
      target: "http://api.example.com/v1",
    },
    {
      config: { mode: "system", url: "" },
      env: { HTTPS_PROXY: "http://env-proxy:8080", NO_PROXY: "localhost,127.0.0.1" },
      target: "http://localhost:11434/v1",
    },
    { config: { mode: "system", url: "" }, env: {}, target: null },
  ].map((entry, index) => ({ name: `proxy.resolve.${index}`, kind: "proxyResolve", ...entry })),

  // ---- fetchWithRetry ----
  {
    name: "fetch.retries-then-succeeds",
    kind: "fetch",
    options: { attempts: 3, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ status: 500 }, { status: 502 }, { status: 200 }],
  },
  {
    name: "fetch.non-retryable-returns-at-once",
    kind: "fetch",
    options: { attempts: 3, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ status: 400 }],
  },
  {
    name: "fetch.last-attempt-is-returned",
    kind: "fetch",
    options: { attempts: 2, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ status: 503 }, { status: 503 }],
  },
  {
    name: "fetch.retry-after-wins",
    kind: "fetch",
    options: { attempts: 3, baseDelayMs: 500, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ status: 429, headers: { "retry-after": "0" } }, { status: 200 }],
  },
  {
    name: "fetch.retry-after-is-clamped",
    kind: "fetch",
    options: { attempts: 3, baseDelayMs: 10, maxDelayMs: 50, timeoutMs: 5000 },
    script: [{ status: 429, headers: { "retry-after": "5" } }, { status: 200 }],
  },
  {
    name: "fetch.backoff-is-clamped",
    kind: "fetch",
    options: { attempts: 4, baseDelayMs: 30, maxDelayMs: 50, timeoutMs: 5000 },
    script: [{ status: 500 }, { status: 500 }, { status: 500 }, { status: 200 }],
  },
  {
    name: "fetch.transport-errors-back-off-unclamped",
    kind: "fetch",
    options: { attempts: 3, baseDelayMs: 30, maxDelayMs: 20, timeoutMs: 5000 },
    script: [{ throws: "dns" }, { throws: "reset" }, { status: 200 }],
  },
  {
    name: "fetch.transport-error-on-last-attempt-throws",
    kind: "fetch",
    options: { attempts: 2, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ throws: "dns" }, { throws: "eof" }],
  },
  {
    name: "fetch.attempts-one-means-no-retry",
    kind: "fetch",
    options: { attempts: 1, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    script: [{ status: 500 }],
  },
  {
    name: "fetch.user-headers-win",
    kind: "fetch",
    options: { attempts: 1, baseDelayMs: 10, maxDelayMs: 1000, timeoutMs: 5000 },
    headers: { "X-Request-Id": "mine", "User-Agent": "custom" },
    script: [{ status: 200 }],
  },

  // ---- anthropic 降级阶梯 ----
  ...[
    {
      name: "ladder.cache-two-rounds",
      failSequence: [
        { status: 400, text: "cache_control: too many breakpoints" },
        { status: 400, text: "unknown field cache_control" },
      ],
    },
    {
      name: "ladder.cache-stops-at-off",
      failSequence: [
        { status: 400, text: "cache_control: bad" },
        { status: 400, text: "cache_control: bad" },
        { status: 400, text: "cache_control: bad" },
      ],
    },
    {
      name: "ladder.cache-422",
      failSequence: [{ status: 422, text: "invalid cache block" }],
    },
    {
      name: "ladder.no-match",
      failSequence: [{ status: 400, text: "model not found" }],
    },
    {
      name: "ladder.500-is-retried-not-degraded",
      failSequence: [{ status: 500, text: "cache_control: bad" }],
    },
    {
      name: "ladder.404-does-not-degrade",
      failSequence: [{ status: 404, text: "cache_control: bad" }],
    },
    {
      name: "ladder.context-editing",
      contextEditing: { triggerTokens: 30000, keepToolUses: 3 },
      failSequence: [{ status: 400, text: "context_management: unknown field" }],
    },
    {
      name: "ladder.thinking-unsupported",
      provider: { reasoningEffort: "high" },
      failSequence: [{ status: 400, text: "thinking is not supported" }],
    },
    {
      name: "ladder.thinking-signature",
      provider: { reasoningEffort: "high" },
      failSequence: [{ status: 422, text: "thinking block signature is invalid" }],
    },
    {
      name: "ladder.phase-order",
      contextEditing: { triggerTokens: 30000, keepToolUses: 3 },
      failSequence: [
        { status: 400, text: "cache_control and context_management" },
        { status: 400, text: "cache_control and context_management" },
        { status: 400, text: "cache_control and context_management" },
      ],
    },
  ].map((entry) => ({
    ...entry,
    kind: "ladder",
    protocol: "anthropic-messages",
    provider: { ...anthropicProvider, ...(entry.provider ?? {}) },
    messages: [
      { role: "system", content: "一" },
      { role: "user", content: "hi" },
    ],
    tools: [toolDef("a")],
  })),

  // ---- responses 增量链回落 ----
  ...[
    { name: "ladder.responses-400", failFirstWith: 400, incremental: { responseId: "resp_1", fromIndex: 1 } },
    { name: "ladder.responses-404", failFirstWith: 404, incremental: { responseId: "resp_1", fromIndex: 1 } },
    { name: "ladder.responses-422", failFirstWith: 422, incremental: { responseId: "resp_1", fromIndex: 1 } },
    { name: "ladder.responses-401", failFirstWith: 401, incremental: { responseId: "resp_1", fromIndex: 1 } },
    { name: "ladder.responses-500", failFirstWith: 500, incremental: { responseId: "resp_1", fromIndex: 1 } },
    { name: "ladder.responses-no-incremental-400", failFirstWith: 400 },
  ].map((entry) => ({
    ...entry,
    kind: "ladder",
    protocol: "openai-responses",
    provider: {
      ...responsesProvider,
      ...(entry.incremental ? { incremental: entry.incremental } : {}),
    },
    messages: [
      { role: "user", content: "一" },
      { role: "user", content: "二" },
    ],
    tools: [],
  })),
];

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} net cases to meowcode-rs/fixtures/net/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/**
 * 把全局 setTimeout / clearTimeout 包一层，记下每次等待的时长。
 * 只记**没有被 clearTimeout 掉**的定时器：等响应头的那个超时在 `finally` 里被清掉，
 * 留下来的就是重试退避（`sleep`）与 Retry-After。
 */
function instrumentTimers() {
  const realSetTimeout = globalThis.setTimeout;
  const realClearTimeout = globalThis.clearTimeout;
  const timers = new Map();
  const handles = new Map();
  let nextId = 1;
  globalThis.setTimeout = (fn, ms, ...args) => {
    const id = nextId++;
    timers.set(id, { ms: Number(ms) || 0, cleared: false });
    handles.set(
      id,
      realSetTimeout(() => {
        fn(...args);
      }, ms),
    );
    return id;
  };
  globalThis.clearTimeout = (id) => {
    const entry = timers.get(id);
    if (entry) entry.cleared = true;
    const handle = handles.get(id);
    if (handle !== undefined) realClearTimeout(handle);
  };
  return {
    delays: () =>
      [...timers.values()].filter((timer) => !timer.cleared).map((timer) => timer.ms),
    restore: () => {
      globalThis.setTimeout = realSetTimeout;
      globalThis.clearTimeout = realClearTimeout;
    },
  };
}

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });

  const http = await import(pathToFileURL(path.join(repoRoot, "dist", "agent", "http.js")).href);
  const proxy = await import(pathToFileURL(path.join(repoRoot, "dist", "agent", "proxy.js")).href);
  const { streamChatCompletion } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "provider.js")).href
  );
  const { resetProviderDegradeMemoryForTests } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "anthropic.js")).href
  );

  const realFetch = globalThis.fetch;

  for (const testCase of cases) {
    let recorded;
    switch (testCase.kind) {
      case "auth":
        recorded = {
          headers: http.buildAuthHeaders(testCase.apiKey, testCase.authStyle, testCase.fallback),
        };
        break;
      case "merge":
        recorded = {
          headers: http.mergeExtraHeaders(testCase.base, testCase.extra),
        };
        break;
      case "retryable":
        recorded = { retryable: http.isRetryableStatus(testCase.status) };
        break;
      case "retryAfter":
        recorded = { ms: http.parseRetryAfter(testCase.value) ?? null };
        break;
      case "proxyNormalize":
        recorded = { url: proxy.normalizeProxyUrl(testCase.raw) ?? null };
        break;
      case "proxyBypass":
        recorded = {
          bypass: proxy.shouldBypassProxy(testCase.target, testCase.noProxy),
        };
        break;
      case "proxyResolve":
        recorded = {
          url:
            proxy.resolveProxyUrl(
              testCase.config,
              // 只给用例自己的 env：不掺机器上的真实代理变量，录制才可复现
              testCase.env,
              testCase.target ?? undefined,
            ) ?? null,
        };
        break;
      case "fetch":
        recorded = await recordFetch(http, testCase);
        break;
      case "ladder":
        recorded = await recordLadder(streamChatCompletion, resetProviderDegradeMemoryForTests, testCase);
        break;
      default:
        throw new Error(`unknown case kind: ${testCase.kind}`);
    }
    await writeFile(
      path.join(recordings, `${testCase.name}.json`),
      `${JSON.stringify({ kind: testCase.kind, ...recorded }, null, 2)}\n`,
      "utf8",
    );
  }

  globalThis.fetch = realFetch;
  console.log(`recorded ${cases.length} net cases to meowcode-rs/fixtures/net/node`);
}

async function recordFetch(http, testCase) {
  const calls = [];
  let callIndex = 0;
  // 大小写不敏感地取头：`fetchWithRetry` 认「已经有同名头」也是大小写不敏感的
  const pick = (headers, name) => {
    const key = Object.keys(headers).find((candidate) => candidate.toLowerCase() === name);
    return key === undefined ? null : headers[key];
  };
  globalThis.fetch = async (_url, init) => {
    const headers = { ...(init?.headers ?? {}) };
    calls.push({
      requestId: pick(headers, "x-request-id"),
      userAgent: pick(headers, "user-agent"),
    });
    const step = testCase.script[callIndex] ?? { status: 200 };
    callIndex += 1;
    if (step.throws) throw new Error(step.throws);
    return new Response("", { status: step.status, headers: step.headers ?? {} });
  };

  const timers = instrumentTimers();
  let result = null;
  let error = null;
  try {
    const response = await http.fetchWithRetry(
      "https://api.example.com/v1/chat/completions",
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          ...(testCase.headers ?? {}),
        },
        body: "{}",
      },
      testCase.options,
    );
    result = { status: response.status };
  } catch (caught) {
    error = caught instanceof Error ? caught.message : String(caught);
  } finally {
    timers.restore();
  }

  const ids = calls.map((call) => call.requestId).filter(Boolean);
  return {
    calls: calls.map((call) => ({
      requestId: call.requestId,
      userAgent: call.userAgent,
    })),
    distinctRequestIds: new Set(ids).size,
    delays: timers.delays(),
    result,
    error,
  };
}

async function recordLadder(streamChatCompletion, resetDegradeMemory, testCase) {
  resetDegradeMemory();
  const bodies = [];
  let callCount = 0;
  const failures = testCase.failSequence ?? [];
  globalThis.fetch = async (_url, init) => {
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;
    bodies.push(body);
    const failure = failures[callCount];
    callCount += 1;
    if (testCase.failFirstWith !== undefined && callCount === 1) {
      return new Response("", { status: testCase.failFirstWith });
    }
    if (failure) return new Response(failure.text ?? "", { status: failure.status });
    const stream = new ReadableStream({
      start(controller) {
        const frame =
          testCase.protocol === "anthropic-messages"
            ? JSON.stringify({ type: "message_stop" })
            : JSON.stringify({ type: "response.completed", response: { id: "resp_2" } });
        controller.enqueue(new Uint8Array(Buffer.from(`data: ${frame}\n\n`, "utf8")));
        controller.close();
      },
    });
    return new Response(stream, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  };

  let error = null;
  try {
    await streamChatCompletion({
      provider: { ...baseProvider, ...testCase.provider },
      messages: testCase.messages,
      tools: testCase.tools,
      ...(testCase.contextEditing ? { contextEditing: testCase.contextEditing } : {}),
      onDelta: () => undefined,
    });
  } catch (caught) {
    error = caught instanceof Error ? caught.message : String(caught);
  }

  return {
    calls: callCount,
    requests: bodies.map(signature),
    error,
  };
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-net-contract.mjs <write|record>");
  process.exitCode = 1;
}
