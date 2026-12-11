#!/usr/bin/env node
/**
 * 上下文估算 / 压缩阈值的契约 fixtures（`meowcode-rs/fixtures/context/`）。
 *
 *   node scripts/rust-context-contract.mjs record   从 `dist/agent/context.js` 导入导出，跑输入矩阵，
 *                                                   把每个函数的返回值以 `JSON.stringify` **原样**
 *                                                   写进 `expected.json`，输入矩阵写进 `cases.json`
 *   node scripts/rust-context-contract.mjs check    用当前 dist 重跑并与 `expected.json` 逐条比对
 *
 * 为什么要录「Node 自己的 JSON.stringify 文本」而不是「值」：
 * 这些数会进「是否压缩」「promptCacheKey 是否丢弃」「max_tokens 钳制」的判定，差 1 就改变行为。
 * 只存解析后的值会漏掉 `1e+21` / `-0` / `NaN→null` 这类**格式**差异，而 Rust 的 serde_json 与
 * JS 的 Number→String 在这些边界上并不一致；存文本才能连格式一起锁死。
 *
 * 录制前提：先 `pnpm build:agent`（`dist/agent/context.js` 是构建产物）。
 *
 * 覆盖的导出（与 `src/agent/context.ts` 一一对应）：
 * estimateTokens / estimateJsonTokens / estimateDocumentTokens / PromptTooLargeError /
 * estimateMessageTokens / estimateMessagesTokens / breakdownMessages /
 * estimateToolDefinitionsTokens / clampOutputTokens / estimateRequestInputTokens /
 * estimateContextTokens / compactionTriggerTokens / shouldRecommendCompaction /
 * repairToolPairs / isCompactionCarrier / isInjectedUserMessage / buildMessageUnits /
 * 六个导出常量。
 */
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "context");
const modulePath = path.join(repoRoot, "dist", "agent", "context.js");

// ---------------------------------------------------------------------------
// 构造器
// ---------------------------------------------------------------------------

const call = (id, name, args) => ({ id, type: "function", function: { name, arguments: args } });
const image = (data = "AAAA", mimeType = "image/png") => ({ data, mimeType });
const document = (data, pages, name = "spec.pdf") => ({
  data,
  mimeType: "application/pdf",
  name,
  ...(pages === undefined ? {} : { pages }),
});
const sys = (content) => ({ role: "system", content });
const user = (content, extra = {}) => ({ role: "user", content, ...extra });
const assistant = (content, extra = {}) => ({ role: "assistant", content, ...extra });
const tool = (content, toolCallId, extra = {}) => ({
  role: "tool",
  content,
  tool_call_id: toolCallId,
  ...extra,
});
const nativeCompaction = (content, items) => ({
  role: "native_compaction",
  content,
  native: {
    providerId: "p1",
    endpoint: "https://api.example.com",
    model: "gpt-x",
    protocol: "openai-responses",
    items,
  },
});

const toolDefinition = (name, description, parameters) => ({
  type: "function",
  function: { name, description, parameters },
});

/** 嵌套 depth 层的 object schema：工具定义嵌套深度会直接改变 JSON 文本长度。 */
const nestedSchema = (depth) => {
  let node = { type: "string", description: "叶子节点" };
  for (let index = 0; index < depth; index += 1) {
    node = {
      type: "object",
      properties: { [`level${index}`]: node },
      required: [`level${index}`],
      additionalProperties: false,
    };
  }
  return node;
};

/** CJK 判定的七个区间边界：区间取闭区间，边界内外差一个字符就差一个 token。 */
const CJK_EDGES = [
  0x10ff, 0x1100, 0x11ff, 0x1200, 0x2fff, 0x3000, 0x30ff, 0x3100, 0x33ff, 0x3400, 0x4dbf,
  0x4dc0, 0x4e00, 0x9fff, 0xa000, 0xabff, 0xac00, 0xd7af, 0xd7b0, 0xf8ff, 0xf900, 0xfaff,
  0xfb00, 0xfeff, 0xff00, 0xffef, 0xfff0,
];
const fromCodes = (codes) => String.fromCharCode(...codes);

/** 长字符串：50 万级字符的会话历史是常态，估算不能因为长度溢出。 */
const LONG_MIXED = "中文段落 with ascii text and emoji 😀 ".repeat(600);
const LONG_ASCII = "abcdefghij".repeat(3000);
const LONG_CJK = "上下文压缩".repeat(3000);

const SUMMARY_PREFIX = "Earlier conversation summary:";

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

/** @type {Array<{name: string, fn: string, args: unknown[], note?: string}>} */
const cases = [];
const C = (name, fn, args, note) => cases.push({ name, fn, args, ...(note ? { note } : {}) });

// ---- estimateTokens --------------------------------------------------------
C("estimateTokens.empty", "estimateTokens", [""], "空串在 JS 里是 falsy，直接 0");
C("estimateTokens.ascii-1", "estimateTokens", ["a"]);
C("estimateTokens.ascii-4", "estimateTokens", ["abcd"], "整除边界：4 字符恰好 1 token");
C("estimateTokens.ascii-5", "estimateTokens", ["abcde"], "非整除：ceil(5/4)=2");
C("estimateTokens.ascii-8", "estimateTokens", ["abcdefgh"]);
C("estimateTokens.cjk-only", "estimateTokens", ["你好世界"], "CJK 恒 1 字 1 token，不受 charsPerToken 影响");
C("estimateTokens.cjk-and-ascii", "estimateTokens", ["hello 你好 world"]);
C("estimateTokens.cjk-punctuation", "estimateTokens", ["。、「」"]);
C("estimateTokens.fullwidth", "estimateTokens", ["ＡＢＣ"], "U+FF00–FFEF 属于 CJK 区间");
C("estimateTokens.hangul-syllable", "estimateTokens", ["한국어"]);
C("estimateTokens.hangul-jamo", "estimateTokens", ["ᄀᄁᄂ"], "U+1100–11FF 属于 CJK 区间");
C("estimateTokens.kana", "estimateTokens", ["こんにちは"]);
C("estimateTokens.compat-ideograph", "estimateTokens", ["豈﫿"], "U+F900–FAFF 属于 CJK 区间");
C("estimateTokens.cjk-ext-a", "estimateTokens", ["㐀䶿"], "U+3400–4DBF 属于 CJK 区间");
C("estimateTokens.edge-sweep", "estimateTokens", [fromCodes(CJK_EDGES)], "七个区间边界内外一次性扫一遍");
C("estimateTokens.edge-10ff", "estimateTokens", [fromCodes([0x10ff])], "区间外侧");
C("estimateTokens.edge-1200", "estimateTokens", [fromCodes([0x1200])], "区间外侧");
C("estimateTokens.edge-3100", "estimateTokens", [fromCodes([0x3100])], "区间外侧");
C("estimateTokens.edge-4dc0", "estimateTokens", [fromCodes([0x4dc0])], "区间外侧");
C("estimateTokens.edge-a000", "estimateTokens", [fromCodes([0xa000])], "区间外侧");
C("estimateTokens.edge-d7b0", "estimateTokens", [fromCodes([0xd7b0])], "区间外侧");
C("estimateTokens.edge-fb00", "estimateTokens", [fromCodes([0xfb00])], "区间外侧");
C("estimateTokens.edge-fff0", "estimateTokens", [fromCodes([0xfff0])], "区间外侧");
C("estimateTokens.emoji-1", "estimateTokens", ["😀"], "代理对按 2 个 UTF-16 码元计，且两个码元都不是 CJK");
C("estimateTokens.emoji-3", "estimateTokens", ["😀😀😀"], "6 码元 → ceil(6/4)=2");
C("estimateTokens.emoji-cjk", "estimateTokens", ["😀你好😀"], "码元数与 CJK 数混合");
C("estimateTokens.emoji-only-boundary", "estimateTokens", ["\u{10000}\u{10FFFF}"], "BMP 之外的两个码元");
C("estimateTokens.whitespace", "estimateTokens", ["  \n\t  "]);
C("estimateTokens.combining", "estimateTokens", ["e\u0301\u0302"], "组合符不是 CJK");
C("estimateTokens.long-mixed", "estimateTokens", [LONG_MIXED], "长会话单条消息的量级");
C("estimateTokens.long-ascii", "estimateTokens", [LONG_ASCII]);
C("estimateTokens.long-cjk", "estimateTokens", [LONG_CJK]);
C("estimateTokens.ratio-1", "estimateTokens", ["abcde", 1]);
C("estimateTokens.ratio-2", "estimateTokens", ["abcde", 2]);
C("estimateTokens.ratio-3", "estimateTokens", ["abcde", 3], "JSON 口径");
C("estimateTokens.ratio-3.5", "estimateTokens", ["abcde", 3.5], "小数比值：ceil 之前不做整数化");
C("estimateTokens.ratio-2.5-cjk", "estimateTokens", ["你好abcde", 2.5], "charsPerToken 只作用于非 CJK 部分");
C("estimateTokens.ratio-100", "estimateTokens", ["abcde", 100]);
C("estimateTokens.ratio-0.5", "estimateTokens", ["abcde", 0.5]);
C("estimateTokens.ratio-0.001", "estimateTokens", ["abcde", 0.001], "浮点除法：结果由 ceil 收口");
C("estimateTokens.ratio-zero", "estimateTokens", ["abcde", 0], "除以 0 → Infinity，JSON.stringify 落成 null");
C("estimateTokens.ratio-zero-cjk", "estimateTokens", ["你好", 0], "0/0 → NaN，同样落成 null");
C("estimateTokens.ratio-negative", "estimateTokens", ["abcde", -2], "负比值：ceil 向 +∞ 取整");

// ---- estimateJsonTokens ----------------------------------------------------
C("estimateJsonTokens.null", "estimateJsonTokens", [null], "null/undefined 直接 0");
C("estimateJsonTokens.empty-string", "estimateJsonTokens", [""], "空串 falsy → 0");
C("estimateJsonTokens.string", "estimateJsonTokens", ["abc"], "字符串入参按「已是 JSON 文本」处理");
C("estimateJsonTokens.string-json", "estimateJsonTokens", ['{"a":1}']);
C("estimateJsonTokens.number", "estimateJsonTokens", [42], "JSON.stringify(42) = \"42\"");
C("estimateJsonTokens.zero", "estimateJsonTokens", [0], "0 不是 null，照样 stringify");
C("estimateJsonTokens.boolean", "estimateJsonTokens", [true]);
C("estimateJsonTokens.empty-array", "estimateJsonTokens", [[]], "本函数不看长度，[] 也有 2 个字符");
C("estimateJsonTokens.empty-object", "estimateJsonTokens", [{}]);
C("estimateJsonTokens.object", "estimateJsonTokens", [{ a: 1 }]);
C("estimateJsonTokens.nested", "estimateJsonTokens", [{ a: { b: [1, 2, { c: "d" }] } }]);
C("estimateJsonTokens.array-of-objects", "estimateJsonTokens", [[{ a: 1 }, { b: 2 }]]);
C("estimateJsonTokens.cjk-in-string", "estimateJsonTokens", [{ 键: "值" }], "非 ASCII 键与值都原样输出，不转义");
C("estimateJsonTokens.quote-escape", "estimateJsonTokens", [{ 'a"b': 1 }], "引号转义成两个字符，影响长度");
C("estimateJsonTokens.control-escape", "estimateJsonTokens", [{ k: "a\nb\tc\u0001" }], "控制字符转义成 \\n / \\t / \\u0001");
C("estimateJsonTokens.emoji", "estimateJsonTokens", [{ k: "😀" }], "代理对原样输出，占 2 个码元");
C("estimateJsonTokens.number-exp", "estimateJsonTokens", [{ n: 1e21 }], "1e21 → \"1e+21\"，比整数写法短");
C("estimateJsonTokens.number-neg-zero", "estimateJsonTokens", [{ n: -0 }], "-0 → \"0\"");
C("estimateJsonTokens.number-small", "estimateJsonTokens", [{ n: 1.5e-7 }]);
C("estimateJsonTokens.number-big-int", "estimateJsonTokens", [{ n: 12345678901234567890 }], "超出 2^53：按最短往返数字串输出");
C("estimateJsonTokens.number-fraction", "estimateJsonTokens", [{ n: 0.1 }]);
C("estimateJsonTokens.deep-nested", "estimateJsonTokens", [nestedSchema(24)], "工具 schema 的嵌套深度");

