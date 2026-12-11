#!/usr/bin/env node
/**
 * 模型流 replay 的契约 fixtures（`meowcode-rs/fixtures/providers/`）。
 *
 *   node scripts/rust-provider-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-provider-contract.mjs record    用 Node 的 streamer 跑每个用例，把结果
 *                                                     录到 `node/<name>.json`（先 `pnpm build:agent`）
 *
 * 阶段 2 的 provider 层要靠它做离线双跑差分：同一段 SSE 分块，Node 与 Rust 必须产出同一个
 * 结果；出站用例还要产出同一个请求体。不发真实请求——`fetch` 被桩掉，只回放录制的分块。
 *
 * 覆盖三个协议的入站解析，以及 chat-completions / openai-responses 的出站请求体、缓存计划
 * 与 Anthropic 工具目录的断点。anthropic 的消息侧出站（`toAnthropicMessages`）还没接。
 */
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "providers");

const provider = {
  id: "contract",
  name: "Contract",
  protocol: "openai-chat-completions",
  baseUrl: "https://api.example.com/v1",
  model: "contract-model",
  contextWindow: 128_000,
};

/** 把若干 `data: …` 行拼成 SSE 文本，再按给定切点切成 base64 分块。 */
function sse(frames, { done = true, cutAt = [] } = {}) {
  const lines = frames.map((frame) => `data: ${frame}\n\n`);
  if (done) lines.push("data: [DONE]\n\n");
  const text = lines.join("");
  const bytes = Buffer.from(text, "utf8");
  const cuts = [0, ...cutAt.filter((at) => at > 0 && at < bytes.length), bytes.length];
  const chunks = [];
  for (let index = 0; index + 1 < cuts.length; index += 1) {
    const slice = bytes.subarray(cuts[index], cuts[index + 1]);
    if (slice.length) chunks.push(slice.toString("base64"));
  }
  return chunks;
}

const delta = (object) => JSON.stringify({ choices: [{ delta: object }] });
const finished = (reason, extra = {}) => JSON.stringify({ choices: [{ delta: {}, finish_reason: reason }], ...extra });

/** Node 内部 `ToolDefinition` 的形状。 */
const toolDef = (name) => ({
  type: "function",
  function: { name, description: `${name} 的说明`, parameters: { type: "object" } },
});

