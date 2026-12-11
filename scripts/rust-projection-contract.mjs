#!/usr/bin/env node
/**
 * 请求投影契约（↔ `src/agent/request-projection.ts`）。
 *
 * `projectUserImages` / `projectUserDocuments` / `projectAnthropicThinking` /
 * `projectAttachmentsHysteresis` / `projectForMainPath` / `projectForRequest` /
 * `retainedThinkingBoundary` / `stripThinkingBefore` 与四个常量都在 Node 侧直接跑，
 * 输入输出逐字节落盘；Rust 的 `meow-context/src/projection.rs` 必须逐字节复现
 * （`meow-context/tests/projection.rs`）。
 *
 * 工具输出抽尾（`shrinkToolOutputs` / `collectOldToolOutputs`，↔
 * `src/agent/context.ts`）与投影共用同一张表：两者的边界（附件说明与省略标注
 * 拼在同一条正文里、正文恰好卡在上限、媒体与落盘 locator 同时出现）互相咬合，
 * 分两张表会漏掉中间态。这两类用例由 `meow-context/tests/projection_edges.rs`
 * 回放，投影类用例由 `projection.rs` 回放。
 *
 *   node scripts/rust-projection-contract.mjs record
 *   node scripts/rust-projection-contract.mjs check
 *
 * fixtures 位置：meowcode-rs/fixtures/projection/cases.json
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = path.join(root, "meowcode-rs", "fixtures", "projection");
const mod = await import(
  pathToFileURL(path.join(root, "dist", "agent", "request-projection.js")).href
);
const contextMod = await import(
  pathToFileURL(path.join(root, "dist", "agent", "context.js")).href
);

const image = (size) => ({ data: "a".repeat(size), mimeType: "image/png" });
const document = (size) => ({ data: "b".repeat(size), name: "spec.pdf" });

const corpus = [
  {
    role: "user",
    content: "look at this",
    images: [image(6), image(6)],
    documents: [document(10)],
  },
  { role: "assistant", content: "ok", anthropic_thinking: [{ text: "t1" }] },
  {
    role: "tool",
    content: "1: hello",
    tool_call_id: "call_1",
    name: "read_file",
  },
  // 注入的提示不算真实 user 回合（thinking 切点不能落在它上面）
  { role: "user", content: "k: N/A\n[plan] step 1" },
  {
    role: "user",
    content: "",
    images: [image(4)],
    documents: [document(3), document(3)],
  },
  { role: "assistant", content: "second", anthropic_thinking: [{ text: "t2" }] },
  {
    role: "user",
    content: "again",
    images: [image(5)],
  },
  { role: "assistant", content: "third", anthropic_thinking: [{ text: "t3" }] },
  {
    role: "user",
    content: "",
    images: [image(7)],
    documents: [document(8)],
  },
];

/** 两条都带图：old 被裁掉、next 留下——「正文怎么和说明拼接」的最小舞台。 */
const twoImageTurns = (oldContent) => [
  { role: "user", content: oldContent, images: [image(6), image(6)] },
  { role: "user", content: "next", images: [image(4)] },
];

const toolCall = (id, name) => ({
  role: "assistant",
  content: null,
  tool_calls: [{ id, type: "function", function: { name, arguments: "{}" } }],
});

/** 抽尾用例的最小单元：一条旧 assistant(tool_calls) + 它的工具结果。 */
const toolUnit = (toolMessage, name = "read_file") => [
  toolCall("c1", name),
  { role: "tool", tool_call_id: "c1", name, ...toolMessage },
];

const longOutput = "x".repeat(4000);