// ---- estimateDocumentTokens ----------------------------------------------
C("estimateDocumentTokens.pages-1", "estimateDocumentTokens", [document("AAAA", 1)], "1 页低于下限，取 4000");
C("estimateDocumentTokens.pages-2", "estimateDocumentTokens", [document("AAAA", 2)]);
C("estimateDocumentTokens.pages-1.5", "estimateDocumentTokens", [document("AAAA", 1.5)], "页数先 ceil 再乘");
C("estimateDocumentTokens.pages-0.2", "estimateDocumentTokens", [document("AAAA", 0.2)], "ceil(0.2)=1 → 仍是 4000");
C("estimateDocumentTokens.pages-0", "estimateDocumentTokens", [document("AAAA", 0)], "0 是 falsy，走体积回退");
C("estimateDocumentTokens.pages-1000", "estimateDocumentTokens", [document("AAAA", 1000)]);
C("estimateDocumentTokens.pages-string", "estimateDocumentTokens", [document("AAAA", "3")], "字符串页数会被 ToNumber");
C("estimateDocumentTokens.pages-null", "estimateDocumentTokens", [document("AAAA", null)], "null 是 falsy");
C("estimateDocumentTokens.pages-missing", "estimateDocumentTokens", [document("AAAA")], "缺省等同 undefined");
C("estimateDocumentTokens.data-empty", "estimateDocumentTokens", [document("", undefined)]);
C("estimateDocumentTokens.data-10", "estimateDocumentTokens", [document("0123456789", undefined)]);
C("estimateDocumentTokens.data-40000", "estimateDocumentTokens", [document("x".repeat(40_000), undefined)], "0.04MB → 4000，正好压在下限上");
C("estimateDocumentTokens.data-40001", "estimateDocumentTokens", [document("x".repeat(40_001), undefined)], "浮点：40001/1e6*1e5 不精确，ceil 后是 4001");
C("estimateDocumentTokens.data-250000", "estimateDocumentTokens", [document("x".repeat(250_000), undefined)], "0.25MB → 25000，锁住「每 1MB 100k」的斜率");

// ---- PromptTooLargeError --------------------------------------------------
C("PromptTooLargeError.typical", "PromptTooLargeError", [250_000, 8_192, 200_000]);
C("PromptTooLargeError.grouping", "PromptTooLargeError", [1_234_567, 21_000, 128_000], "千分位分组");
C("PromptTooLargeError.small", "PromptTooLargeError", [1, 2, 3], "小于 1000 不分组");
C("PromptTooLargeError.zero", "PromptTooLargeError", [0, 0, 0]);
C("PromptTooLargeError.huge", "PromptTooLargeError", [1e21, 4_000, 2e21], "超出 2^53 的窗口也要按分组展开");

// ---- estimateMessageTokens ------------------------------------------------
C("estimateMessageTokens.system", "estimateMessageTokens", [sys("你是助手")]);
C("estimateMessageTokens.user", "estimateMessageTokens", [user("hello")]);
C("estimateMessageTokens.assistant-null-content", "estimateMessageTokens", [assistant(null)], "content 非字符串按空串计");
C("estimateMessageTokens.assistant-empty", "estimateMessageTokens", [assistant("")]);
C("estimateMessageTokens.user-images-1", "estimateMessageTokens", [user("看图", { images: [image()] })]);
C("estimateMessageTokens.user-images-3", "estimateMessageTokens", [
  user("看图", { images: [image(), image(), image()] }),
], "按张数计，不看 base64 长度");
C("estimateMessageTokens.user-images-empty", "estimateMessageTokens", [user("看图", { images: [] })], "空数组 length 为 0，不加");
C("estimateMessageTokens.user-images-null", "estimateMessageTokens", [user("看图", { images: null })], "null?.length → undefined");
C("estimateMessageTokens.user-documents", "estimateMessageTokens", [
  user("读这个", { documents: [document("AAAA", 2), document("BBBB", 1)] }),
]);
C("estimateMessageTokens.assistant-tool-calls", "estimateMessageTokens", [
  assistant("", { tool_calls: [call("c1", "read_file", '{"path":"a.ts"}')] }),
]);
C("estimateMessageTokens.assistant-tool-calls-cjk", "estimateMessageTokens", [
  assistant(null, { tool_calls: [call("c1", "写文件", '{"content":"中文内容"}')] }),
], "参数按 JSON 口径（3 字符/token），函数名按文本口径（4）");
C("estimateMessageTokens.assistant-tool-calls-empty", "estimateMessageTokens", [
  assistant("正文", { tool_calls: [] }),
]);
C("estimateMessageTokens.assistant-tool-calls-missing", "estimateMessageTokens", [assistant("正文")]);
C("estimateMessageTokens.tool", "estimateMessageTokens", [tool("结果内容", "c1", { name: "read_file" })]);
C("estimateMessageTokens.tool-images-documents", "estimateMessageTokens", [
  tool("截图", "c1", { name: "browser", images: [image()], documents: [document("AAAA", 3)] }),
]);
C("estimateMessageTokens.native-compaction", "estimateMessageTokens", [
  nativeCompaction("已压缩", [{ type: "compaction", encrypted_content: "AAAABBBBCCCC" }]),
], "加密 item 是每次请求都要回放的固定开销");
C("estimateMessageTokens.thinking", "estimateMessageTokens", [
  assistant("答", {
    anthropic_thinking: [
      { type: "thinking", thinking: "推理过程", signature: "sig-1234" },
      { type: "redacted_thinking", data: "encrypted-data" },
    ],
  }),
], "thinking 块随请求回传，必须计入");
C("estimateMessageTokens.reasoning-ignored", "estimateMessageTokens", [
  assistant("答", { reasoning: "本地存档，不回传" }),
], "reasoning 只是存档，不计");
C("estimateMessageTokens.thinking-ms", "estimateMessageTokens", [assistant("答", { thinkingMs: 1234 })]);
C("estimateMessageTokens.no-role", "estimateMessageTokens", [{}], "只有固定的每条开销");
C("estimateMessageTokens.content-number", "estimateMessageTokens", [{ role: "user", content: 42 }], "非字符串 content 按空串计");

// ---- estimateMessagesTokens ----------------------------------------------
C("estimateMessagesTokens.empty", "estimateMessagesTokens", [[]]);
C("estimateMessagesTokens.single", "estimateMessagesTokens", [[user("hi")]]);
C("estimateMessagesTokens.triple", "estimateMessagesTokens", [[sys("s"), user("u"), assistant("a")]]);
C("estimateMessagesTokens.with-tools", "estimateMessagesTokens", [
  [
    user("读 a.ts"),
    assistant(null, { tool_calls: [call("c1", "read_file", '{"path":"a.ts"}')] }),
    tool("文件内容", "c1", { name: "read_file" }),
  ],
]);
C("estimateMessagesTokens.many", "estimateMessagesTokens", [
  Array.from({ length: 40 }, (_, index) => user(`第 ${index} 条消息`)),
]);

// ---- breakdownMessages ----------------------------------------------------
const toolHeavy = (name, content, id) => tool(content, id, { name });
C("breakdownMessages.empty", "breakdownMessages", [[]]);
C("breakdownMessages.roles", "breakdownMessages", [[sys("系统提示"), user("用户"), assistant("助手")]]);
C("breakdownMessages.media-split", "breakdownMessages", [
  [user("看图", { images: [image(), image()], documents: [document("AAAA", 2)] })],
], "media 从角色桶里切出来单列");
C("breakdownMessages.tools-default-top", "breakdownMessages", [
  [
    toolHeavy("read_file", "a".repeat(400), "c1"),
    toolHeavy("run_command", "b".repeat(200), "c2"),
    toolHeavy("read_file", "c".repeat(100), "c3"),
  ],
]);
C("breakdownMessages.top-1", "breakdownMessages", [
  [toolHeavy("read_file", "a".repeat(400), "c1"), toolHeavy("run_command", "b".repeat(200), "c2")],
  1,
], "超出 topN 的合并成 other tools");
C("breakdownMessages.top-0", "breakdownMessages", [[toolHeavy("read_file", "a".repeat(40), "c1")], 0]);
C("breakdownMessages.top-20", "breakdownMessages", [[toolHeavy("read_file", "a".repeat(40), "c1")], 20]);
C("breakdownMessages.top-negative", "breakdownMessages", [
  [toolHeavy("read_file", "a".repeat(400), "c1"), toolHeavy("run_command", "b".repeat(200), "c2")],
  -1,
], "负数走 Array.prototype.slice 的负下标语义");
C("breakdownMessages.ties", "breakdownMessages", [
  [toolHeavy("zeta", "a".repeat(40), "c1"), toolHeavy("alpha", "b".repeat(40), "c2")],
], "并列时保持插入顺序（sort 必须稳定）");
C("breakdownMessages.empty-tail", "breakdownMessages", [
  [toolHeavy("read_file", "", "c1"), toolHeavy("run_command", "", "c2")],
  1,
], "每条消息至少 4 token 的固定开销，尾部合计恒 > 0 → 一定追加 other tools");
C("breakdownMessages.assistant-calls", "breakdownMessages", [
  [assistant("正文", { tool_calls: [call("c1", "read_file", '{"path":"a.ts"}')] })],
], "工具调用参数切进 other，正文只算文本");
C("breakdownMessages.injected", "breakdownMessages", [
  [user("真实提问"), user("Runtime context: 注入"), user("[plan] 计划")],
]);
C("breakdownMessages.tool-without-name", "breakdownMessages", [[tool("结果", "c1")]], "缺 name 时按 tool 归桶");
C("breakdownMessages.native-compaction", "breakdownMessages", [
  [nativeCompaction("已压缩", [{ type: "compaction", encrypted_content: "AAAA" }])],
], "非四类角色落进 other");
C("breakdownMessages.everything", "breakdownMessages", [
  [
    sys("系统提示词"),
    user("看图", { images: [image()], documents: [document("AAAA", 2)] }),
    user("Runtime context: 注入"),
    assistant("正文", { tool_calls: [call("c1", "read_file", '{"path":"a.ts"}')] }),
    toolHeavy("read_file", "文件内容", "c1"),
    toolHeavy("run_command", "日志".repeat(50), "c2"),
    nativeCompaction("已压缩", [{ type: "compaction", encrypted_content: "AAAA" }]),
  ],
]);

// ---- estimateToolDefinitionsTokens ---------------------------------------
C("estimateToolDefinitionsTokens.null", "estimateToolDefinitionsTokens", [null]);
C("estimateToolDefinitionsTokens.empty-array", "estimateToolDefinitionsTokens", [[]]);
C("estimateToolDefinitionsTokens.one", "estimateToolDefinitionsTokens", [
  [toolDefinition("read_file", "读取文件", { type: "object", properties: { path: { type: "string" } }, required: ["path"] })],
]);
C("estimateToolDefinitionsTokens.many", "estimateToolDefinitionsTokens", [
  Array.from({ length: 30 }, (_, index) =>
    toolDefinition(`tool_${index}`, `第 ${index} 个工具`, {
      type: "object",
      properties: { [`arg${index}`]: { type: "string", description: "参数说明" } },
      required: [`arg${index}`],
    }),
  ),
]);
C("estimateToolDefinitionsTokens.deep", "estimateToolDefinitionsTokens", [
  [toolDefinition("deep", "嵌套 schema", nestedSchema(24))],
], "嵌套深度直接体现在 JSON 文本长度上");
C("estimateToolDefinitionsTokens.object", "estimateToolDefinitionsTokens", [{ name: "x" }], "非数组也照常 stringify");
C("estimateToolDefinitionsTokens.zero", "estimateToolDefinitionsTokens", [0], "0 是 falsy → 0");
C("estimateToolDefinitionsTokens.empty-string", "estimateToolDefinitionsTokens", [""]);
C("estimateToolDefinitionsTokens.false", "estimateToolDefinitionsTokens", [false]);
C("estimateToolDefinitionsTokens.string", "estimateToolDefinitionsTokens", ["abc"]);