/** 两侧都要跑的用例表。`chunks` 是 base64 分块。 */
const cases = [
  {
    name: "text.plain",
    chunks: sse([delta({ content: "你" }), delta({ content: "好" }), finished("stop")]),
  },
  {
    name: "text.multibyte-split-across-chunks",
    // 把「好」的 UTF-8 字节从中间切开：分块边界不该影响结果
    chunks: sse([delta({ content: "你好世界" }), finished("stop")], {
      cutAt: [Buffer.byteLength('data: {"choices":[{"delta":{"content":"你"}}]}\n\n') + 30],
    }),
  },
  {
    name: "text.reasoning-content",
    chunks: sse([
      delta({ reasoning_content: "想" }),
      delta({ reasoning: "法" }),
      delta({ content: "答" }),
      finished("stop"),
    ]),
  },
  {
    name: "tools.two-calls-out-of-order",
    chunks: sse([
      delta({ tool_calls: [{ index: 1, id: "b", function: { name: "second", arguments: '{"x":' } }] }),
      delta({ tool_calls: [{ index: 0, id: "a", function: { name: "first", arguments: "{" } }] }),
      delta({ tool_calls: [{ index: 0, function: { arguments: "}" } }] }),
      finished("tool_calls"),
    ]),
  },
  {
    name: "tools.no-text-means-null-content",
    chunks: sse([delta({ tool_calls: [{ index: 0, id: "a", function: { name: "f", arguments: "{}" } }] }), finished("tool_calls")]),
  },
  {
    name: "usage.nested-cached-clamped-to-prompt",
    chunks: sse([
      delta({ content: "x" }),
      finished("stop", {
        usage: { prompt_tokens: 100, completion_tokens: 20, prompt_tokens_details: { cached_tokens: 150 } },
      }),
    ]),
  },
  {
    name: "usage.exclusive-prompt",
    chunks: sse([
      finished("stop", {
        usage: {
          prompt_tokens: 10,
          completion_tokens: 5,
          cache_read_input_tokens: 90,
          cache_creation_input_tokens: 7,
          total_tokens: 112,
        },
      }),
    ]),
  },
  {
    name: "usage.deepseek-hit-and-miss",
    chunks: sse([
      finished("stop", {
        usage: { prompt_tokens: 100, completion_tokens: 1, prompt_cache_hit_tokens: 40, prompt_cache_miss_tokens: 60 },
      }),
    ]),
  },
  {
    name: "usage.cache-write-clamped",
    chunks: sse([
      finished("stop", {
        usage: {
          prompt_tokens: 50,
          completion_tokens: 1,
          prompt_tokens_details: { cached_tokens: 40, cache_creation_input_tokens: 30 },
        },
      }),
    ]),
  },
  {
    name: "usage.last-frame-wins",
    chunks: sse([
      delta({ content: "a" }),
      JSON.stringify({ choices: [{ delta: {} }], usage: { prompt_tokens: 1, completion_tokens: 1 } }),
      finished("stop", { usage: { prompt_tokens: 9, completion_tokens: 9 } }),
    ]),
  },
  {
    name: "usage.null-is-ignored",
    chunks: sse([JSON.stringify({ choices: [{ delta: { content: "a" } }], usage: null }), finished("stop")]),
  },
  {
    name: "usage.missing-prompt-tokens",
    chunks: sse([finished("stop", { usage: { completion_tokens: 3 } })]),
  },
  {
    name: "frames.malformed-and-non-data-lines-are-skipped",
    chunks: sse(["not json", delta({ content: "ok" }), finished("stop")]),
  },
  {
    name: "frames.done-stops-processing",
    chunks: sse([delta({ content: "a" }), delta({ content: "b" })], {
      done: true,
    }).concat([
      Buffer.from('data: {"choices":[{"delta":{"content":"c"}}]}\n\n', "utf8").toString("base64"),
    ]),
  },
  {
    name: "frames.empty-finish-reason-does-not-count",
    // 空串是假值：不覆盖 finishReason，流因此算不完整
    chunks: sse([delta({ content: "a" }), finished("")], { done: false }),
  },
  {
    name: "error.provider-frame",
    chunks: sse([JSON.stringify({ error: { message: "boom" } })]),
  },
  {
    name: "error.incomplete-without-done-or-finish",
    chunks: sse([delta({ content: "x" })], { done: false }),
  },

  // ---- anthropic-messages ----
  {
    name: "anthropic.text-and-message-stop",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "你" } }),
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "好" } }),
      JSON.stringify({ type: "message_delta", delta: { stop_reason: "end_turn" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.stop-reason-mapping",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "message_delta", delta: { stop_reason: "max_tokens" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.stop-reason-tool-use",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "message_delta", delta: { stop_reason: "tool_use" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.usage-merges-by-max",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({
        type: "message_start",
        message: {
          usage: {
            input_tokens: 100,
            output_tokens: 1,
            cache_read_input_tokens: 50,
            cache_creation_input_tokens: 10,
          },
        },
      }),
      // 后来的 0 不能覆盖真实值
      JSON.stringify({
        type: "message_delta",
        usage: {
          input_tokens: 0,
          output_tokens: 7,
          cache_read_input_tokens: 0,
          cache_creation_input_tokens: 0,
        },
      }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.usage-absent-is-empty-object",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "x" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.thinking-kept-only-with-signature",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "content_block_start", index: 0, content_block: { type: "thinking", thinking: "" } }),
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "想" } }),
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "signature_delta", signature: "sig" } }),
      // 第二个块只有文本、没有签名：必须丢弃
      JSON.stringify({ type: "content_block_start", index: 1, content_block: { type: "thinking", thinking: "" } }),
      JSON.stringify({ type: "content_block_delta", index: 1, delta: { type: "thinking_delta", thinking: "半截" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.redacted-thinking",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "content_block_start", index: 0, content_block: { type: "redacted_thinking", data: "enc" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.tool-use-by-index",
    protocol: "anthropic-messages",
    chunks: sse([
      JSON.stringify({ type: "content_block_start", index: 1, content_block: { type: "tool_use", id: "b", name: "second" } }),
      JSON.stringify({ type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "a", name: "first" } }),
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: '{"k":' } }),
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: "1}" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.malformed-frames-are-skipped",
    protocol: "anthropic-messages",
    chunks: sse([
      "not json",
      JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } }),
      JSON.stringify({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.done-is-terminal",
    protocol: "anthropic-messages",
    chunks: sse([JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "a" } })]),
  },
  {
    name: "anthropic.error-frame",
    protocol: "anthropic-messages",
    chunks: sse([JSON.stringify({ error: { message: "boom" } })]),
  },
  {
    name: "anthropic.incomplete-without-terminal",
    protocol: "anthropic-messages",
    chunks: sse(
      [JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "x" } })],
      { done: false },
    ),
  },

  // ---- openai-responses ----
  {
    name: "responses.text-and-completed",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({ type: "response.output_text.delta", delta: "你" }),
      JSON.stringify({ type: "response.output_text.delta", delta: "好" }),
      JSON.stringify({ type: "response.completed", response: { id: "resp_1" } }),
    ]),
  },
  {
    name: "responses.response-id-only-on-incremental-chain",
    protocol: "openai-responses",
    incremental: {},
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_1" } })]),
  },
  {
    name: "responses.reasoning-summary",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({ type: "response.reasoning_summary_text.delta", delta: "想" }),
      // 原始 reasoning 增量只算「有进展」，不该进结果
      JSON.stringify({ type: "response.reasoning_text.delta", delta: "不该出现" }),
      JSON.stringify({ type: "response.output_text.delta", delta: "答" }),
      JSON.stringify({ type: "response.completed" }),
    ]),
  },
  {
    name: "responses.usage-subtracts-cached-and-write",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.completed",
        response: {
          usage: {
            input_tokens: 100,
            output_tokens: 5,
            input_tokens_details: { cached_tokens: 30, cache_write_tokens: 10 },
          },
        },
      }),
    ]),
  },
  {
    name: "responses.function-call-merged",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.output_item.added",
        item: { type: "function_call", call_id: "c1", name: "f" },
      }),
      JSON.stringify({ type: "response.function_call_arguments.delta", delta: '{"k":' }),
      JSON.stringify({ type: "response.function_call_arguments.delta", delta: "1}" }),
      JSON.stringify({
        type: "response.output_item.done",
        item: { type: "function_call", call_id: "c1", name: "f", arguments: '{"k":1}' },
      }),
      JSON.stringify({ type: "response.completed" }),
    ]),
  },
  {
    name: "responses.completed-output-fallback",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.completed",
        response: {
          output: [{ type: "function_call", call_id: "c1", name: "f", arguments: "{}" }],
        },
      }),
    ]),
  },
  {
    name: "responses.two-calls-delta-goes-to-the-last-inserted",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.output_item.added",
        item: { type: "function_call", call_id: "c1", name: "first" },
      }),
      JSON.stringify({
        type: "response.output_item.added",
        item: { type: "function_call", call_id: "c2", name: "second" },
      }),
      // 增量只加到最后插入的那条
      JSON.stringify({ type: "response.function_call_arguments.delta", delta: "{}" }),
      JSON.stringify({ type: "response.completed" }),
    ]),
  },
  {
    name: "responses.incomplete-max-output-tokens",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.incomplete",
        response: { incomplete_details: { reason: "max_output_tokens" } },
      }),
    ]),
  },
  {
    name: "responses.incomplete-other-reason",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({
        type: "response.incomplete",
        response: { incomplete_details: { reason: "content_filter" } },
      }),
    ]),
  },
  {
    name: "responses.failed",
    protocol: "openai-responses",
    chunks: sse([
      JSON.stringify({ type: "response.failed", response: { error: { message: "nope" } } }),
    ]),
  },
  {
    name: "responses.failed-without-message",
    protocol: "openai-responses",
    chunks: sse([JSON.stringify({ type: "response.failed" })]),
  },
  {
    name: "responses.incomplete-without-terminal",
    protocol: "openai-responses",
    chunks: sse([JSON.stringify({ type: "response.output_text.delta", delta: "x" })], { done: false }),
  },

  // ---- chat-completions 出站请求体 ----
  // 这些用例关心的是 Node 发出去的 body；分块给一个最小可结束流即可。
  {
    name: "outbound.plain",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
  },
  {
    name: "outbound.passthrough-strips-archive-fields",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "assistant",
        content: "答",
        // 这五个字段 chat completions 不回传
        imageRefs: ["a"],
        documentRefs: ["b"],
        reasoning: "想",
        thinkingMs: 12,
        anthropic_thinking: [{ type: "thinking", thinking: "x", signature: "s" }],
        // 其余键保持原顺序透传
        tool_calls: [{ id: "c1", type: "function", function: { name: "f", arguments: "{}" } }],
      },
    ],
    tools: [],
  },
  {
    name: "outbound.user-with-images",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "user",
        content: "看图",
        images: [{ mimeType: "image/png", data: "AAAA" }],
      },
    ],
    tools: [],
  },
  {
    name: "outbound.user-with-documents-only",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "user",
        content: "看文档",
        documents: [{ name: "spec.pdf", mimeType: "application/pdf", data: "JVBERi0=" }],
      },
    ],
    tools: [],
  },
  {
    name: "outbound.tool-with-images",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "tool",
        tool_call_id: "c1",
        name: "read",
        content: "结果",
        images: [{ mimeType: "image/png", data: "BBBB" }],
      },
    ],
    tools: [],
  },
  {
    name: "outbound.tool-with-documents-only",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "tool",
        tool_call_id: "c1",
        content: "结果",
        // name 为空串：回落到 mimeType
        documents: [{ name: "", mimeType: "application/pdf", data: "JVBERi0=" }],
      },
    ],
    tools: [],
  },
  {
    name: "outbound.native-compaction",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [
      {
        role: "native_compaction",
        content: "被压掉的历史",
        native: {
          providerId: "contract",
          endpoint: "https://api.example.com",
          model: "contract-model",
          protocol: "openai-responses",
          items: [],
        },
      },
    ],
    tools: [],
  },
  {
    name: "outbound.tool-choice-none",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [{ type: "function", function: { name: "f", parameters: {} } }],
    toolChoice: "none",
  },
  {
    name: "outbound.max-tokens-and-effort",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { maxTokens: 4096, reasoningEffort: "high" },
  },
  {
    name: "outbound.prompt-cache-key-on-official-openai",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { baseUrl: "https://api.openai.com/v1", promptCacheKey: "affinity-1" },
  },
  {
    name: "outbound.prompt-cache-key-on-third-party-is-dropped",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { baseUrl: "https://api.example.com/v1", promptCacheKey: "affinity-1" },
  },
  {
    name: "outbound.extra-body-overrides-in-place",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    // 同名键覆盖内置但保留原位置；新键追加在末尾
    provider: {
      extraBody: { model: "overridden", enable_thinking: true },
    },
  },

  // ---- openai-responses 出站请求体 ----
  // 走真实调用路径（`streamChatCompletion`）：instructions / input / tools / retention
  // 全部由 Node 自己算，Rust 侧必须算出同一个 body。
  {
    name: "responses.outbound.plain",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_1" } })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
  },
  {
    name: "responses.outbound.system-becomes-instructions",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [
      { role: "system", content: "一" },
      // 空串不参与拼接
      { role: "system", content: "" },
      { role: "system", content: "二" },
      { role: "user", content: "hi" },
    ],
    tools: [],
  },
  {
    name: "responses.outbound.user-with-attachments",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [
      {
        role: "user",
        content: "看",
        images: [{ mimeType: "image/png", data: "AAAA" }],
        documents: [{ name: "", mimeType: "application/pdf", data: "JVBERi0=" }],
      },
    ],
    tools: [],
  },
  {
    name: "responses.outbound.user-without-content",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user" }],
    tools: [],
  },
  {
    name: "responses.outbound.assistant-text-and-tool-calls",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [
      {
        role: "assistant",
        content: "答",
        tool_calls: [{ id: "c1", type: "function", function: { name: "f", arguments: "{}" } }],
      },
    ],
    tools: [],
  },
  {
    name: "responses.outbound.tool-result-with-attachments",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [
      {
        role: "tool",
        tool_call_id: "c1",
        name: "read",
        content: "结果",
        images: [{ mimeType: "image/png", data: "BBBB" }],
        documents: [{ name: "spec.pdf", mimeType: "application/pdf", data: "JVBERi0=" }],
      },
    ],
    tools: [],
  },
  {
    name: "responses.outbound.tool-result-without-content",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "tool", tool_call_id: "c1", name: "read" }],
    tools: [],
  },
  {
    name: "responses.outbound.native-compaction",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [
      {
        role: "native_compaction",
        content: "被压掉的历史",
        native: {
          providerId: "contract",
          endpoint: "https://api.example.com",
          model: "contract-model",
          protocol: "openai-responses",
          items: [{ type: "compaction", encrypted: "abc" }],
        },
      },
    ],
    tools: [],
  },
  {
    name: "responses.outbound.tools-and-tool-choice-none",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [toolDef("a"), toolDef("b")],
    toolChoice: "none",
  },
  {
    name: "responses.outbound.reasoning-and-max-tokens",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [toolDef("a")],
    provider: { maxTokens: 4096, reasoningEffort: "high", reasoningSummary: "concise" },
  },
  {
    name: "responses.outbound.summary-none-is-dropped",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [toolDef("a")],
    provider: { reasoningEffort: "low", reasoningSummary: "none" },
  },
  {
    name: "responses.outbound.retention-on-official-openai",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [toolDef("a")],
    provider: { baseUrl: "https://api.openai.com/v1", model: "gpt-5", promptCacheKey: "affinity-1" },
  },
  {
    name: "responses.outbound.retention-dropped-on-third-party",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [toolDef("a")],
    provider: { baseUrl: "https://gw.example.com/v1", model: "gpt-5", promptCacheKey: "affinity-1" },
  },
  {
    name: "responses.outbound.extra-body-overrides-in-place",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    // 同名键覆盖内置但保留原位置；新键追加在末尾
    provider: { extraBody: { model: "overridden", enable_thinking: true } },
  },
  {
    name: "responses.outbound.incremental-chain",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_2" } })]),
    messages: [
      { role: "user", content: "一" },
      { role: "assistant", content: "二" },
      { role: "user", content: "三" },
    ],
    tools: [],
    provider: { incremental: { responseId: "resp_1", fromIndex: 2 } },
  },
  {
    name: "responses.outbound.incremental-chain-head",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_1" } })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { incremental: {} },
  },
  {
    name: "responses.outbound.incremental-out-of-range",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_2" } })]),
    messages: [{ role: "user", content: "一" }, { role: "user", content: "二" }],
    tools: [],
    provider: { incremental: { responseId: "resp_1", fromIndex: 9 } },
  },
  {
    name: "responses.outbound.incremental-fallback-after-400",
    protocol: "openai-responses",
    outbound: true,
    // 链失效：Node 先发增量（带 previous_response_id），被 400 拒后全量重发一次
    failFirstWith: 400,
    chunks: sse([JSON.stringify({ type: "response.completed", response: { id: "resp_2" } })]),
    messages: [
      { role: "user", content: "一" },
      { role: "assistant", content: "二" },
      { role: "user", content: "三" },
    ],
    tools: [],
    provider: { incremental: { responseId: "resp_1", fromIndex: 2 } },
  },

  // ---- anthropic-messages 出站请求体 ----
  // 走真实调用路径（`streamChatCompletion`）：toAnthropicMessages / anthropicTools /
  // buildBody 全由 Node 自己算，断点位置与消息形状是缓存前缀的一部分。
  ...[
    {
      name: "anthropic.outbound.plain",
      messages: [{ role: "system", content: "一" }, { role: "user", content: "hi" }],
      tools: [toolDef("a")],
    },
    {
      name: "anthropic.outbound.two-system-blocks",
      messages: [
        { role: "system", content: "一" },
        { role: "system", content: "二" },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.qwen-profile",
      provider: { baseUrl: "https://dashscope.aliyuncs.com", model: "qwen3-max" },
      messages: [{ role: "system", content: "一" }, { role: "user", content: "hi" }],
      tools: [toolDef("a")],
    },
    {
      name: "anthropic.outbound.gateway-degraded",
      gatewayMinimal: true,
      provider: { id: "gw", baseUrl: "https://one-api.example.com", model: "some-model" },
      messages: [{ role: "system", content: "一" }, { role: "user", content: "hi" }],
      tools: [toolDef("a")],
    },
    {
      name: "anthropic.outbound.user-with-attachments",
      messages: [
        {
          role: "user",
          content: "看",
          images: [{ mimeType: "image/png", data: "AAAA" }],
          documents: [{ name: "spec.pdf", mimeType: "application/pdf", data: "JVBERi0=" }],
        },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.user-without-content",
      // 空内容：既不是 anchor，尾断点也要往前找
      messages: [{ role: "user", content: "一" }, { role: "user", content: "" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.native-compaction",
      messages: [
        {
          role: "native_compaction",
          content: "被压掉的历史",
          native: {
            providerId: "contract",
            endpoint: "https://api.anthropic.com",
            model: "claude-sonnet-4-5",
            protocol: "openai-responses",
            items: [],
          },
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.assistant-thinking-kept",
      provider: { reasoningEffort: "high" },
      messages: [
        {
          role: "assistant",
          content: "答",
          anthropic_thinking: [{ type: "thinking", thinking: "想", signature: "sig" }],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.assistant-thinking-stripped",
      // 没开思考：历史 thinking 块不能回传
      messages: [
        {
          role: "assistant",
          content: "答",
          anthropic_thinking: [{ type: "thinking", thinking: "想", signature: "sig" }],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.assistant-thinking-without-signature",
      provider: { reasoningEffort: "low" },
      messages: [
        {
          role: "assistant",
          content: "答",
          anthropic_thinking: [
            { type: "thinking", thinking: "想" },
            { type: "thinking", thinking: "", signature: "sig" },
          ],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.assistant-redacted-thinking",
      provider: { reasoningEffort: "low" },
      messages: [
        {
          role: "assistant",
          content: "答",
          anthropic_thinking: [{ type: "redacted_thinking", data: "enc" }],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.assistant-tool-calls",
      messages: [
        {
          role: "assistant",
          content: "",
          tool_calls: [
            { id: "c1", type: "function", function: { name: "f", arguments: '{"k":1}' } },
            // 参数不是合法 JSON：safeParse 回落空对象
            { id: "c2", type: "function", function: { name: "g", arguments: "not json" } },
          ],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.parallel-tool-results",
      messages: [
        {
          role: "assistant",
          content: null,
          tool_calls: [
            { id: "c1", type: "function", function: { name: "f", arguments: "{}" } },
            { id: "c2", type: "function", function: { name: "g", arguments: "{}" } },
          ],
        },
        { role: "tool", tool_call_id: "c1", name: "f", content: "一" },
        { role: "tool", tool_call_id: "c2", name: "g", content: "二" },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.tool-result-with-images",
      messages: [
        {
          role: "assistant",
          content: null,
          tool_calls: [{ id: "c1", type: "function", function: { name: "f", arguments: "{}" } }],
        },
        {
          role: "tool",
          tool_call_id: "c1",
          name: "f",
          content: "结果",
          images: [{ mimeType: "image/png", data: "BBBB" }],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.tool-result-with-documents",
      messages: [
        {
          role: "assistant",
          content: null,
          tool_calls: [{ id: "c1", type: "function", function: { name: "f", arguments: "{}" } }],
        },
        {
          role: "tool",
          tool_call_id: "c1",
          name: "f",
          content: "结果",
          documents: [{ name: "scan.pdf", mimeType: "application/pdf", data: "JVBERi0=" }],
        },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.tool-result-after-real-user",
      // 上一条是真实 user：不能被误并进 tool_result 消息
      messages: [
        { role: "user", content: "先说一句" },
        { role: "tool", tool_call_id: "c1", name: "f", content: "结果" },
        { role: "user", content: "hi" },
      ],
      tools: [],
    },
    {
      name: "anthropic.outbound.tools-and-tool-choice-none",
      messages: [{ role: "user", content: "hi" }],
      tools: [toolDef("a"), toolDef("b")],
      toolChoice: "none",
    },
    {
      name: "anthropic.outbound.tool-cache-anchor",
      toolCacheAnchor: 0,
      messages: [{ role: "user", content: "hi" }],
      tools: [toolDef("a"), toolDef("b")],
    },
    {
      name: "anthropic.outbound.thinking-budget-explicit",
      provider: { thinkingBudget: 3000 },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.thinking-budget-clamped-by-max-tokens",
      provider: { maxTokens: 2048, reasoningEffort: "high" },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.thinking-budget-too-small",
      // max_tokens 放不下合法预算 + 正文预留：整个 thinking 不下发
      provider: { maxTokens: 1500, reasoningEffort: "high" },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.deepseek-thinking",
      provider: { baseUrl: "https://api.deepseek.com", model: "deepseek-chat", reasoningEffort: "high" },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.gateway-reasoning-effort",
      provider: { baseUrl: "https://gw.example.com", model: "glm-4.6", reasoningEffort: "high" },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.max-tokens-default",
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.extra-body-overrides-in-place",
      provider: { extraBody: { model: "overridden", enable_thinking: true } },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.context-editing",
      contextEditing: { triggerTokens: 30000, keepToolUses: 3, clearAtLeastTokens: 5000 },
      messages: [{ role: "user", content: "hi" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.prefix-reuse",
      cacheMode: "prefix-reuse",
      messages: [{ role: "user", content: "一" }, { role: "user", content: "合成指令" }],
      tools: [],
    },
    {
      name: "anthropic.outbound.cache-ladder",
      // 网关嫌断点多：full → minimal → off，每级一具请求体
      failSequence: [
        { status: 400, text: "cache_control: too many breakpoints" },
        { status: 400, text: "unknown field cache_control" },
      ],
      messages: [{ role: "system", content: "一" }, { role: "user", content: "hi" }],
      tools: [toolDef("a")],
    },
  ].map((entry) => ({
    ...entry,
    protocol: "anthropic-messages",
    outbound: true,
    provider: {
      baseUrl: "https://api.anthropic.com",
      model: "claude-sonnet-4-5",
      ...(entry.provider ?? {}),
    },
    chunks: sse([JSON.stringify({ type: "message_stop" })]),
  })),

  // ---- 请求头与 URL（对着 Node 实录比）----
  {
    name: "outbound.auth-bearer-default",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { apiKey: "secret" },
  },
  {
    name: "outbound.auth-style-none",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { apiKey: "secret", authStyle: "none" },
  },
  {
    name: "outbound.auth-style-api-key",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { apiKey: "secret", authStyle: "api-key" },
  },
  {
    name: "outbound.auth-style-bedrock",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { apiKey: "secret", authStyle: "bedrock-api-key" },
  },
  {
    name: "outbound.extra-headers-override",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    // 同名键覆盖内置但保留原位置；`X-Request-Id` 大小写不同 → 存在性检查不区分大小写，
    // 所以 fetchWithRetry 不会再补一个 `x-request-id`
    provider: {
      extraHeaders: {
        "content-type": "application/x-www-form-urlencoded",
        "x-custom": "1",
        "X-Request-Id": "fixed",
      },
    },
  },
  {
    name: "outbound.url-without-version",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { baseUrl: "https://api.example.com" },
  },
  {
    name: "outbound.url-v1beta-openai",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    // 带后缀的版本段：只补后缀，不再插 /v1
    provider: { baseUrl: "https://gw.example.com/v1beta/openai" },
  },
  {
    name: "outbound.url-already-suffixed",
    outbound: true,
    chunks: sse([finished("stop")]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { baseUrl: "https://api.example.com/v1/chat/completions/" },
  },
  {
    name: "responses.outbound.auth-bearer",
    protocol: "openai-responses",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "response.completed" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: { apiKey: "secret" },
  },
  {
    name: "anthropic.outbound.auth-x-api-key",
    protocol: "anthropic-messages",
    outbound: true,
    chunks: sse([JSON.stringify({ type: "message_stop" })]),
    messages: [{ role: "user", content: "hi" }],
    tools: [],
    provider: {
      baseUrl: "https://api.anthropic.com",
      model: "claude-sonnet-4-5",
      apiKey: "secret",
    },
  },

  // ---- 缓存计划（resolveCachePlan）----
  // 断点位置直接决定缓存前缀，所以单独对着 Node 验一遍。
  ...[
    { name: "plan.anthropic-native", provider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-sonnet-4-5" } },
    { name: "plan.claude-model-on-gateway", provider: { protocol: "anthropic-messages", baseUrl: "https://gateway.example.com", model: "claude-3-5" } },
    { name: "plan.qwen-by-host", provider: { protocol: "anthropic-messages", baseUrl: "https://dashscope.aliyuncs.com", model: "x" } },
    { name: "plan.qwen-by-model", provider: { protocol: "anthropic-messages", baseUrl: "https://gw.example.com", model: "qwen3-max" } },
    { name: "plan.qwq-by-model", provider: { protocol: "anthropic-messages", baseUrl: "https://gw.example.com", model: "qwq-32b" } },
    { name: "plan.unknown-anthropic-host-is-gateway", provider: { protocol: "anthropic-messages", baseUrl: "https://one-api.example.com", model: "some-model", id: "gw" } },
    { name: "plan.gateway-degraded", gatewayMinimal: true, provider: { protocol: "anthropic-messages", baseUrl: "https://one-api.example.com", model: "some-model", id: "gw" } },
    { name: "plan.unparseable-base-url", provider: { protocol: "anthropic-messages", baseUrl: "not a url", model: "x" } },
    { name: "plan.ttl-explicit-1h", provider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-x", cacheTtl: "1h" } },
    { name: "plan.ttl-auto-interactive", provider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-x", pace: "interactive" } },
    { name: "plan.ttl-auto-unstamped", provider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-x" } },
    { name: "plan.ttl-explicit-5m", provider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-x", cacheTtl: "5m" } },
    { name: "plan.ttl-1h-on-unmeasured-host", provider: { protocol: "anthropic-messages", baseUrl: "https://gw.example.com", model: "claude-x", cacheTtl: "1h" } },
    { name: "plan.responses-retention-gpt5", provider: { protocol: "openai-responses", baseUrl: "https://api.openai.com/v1", model: "gpt-5" } },
    { name: "plan.responses-retention-gpt41", provider: { protocol: "openai-responses", baseUrl: "https://api.openai.com/v1", model: "gpt-4.1-mini" } },
    { name: "plan.responses-retention-o3", provider: { protocol: "openai-responses", baseUrl: "https://api.openai.com/v1", model: "o3" } },
    { name: "plan.responses-retention-o4", provider: { protocol: "openai-responses", baseUrl: "https://api.openai.com/v1", model: "o4-mini" } },
    { name: "plan.responses-no-retention-gpt4o", provider: { protocol: "openai-responses", baseUrl: "https://api.openai.com/v1", model: "gpt-4o" } },
    { name: "plan.responses-no-retention-third-party", provider: { protocol: "openai-responses", baseUrl: "https://gw.example.com", model: "gpt-5" } },
    { name: "plan.chat-completions-has-no-breakpoints", provider: { protocol: "openai-chat-completions", baseUrl: "https://api.openai.com/v1", model: "gpt-5" } },
    { name: "plan.protocol-defaults-to-chat", provider: { baseUrl: "https://api.openai.com/v1", model: "gpt-5" } },
  ].map((entry) => ({ ...entry, plan: true, chunks: [] })),

  // ---- Anthropic 工具目录的缓存断点 ----
  // 工具目录的断点位置同样影响缓存前缀。
  ...[
    {
      name: "tools.anchor-defaults-to-last",
      planProvider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-sonnet-4-5" },
      tools: [toolDef("a"), toolDef("b"), toolDef("c")],
    },
    {
      name: "tools.explicit-anchor",
      planProvider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-sonnet-4-5" },
      tools: [toolDef("a"), toolDef("b")],
      anchor: 0,
    },
    {
      name: "tools.anchor-clamped-to-last",
      planProvider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-sonnet-4-5" },
      tools: [toolDef("a"), toolDef("b")],
      anchor: 9,
    },
    {
      name: "tools.empty",
      planProvider: { protocol: "anthropic-messages", baseUrl: "https://api.anthropic.com", model: "claude-sonnet-4-5" },
      tools: [],
    },
    {
      name: "tools.qwen-profile-never-tags",
      planProvider: { protocol: "anthropic-messages", baseUrl: "https://dashscope.aliyuncs.com", model: "qwen3-max" },
      tools: [toolDef("a")],
    },
    {
      name: "tools.one-hour-ttl",
      planProvider: {
        protocol: "anthropic-messages",
        baseUrl: "https://api.anthropic.com",
        model: "claude-x",
        cacheTtl: "1h",
      },
      tools: [toolDef("a")],
    },
    {
      name: "tools.gateway-degraded-has-no-tools-breakpoint",
      planProvider: {
        protocol: "anthropic-messages",
        baseUrl: "https://one-api.example.com",
        model: "some-model",
        id: "gw",
      },
      gatewayMinimal: true,
      tools: [toolDef("a")],
    },
  ].map((entry) => ({ ...entry, toolsOutbound: true, chunks: [] })),
];

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ protocol: "openai-chat-completions", provider, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} provider cases to meowcode-rs/fixtures/providers/cases.json`);
}

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });

  const { streamChatCompletion } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "provider.js")).href
  );
  const { streamAnthropicMessages, anthropicTools, resetProviderDegradeMemoryForTests } =
    await import(pathToFileURL(path.join(repoRoot, "dist", "agent", "anthropic.js")).href);
  const { streamResponses } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "responses.js")).href
  );
  const { resolveCachePlan, noteGatewayMinimalCache, resetGatewayCacheDegradation } =
    await import(pathToFileURL(path.join(repoRoot, "dist", "agent", "cache-profile.js")).href);

  for (const testCase of cases) {
    const protocol = testCase.protocol ?? "openai-chat-completions";
    const caseProvider = {
      ...provider,
      // 顶层 protocol 先落进 provider（Node 的 streamChatCompletion 读的是 provider.protocol）
      ...(testCase.protocol ? { protocol: testCase.protocol } : {}),
      ...(testCase.provider ?? {}),
    };
    // anthropic 的降级记忆是模块级的（生产语义）：每个用例前归零，否则降级用例会污染后续用例
    if (protocol === "anthropic-messages") resetProviderDegradeMemoryForTests();
    if (testCase.gatewayMinimal) noteGatewayMinimalCache(caseProvider.id);

    // 工具目录用例：按计划打 cache_control，不发请求
    if (testCase.toolsOutbound) {
      resetGatewayCacheDegradation();
      if (testCase.gatewayMinimal) noteGatewayMinimalCache(testCase.planProvider.id);
      const plan = resolveCachePlan(testCase.planProvider);
      const tools = anthropicTools(testCase.tools, plan, testCase.anchor);
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ tools: JSON.parse(JSON.stringify(tools)) }, null, 2)}\n`,
        "utf8",
      );
      continue;
    }

    // 缓存计划用例：不发请求，直接问 Node 的 resolveCachePlan
    if (testCase.plan) {
      resetGatewayCacheDegradation();
      if (testCase.gatewayMinimal) noteGatewayMinimalCache(caseProvider.id);
      const plan = resolveCachePlan(caseProvider);
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ plan: JSON.parse(JSON.stringify(plan)) }, null, 2)}\n`,
        "utf8",
      );
      continue;
    }

    const chunks = testCase.chunks.map((base64) => Buffer.from(base64, "base64"));
    // 出站用例要逐字段对齐 Node 发出去的 body / URL / 头，所以都抓下来
    let sentBody = null;
    let firstBody = null;
    const sentBodies = [];
    const sentUrls = [];
    const sentHeaders = [];
    let callCount = 0;
    // 失败序列：链失效 / 缓存降级阶梯（每级一具请求体）
    const failures = testCase.failSequence ?? [];
    globalThis.fetch = async (url, init) => {
      const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;
      if (firstBody === null) firstBody = body;
      sentBody = body;
      sentBodies.push(body);
      sentUrls.push(String(url));
      // 每次尝试的 x-request-id 是随机 UUID：归一化掉才能逐字比。
      // 只认精确键名——用户自己配的 `X-Request-Id` 是另一个键，值要留着
      const headers = {};
      for (const [key, value] of Object.entries(init?.headers ?? {})) {
        headers[key] = key === "x-request-id" ? "<request-id>" : value;
      }
      sentHeaders.push(headers);
      const failure = failures[callCount];
      callCount += 1;
      // 链失效用例：首次请求直接拒掉，让 Node 走全量重发
      if (testCase.failFirstWith && callCount === 1) {
        return new Response("", { status: testCase.failFirstWith });
      }
      if (failure) return new Response(failure.text ?? "", { status: failure.status });
      const stream = new ReadableStream({
        start(controller) {
          for (const chunk of chunks) controller.enqueue(new Uint8Array(chunk));
          controller.close();
        },
      });
      return new Response(stream, { status: 200, headers: { "content-type": "text/event-stream" } });
    };

    const caseMessages = testCase.messages ?? [{ role: "user", content: "hi" }];
    const caseTools = testCase.tools ?? [];

    // 三个协议的 streamer 选项形状各不相同
    const run = () => {
      if (protocol === "anthropic-messages") {
        if (testCase.outbound) {
          // 出站走真实调用路径：toAnthropicMessages / anthropicTools / buildBody 都由 Node 算
          return streamChatCompletion({
            provider: caseProvider,
            messages: caseMessages,
            tools: caseTools,
            ...(testCase.toolChoice ? { toolChoice: testCase.toolChoice } : {}),
            ...(testCase.toolCacheAnchor !== undefined
              ? { toolCacheAnchor: testCase.toolCacheAnchor }
              : {}),
            ...(testCase.cacheMode ? { cacheMode: testCase.cacheMode } : {}),
            ...(testCase.contextEditing ? { contextEditing: testCase.contextEditing } : {}),
            onDelta: () => undefined,
          });
        }
        return streamAnthropicMessages({
          url: "https://api.anthropic.com/v1/messages",
          model: provider.model,
          system: [],
          messages: [{ role: "user", content: "hi" }],
          tools: [],
          onDelta: () => undefined,
        });
      }
      if (protocol === "openai-responses") {
        if (testCase.outbound) {
          // 出站走真实调用路径：instructions / input / tools / retention 都由 Node 自己算
          return streamChatCompletion({
            provider: caseProvider,
            messages: caseMessages,
            tools: caseTools,
            ...(testCase.toolChoice ? { toolChoice: testCase.toolChoice } : {}),
            onDelta: () => undefined,
          });
        }
        return streamResponses({
          url: "https://api.example.com/v1/responses",
          model: provider.model,
          instructions: "be brief",
          input: [{ role: "user", content: "hi" }],
          tools: [],
          onDelta: () => undefined,
          // 只有给了 incremental 才算增量链，才会回传 responseId
          ...(testCase.incremental ? { incremental: testCase.incremental } : {}),
        });
      }
      return streamChatCompletion({
        provider: caseProvider,
        messages: caseMessages,
        tools: caseTools,
        ...(testCase.toolChoice ? { toolChoice: testCase.toolChoice } : {}),
        onDelta: () => undefined,
      });
    };

    let recorded;
    try {
      const result = await run();
      recorded = { outcome: JSON.parse(JSON.stringify(result)) };
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      // 两类：服务商在流里报的错，与「流没结束」
      recorded = message.includes("ended before completion")
        ? { error: "incomplete" }
        : { error: "provider", message };
    }
    // 出站用例额外记下 Node 实际发出的请求体、URL 与头
    if (testCase.outbound) {
      recorded.request = sentBody;
      // 链被拒时记两具：先增量（firstRequest）后全量（request）
      if (testCase.failFirstWith) recorded.firstRequest = firstBody;
      // 每一具尝试（降级阶梯 / 链失效回落）都留一份
      recorded.requests = sentBodies;
      recorded.urls = sentUrls;
      recorded.headersList = sentHeaders;
    }
    await writeFile(
      path.join(recordings, `${testCase.name}.json`),
      `${JSON.stringify(recorded, null, 2)}\n`,
      "utf8",
    );
  }
  console.log(`recorded ${cases.length} provider cases to meowcode-rs/fixtures/providers/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-provider-contract.mjs <write|record>");
  process.exitCode = 1;
}