const cases = [
  { name: "constants", kind: "constants", input: {} },
  { name: "images.keep-default", kind: "images", input: { messages: corpus } },
  { name: "images.keep-one", kind: "images", input: { messages: corpus, keep: 1 } },
  { name: "images.keep-zero", kind: "images", input: { messages: corpus, keep: 0 } },
  { name: "documents.keep-default", kind: "documents", input: { messages: corpus } },
  { name: "documents.keep-two", kind: "documents", input: { messages: corpus, keep: 2 } },
  {
    name: "thinking.keep-default",
    kind: "thinking",
    input: { messages: corpus },
  },
  {
    name: "thinking.keep-two",
    kind: "thinking",
    input: { messages: corpus, keepTurns: 2 },
  },
  {
    name: "hysteresis.images-trigger-20-target-10",
    kind: "hysteresis",
    input: { messages: corpus, field: "images", trigger: 20, target: 10 },
  },
  {
    name: "hysteresis.documents-trigger-20-target-10",
    kind: "hysteresis",
    input: { messages: corpus, field: "documents", trigger: 20, target: 10 },
  },
  {
    name: "hysteresis.images-below-trigger",
    kind: "hysteresis",
    input: { messages: corpus, field: "images", trigger: 10_000, target: 5_000 },
  },
  {
    name: "hysteresis.images-target-ge-trigger",
    kind: "hysteresis",
    input: { messages: corpus, field: "images", trigger: 20, target: 20 },
  },
  { name: "main-path.default", kind: "mainPath", input: { messages: corpus } },
  {
    name: "request.openai",
    kind: "request",
    input: { messages: corpus, provider: { protocol: "openai-chat-completions" } },
  },
  {
    name: "request.anthropic",
    kind: "request",
    input: { messages: corpus, provider: { protocol: "anthropic-messages" } },
  },
  {
    name: "request.anthropic-explicit",
    kind: "request",
    input: {
      messages: corpus,
      provider: { protocol: "anthropic-messages" },
      options: { keepUserImageMessages: 1, keepThinkingUserTurns: 2 },
    },
  },
  { name: "request.no-provider", kind: "request", input: { messages: corpus } },
  {
    name: "strip.from-third",
    kind: "strip",
    input: { messages: corpus, keepFrom: 3 },
  },
  { name: "strip.from-zero", kind: "strip", input: { messages: corpus, keepFrom: 0 } },
  {
    name: "boundary.corpus",
    kind: "boundary",
    input: { messages: corpus },
  },
  {
    name: "boundary.no-real-user",
    kind: "boundary",
    input: {
      messages: [
        { role: "user", content: "Runtime context: injected" },
        { role: "assistant", content: "ok", anthropic_thinking: [{ text: "t" }] },
      ],
    },
  },

  // ---- 附件投影的边界 ----
  // 只有一条带附件消息：保留集合等于全部，投影是恒等（不能平白改写正文）。
  {
    name: "images.single-attachment-message",
    kind: "images",
    input: { messages: [{ role: "user", content: "only shot", images: [image(9)] }] },
  },
  // 纯空白正文：`content.trim()` 为空 → 正文整体被说明替换，不留空行。
  {
    name: "images.whitespace-content",
    kind: "images",
    input: { messages: twoImageTurns("  \n\t "), keep: 1 },
  },
  // 正文两端带空白：拼接用的是**未 trim 的原文**（与「是否为空」的判定分开）。
  {
    name: "images.content-surrounding-whitespace",
    kind: "images",
    input: { messages: twoImageTurns("hello   \n"), keep: 1 },
  },
  // `images: []` 与「没有 images 字段」同义：不进入保留窗口的计数。
  {
    name: "images.empty-array-ignored",
    kind: "images",
    input: {
      messages: [
        { role: "user", content: "no shot yet", images: [] },
        { role: "user", content: "shot", images: [image(4)] },
      ],
      keep: 1,
    },
  },
  // 图片投影不碰 documents：同一条消息里的文档原样留下，只去掉 images。
  {
    name: "images.mixed-attachments-keep-documents",
    kind: "images",
    input: {
      messages: [
        {
          role: "user",
          content: "spec",
          images: [image(6)],
          documents: [document(5)],
        },
        { role: "user", content: "shot", images: [image(4)] },
      ],
      keep: 1,
    },
  },
  // 注入的提示照样被图片投影裁掉：只有 thinking 切点才豁免注入消息。
  {
    name: "images.injected-message-with-attachment",
    kind: "images",
    input: {
      messages: [
        { role: "user", content: "[plan] look", images: [image(6)] },
        { role: "user", content: "real", images: [image(4)] },
      ],
      keep: 1,
    },
  },
  // `keep <= 0` 的守卫（不只是 == 0）：负数按「关掉投影」处理。四条带图消息才能把
  // 「当成缺省 3」和「关掉」区分开 —— 两条消息时两种解释都返回原数组。
  {
    name: "images.keep-negative",
    kind: "images",
    input: {
      messages: [
        { role: "user", content: "one", images: [image(4)] },
        { role: "user", content: "two", images: [image(4)] },
        { role: "user", content: "three", images: [image(4)] },
        { role: "user", content: "four", images: [image(4)] },
      ],
      keep: -1,
    },
  },

  // ---- 滞回投影的边界 ----
  // `data` 缺失 / 为空 / 非字符串的项不计字节：整条不进 carrier，总量不到触发线。
  {
    name: "hysteresis.missing-attachment-data",
    kind: "hysteresis",
    input: {
      messages: [
        {
          role: "user",
          content: "a",
          images: [{ mimeType: "image/png" }, { data: "", mimeType: "image/png" }],
        },
        { role: "user", content: "b", images: [{ data: null }] },
        { role: "user", content: "c", images: [image(50)] },
      ],
      field: "images",
      trigger: 40,
      target: 20,
    },
  },
  // 省略说明里的数量是附件**数组长度**，不是贡献了字节的项数。
  {
    name: "hysteresis.partial-data-note-counts-array",
    kind: "hysteresis",
    input: {
      messages: [
        {
          role: "user",
          content: "",
          images: [image(50), { mimeType: "image/png" }],
        },
        { role: "user", content: "new", images: [image(30)] },
      ],
      field: "images",
      trigger: 40,
      target: 20,
    },
  },
  // 总量**正好等于**触发线：`total <= trigger`，一刀不裁。
  {
    name: "hysteresis.exactly-at-trigger",
    kind: "hysteresis",
    input: {
      messages: [
        { role: "user", content: "a", images: [image(30)] },
        { role: "user", content: "b", images: [image(30)] },
      ],
      field: "images",
      trigger: 60,
      target: 40,
    },
  },
  // 唯一的附件消息单独超目标线：仍保留（cut 不会越过最后一条）。
  {
    name: "hysteresis.single-message-above-target",
    kind: "hysteresis",
    input: {
      messages: [{ role: "user", content: "a", images: [image(100)] }],
      field: "images",
      trigger: 40,
      target: 10,
    },
  },
  // 文档口径的说明文案不同（没有 "to save context"），纯空白正文同样只剩说明。
  {
    name: "hysteresis.documents-whitespace-content",
    kind: "hysteresis",
    input: {
      messages: [
        {
          role: "user",
          content: "  \n ",
          documents: [document(40), document(40)],
        },
        { role: "user", content: "next", documents: [document(30)] },
      ],
      field: "documents",
      trigger: 50,
      target: 20,
    },
  },
  // 滞回路径同样保留未 trim 的正文再拼说明。
  {
    name: "hysteresis.content-surrounding-whitespace",
    kind: "hysteresis",
    input: {
      messages: [
        { role: "user", content: "hi  \n", images: [image(50)] },
        { role: "user", content: "next", images: [image(30)] },
      ],
      field: "images",
      trigger: 40,
      target: 20,
    },
  },
  // 主路径：图片说明在前、文档说明在后，两条说明会叠在同一条正文上。
  {
    name: "request.notes-stack-on-same-message",
    kind: "request",
    input: {
      messages: [
        {
          role: "user",
          content: "first spec",
          images: [image(6)],
          documents: [document(5)],
        },
        { role: "assistant", content: "ok" },
        {
          role: "user",
          content: "second spec",
          images: [image(6)],
          documents: [document(5)],
        },
      ],
      provider: { protocol: "openai-chat-completions" },
      options: { keepUserImageMessages: 1, keepUserDocumentMessages: 1 },
    },
  },

  // ---- thinking 切点的边界 ----
  // 空数组的 thinking 与没有 thinking 同义：整键原样保留，不被裁剪也不会被删。
  {
    name: "thinking.empty-array-untouched",
    kind: "thinking",
    input: {
      messages: [
        { role: "user", content: "one" },
        { role: "assistant", content: "a1", anthropic_thinking: [] },
        { role: "user", content: "two" },
        { role: "assistant", content: "a2", anthropic_thinking: [{ text: "t2" }] },
      ],
      keepTurns: 1,
    },
  },
  // 切点跳过注入提示：`[plan]` 不算真实回合，切点落在它之前的那条真实 user 上。
  {
    name: "thinking.boundary-skips-injected",
    kind: "thinking",
    input: {
      messages: [
        { role: "user", content: "earlier", images: [] },
        { role: "assistant", content: "a1", anthropic_thinking: [{ text: "t1" }] },
        { role: "user", content: "now" },
        { role: "user", content: "[plan] injected step" },
        { role: "assistant", content: "a2", anthropic_thinking: [{ text: "t2" }] },
      ],
      keepTurns: 1,
    },
  },
  // 全是注入消息：没有真实回合 → 恒等返回。
  {
    name: "thinking.all-users-injected",
    kind: "thinking",
    input: {
      messages: [
        { role: "user", content: "[plan] only" },
        { role: "assistant", content: "a1", anthropic_thinking: [{ text: "t1" }] },
      ],
      keepTurns: 1,
    },
  },
  // keepTurns=0 被 `Math.max(1, ...)` 抬回 1；负数同理。
  {
    name: "thinking.keep-zero-clamps-to-one",
    kind: "thinking",
    input: {
      messages: [
        { role: "user", content: "one" },
        { role: "assistant", content: "a1", anthropic_thinking: [{ text: "t1" }] },
        { role: "user", content: "two" },
        { role: "assistant", content: "a2", anthropic_thinking: [{ text: "t2" }] },
      ],
      keepTurns: 0,
    },
  },
  // 前缀判定是 startsWith 原文：前导空格会让 "[plan]" 变成真实用户回合。
  {
    name: "thinking.leading-space-plan-is-real-user",
    kind: "thinking",
    input: {
      messages: [
        { role: "user", content: " [plan] not injected" },
        { role: "assistant", content: "a1", anthropic_thinking: [{ text: "t1" }] },
        { role: "user", content: "two" },
      ],
      keepTurns: 1,
    },
  },
  // 保留段以真实 user 开头：切点为 0（不剥任何 thinking）。
  {
    name: "boundary.at-zero",
    kind: "boundary",
    input: {
      messages: [
        { role: "user", content: "one" },
        { role: "assistant", content: "a1", anthropic_thinking: [{ text: "t1" }] },
      ],
    },
  },

  // ---- 工具输出抽尾的边界（由 projection_edges.rs 回放）----
  // 图片与文档同时被丢：两条说明按 images → documents 的顺序用 "; " 连成一条。
  {
    name: "shrink.images-and-documents-dropped",
    kind: "shrink",
    input: {
      messages: toolUnit({
        content: longOutput,
        images: [image(4)],
        documents: [document(4)],
      }),
      options: { keepRecentUnits: 0 },
    },
  },
  // 正文为空、只靠附件才算「可抽尾」：结果正文以说明前的空格开头。
  {
    name: "shrink.empty-content-with-images",
    kind: "shrink",
    input: {
      messages: toolUnit({ content: "", images: [image(4)] }, "view_image"),
      options: { keepRecentUnits: 0 },
    },
  },
  // 落盘 locator + 图片 + 文档：三段说明共用同一个 "; " 连接与同一份预算。
  {
    name: "shrink.spilled-with-media",
    kind: "shrink",
    input: {
      messages: toolUnit({
        content: longOutput,
        images: [image(4)],
        documents: [document(4)],
      }),
      options: { keepRecentUnits: 0, spilled: { c1: ".meow/spill/c1.txt" } },
    },
  },
  // 省略标注本身比余量还长时，摘录会越过 maxChars —— 上限只对「标注外的正文」生效。
  {
    name: "shrink.marker-pushes-past-cap",
    kind: "shrink",
    input: {
      messages: toolUnit({ content: "y".repeat(400) }),
      options: { keepRecentUnits: 0, maxChars: 200 },
    },
  },
  // 抽尾后总长**正好等于**上限：头 165 + 尾 105 + 标注 30（四位数省略量）= 300。
  {
    name: "shrink.excerpt-lands-exactly-on-cap",
    kind: "shrink",
    input: {
      messages: toolUnit({ content: "z".repeat(1270) }),
      options: { keepRecentUnits: 0, maxChars: 300 },
    },
  },
  // 所有可抽尾输出都在逐字保留的单元里：changed=false，原样返回。
  {
    name: "shrink.only-kept-units",
    kind: "shrink",
    input: {
      messages: toolUnit({ content: longOutput }),
      options: {},
    },
  },
  // 只有媒体、正文为空：靠 images 入选，工具名缺省成 "tool"。
  {
    name: "collect.media-only-default-tool-name",
    kind: "collect",
    input: {
      messages: [
        toolCall("c1", "view_image"),
        {
          role: "tool",
          content: "",
          tool_call_id: "c1",
          images: [image(4)],
          documents: [document(4)],
        },
        { role: "user", content: "x" },
        { role: "assistant", content: "y" },
      ],
      options: {},
    },
  },
];