// ---- clampOutputTokens ----------------------------------------------------
const provider = (maxTokens, contextWindow) => ({
  id: "p1",
  name: "测试",
  model: "m",
  ...(maxTokens === undefined ? {} : { maxTokens }),
  ...(contextWindow === undefined ? {} : { contextWindow }),
});
C("clampOutputTokens.no-window", "clampOutputTokens", [provider(8192), 1000], "窗口未知不做预检");
C("clampOutputTokens.plenty", "clampOutputTokens", [provider(8192, 200_000), 1000]);
C("clampOutputTokens.clamped", "clampOutputTokens", [provider(8192, 20_000), 15_000], "余量压到配置值以下");
C("clampOutputTokens.overflow", "clampOutputTokens", [provider(8192, 20_000), 19_500], "余量不足 256 → 硬发 256");
C("clampOutputTokens.default-max", "clampOutputTokens", [provider(undefined, 200_000), 1000], "未配置 maxTokens → 8192");
C("clampOutputTokens.max-below-min", "clampOutputTokens", [provider(100, 200_000), 1000], "配置值低于 256 时抬到 256");
C("clampOutputTokens.max-zero", "clampOutputTokens", [provider(0, 200_000), 1000]);
C("clampOutputTokens.measured", "clampOutputTokens", [provider(8192, 20_000), 1000, 15_000], "有真实用量锚点时优先用它");
C("clampOutputTokens.measured-zero", "clampOutputTokens", [provider(8192, 20_000), 1000, 0], "0 不算可用锚点");
C("clampOutputTokens.measured-negative", "clampOutputTokens", [provider(8192, 20_000), 1000, -5]);
C("clampOutputTokens.input-negative", "clampOutputTokens", [provider(8192, 20_000), -100]);
C("clampOutputTokens.input-fraction", "clampOutputTokens", [provider(8192, 20_000), 1000.9], "输入先 floor");
C("clampOutputTokens.boundary-256", "clampOutputTokens", [provider(8192, 20_000), 18_720], "available 恰好 256");
C("clampOutputTokens.boundary-255", "clampOutputTokens", [provider(8192, 20_000), 18_721], "available 255 → overflow");
C("clampOutputTokens.window-zero", "clampOutputTokens", [provider(8192, 0), 1000], "窗口为 0 视同未知");
C("clampOutputTokens.huge-window", "clampOutputTokens", [provider(64_000, 1_000_000), 10]);
C("clampOutputTokens.measured-huge", "clampOutputTokens", [provider(8192, 20_000), 10, 999_999], "锚点溢出窗口");

// ---- estimateRequestInputTokens ------------------------------------------
const anchor = (inputTokens, messageCount) => ({ inputTokens, messageCount });
C("estimateRequestInputTokens.no-anchor", "estimateRequestInputTokens", [[user("a"), user("b")], null, 500]);
C("estimateRequestInputTokens.anchor", "estimateRequestInputTokens", [
  [user("a"), user("b"), user("c")],
  anchor(1000, 2),
  500,
], "锚点已含 system + 工具定义，只补算之后新增的消息");
C("estimateRequestInputTokens.anchor-with-system", "estimateRequestInputTokens", [
  [sys("s1"), sys("s2"), user("a"), user("b")],
  anchor(1000, 1),
  500,
], "有效消息下标要跳过开头的 system");
C("estimateRequestInputTokens.anchor-full", "estimateRequestInputTokens", [
  [user("a"), user("b")],
  anchor(1000, 2),
  500,
], "messageCount 等于有效条数 → 尾部为空");
C("estimateRequestInputTokens.anchor-zero-input", "estimateRequestInputTokens", [
  [user("a")],
  anchor(0, 0),
  500,
], "inputTokens 为 0 的锚点不可用");
C("estimateRequestInputTokens.anchor-negative-input", "estimateRequestInputTokens", [
  [user("a")],
  anchor(-1, 0),
  500,
]);
C("estimateRequestInputTokens.anchor-too-many", "estimateRequestInputTokens", [
  [user("a")],
  anchor(1000, 5),
  500,
]);
C("estimateRequestInputTokens.anchor-negative-count", "estimateRequestInputTokens", [
  [user("a")],
  anchor(1000, -1),
  500,
]);
C("estimateRequestInputTokens.anchor-null-count", "estimateRequestInputTokens", [
  [user("a")],
  { inputTokens: 1000, messageCount: null },
  500,
], "Number.isFinite(null) 为 false");
C("estimateRequestInputTokens.anchor-fraction-count", "estimateRequestInputTokens", [
  [user("a"), user("b"), user("c")],
  anchor(1000, 1.7),
  500,
], "slice 的下标向零取整");
C("estimateRequestInputTokens.empty", "estimateRequestInputTokens", [[], null, 0]);

// ---- estimateContextTokens ------------------------------------------------
C("estimateContextTokens.no-anchor", "estimateContextTokens", [[user("a"), user("b")]]);
C("estimateContextTokens.null-anchor", "estimateContextTokens", [[user("a"), user("b")], null]);
C("estimateContextTokens.anchor", "estimateContextTokens", [[user("a"), user("b"), user("c")], anchor(1000, 1)]);
C("estimateContextTokens.anchor-zero", "estimateContextTokens", [[user("a")], anchor(1000, 0)], "锚点覆盖 0 条 → 尾部是全部");
C("estimateContextTokens.anchor-full", "estimateContextTokens", [[user("a"), user("b")], anchor(1000, 2)]);
C("estimateContextTokens.anchor-zero-input", "estimateContextTokens", [[user("a")], anchor(0, 0)]);
C("estimateContextTokens.anchor-too-many", "estimateContextTokens", [[user("a")], anchor(1000, 5)]);
C("estimateContextTokens.anchor-negative", "estimateContextTokens", [[user("a")], anchor(1000, -1)]);
C("estimateContextTokens.anchor-with-system", "estimateContextTokens", [
  [sys("s"), user("a"), user("b")],
  anchor(1000, 1),
], "本函数按 messages.length 而不是有效条数比较");
C("estimateContextTokens.empty", "estimateContextTokens", [[]]);

// ---- compactionTriggerTokens ---------------------------------------------
C("compactionTriggerTokens.null-window", "compactionTriggerTokens", [null]);
C("compactionTriggerTokens.zero-window", "compactionTriggerTokens", [0]);
C("compactionTriggerTokens.negative-window", "compactionTriggerTokens", [-100]);
C("compactionTriggerTokens.200k", "compactionTriggerTokens", [200_000, 8192], "比值与余量相等 → 170000");
C("compactionTriggerTokens.200k-big-output", "compactionTriggerTokens", [200_000, 64_000], "输出预留封顶 21000");
C("compactionTriggerTokens.32k", "compactionTriggerTokens", [32_000, 8192], "窗口刚好到 2×16000，余量取 16000");
C("compactionTriggerTokens.32k-minus-1", "compactionTriggerTokens", [31_999, 8192], "差 1 就退回 15% 余量");
C("compactionTriggerTokens.128k", "compactionTriggerTokens", [128_000, 8192]);
C("compactionTriggerTokens.10k", "compactionTriggerTokens", [10_000, 8192]);
C("compactionTriggerTokens.2k", "compactionTriggerTokens", [2000, 8192], "预留吃满窗口 → 退回纯比值");
C("compactionTriggerTokens.1k", "compactionTriggerTokens", [1000, 8192]);
C("compactionTriggerTokens.no-max-output", "compactionTriggerTokens", [200_000], "maxOutputTokens 缺省 8192");
C("compactionTriggerTokens.max-output-zero", "compactionTriggerTokens", [200_000, 0], "0 不是 nullish，输出预留为 0");
C("compactionTriggerTokens.max-output-null", "compactionTriggerTokens", [200_000, null], "null 是 nullish → 8192");
C("compactionTriggerTokens.fraction-window", "compactionTriggerTokens", [1000.5, 8192]);
C("compactionTriggerTokens.ratio-0.5", "compactionTriggerTokens", [200_000, 8192, 0.5]);
C("compactionTriggerTokens.ratio-0.95", "compactionTriggerTokens", [200_000, 8192, 0.95], "总量硬闸口径");
C("compactionTriggerTokens.ratio-1", "compactionTriggerTokens", [200_000, 8192, 1]);
C("compactionTriggerTokens.ratio-0", "compactionTriggerTokens", [200_000, 8192, 0]);
C("compactionTriggerTokens.ratio-null", "compactionTriggerTokens", [200_000, 8192, null], "null 不是 undefined：默认参数不生效");
C("compactionTriggerTokens.ratio-0.333", "compactionTriggerTokens", [128_000, 8192, 0.333], "非精确比值：floor 前不做整数化");

// ---- shouldRecommendCompaction -------------------------------------------
C("shouldRecommendCompaction.below", "shouldRecommendCompaction", [169_999, 200_000, 8192]);
C("shouldRecommendCompaction.at", "shouldRecommendCompaction", [170_000, 200_000, 8192], "used >= trigger 触发");
C("shouldRecommendCompaction.above", "shouldRecommendCompaction", [170_001, 200_000, 8192]);
C("shouldRecommendCompaction.no-window", "shouldRecommendCompaction", [1_000_000, null]);
C("shouldRecommendCompaction.zero-window", "shouldRecommendCompaction", [1_000_000, 0]);
C("shouldRecommendCompaction.tiny-window", "shouldRecommendCompaction", [500, 1000, 8192], "阈值 850 > 0，仍可触发");
C("shouldRecommendCompaction.tiny-window-below", "shouldRecommendCompaction", [849, 1000, 8192]);
C("shouldRecommendCompaction.default-max-output", "shouldRecommendCompaction", [170_000, 200_000]);
C("shouldRecommendCompaction.zero-used", "shouldRecommendCompaction", [0, 200_000, 8192]);

// ---- repairToolPairs ------------------------------------------------------
const paired = [
  user("读文件"),
  assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
  tool("内容", "c1", { name: "read_file" }),
];
C("repairToolPairs.empty", "repairToolPairs", [[]]);
C("repairToolPairs.complete", "repairToolPairs", [paired], "配对完整时原样保留");
C("repairToolPairs.no-messages", "repairToolPairs", [[user("只有用户")]]);
C("repairToolPairs.orphan-call-with-content", "repairToolPairs", [
  [assistant("正文", { tool_calls: [call("c1", "read_file", "{}")] })],
], "调用无结果：去掉 tool_calls，正文保留");
C("repairToolPairs.orphan-call-null-content", "repairToolPairs", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")] })],
], "content 为 null 不算有正文，整条丢弃");
C("repairToolPairs.orphan-call-reasoning-null-content", "repairToolPairs", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")], reasoning: "想了一下" })],
], "靠 reasoning 留住消息时，content 不能保持 null，补空串（键序保持在原位）");
C("repairToolPairs.orphan-call-empty-content", "repairToolPairs", [
  [assistant("", { tool_calls: [call("c1", "read_file", "{}")] })],
], "既无正文也无思考 → 整条丢弃");
C("repairToolPairs.orphan-call-reasoning", "repairToolPairs", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")], reasoning: "想了一下" })],
], "有 reasoning 就保留");
C("repairToolPairs.orphan-call-blank-reasoning", "repairToolPairs", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")], reasoning: "   " })],
], "全空白的 reasoning 不算");
C("repairToolPairs.orphan-result", "repairToolPairs", [[tool("孤儿结果", "c1")]], "找不到调用的 tool 消息丢弃");
C("repairToolPairs.result-before-call", "repairToolPairs", [
  [tool("结果", "c1"), assistant(null, { tool_calls: [call("c1", "read_file", "{}")] })],
], "结果在调用之前：结果丢弃，调用也失去配对");
C("repairToolPairs.duplicate-result", "repairToolPairs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("第一条", "c1"),
    tool("第二条", "c1"),
  ],
], "同一个 callId 只保留第一条结果");
C("repairToolPairs.partial-calls", "repairToolPairs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}"), call("c2", "run_command", "{}")] }),
    tool("结果", "c2"),
  ],
], "只保留有结果的调用");
C("repairToolPairs.partial-calls-with-content", "repairToolPairs", [
  [
    assistant("正文", { tool_calls: [call("c1", "read_file", "{}"), call("c2", "run_command", "{}")] }),
    tool("结果", "c1"),
  ],
], "过滤后仍有调用：content 不动");
C("repairToolPairs.parallel-calls", "repairToolPairs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}"), call("c2", "read_file", "{}")] }),
    tool("结果一", "c1"),
    tool("结果二", "c2"),
  ],
]);
C("repairToolPairs.empty-call-id", "repairToolPairs", [
  [
    assistant(null, { tool_calls: [call("", "read_file", "{}")] }),
    tool("结果", ""),
  ],
], "空串 tool_call_id 是 falsy，不算结果");
C("repairToolPairs.missing-result-id", "repairToolPairs", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }), { role: "tool", content: "无 id" }],
]);
C("repairToolPairs.empty-tool-calls", "repairToolPairs", [
  [assistant("正文", { tool_calls: [] })],
], "空数组不算工具调用消息，原样保留");
C("repairToolPairs.shared-call-id", "repairToolPairs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("结果", "c1"),
  ],
], "两条 assistant 共用 callId：结果只发一次");
C("repairToolPairs.mixed", "repairToolPairs", [
  [
    sys("系统"),
    user("读两个文件"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}"), call("c2", "read_file", "{}")] }),
    tool("内容一", "c1"),
    assistant(null, { tool_calls: [call("c3", "run_command", "{}")] }),
    tool("孤儿", "c9"),
    user("继续"),
  ],
], "真实会话里的混合残缺形态");
C("repairToolPairs.native-compaction", "repairToolPairs", [
  [nativeCompaction("已压缩", [{ type: "compaction", encrypted_content: "AAAA" }])],
]);

