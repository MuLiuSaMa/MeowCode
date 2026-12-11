#!/usr/bin/env node
/**
 * 流式增量契约（`meowcode-rs/fixtures/stream/`）。
 *
 *   node scripts/rust-stream-contract.mjs write     重写用例表 `cases.json`
 *   node scripts/rust-stream-contract.mjs record    用 Node 三个协议的真实 streamer 跑每个用例，
 *                                                   把增量回调序列与最终结果录到 `node/<name>.json`
 *
 * 与 `rust-provider-contract.mjs` 的分工：那边钉「一段流最终是什么」，这边钉「流**进行中**
 * 按什么顺序回调什么」——回合循环的事件、半截检查点、流中提前执行只读工具、实时用量都吃这条
 * 序列。两边都走真实解析路径（`streamChatCompletion` 按 provider.protocol 分派），`fetch`
 * 被桩成只回放录制的 SSE 分块，不发真实网络。
 *
 * 录制口径：
 * - 每个回调归一成一个 JSON 对象：thinking / text / tool_progress / tool_call_complete /
 *   usage；流正常结束后补一条 finished（`reason` = 最终结果的 `finishReason`）。
 * - `Date.now` 钉成 0：anthropic 的实时用量按 32 token + 250ms 节流，回放里帧之间没有时间
 *   流逝，Rust 侧用同样的常数时钟，序列才可复现。
 * - 帧内错误（`error.message` / `response.failed`）与「没有终态帧」分别落成
 *   `error: "provider"` + `message` 与 `error: "incomplete"`；出错前已经回调过的增量照常保留。
 */
import { mkdir, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "stream");
const recordingsDir = path.join(fixturesDir, "node");

const provider = {
  id: "contract",
  name: "Contract",
  protocol: "openai-chat-completions",
  baseUrl: "https://api.example.com/v1",
  apiKey: "contract-key",
  model: "contract-model",
  contextWindow: 128_000,
  maxTokens: 4_096,
};

/** 把若干 `data: …` 行拼成 SSE 文本，再按给定切点切成 base64 分块。 */
function sse(frames, { done = true, cutAt = [] } = {}) {
  const lines = frames.map((frame) => `data: ${typeof frame === "string" ? frame : JSON.stringify(frame)}\n\n`);
  if (done) lines.push("data: [DONE]\n\n");
  return toChunks(lines.join(""), cutAt);
}

function toChunks(text, cutAt = []) {
  const bytes = Buffer.from(text, "utf8");
  const cuts = [0, ...cutAt.filter((at) => at > 0 && at < bytes.length), bytes.length];
  const chunks = [];
  for (let index = 0; index + 1 < cuts.length; index += 1) {
    const slice = bytes.subarray(cuts[index], cuts[index + 1]);
    if (slice.length) chunks.push(slice.toString("base64"));
  }
  return chunks;
}

const delta = (object) => ({ choices: [{ delta: object }] });
const finished = (reason, extra = {}) => ({ choices: [{ delta: {}, finish_reason: reason }], ...extra });
const anthropic = (object) => object;
const responses = (object) => object;