function run(testCase) {
  switch (testCase.kind) {
    case "constants":
      return {
        MAX_USER_IMAGE_MESSAGES_IN_CONTEXT: mod.MAX_USER_IMAGE_MESSAGES_IN_CONTEXT,
        MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT: mod.MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT,
        KEEP_THINKING_USER_TURNS: mod.KEEP_THINKING_USER_TURNS,
        ATTACHMENT_HYSTERESIS_TRIGGER_BYTES: mod.ATTACHMENT_HYSTERESIS_TRIGGER_BYTES,
        ATTACHMENT_HYSTERESIS_TARGET_BYTES: mod.ATTACHMENT_HYSTERESIS_TARGET_BYTES,
      };
    case "images":
      return mod.projectUserImages(testCase.input.messages, testCase.input.keep);
    case "documents":
      return mod.projectUserDocuments(testCase.input.messages, testCase.input.keep);
    case "thinking":
      return mod.projectAnthropicThinking(
        testCase.input.messages,
        testCase.input.keepTurns,
      );
    case "hysteresis":
      return mod.projectAttachmentsHysteresis(
        testCase.input.messages,
        testCase.input.field,
        testCase.input.trigger,
        testCase.input.target,
      );
    case "mainPath":
      return mod.projectForMainPath(testCase.input.messages);
    case "request":
      return mod.projectForRequest(
        testCase.input.messages,
        testCase.input.provider ?? null,
        testCase.input.options ?? {},
      );
    case "strip":
      return mod.stripThinkingBefore(testCase.input.messages, testCase.input.keepFrom);
    case "boundary":
      return mod.retainedThinkingBoundary(testCase.input.messages);
    case "shrink": {
      // fixture 里的 spilled 是普通对象（JSON 没有 Map），这里还原成 Map。
      const options = testCase.input.options ?? {};
      const spilled = options.spilled
        ? new Map(Object.entries(options.spilled))
        : undefined;
      return contextMod.shrinkToolOutputs(testCase.input.messages, { ...options, spilled });
    }
    case "collect":
      return contextMod.collectOldToolOutputs(
        testCase.input.messages,
        testCase.input.options ?? {},
      );
    default:
      throw new Error(`unknown kind ${testCase.kind}`);
  }
}

function record() {
  const recorded = cases.map((testCase) => ({
    name: testCase.name,
    kind: testCase.kind,
    input: testCase.input,
    output: run(testCase),
  }));
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(
    path.join(outDir, "cases.json"),
    `${JSON.stringify({ cases: recorded }, null, 2)}\n`,
  );
  console.log(`recorded ${recorded.length} cases → fixtures/projection/cases.json`);
}

function check() {
  const payload = JSON.parse(fs.readFileSync(path.join(outDir, "cases.json"), "utf8"));
  let drifted = 0;
  for (const testCase of payload.cases) {
    const actual = run(testCase);
    if (JSON.stringify(actual) !== JSON.stringify(testCase.output)) {
      drifted += 1;
      console.error(`stale: ${testCase.name}`);
    }
  }
  if (drifted > 0) {
    console.error(`${drifted} case(s) drifted — rerun with \`record\``);
    process.exit(1);
  }
  console.log(`checked ${payload.cases.length} cases — fixtures match Node`);
}

const mode = process.argv[2] ?? "check";
if (mode === "record") record();
else if (mode === "check") check();
else {
  console.error(`unknown mode ${mode}`);
  process.exit(1);
}