// ---- isCompactionCarrier --------------------------------------------------
C("isCompactionCarrier.native", "isCompactionCarrier", [nativeCompaction("已压缩", [])]);
C("isCompactionCarrier.summary", "isCompactionCarrier", [user(`${SUMMARY_PREFIX} 内容`)]);
C("isCompactionCarrier.summary-exact", "isCompactionCarrier", [user(SUMMARY_PREFIX)]);
C("isCompactionCarrier.summary-near", "isCompactionCarrier", [user("Earlier conversation summary")], "少一个冒号就不算");
C("isCompactionCarrier.user", "isCompactionCarrier", [user("普通消息")]);
C("isCompactionCarrier.assistant-summary", "isCompactionCarrier", [assistant(`${SUMMARY_PREFIX} 内容`)]);
C("isCompactionCarrier.summary-non-string", "isCompactionCarrier", [{ role: "user", content: 42 }]);

// ---- isInjectedUserMessage ------------------------------------------------
C("isInjectedUserMessage.plain", "isInjectedUserMessage", [user("你好")]);
C("isInjectedUserMessage.runtime", "isInjectedUserMessage", [user("Runtime context: 当前目录")]);
C("isInjectedUserMessage.plan", "isInjectedUserMessage", [user("[plan] 计划快照")]);
C("isInjectedUserMessage.workflow", "isInjectedUserMessage", [user("[workflow] 编排")]);
C("isInjectedUserMessage.context", "isInjectedUserMessage", [user("[context] 上下文")]);
C("isInjectedUserMessage.mentions", "isInjectedUserMessage", [
  user("The user referenced these workspace files with @mentions.\n- a.ts"),
]);
C("isInjectedUserMessage.summary", "isInjectedUserMessage", [user(`${SUMMARY_PREFIX} 内容`)]);
C("isInjectedUserMessage.assistant", "isInjectedUserMessage", [assistant("Runtime context: 注入")]);
C("isInjectedUserMessage.non-string", "isInjectedUserMessage", [{ role: "user", content: null }]);
C("isInjectedUserMessage.near-miss", "isInjectedUserMessage", [user("Runtime context ：全角冒号")], "前缀必须逐字匹配");
C("isInjectedUserMessage.tool", "isInjectedUserMessage", [tool("[plan] 结果", "c1")]);

// ---- buildMessageUnits ----------------------------------------------------
C("buildMessageUnits.empty", "buildMessageUnits", [[]]);
C("buildMessageUnits.single", "buildMessageUnits", [[user("hi")]]);
C("buildMessageUnits.call-with-results", "buildMessageUnits", [
  [
    user("读文件"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("内容", "c1"),
  ],
]);
C("buildMessageUnits.parallel-results", "buildMessageUnits", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}"), call("c2", "read_file", "{}")] }),
    tool("内容一", "c1"),
    tool("内容二", "c2"),
  ],
]);
C("buildMessageUnits.orphan-result", "buildMessageUnits", [[tool("孤儿", "c1")]], "没有前置 assistant 的孤儿 tool 直接丢弃");
C("buildMessageUnits.result-after-plain-assistant", "buildMessageUnits", [
  [assistant("正文"), tool("结果", "c1")],
], "普通 assistant 之后的 tool 也会被丢掉");
C("buildMessageUnits.call-without-results", "buildMessageUnits", [
  [assistant(null, { tool_calls: [call("c1", "read_file", "{}")] })],
]);
C("buildMessageUnits.empty-tool-calls", "buildMessageUnits", [
  [assistant("正文", { tool_calls: [] }), tool("结果", "c1")],
]);
C("buildMessageUnits.multi-turn", "buildMessageUnits", [
  [
    sys("系统"),
    user("第一轮"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("内容", "c1"),
    assistant("回答"),
    user("第二轮"),
    assistant(null, { tool_calls: [call("c2", "run_command", "{}")] }),
    tool("日志", "c2"),
    tool("日志二", "c3"),
  ],
]);
C("buildMessageUnits.trailing-results", "buildMessageUnits", [
  [
    user("读文件"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("内容", "c1"),
    tool("多余", "c2"),
  ],
], "同组内多余的 tool 一并收进单元");
C("buildMessageUnits.native-compaction", "buildMessageUnits", [
  [nativeCompaction("已压缩", []), user("继续")],
]);

// ---- 导出常量 -------------------------------------------------------------
C("constant.COMPACTION_WARNING_RATIO", "constant", ["COMPACTION_WARNING_RATIO"]);
C("constant.COMPACTION_OUTPUT_RESERVE_CAP", "constant", ["COMPACTION_OUTPUT_RESERVE_CAP"]);
C("constant.COMPACTION_RESERVE_SHARE", "constant", ["COMPACTION_RESERVE_SHARE"]);
C("constant.COMPACTION_RESERVE_MIN_TOKENS", "constant", ["COMPACTION_RESERVE_MIN_TOKENS"]);
C("constant.SHRINK_KEEP_RECENT_UNITS", "constant", ["SHRINK_KEEP_RECENT_UNITS"]);
C("constant.SHRINK_MAX_CHARS", "constant", ["SHRINK_MAX_CHARS"]);

// ---------------------------------------------------------------------------
// 上下文治理（裁剪 / 压缩 / 前缀快照）—— 第二批
//
// `dist/agent/context.js` 的 trimMessages / shrinkToolOutputs / collectOldToolOutputs、
// `dist/agent/cache-diagnostics.js` 的 diffPrefix / prefixChangeSegments、
// `dist/agent/compaction.js` 的摘要函数与常量，以及 `dist/agent/session-store.js`
// 的压缩点插入（`effectiveMessages`）。fixture 单独落 `fixtures/context/governance/`，
// 不往第一批的 cases.json 里混新函数名（老的 Rust 回放遇到未知导出会 panic）。
// ---------------------------------------------------------------------------

const governanceDir = path.join(fixturesDir, "governance");
const governanceModulePaths = {
  context: path.join(repoRoot, "dist", "agent", "context.js"),
  cache: path.join(repoRoot, "dist", "agent", "cache-diagnostics.js"),
  compaction: path.join(repoRoot, "dist", "agent", "compaction.js"),
  session: path.join(repoRoot, "dist", "agent", "session-store.js"),
};

/** @type {Array<{name: string, module: string, fn: string, args: unknown[], note?: string}>} */
const governanceCases = [];
const G = (name, module, fn, args, note) =>
  governanceCases.push({ name, module, fn, args, ...(note ? { note } : {}) });

const snapshot = (tools, system, extra = {}) => ({ tools, system, ...extra });
const injectedNote = () =>
  user("The user referenced these workspace files with @mentions.\n\n<file path=\"a.txt\">x</file>");

// ---- trimMessages ---------------------------------------------------------
const LONG_A = "a".repeat(4_000);
const LONG_B = "b".repeat(4_000);
const LONG_C = "c".repeat(4_000);

G("trim.noop.within-budget", "context", "trimMessages", [
  [sys("稳定前缀"), user("hi"), assistant("hello")],
  100_000,
]);
G("trim.noop.zero-window", "context", "trimMessages", [
  [sys("稳定前缀"), user("x".repeat(1_000))],
  0,
], "contextWindow 为 0 时原样返回，连 repairToolPairs 都不跑");
G("trim.noop.negative-window", "context", "trimMessages", [
  [sys("s"), user("x")],
  -500,
]);
G("trim.noop.single-message", "context", "trimMessages", [[user("只有一条")], 100]);
G("trim.noop.empty", "context", "trimMessages", [[], 1_000]);
G("trim.system-prefix-preserved", "context", "trimMessages", [
  [sys("稳定系统提示"), sys("Current task plan:\n1. [pending] A"), user(LONG_A), user(LONG_B)],
  2_000,
]);
G("trim.keeps-last-user-oversized", "context", "trimMessages", [
  [sys("s"), user("旧问题"), user("x".repeat(100_000))],
  500,
], "最后一条 user 单独超预算也必须逐字保留");
G("trim.basic-drop-old", "context", "trimMessages", [
  [sys("s"), user(LONG_A), assistant(LONG_B), user(LONG_C)],
  3_000,
]);
G("trim.injected-note-kept-with-last-user", "context", "trimMessages", [
  [sys("s"), user("old".repeat(1_000)), user("新请求"), injectedNote(), assistant("回答")],
  200,
]);
G("trim.summary-carrier-kept", "context", "trimMessages", [
  [
    sys("s"),
    user("Earlier conversation summary:\n旧摘要"),
    user(LONG_A),
    assistant(LONG_B),
    user(LONG_C),
  ],
  3_000,
], "压缩摘要是更早历史的替代，必须无条件保留");
G("trim.native-carrier-kept", "context", "trimMessages", [
  [
    sys("s"),
    nativeCompaction("服务端压缩", [{ type: "compaction", encrypted_content: "AAAA" }]),
    user(LONG_A),
    assistant(LONG_B),
    user(LONG_C),
  ],
  3_000,
]);
G("trim.tool-unit-grouped", "context", "trimMessages", [
  [
    sys("s"),
    user("读一下"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(3_000), "c1"),
    assistant("读完了"),
    user("y".repeat(4_000)),
  ],
  1_500,
]);
G("trim.tool-group-dropped-whole", "context", "trimMessages", [
  [
    sys("s"),
    user("做点事"),
    assistant(null, {
      tool_calls: [call("c1", "write_file", JSON.stringify({ path: "a", content: "x".repeat(20_000) }))],
    }),
    tool("ok", "c1"),
    assistant("完成"),
    user("下一步"),
  ],
  1_500,
], "工具调用组放不下时整组丢弃，不留孤儿 tool 消息");
G("trim.duplicate-tool-results", "context", "trimMessages", [
  [
    sys("s"),
    user("读"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("first", "c1"),
    tool("second", "c1"),
    user("继续"),
  ],
  5_000,
], "预算内也要 repairToolPairs：重复结果只留第一条");
G("trim.reserved-tokens", "context", "trimMessages", [
  [sys("s"), user(LONG_A), user(LONG_B), user(LONG_C)],
  4_000,
  0,
  3_000,
]);
G("trim.reserved-negative-clamped", "context", "trimMessages", [
  [sys("s"), user(LONG_A), user(LONG_B)],
  4_000,
  0,
  -100,
]);
G("trim.max-tokens", "context", "trimMessages", [
  [sys("s"), user(LONG_A), user(LONG_B), user(LONG_C)],
  5_000,
  2_000,
]);
G("trim.shrink-then-fit", "context", "trimMessages", [
  [
    sys("s"),
    user("旧问题"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(20_000), "c1"),
    assistant("完成"),
    user("最近"),
    assistant("答"),
  ],
  2_000,
], "超预算先抽头尾；收缩后回到预算内就不再丢单元");
G("trim.shrink-still-over-budget", "context", "trimMessages", [
  [
    sys("s"),
    user("旧问题"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(20_000), "c1"),
    assistant("完成"),
    user("y".repeat(10_000)),
    assistant("答"),
  ],
  2_000,
], "收缩后仍超预算：继续按单元丢弃（丢的是已收缩的版本）");
G("trim.summary-after-last-user", "context", "trimMessages", [
  [
    sys("s"),
    user("q1"),
    user("Earlier conversation summary:\n旧摘要"),
    user(LONG_A),
    assistant(LONG_B),
    user(LONG_C),
  ],
  3_000,
], "摘要单元不在最后 user 之后也要单独保留");
G("trim.cjk-budget", "context", "trimMessages", [
  [sys("系统提示"), user("上下文".repeat(1_000)), assistant("回答".repeat(800)), user("最后".repeat(500))],
  3_000,
]);
G("trim.null-content", "context", "trimMessages", [
  [sys("s"), user("q"), assistant(null), user("r")],
  100_000,
]);

// ---- shrinkToolOutputs ----------------------------------------------------
const shrinkMessages = () => [
  assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
  tool("x".repeat(4_000), "c1"),
  assistant(null, { tool_calls: [call("c2", "edit_file", "{}")] }),
  tool("y".repeat(4_000), "c2"),
  assistant(null, { tool_calls: [call("c3", "read_file", "{}")] }),
  tool("z".repeat(4_000), "c3"),
];

G("shrink.default", "context", "shrinkToolOutputs", [shrinkMessages()]);
G("shrink.keep-one-recent-unit", "context", "shrinkToolOutputs", [
  shrinkMessages(),
  { keepRecentUnits: 1 },
]);
G("shrink.keep-zero", "context", "shrinkToolOutputs", [shrinkMessages(), { keepRecentUnits: 0 }]);
G("shrink.max-chars-200", "context", "shrinkToolOutputs", [shrinkMessages(), { maxChars: 200 }]);
G("shrink.spilled-locator", "context", "shrinkToolOutputs", [
  shrinkMessages(),
  { keepRecentUnits: 0, spilled: { c1: "outputs/c1.txt" } },
]);
G("shrink.images-dropped", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("short", "c1", { images: [
      { data: "AAAA", mimeType: "image/png" },
      { data: "BBBB", mimeType: "image/png" },
    ] }),
  ],
  { keepRecentUnits: 0 },
], "图片让短输出也进入收缩：标注张数并移除 images");
G("shrink.documents-dropped", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(4_000), "c1", { documents: [{ data: "AAAA", mimeType: "application/pdf", name: "s.pdf" }] }),
  ],
  { keepRecentUnits: 0 },
]);
G("shrink.short-documents-not-shrunk", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("short", "c1", { documents: [{ data: "AAAA", mimeType: "application/pdf", name: "s.pdf" }] }),
  ],
  { keepRecentUnits: 0 },
], "documents 不在「可收缩」判据里：短正文 + 文档不会被改写");
G("shrink.no-change", "context", "shrinkToolOutputs", [
  [user("hi"), assistant("hello")],
]);
G("shrink.edit-file-kept", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "edit_file", "{}")] }),
    tool("y".repeat(4_000), "c1"),
    assistant(null, { tool_calls: [call("c2", "read_file", "{}")] }),
    tool("z".repeat(4_000), "c2"),
    user("继续"),
  ],
  { keepRecentUnits: 0 },
]);
G("shrink.orphan-tool-aborts", "context", "shrinkToolOutputs", [
  [
    tool("孤儿结果", "c9"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(4_000), "c1"),
    user("继续"),
    assistant("答"),
  ],
  { keepRecentUnits: 0 },
], "buildMessageUnits 丢掉孤儿 → 数量对不上 → 放弃改写");
G("shrink.exactly-max-chars", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(1_200), "c1"),
    user("a"),
    assistant("b"),
    user("c"),
  ],
  { keepRecentUnits: 0 },
]);
G("shrink.cjk-excerpt", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("上下文".repeat(2_000), "c1"),
    user("继续"),
    assistant("答"),
  ],
  { keepRecentUnits: 0 },
]);
G("shrink.tiny-max-chars-with-note", "context", "shrinkToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(4_000), "c1"),
    user("继续"),
    assistant("答"),
  ],
  { keepRecentUnits: 0, maxChars: 10, spilled: { c1: "out/c1.txt" } },
], "标注比 maxChars 还长时仍按 max(64, …) 截，不吞掉 locator");