const cases = [
  // ---- openai-chat-completions ----
  {
    name: "chat.text-and-thinking",
    chunks: sse([
      delta({ role: "assistant" }),
      delta({ reasoning_content: "想" }),
      // 部分网关用 reasoning 这个名字；`??` 链要能回落到它。
      // 同一帧里思考和正文都有：回调顺序是 onThinking → onDelta。
      delta({ reasoning_content: null, reasoning: "法", content: "答" }),
      delta({ content: "。" }),
      finished("stop", { usage: { prompt_tokens: 10, completion_tokens: 2, total_tokens: 12 } }),
    ]),
  },
  {
    name: "chat.tool-progress-and-complete",
    chunks: sse([
      delta({ tool_calls: [{ index: 1, id: "b", function: { name: "second", arguments: '{"y":' } }] }),
      delta({ tool_calls: [{ index: 0, id: "a", function: { name: "first", arguments: '{"path":"src/a.rs"' } }] }),
      delta({ tool_calls: [{ index: 0, function: { arguments: "}" } }] }),
      finished("tool_calls"),
    ]),
  },
  {
    name: "chat.usage-live-samples",
    chunks: sse([
      // 同一帧里用量与正文都有：onUsage 在 onDelta 之前（用量先于 choices 解析）
      {
        choices: [{ delta: { content: "x" } }],
        usage: {
          prompt_tokens: 100,
          completion_tokens: 1,
          prompt_tokens_details: { cached_tokens: 150 },
        },
      },
      {
        choices: [{ delta: { content: "y" } }],
        usage: {
          prompt_tokens: 100,
          completion_tokens: 20,
          prompt_tokens_details: { cached_tokens: 40 },
        },
      },
      finished("stop"),
    ]),
  },
  {
    name: "chat.progress-512-gate",
    chunks: sse([
      delta({ tool_calls: [{ index: 0, id: "a", function: { name: "read_file", arguments: "x".repeat(600) } }] }),
      // 同一个 key 下只增长 10 个字符：不到 512 的闸门，不再发进度
      delta({ tool_calls: [{ index: 0, function: { arguments: "y".repeat(10) } }] }),
      finished("tool_calls"),
    ]),
  },
  {
    name: "chat.done-without-finish-reason",
    // 只看 [DONE] 收尾、没有 finish_reason 的网关：流成功，但结果不带 finishReason
    chunks: sse([delta({ content: "x" })]),
  },
  {
    name: "chat.skips-malformed-and-empty",
    chunks: sse([
      "{not json",
      delta({ content: "" }),
      { choices: [] },
      delta({ content: "ok" }),
      finished("stop"),
    ]),
  },
  {
    name: "chat.error-frame",
    chunks: sse([
      delta({ content: "x" }),
      { error: { message: "boom" } },
      // Node 在回调里直接 throw，后面的帧不会再处理
      delta({ content: "ignored" }),
    ]),
  },
  {
    name: "chat.incomplete-without-terminal",
    chunks: sse([delta({ content: "x" })], { done: false }),
  },

  // ---- anthropic-messages ----
  {
    name: "anthropic.thinking-text-usage",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({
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
      anthropic({ type: "content_block_start", index: 0, content_block: { type: "thinking", thinking: "" } }),
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "想" } }),
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "signature_delta", signature: "sig" } }),
      anthropic({ type: "content_block_delta", index: 1, delta: { type: "text_delta", text: "答" } }),
      anthropic({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 } }),
      anthropic({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.tool-use-by-index",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "message_start", message: { usage: { input_tokens: 10, output_tokens: 1 } } }),
      anthropic({ type: "content_block_start", index: 1, content_block: { type: "tool_use", id: "b", name: "second" } }),
      anthropic({ type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "a", name: "first" } }),
      anthropic({
        type: "content_block_delta",
        index: 0,
        delta: { type: "input_json_delta", partial_json: '{"path":"a.txt"' },
      }),
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: "}" } }),
      anthropic({ type: "message_delta", delta: { stop_reason: "tool_use" } }),
      anthropic({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.usage-metadata-change",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "message_start", message: { usage: { input_tokens: 10, output_tokens: 1 } } }),
      // 输入变化不受 32 token / 250ms 的输出节流影响，立刻发一帧新用量
      anthropic({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { input_tokens: 20, output_tokens: 1 } }),
      anthropic({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.stop-reason-max-tokens",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "x" } }),
      anthropic({ type: "message_delta", delta: { stop_reason: "max_tokens" } }),
      anthropic({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.redacted-thinking",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "content_block_start", index: 0, content_block: { type: "redacted_thinking", data: "enc" } }),
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "hidden" } }),
      anthropic({ type: "message_stop" }),
    ]),
  },
  {
    name: "anthropic.error-frame",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "x" } }),
      { type: "error", error: { type: "overloaded_error", message: "overloaded" } },
    ]),
  },
  {
    name: "anthropic.incomplete-without-terminal",
    protocol: "anthropic-messages",
    chunks: sse([
      anthropic({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "x" } }),
    ], { done: false }),
  },

  // ---- openai-responses ----
  {
    name: "responses.thinking-text-usage",
    protocol: "openai-responses",
    chunks: sse([
      responses({ type: "response.reasoning_summary_text.delta", delta: "想" }),
      // 原始 reasoning 只算「有进展」，不进结果/callback
      responses({ type: "response.reasoning_text.delta", delta: "raw" }),
      responses({ type: "response.output_text.delta", delta: "答" }),
      responses({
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
      responses({ type: "response.output_item.added", item: { type: "function_call", call_id: "c1", name: "f" } }),
      responses({ type: "response.function_call_arguments.delta", delta: '{"k":' }),
      responses({ type: "response.function_call_arguments.delta", delta: "1}" }),
      responses({
        type: "response.output_item.done",
        item: { type: "function_call", call_id: "c1", name: "f", arguments: '{"k":1}' },
      }),
      responses({ type: "response.completed" }),
    ]),
  },
  {
    name: "responses.two-calls-delta-targets-last",
    protocol: "openai-responses",
    chunks: sse([
      responses({ type: "response.output_item.added", item: { type: "function_call", call_id: "c1", name: "first" } }),
      responses({ type: "response.output_item.added", item: { type: "function_call", call_id: "c2", name: "second" } }),
      // 参数增量只加到最后插入的那条调用
      responses({ type: "response.function_call_arguments.delta", delta: "{}" }),
      responses({ type: "response.completed" }),
    ]),
  },
  {
    name: "responses.completed-output-fallback",
    protocol: "openai-responses",
    chunks: sse([
      responses({
        type: "response.completed",
        response: {
          output: [{ type: "function_call", call_id: "c1", name: "f", arguments: "{}" }],
          usage: { input_tokens: 10, output_tokens: 2 },
        },
      }),
    ]),
  },
  {
    name: "responses.failed",
    protocol: "openai-responses",
    chunks: sse([
      responses({ type: "response.output_text.delta", delta: "x" }),
      responses({ type: "response.failed" }),
    ]),
  },
  {
    name: "responses.incomplete-max-output-tokens",
    protocol: "openai-responses",
    chunks: sse([
      responses({
        type: "response.incomplete",
        response: { incomplete_details: { reason: "max_output_tokens" } },
      }),
    ]),
  },
  {
    name: "responses.incremental-response-id",
    protocol: "openai-responses",
    incremental: true,
    chunks: sse([
      responses({ type: "response.output_text.delta", delta: "x" }),
      responses({ type: "response.completed", response: { id: "resp_1" } }),
    ]),
  },
];

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ provider, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} stream cases to meowcode-rs/fixtures/stream/cases.json`);
}

/** 回调 → 契约 chunk。键序固定，Rust 侧 `StreamChunk::to_json` 同序。 */
function normalize(events) {
  const onThinking = (delta) => events.push({ type: "thinking", delta });
  const onDelta = (delta) => events.push({ type: "text", delta });
  const onUsage = (usage) => events.push({ type: "usage", usage: JSON.parse(JSON.stringify(usage)) });
  const onToolCall = (progress) => {
    const chunk = { type: "tool_progress", count: progress.count };
    if (progress.tool) chunk.tool = progress.tool;
    if (progress.names?.length) chunk.names = [...progress.names];
    if (progress.path) chunk.path = progress.path;
    chunk.chars = progress.chars;
    events.push(chunk);
  };
  const onToolCallComplete = (call) =>
    events.push({ type: "tool_call_complete", call: JSON.parse(JSON.stringify(call)) });
  return { onThinking, onDelta, onUsage, onToolCall, onToolCallComplete };
}

async function record() {
  const { streamChatCompletion } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "provider.js")).href
  );

  await rm(recordingsDir, { recursive: true, force: true });
  await mkdir(recordingsDir, { recursive: true });

  // anthropic 的实时用量节流吃墙钟；回放里帧之间没有时间流逝，钉成常数才可复现。
  Date.now = () => 0;

  for (const testCase of cases) {
    const protocol = testCase.protocol ?? "openai-chat-completions";
    const caseProvider = {
      ...provider,
      protocol,
      ...(testCase.incremental ? { incremental: {} } : {}),
    };
    const chunks = testCase.chunks.map((base64) => Buffer.from(base64, "base64"));

    globalThis.fetch = async () => {
      const stream = new ReadableStream({
        start(controller) {
          for (const chunk of chunks) controller.enqueue(new Uint8Array(chunk));
          controller.close();
        },
      });
      return new Response(stream, { status: 200, headers: { "content-type": "text/event-stream" } });
    };

    const events = [];
    const callbacks = normalize(events);
    let recorded;
    try {
      const result = await streamChatCompletion({
        provider: caseProvider,
        messages: [{ role: "user", content: "hi" }],
        tools: [],
        ...callbacks,
      });
      events.push({
        type: "finished",
        ...(result.finishReason ? { reason: result.finishReason } : {}),
      });
      recorded = {
        chunks: events.map((event) => JSON.stringify(event)),
        outcome: JSON.parse(JSON.stringify(result)),
      };
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      recorded = {
        chunks: events.map((event) => JSON.stringify(event)),
        ...(message.includes("ended before completion")
          ? { error: "incomplete" }
          : { error: "provider", message }),
      };
    }
    await writeFile(
      path.join(recordingsDir, `${testCase.name}.json`),
      `${JSON.stringify(recorded, null, 2)}\n`,
      "utf8",
    );
  }
  console.log(`recorded ${cases.length} stream cases to meowcode-rs/fixtures/stream/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-stream-contract.mjs <write|record>");
  process.exitCode = 1;
}