// ---- collectOldToolOutputs ------------------------------------------------
G("collect.default", "context", "collectOldToolOutputs", [shrinkMessages()]);
G("collect.min-chars", "context", "collectOldToolOutputs", [shrinkMessages(), { minChars: 10 }]);
G("collect.keep-zero", "context", "collectOldToolOutputs", [
  shrinkMessages(),
  { keepRecentUnits: 0 },
]);
G("collect.images-only", "context", "collectOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("short", "c1", { images: [{ data: "AAAA", mimeType: "image/png" }] }),
    user("x"),
    assistant("y"),
  ],
]);
G("collect.edit-file-skipped", "context", "collectOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "edit_file", "{}")] }),
    tool("y".repeat(4_000), "c1"),
    assistant(null, { tool_calls: [call("c2", "read_file", "{}")] }),
    tool("z".repeat(4_000), "c2"),
    user("继续"),
  ],
  { keepRecentUnits: 0 },
]);
G("collect.empty", "context", "collectOldToolOutputs", [[]]);
G("collect.min-chars-includes-short", "context", "collectOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("x".repeat(500), "c1"),
    user("继续"),
    assistant("答"),
  ],
  { keepRecentUnits: 0, minChars: 10 },
], "默认 1200 字符门槛跳过，自定义门槛收进来");


// ---- 压缩：摘要提取 / 指令 / 预算 / 常量 ---------------------------------
G("compaction.extract.plain", "compaction", "extractCompactionSummary", ["just text"]);
G("compaction.extract.summary-block", "compaction", "extractCompactionSummary", [
  "<analysis>草稿</analysis>\n<summary>\n正文\n</summary>",
]);
G("compaction.extract.uppercase", "compaction", "extractCompactionSummary", [
  "<SUMMARY>正文</SUMMARY>",
]);
G("compaction.extract.unclosed", "compaction", "extractCompactionSummary", [
  "<analysis>x</analysis>\n<summary>正文没有闭合",
]);
G("compaction.extract.empty", "compaction", "extractCompactionSummary", [""]);
G("compaction.extract.whitespace-only", "compaction", "extractCompactionSummary", ["  \n\t "]);
G("compaction.extract.empty-tag-then-tail", "compaction", "extractCompactionSummary", [
  "<summary></summary> tail",
], "空捕获落回第二段正则，从第一个开标签一路取到结尾");
G("compaction.extract.first-empty-second-filled", "compaction", "extractCompactionSummary", [
  "<summary></summary><summary>第二个</summary>",
]);
G("compaction.extract.multiline", "compaction", "extractCompactionSummary", [
  "前言\n<summary>\n1. 目标\n2. 进展\n</summary>\n后记",
]);
G("compaction.extract.attributes-not-a-tag", "compaction", "extractCompactionSummary", [
  '<summary id="x">正文</summary>',
]);
G("compaction.extract.spaces-around", "compaction", "extractCompactionSummary", [
  "  <summary>   正文   </summary>  ",
]);
G("compaction.instruction.default", "compaction", "buildCompactionInstruction", [false]);
G("compaction.instruction.neutralize", "compaction", "buildCompactionInstruction", [true]);

G("compaction.summaryMaxTokens.200k-8k", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 200_000, maxTokens: 8_192 },
]);
G("compaction.summaryMaxTokens.48k-2k", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 48_000, maxTokens: 2_048 },
]);
G("compaction.summaryMaxTokens.no-max", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 100_000 },
]);
G("compaction.summaryMaxTokens.max-below-floor", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 300_000, maxTokens: 1_000 },
]);
G("compaction.summaryMaxTokens.zero-window", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 0, maxTokens: 8_192 },
]);
G("compaction.summaryMaxTokens.missing-window", "compaction", "compactionSummaryMaxTokens", [
  { maxTokens: 8_192 },
]);
G("compaction.summaryMaxTokens.null-max", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 50_000, maxTokens: null },
]);
G("compaction.summaryMaxTokens.32k-8k", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: 32_000, maxTokens: 8_192 },
]);
G("compaction.summaryMaxTokens.negative-window", "compaction", "compactionSummaryMaxTokens", [
  { contextWindow: -5, maxTokens: 8_192 },
]);
G("compaction.constant.system-prompt", "compaction", "COMPACTION_SYSTEM_PROMPT", []);
G("compaction.constant.instruction", "compaction", "COMPACTION_INSTRUCTION", []);

// ---- 前缀快照 diff --------------------------------------------------------
G("prefix.diff.no-previous", "cache", "diffPrefix", [
  undefined,
  snapshot("t1", ["a"]),
], "首次请求没有基线：不算变化，也不产出段名");
G("prefix.diff.identical", "cache", "diffPrefix", [
  snapshot("t1", ["a", "b"]),
  snapshot("t1", ["a", "b"]),
]);
G("prefix.diff.tools-changed", "cache", "diffPrefix", [
  snapshot("t1", ["a"]),
  snapshot("t2", ["a"]),
]);
G("prefix.diff.system-changed", "cache", "diffPrefix", [
  snapshot("t1", ["a", "b", "c"]),
  snapshot("t1", ["a", "B", "c"]),
]);
G("prefix.diff.system-appended", "cache", "diffPrefix", [
  snapshot("t1", ["a", "b"]),
  snapshot("t1", ["a", "b", "style"]),
]);
G("prefix.diff.system-shrunk", "cache", "diffPrefix", [
  snapshot("t1", ["a", "b", "c"]),
  snapshot("t1", ["a"]),
]);
G("prefix.diff.tools-and-system", "cache", "diffPrefix", [
  snapshot("t1", ["a", "b"]),
  snapshot("t2", ["a", "B"]),
]);
G("prefix.diff.tool-hashes", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { toolHashes: ["h1", "h2"], toolNames: ["read_file", "edit_file"] }),
  snapshot("t1", ["a"], { toolHashes: ["h1", "h3"], toolNames: ["read_file", "edit_file"] }),
], "逐工具指纹能说出是哪个工具变了");
G("prefix.diff.tool-hashes-no-names", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { toolHashes: ["h1"] }),
  snapshot("t1", ["a"], { toolHashes: ["h2"] }),
]);
G("prefix.diff.tool-hashes-one-side-missing", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { toolHashes: ["h1"], toolNames: ["read_file"] }),
  snapshot("t1", ["a"]),
], "只有一侧带逐工具指纹时退回整体归因，不产出 toolChanges");
G("prefix.diff.tool-appended", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { toolHashes: ["h1"], toolNames: ["read_file"] }),
  snapshot("t1", ["a"], { toolHashes: ["h1", "h2"], toolNames: ["read_file", "glob"] }),
], "追加工具不逐条报，只由 tools 指纹变化体现");
G("prefix.diff.meta-changed", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { meta: { profile: "native", ttl: "5m", breakpoints: "1", sessionKey: "s" } }),
  snapshot("t1", ["a"], { meta: { profile: "gateway", ttl: "1h", breakpoints: "1", sessionKey: "s" } }),
], "meta 变化单独列出，不算内容前缀变化");
G("prefix.diff.meta-removed-key", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { meta: { profile: "native", ttl: "5m" } }),
  snapshot("t1", ["a"], { meta: { profile: "native" } }),
]);
G("prefix.diff.meta-one-side-missing", "cache", "diffPrefix", [
  snapshot("t1", ["a"], { meta: { profile: "native" } }),
  snapshot("t1", ["a"]),
]);
G("prefix.diff.empty-system", "cache", "diffPrefix", [
  snapshot("t1", []),
  snapshot("t1", []),
]);

G("prefix.segments.tool-and-system", "cache", "prefixChangeSegments", [
  { changed: true, tools: true, system: [1], countChanged: false, toolChanges: [{ index: 0, name: "read_file" }] },
]);
G("prefix.segments.tools-only", "cache", "prefixChangeSegments", [
  { changed: true, tools: true, system: [], countChanged: false },
]);
G("prefix.segments.count-changed", "cache", "prefixChangeSegments", [
  { changed: true, tools: false, system: [], countChanged: true },
]);
G("prefix.segments.multiple-system", "cache", "prefixChangeSegments", [
  { changed: true, tools: false, system: [0, 2], countChanged: false },
]);
G("prefix.segments.empty-tool-changes", "cache", "prefixChangeSegments", [
  { changed: true, tools: true, system: [], countChanged: false, toolChanges: [] },
], "空数组是 falsy，退回整体 tools");
G("prefix.segments.meta-only", "cache", "prefixChangeSegments", [
  { changed: false, tools: false, system: [], countChanged: false, metaChanged: ["profile"] },
], "meta 变化不算内容前缀变化，不产段名");
G("prefix.segments.everything", "cache", "prefixChangeSegments", [
  {
    changed: true,
    tools: true,
    system: [1, 3],
    countChanged: true,
    toolChanges: [{ index: 1, name: "edit_file" }],
  },
]);

// ---- 压缩点插入（SessionStore.effectiveMessages）--------------------------
const S = (name, args, note) => G(name, "session", "sessionCompactionSummary", [args], note);
S("summary.insert.only", { before: [], summary: "摘要", keepRecentMessages: 0, after: [] });
S("summary.insert.replace-all", {
  before: [user("old"), assistant("old answer")],
  summary: "全部替换",
  keepRecentMessages: 0,
  after: [assistant("after")],
});
S("summary.insert.keep-last-two", {
  before: [user("q1"), assistant("a1"), user("q2"), assistant("a2")],
  summary: "保留两条",
  keepRecentMessages: 2,
  after: [assistant("after")],
});
S("summary.insert.keep-more-than-available", {
  before: [user("q1"), assistant("a1")],
  summary: "全留",
  keepRecentMessages: 10,
  after: [],
});
S("summary.insert.keep-zero", {
  before: [user("q1"), assistant("a1")],
  summary: "不留",
  keepRecentMessages: 0,
  after: [],
});
S("summary.insert.orphan-tool-at-boundary", {
  before: [
    user("q1"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("结果", "c1"),
  ],
  summary: "切点落在 tool 结果上",
  keepRecentMessages: 1,
  after: [],
}, "保留段只剩 tool 结果 → repairToolPairs 丢掉孤儿");
S("summary.insert.keep-tool-pair", {
  before: [
    user("q1"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("结果", "c1"),
    user("q2"),
  ],
  summary: "保留完整工具组",
  keepRecentMessages: 3,
  after: [assistant("after")],
});
S("summary.insert.multiline-summary", {
  before: [user("q1")],
  summary: "1. 目标\n2. 进展\n- 文件 a.ts:10",
  keepRecentMessages: 1,
  after: [],
});
S("summary.insert.context-note-after", {
  before: [user("q1")],
  summary: "摘要",
  keepRecentMessages: 1,
  after: [user("Runtime context: the conversation was compacted"), assistant("继续")],
});

// ---- 压缩触发阈值（与第一批同口径，收进治理 matrix 便于单文件回放）------
G("compaction.trigger.200k-8k", "context", "compactionTriggerTokens", [200_000, 8_192]);
G("compaction.trigger.32k-8k", "context", "compactionTriggerTokens", [32_000, 8_192]);
G("compaction.trigger.2k-8k", "context", "compactionTriggerTokens", [2_000, 8_192]);
G("compaction.trigger.zero-window", "context", "compactionTriggerTokens", [0, 8_192]);
G("compaction.trigger.custom-ratio", "context", "compactionTriggerTokens", [200_000, 8_192, 0.5]);
G("compaction.trigger.null-ratio", "context", "compactionTriggerTokens", [200_000, 8_192, null]);
G("compaction.recommend.below", "context", "shouldRecommendCompaction", [169_999, 200_000, 8_192]);
G("compaction.recommend.at-trigger", "context", "shouldRecommendCompaction", [170_000, 200_000, 8_192]);
G("compaction.recommend.no-window", "context", "shouldRecommendCompaction", [950, null]);
G("compaction.recommend.1k-window", "context", "shouldRecommendCompaction", [950, 1_000, 8_192]);

// ---------------------------------------------------------------------------
// 摘要降级梯 / 工具纪要前处理 / sha1 前缀指纹 —— 第三批
//
// `fitSummaryInput` 与三个降级档在 `dist/agent/compaction.js` 里是**私有函数**：录制时
// 把构建产物复制成 `dist/agent/__contract_probe_compaction.mjs` 并在末尾追加
// `export { ... }`，导入后立即删除 —— 跑的还是构建产物里的同一份逻辑，不重写一份。
//
// `buildSummaryRequestMessages` 与 `summaryFallbackRequest` 在 Node 侧没有同名导出
// （分别是 `createCompactionSummary` 的复用前缀分支和专用分支）：用假 fetch 驱动真实
// 函数，只录它发出去的 messages。输入刻意不含 reasoning / images / native_compaction，
// 否则 `toChatCompletionMessages` 会改写消息，fixture 就不再是 ChatMessage 层的形状。
// ---------------------------------------------------------------------------

const extraDir = path.join(fixturesDir, "governance_extra");
const probeModulePath = path.join(repoRoot, "dist", "agent", "compaction.js");
const probeImportPath = path.join(repoRoot, "dist", "agent", "__contract_probe_compaction.mjs");
const extraModulePaths = {
  context: path.join(repoRoot, "dist", "agent", "context.js"),
  cache: path.join(repoRoot, "dist", "agent", "cache-diagnostics.js"),
  compaction: path.join(repoRoot, "dist", "agent", "compaction.js"),
  catalog: path.join(repoRoot, "dist", "agent", "tool-catalog.js"),
  trajectory: path.join(repoRoot, "dist", "agent", "prompt-trajectory.js"),
};
const PROBE_EXPORTS = [
  "fitSummaryInput",
  "collapseOldToolOutputs",
  "keepConversationText",
  "dropOldestUntilFit",
  "summaryBudget",
];

/** @type {Array<{name: string, fn: string, args: unknown[], note?: string}>} */
const extraCases = [];
const X = (name, fn, args, note) => extraCases.push({ name, fn, args, ...(note ? { note } : {}) });

/** 摘要 / 纪要请求用的假 provider：协议固定成 chat completions，fetch 被换掉，不会出网。 */
const probeProvider = (extra = {}) => ({
  id: "probe-provider",
  name: "probe",
  baseUrl: "https://api.example.com",
  model: "probe-model",
  protocol: "openai-chat-completions",
  apiKey: "probe-key",
  ...extra,
});

// ---- summaryBudget --------------------------------------------------------
X("summaryBudget.200k-4k", "summaryBudget", [200_000, 4_000]);
X("summaryBudget.48k-2k", "summaryBudget", [48_000, 2_048]);
X("summaryBudget.8k-2k", "summaryBudget", [8_000, 2_000]);
X("summaryBudget.floor-2k", "summaryBudget", [2_000, 2_000], "预留吃满窗口 → 下限 1024");
X("summaryBudget.zero", "summaryBudget", [0, 0]);
X("summaryBudget.negative", "summaryBudget", [-5_000, 2_000]);
X("summaryBudget.no-output-reserve", "summaryBudget", [100_000, 0]);

// ---- 降级梯第 2 档：旧工具输出压成单行 ----------------------------------
const collapsibleMessages = () => [
  assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
  tool("\n\n  第一行结果  \n第二行\n" + "x".repeat(400), "c1", {
    name: "read_file",
    images: [{ data: "AAAA", mimeType: "image/png" }],
    documents: [{ data: "BBBB", mimeType: "application/pdf", name: "s.pdf" }],
  }),
  user("继续"),
  assistant(null, { tool_calls: [call("c2", "grep", "{}")] }),
  tool("short", "c2", { name: "grep" }),
  assistant(null, { tool_calls: [call("c3", "read_file", "{}")] }),
  tool("最后一个单元逐字保留", "c3", { name: "read_file" }),
];
X("collapse.old-units", "collapseOldToolOutputs", [collapsibleMessages()], "只压最近一个单元之前的工具输出，图片 / 文档一并丢弃");
X("collapse.single-unit", "collapseOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("只有一组工具往来", "c1", { name: "read_file" }),
  ],
], "cutoff = max(0, units - 1)：只有一组时整组保留");
X("collapse.name-missing", "collapseOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("没有 name 字段", "c1"),
    assistant(null, { tool_calls: [call("c2", "read_file", "{}")] }),
    tool("尾部", "c2"),
  ],
], "name 缺省时占位符是 tool");
X("collapse.blank-content", "collapseOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("  \n\t\n ", "c1", { name: "read_file" }),
    user("尾部"),
  ],
], "首行为空 → 只有 [name output omitted]");
X("collapse.head-120", "collapseOldToolOutputs", [
  [
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
    tool("头".repeat(200) + "\n尾巴", "c1", { name: "read_file" }),
    user("尾部"),
  ],
], "首行截到 120 个 UTF-16 码元");
X("collapse.orphan-tool-dropped", "collapseOldToolOutputs", [
  [tool("孤儿结果", "c9", { name: "read_file" }), user("问题")],
], "buildMessageUnits 丢掉孤儿 tool 消息，结果比入参短");

// ---- 降级梯第 3 档：只留对话正文 ----------------------------------------
X("keep-text.mixed", "keepConversationText", [
  [
    user("问题"),
    assistant(null, { tool_calls: [call("c1", "read_file", "{}")], reasoning: "想看文件" }),
    tool("结果", "c1", { name: "read_file" }),
    user("追问", { reasoning: "user 上的 reasoning 不保留" }),
    assistant("答", { reasoning: "思考" }),
    nativeCompaction("服务端压缩", [{ type: "compaction", encrypted_content: "AAAA" }]),
  ],
], "工具往来与 native_compaction 全丢；reasoning 只挂在 assistant 上");
X("keep-text.no-reasoning", "keepConversationText", [
  [user("问题"), assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }), assistant("答")],
]);
X("keep-text.empty", "keepConversationText", [[]], "空输入也只剩一行说明");
X("keep-text.missing-content", "keepConversationText", [
  [{ role: "user" }, { role: "assistant", content: null }],
], "缺省的 content 在 JSON 里不出现，null 保留");

// ---- 降级梯第 4 档：从最老端整条省略 ------------------------------------
X("drop.already-fits", "dropOldestUntilFit", [[user("q"), assistant("a")], 100_000], "预算内原样返回，不加说明");
X("drop.drops-until-fit", "dropOldestUntilFit", [
  [user("a".repeat(4_000)), user("b".repeat(4_000)), user("c".repeat(4_000)), user("d".repeat(4_000))],
  2_100,
], "从最老端整条省略到落进预算，前面补一行说明");
X("drop.stops-at-last", "dropOldestUntilFit", [
  [user("a".repeat(4_000)), assistant("b".repeat(4_000))],
  10,
], "至少留最后一条：仍超预算也不再丢");
X("drop.single-over-budget", "dropOldestUntilFit", [[user("z".repeat(4_000))], 100]);
X("drop.empty", "dropOldestUntilFit", [[], 100]);

// ---- fitSummaryInput：四级降级梯 ----------------------------------------
const TRIM_ONLY_MESSAGES = () => [
  user("a".repeat(4_000)),
  assistant("a".repeat(4_000)),
  user("最近的问题"),
  assistant("答"),
];
const TOOL_TAIL_MESSAGES = () => [
  user("继续"),
  assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
  tool("x".repeat(8_000), "c1", { name: "read_file" }),
  assistant(null, { tool_calls: [call("c2", "read_file", "{}")] }),
  tool("y".repeat(8_000), "c2", { name: "read_file" }),
  assistant(null, { tool_calls: [call("c3", "read_file", "{}")] }),
  tool("z".repeat(8_000), "c3", { name: "read_file" }),
];
const BIG_TOOL_TAIL_MESSAGES = () => [
  user("继续"),
  assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
  tool("上下文".repeat(4_000), "c1", { name: "read_file" }),
  assistant(null, { tool_calls: [call("c2", "read_file", "{}")] }),
  tool("压缩".repeat(20_000), "c2", { name: "read_file" }),
];

X("fit.no-degradation.exact-budget", "fitSummaryInput", [
  [user("x".repeat(4_000)), assistant("y".repeat(4_000))],
  5_080,
  2_048,
], "预算正好 2008 = 估算值：一个字节都不改");
X("fit.no-degradation.one-token-over", "fitSummaryInput", [
  [user("x".repeat(4_000)), assistant("y".repeat(4_000))],
  5_079,
  2_048,
], "超 1 token 就一路降到第 4 档：只剩说明 + 最后一条");
X("fit.l1.trim-only", "fitSummaryInput", [TRIM_ONLY_MESSAGES(), 3_000, 2_000], "第 1 档就够：trimMessages 按单元丢旧回合");
X("fit.l1.tool-outputs-shrunk", "fitSummaryInput", [TOOL_TAIL_MESSAGES(), 12_000, 2_000], "窗口够大时第 1 档就成（含 trim 自己的抽头尾）");
X("fit.l2.collapse-tool-outputs", "fitSummaryInput", [TOOL_TAIL_MESSAGES(), 6_000, 2_000], "第 2 档：旧工具输出压成单行，最近一组保留");
X("fit.l3.keep-conversation-text", "fitSummaryInput", [BIG_TOOL_TAIL_MESSAGES(), 4_000, 2_000], "第 3 档：丢掉全部工具往来");
X("fit.l4.single-huge-user", "fitSummaryInput", [
  [user("z".repeat(50_000))],
  8_000,
  2_000,
], "最后一条 user 单独超预算：一路降级也必须逐字保留");
X("fit.l4.drop-oldest", "fitSummaryInput", [
  [user("q"), assistant("a".repeat(8_000)), assistant("b".repeat(8_000)), assistant("c".repeat(8_000)), assistant("d".repeat(8_000))],
  8_000,
  2_000,
], "第 4 档：从最老端省略，停在预算内");
X("fit.l4.still-over", "fitSummaryInput", [
  [user("a".repeat(20_000)), assistant("b".repeat(20_000)), user("c".repeat(20_000)), assistant("d".repeat(20_000))],
  8_000,
  2_000,
], "全部降级仍超长：结果就是说明 + 最后一条");
X("fit.empty", "fitSummaryInput", [[], 8_000, 2_000]);
X("fit.zero-window", "fitSummaryInput", [[user("q".repeat(10_000))], 0, 2_000], "窗口为 0 时 trimMessages 原样返回，照样逐档降级");

// ---- 复用前缀：system + 对话 + 末尾指令 ---------------------------------
X("summary.request.system-prefix", "buildSummaryRequestMessages", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    messages: [sys("稳定提示"), sys(""), user("问题"), assistant("回答")],
  },
], "空正文的 system 被滤掉；system 在前，末尾指令追加在对话之后");
X("summary.request.system-override", "buildSummaryRequestMessages", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    messages: [sys("来自 messages 的 system"), user("问题")],
    systemMessages: [sys("覆盖用 system")],
  },
], "systemMessages 优先，messages 里的 system 仍然从对话段剔除");
X("summary.request.neutralize", "buildSummaryRequestMessages", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    messages: [user("问题")],
    neutralizePersona: true,
  },
], "语色开启：末尾指令补一句中性要求");
X("summary.request.tool-pair", "buildSummaryRequestMessages", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    messages: [
      user("读文件"),
      assistant(null, { tool_calls: [call("c1", "read_file", "{}")] }),
      tool("文件内容", "c1", { name: "read_file" }),
    ],
  },
], "工具往来逐字保留（输入不含 reasoning / images，才与 ChatMessage 层逐字节可比）");

// ---- 专用回退路径：system 换成 COMPACTION_SYSTEM_PROMPT + 降级梯 --------
X("summary.fallback.reuse-disabled", "summaryFallbackRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    messages: [sys("稳定提示"), user("问题"), assistant("回答")],
    reusePrefix: false,
  },
]);
X("summary.fallback.gate-too-small", "summaryFallbackRequest", [
  {
    provider: probeProvider({ contextWindow: 4_096, maxTokens: 2_048 }),
    messages: [sys("稳定提示"), user("x".repeat(8_000))],
    reusePrefix: true,
  },
], "复用输入 + 输出预留 + 1024 超窗 → 回退专用路径");
X("summary.fallback.ladder", "summaryFallbackRequest", [
  {
    provider: probeProvider({ contextWindow: 4_000, maxTokens: 2_000 }),
    messages: [sys("稳定提示"), ...TOOL_TAIL_MESSAGES()],
    reusePrefix: false,
  },
], "专用路径里跑完整降级梯：超长输入被压成说明 + 纯文本");

// ---- 工具纪要（第二层压缩）的前处理 -------------------------------------
const digestOutput = (callId, toolName, content) => ({ callId, tool: toolName, content });
X("digest.basic", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [
      digestOutput("c1", "read_file", "第一行\n第二行"),
      digestOutput("c2", "grep", "no matches"),
    ],
    reply: "c1: 读到 src/a.ts:10 的 parse()\nc2: 无匹配",
  },
], "items 里每条是 #callId tool 换行接正文，条目之间空行分隔；回复按 <id>: <digest> 解析");
X("digest.order-by-length", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [
      digestOutput("c1", "grep", "短结果"),
      digestOutput("c2", "read_file", "长".repeat(300)),
    ],
    reply: "c2: 长结果摘要\nc1: 短结果摘要",
  },
], "按正文长度从大到小挑选：长的那条排在 items 前面");
X("digest.prefix-and-fullwidth", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: "  #c1 ：  摘要一  ",
  },
], "行首 # 可选，全角冒号等价，正文两端空白裁掉");
X("digest.unknown-and-empty", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: "c9: 不在列表\nc1:\nc1:   \nc1: 有效摘要",
  },
], "未请求过的 id / 空正文丢掉，重复 id 后者覆盖");
X("digest.long-digest-cap", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: `c1: ${"长".repeat(700)}`,
  },
], "纪要正文硬上限 600 码元");
X("digest.crlf", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果"), digestOutput("c2", "grep", "结果")],
    reply: "c1: 第一行\r\nc2: 第二行\r\n",
  },
], "CRLF 回复按 /\\r?\\n/ 切行，行尾的 \\r 不进正文");
X("digest.lone-cr-rejected", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: "c1: 行内\r回车",
  },
], "`.` 不匹配行终止符：含 \\r 的行整条不匹配（不是裁掉再算）");
X("digest.trailing-cr-rejected", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: "c1: 末尾\r",
  },
], "最后一段末尾的 \\r 不是 CRLF 分隔符 → 该行不匹配");
X("digest.budget-skip", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 5_000, maxTokens: 8_192 }),
    outputs: [
      digestOutput("c1", "read_file", "x".repeat(10_000)),
      digestOutput("c2", "grep", "short"),
    ],
    reply: "c2: 只挑了小的那条",
  },
], "窗口 5000 → token 预算 2000：一万字符（2500 token）的条目跳过，留在原位等全量摘要");
X("digest.max-tokens-clamp", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 1_000 }),
    outputs: [digestOutput("c1", "read_file", "结果")],
    reply: "c1: 摘要",
  },
], "max_tokens 服从 provider 的 1000（上限 2048）");
X("digest.no-outputs", "toolDigestRequest", [
  {
    provider: probeProvider({ contextWindow: 200_000, maxTokens: 8_192 }),
    outputs: [],
    reply: "",
  },
], "没有工具输出就不发请求");

// ---- sha1 前缀指纹 -------------------------------------------------------
X("prefix.fingerprint.empty", "prefixFingerprint", [{ tools: [], systemTexts: [] }], "空工具表 = sha1 空载荷");
X("prefix.fingerprint.two-tools", "prefixFingerprint", [
  {
    tools: [
      toolDefinition("read_file", "读取文件", {
        type: "object",
        properties: { path: { type: "string" } },
        required: ["path"],
      }),
      toolDefinition("grep", "搜索", { type: "object", properties: {} }),
    ],
    systemTexts: ["稳定提示", "Current task plan:\n1. [pending] A"],
  },
], "tools 取完整 40 位；system / 逐工具指纹截 16 位；key = tools|sha1(system.join(换行))");
X("prefix.fingerprint.missing-description", "prefixFingerprint", [
  {
    tools: [{ type: "function", function: { name: "bare", parameters: null } }],
    systemTexts: ["只有一条 system"],
  },
], "description 缺省不进 definitionKey；parameters 为 null 时保留 null");
X("prefix.fingerprint.many-systems", "prefixFingerprint", [
  {
    tools: [toolDefinition("read_file", "读取文件", { type: "object" })],
    systemTexts: ["a", "b", "c", "d"],
  },
]);

// ---- sha1 与前缀 diff 的组合 --------------------------------------------
const readFileTool = toolDefinition("read_file", "读取文件", { type: "object" });
X("prefix.diff.sha1.system-changed", "prefixFingerprintDiff", [
  {
    before: { tools: [readFileTool], systemTexts: ["稳定提示", "计划 A"] },
    after: { tools: [readFileTool], systemTexts: ["稳定提示", "计划 B"] },
  },
], "system 内容变化由 sha1 体现，段名定位到 system[1]");
X("prefix.diff.sha1.tool-rewritten", "prefixFingerprintDiff", [
  {
    before: { tools: [readFileTool], systemTexts: ["稳定提示"] },
    after: {
      tools: [toolDefinition("read_file", "读取文件（含大文件分页）", { type: "object" })],
      systemTexts: ["稳定提示"],
    },
  },
], "工具描述改写 → toolChanges 指名到具体工具");
X("prefix.diff.sha1.identical", "prefixFingerprintDiff", [
  {
    before: { tools: [readFileTool], systemTexts: ["稳定提示"] },
    after: { tools: [readFileTool], systemTexts: ["稳定提示"] },
  },
]);
X("prefix.diff.sha1.system-added", "prefixFingerprintDiff", [
  {
    before: { tools: [readFileTool], systemTexts: ["稳定提示"] },
    after: { tools: [readFileTool], systemTexts: ["稳定提示", "新增的语色段"] },
  },
], "条数变化 → countChanged，不逐条归因");

// ---------------------------------------------------------------------------
// 求值
// ---------------------------------------------------------------------------

async function loadModule() {
  const module = await import(pathToFileURL(modulePath).href);
  for (const name of [
    "estimateTokens",
    "estimateJsonTokens",
    "estimateDocumentTokens",
    "PromptTooLargeError",
    "estimateMessageTokens",
    "estimateMessagesTokens",
    "breakdownMessages",
    "estimateToolDefinitionsTokens",
    "clampOutputTokens",
    "estimateRequestInputTokens",
    "estimateContextTokens",
    "compactionTriggerTokens",
    "shouldRecommendCompaction",
    "repairToolPairs",
    "isCompactionCarrier",
    "isInjectedUserMessage",
    "buildMessageUnits",
  ]) {
    if (module[name] === undefined) {
      throw new Error(`${modulePath} does not export ${name}; rebuild with \`pnpm build:agent\``);
    }
  }
  return module;
}

function evaluate(module, testCase) {
  if (testCase.fn === "constant") {
    const name = testCase.args[0];
    if (module[name] === undefined) throw new Error(`unknown constant ${name}`);
    return module[name];
  }
  if (testCase.fn === "PromptTooLargeError") {
    const error = new module.PromptTooLargeError(...testCase.args);
    // 字段顺序即 Node 侧读取顺序；message 里的 toLocaleString 也进契约。
    return {
      name: error.name,
      message: error.message,
      inputTokens: error.inputTokens,
      outputTokens: error.outputTokens,
      contextWindow: error.contextWindow,
    };
  }
  const fn = module[testCase.fn];
  if (typeof fn !== "function") throw new Error(`unknown export ${testCase.fn}`);
  return fn(...testCase.args);
}

async function loadGovernanceModules() {
  const modules = {};
  for (const [name, file] of Object.entries(governanceModulePaths)) {
    modules[name] = await import(pathToFileURL(file).href);
  }
  for (const name of ["trimMessages", "shrinkToolOutputs", "collectOldToolOutputs"]) {
    if (modules.context[name] === undefined) {
      throw new Error(`${governanceModulePaths.context} does not export ${name}`);
    }
  }
  for (const name of ["diffPrefix", "prefixChangeSegments"]) {
    if (modules.cache[name] === undefined) {
      throw new Error(`${governanceModulePaths.cache} does not export ${name}`);
    }
  }
  for (const name of [
    "extractCompactionSummary",
    "buildCompactionInstruction",
    "compactionSummaryMaxTokens",
    "COMPACTION_SYSTEM_PROMPT",
    "COMPACTION_INSTRUCTION",
  ]) {
    if (modules.compaction[name] === undefined) {
      throw new Error(`${governanceModulePaths.compaction} does not export ${name}`);
    }
  }
  if (modules.session.SessionStore === undefined) {
    throw new Error(`${governanceModulePaths.session} does not export SessionStore`);
  }
  return modules;
}

/** args 里 `spilled` 用普通对象写入 fixture；真跑 Node 时换成 Map（Node 期望 ReadonlyMap）。 */
function prepareGovernanceArgs(testCase) {
  if (testCase.fn === "shrinkToolOutputs" && testCase.args[1]?.spilled) {
    const [messages, options] = testCase.args;
    return [messages, { ...options, spilled: new Map(Object.entries(options.spilled)) }];
  }
  return testCase.args;
}

async function evaluateGovernance(modules, testCase) {
  if (testCase.fn === "sessionCompactionSummary") {
    const { before, summary, keepRecentMessages, after } = testCase.args[0];
    const directory = await mkdtemp(path.join(tmpdir(), "meowcode-context-contract-"));
    try {
      const session = await modules.session.SessionStore.create(
        path.join(directory, "session.jsonl"),
        "D:/contract",
      );
      for (const message of before) await session.appendMessage(message);
      await session.appendCompactionSummary(summary, keepRecentMessages ?? 0);
      for (const message of after) await session.appendMessage(message);
      return session.effectiveMessages;
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  }
  const module = modules[testCase.module];
  if (!module) throw new Error(`unknown governance module ${testCase.module}`);
  const target = module[testCase.fn];
  if (typeof target === "function") return target(...prepareGovernanceArgs(testCase));
  if (target === undefined) throw new Error(`unknown export ${testCase.fn}`);
  return target;
}

async function serializeGovernance(modules) {
  const names = new Set();
  const results = [];
  for (const testCase of governanceCases) {
    if (names.has(testCase.name)) throw new Error(`duplicate case name ${testCase.name}`);
    names.add(testCase.name);
    results.push({
      name: testCase.name,
      fn: testCase.fn,
      json: JSON.stringify(await evaluateGovernance(modules, testCase)),
    });
  }
  return results;
}

// ---------------------------------------------------------------------------
// 第三批的求值：私有函数探针 + 假 fetch
// ---------------------------------------------------------------------------

/**
 * 私有函数探针：复制构建产物并追加 `export { ... }`，导入后立刻删掉临时文件。
 *
 * ESM 的导出是静态的，私有函数没法从外面拿到；复制一份源码再补导出，跑的仍然是
 * `dist/agent/compaction.js` 里的同一份实现（不重写、不复制逻辑），临时文件也不会
 * 留在 dist 里（`finally` 里删）。
 */
async function loadExtraModules() {
  const source = await readFile(probeModulePath, "utf8");
  await writeFile(probeImportPath, `${source}\nexport { ${PROBE_EXPORTS.join(", ")} };\n`, "utf8");
  const modules = {};
  try {
    modules.probe = await import(pathToFileURL(probeImportPath).href);
  } finally {
    await rm(probeImportPath, { force: true });
  }
  for (const [name, file] of Object.entries(extraModulePaths)) {
    modules[name] = await import(pathToFileURL(file).href);
  }
  for (const name of PROBE_EXPORTS) {
    if (modules.probe[name] === undefined) {
      throw new Error(`${probeModulePath} 里找不到 ${name}；先 \`pnpm build:agent\``);
    }
  }
  if (modules.catalog.fingerprintTools === undefined) {
    throw new Error("tool-catalog.js 里找不到 fingerprintTools");
  }
  if (modules.trajectory.PromptTrajectoryRecorder === undefined) {
    throw new Error("prompt-trajectory.js 里找不到 PromptTrajectoryRecorder");
  }
  if (modules.compaction.createCompactionSummary === undefined) {
    throw new Error("compaction.js 里找不到 createCompactionSummary");
  }
  if (modules.compaction.summarizeToolOutputs === undefined) {
    throw new Error("compaction.js 里找不到 summarizeToolOutputs");
  }
  return modules;
}

/** 一段最小可用的 SSE 流：一个内容增量 + finish_reason + [DONE]。 */
function sseResponse(text) {
  const body =
    [
      JSON.stringify({ choices: [{ delta: { content: text } }] }),
      JSON.stringify({ choices: [{ delta: {}, finish_reason: "stop" }] }),
    ]
      .map((frame) => `data: ${frame}\n\n`)
      .join("") + "data: [DONE]\n\n";
  const encoded = new TextEncoder().encode(body);
  return new Response(
    new ReadableStream({
      start(controller) {
        controller.enqueue(encoded);
        controller.close();
      },
    }),
    { status: 200, headers: { "content-type": "text/event-stream" } },
  );
}

/** 把全局 fetch 换成「记录请求 + 回一段固定 SSE」的桩；退出时原样还原。 */
async function withFakeFetch(reply, run) {
  const requests = [];
  const original = globalThis.fetch;
  globalThis.fetch = async (_input, init) => {
    requests.push(init?.body ? JSON.parse(String(init.body)) : undefined);
    return sseResponse(reply);
  };
  try {
    const result = await run();
    return { result, requests };
  } finally {
    globalThis.fetch = original;
  }
}

/** 真实 `createCompactionSummary` 发出去的唯一一条请求的 messages。 */
async function captureSummaryRequest(modules, options) {
  const { requests } = await withFakeFetch("## handoff\n- 摘要正文", () =>
    modules.compaction.createCompactionSummary(options),
  );
  if (requests.length !== 1) {
    throw new Error(`摘要请求应该只有一条，实际 ${requests.length} 条`);
  }
  return requests[0].messages;
}

/**
 * 前缀快照的 sha1 部分：`fingerprintTools` 取完整指纹，system / 逐工具取 16 位，
 * key 复刻 runtime 的 `tools|sha1(system.join(换行))`。
 *
 * 16 位哈希借 `PromptTrajectoryRecorder`（真实代码路径里同一个 sha1 截断），
 * 不在这里另写一份哈希函数。
 */
function fingerprintSnapshot(modules, spec) {
  const recorder = new modules.trajectory.PromptTrajectoryRecorder();
  const base = {
    sessionId: "contract",
    turnId: null,
    roundId: "round",
    providerId: "probe-provider",
    model: "probe-model",
    protocol: "openai-chat-completions",
    promptVersion: { baseline: "contract", instructions: null, segments: [] },
  };
  const entry = recorder.record({
    ...base,
    tools: spec.tools,
    messages: spec.systemTexts.map((text) => ({ role: "system", content: text })),
  });
  const joined = recorder.record({
    ...base,
    tools: [],
    messages: [{ role: "system", content: spec.systemTexts.join("\n") }],
  }).segments[0].sha1;
  const tools = modules.catalog.fingerprintTools(spec.tools);
  return {
    tools,
    system: entry.segments.map((segment) => segment.sha1),
    toolNames: spec.tools.map((tool) => tool.function.name),
    toolHashes: entry.tools.map((tool) => tool.sha1),
    key: `${tools}|${joined}`,
  };
}

async function evaluateExtra(modules, testCase) {
  const args = testCase.args;
  switch (testCase.fn) {
    case "summaryBudget":
      return modules.probe.summaryBudget(...args);
    case "collapseOldToolOutputs":
      return modules.probe.collapseOldToolOutputs(...args);
    case "keepConversationText":
      return modules.probe.keepConversationText(...args);
    case "dropOldestUntilFit":
      return modules.probe.dropOldestUntilFit(...args);
    case "fitSummaryInput":
      return modules.probe.fitSummaryInput(...args);
    case "buildSummaryRequestMessages": {
      const { provider, messages, systemMessages, neutralizePersona } = args[0];
      return captureSummaryRequest(modules, {
        provider,
        messages,
        ...(systemMessages === undefined ? {} : { systemMessages }),
        ...(neutralizePersona === undefined ? {} : { neutralizePersona }),
        reusePrefix: true,
      });
    }
    case "summaryFallbackRequest": {
      const { provider, messages, systemMessages, neutralizePersona, reusePrefix } = args[0];
      return captureSummaryRequest(modules, {
        provider,
        messages,
        ...(systemMessages === undefined ? {} : { systemMessages }),
        ...(neutralizePersona === undefined ? {} : { neutralizePersona }),
        ...(reusePrefix === undefined ? {} : { reusePrefix }),
      });
    }
    case "toolDigestRequest": {
      const { provider, outputs, reply } = args[0];
      const { result, requests } = await withFakeFetch(reply, () =>
        modules.compaction.summarizeToolOutputs({ provider, outputs }),
      );
      const request = requests.at(-1);
      return {
        requested: requests.length,
        messages: request ? request.messages : [],
        maxTokens: request ? (request.max_tokens ?? null) : null,
        digests: [...result],
      };
    }
    case "prefixFingerprint": {
      const snapshot = fingerprintSnapshot(modules, args[0]);
      return {
        tools: snapshot.tools,
        system: snapshot.system,
        toolHashes: snapshot.toolHashes,
        key: snapshot.key,
      };
    }
    case "prefixFingerprintDiff": {
      const before = fingerprintSnapshot(modules, args[0].before);
      const after = fingerprintSnapshot(modules, args[0].after);
      const diff = modules.cache.diffPrefix(
        {
          tools: before.tools,
          system: before.system,
          toolNames: before.toolNames,
          toolHashes: before.toolHashes,
        },
        {
          tools: after.tools,
          system: after.system,
          toolNames: after.toolNames,
          toolHashes: after.toolHashes,
        },
      );
      return {
        previous: before,
        next: after,
        diff,
        segments: modules.cache.prefixChangeSegments(diff),
      };
    }
    default:
      throw new Error(`unknown extra export ${testCase.fn}`);
  }
}

async function serializeExtra(modules) {
  const names = new Set();
  const results = [];
  for (const testCase of extraCases) {
    if (names.has(testCase.name)) throw new Error(`duplicate case name ${testCase.name}`);
    names.add(testCase.name);
    results.push({
      name: testCase.name,
      fn: testCase.fn,
      json: JSON.stringify(await evaluateExtra(modules, testCase)),
    });
  }
  return results;
}

async function recordExtra() {
  const modules = await loadExtraModules();
  const results = await serializeExtra(modules);
  await mkdir(extraDir, { recursive: true });
  await writeFile(
    path.join(extraDir, "cases.json"),
    `${JSON.stringify(
      { generatedBy: "scripts/rust-context-contract.mjs", count: extraCases.length, cases: extraCases },
      null,
      2,
    )}\n`,
    "utf8",
  );
  await writeFile(
    path.join(extraDir, "expected.json"),
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-context-contract.mjs",
        node: process.version,
        platform: process.platform,
        locale: Intl.NumberFormat().resolvedOptions().locale,
        count: results.length,
        results,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${results.length} governance-extra cases to ` +
      path.relative(repoRoot, extraDir).split(path.sep).join("/"),
  );
}

async function checkExtra() {
  const modules = await loadExtraModules();
  const actual = await serializeExtra(modules);
  const expectedPath = path.join(extraDir, "expected.json");
  let expected;
  try {
    expected = JSON.parse(await readFile(expectedPath, "utf8"));
  } catch {
    throw new Error(`${expectedPath} is missing: run record first`);
  }
  const byName = new Map(expected.results.map((entry) => [entry.name, entry.json]));
  const drifted = [];
  for (const entry of actual) {
    const recorded = byName.get(entry.name);
    if (recorded === undefined) drifted.push(`${entry.name}: not recorded`);
    else if (recorded !== entry.json) {
      drifted.push(`${entry.name}:\n  recorded ${recorded}\n  actual   ${entry.json}`);
    }
  }
  for (const name of byName.keys()) {
    if (!actual.some((entry) => entry.name === name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(
      `governance-extra contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`,
    );
  }
  console.log(`governance-extra contract matches the recording (${actual.length} cases)`);
}

function serializeAll(module) {
  const names = new Set();
  return cases.map((testCase) => {
    if (names.has(testCase.name)) throw new Error(`duplicate case name ${testCase.name}`);
    names.add(testCase.name);
    return {
      name: testCase.name,
      fn: testCase.fn,
      json: JSON.stringify(evaluate(module, testCase)),
    };
  });
}

async function recordGovernance() {
  const modules = await loadGovernanceModules();
  const results = await serializeGovernance(modules);
  await mkdir(governanceDir, { recursive: true });
  await writeFile(
    path.join(governanceDir, "cases.json"),
    `${JSON.stringify({ generatedBy: "scripts/rust-context-contract.mjs", count: governanceCases.length, cases: governanceCases }, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    path.join(governanceDir, "expected.json"),
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-context-contract.mjs",
        node: process.version,
        platform: process.platform,
        locale: Intl.NumberFormat().resolvedOptions().locale,
        count: results.length,
        results,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${results.length} governance cases to ` +
      path.relative(repoRoot, governanceDir).split(path.sep).join("/"),
  );
}

async function checkGovernance() {
  const modules = await loadGovernanceModules();
  const actual = await serializeGovernance(modules);
  const expectedPath = path.join(governanceDir, "expected.json");
  let expected;
  try {
    expected = JSON.parse(await readFile(expectedPath, "utf8"));
  } catch {
    throw new Error(`${expectedPath} is missing: run record first`);
  }
  const byName = new Map(expected.results.map((entry) => [entry.name, entry.json]));
  const drifted = [];
  for (const entry of actual) {
    const recorded = byName.get(entry.name);
    if (recorded === undefined) drifted.push(`${entry.name}: not recorded`);
    else if (recorded !== entry.json) {
      drifted.push(`${entry.name}:\n  recorded ${recorded}\n  actual   ${entry.json}`);
    }
  }
  for (const name of byName.keys()) {
    if (!actual.some((entry) => entry.name === name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(`governance contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`);
  }
  console.log(`governance contract matches the recording (${actual.length} cases)`);
}

async function record() {
  const module = await loadModule();
  const results = serializeAll(module);
  await recordGovernance();
  await recordExtra();
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ generatedBy: "scripts/rust-context-contract.mjs", count: cases.length, cases }, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-context-contract.mjs",
        node: process.version,
        platform: process.platform,
        // toLocaleString 的分组规则随 ICU 默认 locale 变；录下来便于排查差异。
        locale: Intl.NumberFormat().resolvedOptions().locale,
        count: results.length,
        results,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${results.length} context contract cases to ` +
      path.relative(repoRoot, fixturesDir).split(path.sep).join("/"),
  );
}

async function check() {
  const module = await loadModule();
  const actual = serializeAll(module);
  const expectedPath = path.join(fixturesDir, "expected.json");
  let expected;
  try {
    expected = JSON.parse(await readFile(expectedPath, "utf8"));
  } catch {
    throw new Error(`${expectedPath} is missing: run \`node scripts/rust-context-contract.mjs record\``);
  }
  const byName = new Map(expected.results.map((entry) => [entry.name, entry.json]));
  const drifted = [];
  for (const entry of actual) {
    const recorded = byName.get(entry.name);
    if (recorded === undefined) drifted.push(`${entry.name}: not recorded`);
    else if (recorded !== entry.json) drifted.push(`${entry.name}:\n  recorded ${recorded}\n  actual   ${entry.json}`);
  }
  for (const name of byName.keys()) {
    if (!actual.some((entry) => entry.name === name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(`context contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`);
  }
  console.log(`context contract matches the recording (${actual.length} cases)`);
  await checkGovernance();
  await checkExtra();
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-context-contract.mjs <record|check>");
  process.exitCode = 1;
}
