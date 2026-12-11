#!/usr/bin/env node
/**
 * 子 Agent 结果契约的 fixtures（`meowcode-rs/fixtures/child-result/`）。
 *
 *   node scripts/rust-child-result-contract.mjs record   用 Node 的 child-result.js 跑矩阵
 *   node scripts/rust-child-result-contract.mjs check    重跑并与录制比对
 *
 * 结果以 `JSON.stringify` **原文**（字符串）入档，Rust 侧逐字节比对：
 * 键序、可选字段的省略、数字格式都会在字节层面暴露出来，而不是被反序列化悄悄吃掉。
 *
 * 矩阵覆盖：围栏块提取（无块 / 多块取最后一个 / 畸形 / 顶层非对象）、status 别名、verdict 形态、
 * findings 与 checked 的条数上限 / 截断 / 去重 / 类型污染、宿主观测合并、9 个契约角色 × 8 条
 * fail-closed 规则的命中与未命中、buildChildResult 的四种 turnStatus、renderChildResult 的
 * 可选字段组合。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "child-result");
const fixtureFile = path.join(fixturesDir, "child-result-contract.json");
const module = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "child-result.js")).href
);

/** `AgentRole` 联合（`src/agent/types.ts`）：13 个，含 4 个不受契约约束的角色。 */
const ALL_ROLES = [
  "general",
  "explore",
  "planner",
  "scoper",
  "depth-prober",
  "implementer",
  "reviewer",
  "verifier",
  "fresh-verifier",
  "juror",
  "sweeper",
  "goal-checker",
  "custom",
];

const cases = [];
/** 结果一律存 `JSON.stringify` 原文；Rust 用自己的序列化结果逐字节比对。 */
function add(op, name, input, result) {
  cases.push({ op, name, input, result: JSON.stringify(result) });
}

// ---------------------------------------------------------------------------
// 输入构造器：键序必须与 Node 产出的 ChildResult 一致（normalizeChildResult 的字面量序），
// 因为 merge / validate 都是 `{ ...result }` 展开——输入键序即输出键序。
// ---------------------------------------------------------------------------

function childResult(overrides = {}) {
  const out = {
    status: overrides.status ?? "completed",
    summary: overrides.summary ?? "ok",
    findings: overrides.findings ?? [],
    checked: overrides.checked ?? [],
  };
  if ("verdict" in overrides) out.verdict = overrides.verdict;
  out.filesChanged = overrides.filesChanged ?? [];
  out.commands = overrides.commands ?? [];
  out.blockMissing = overrides.blockMissing ?? false;
  out.valid = overrides.valid ?? true;
  if ("invalidReason" in overrides) out.invalidReason = overrides.invalidReason;
  return out;
}

/** 报告 = 一句前言 + 一个 ```json 围栏块。 */
const fenced = (value) => `Prose.\n\`\`\`json\n${JSON.stringify(value)}\n\`\`\``;
const fencedRaw = (text) => `Prose.\n\`\`\`json\n${text}\n\`\`\``;

// ---------------------------------------------------------------------------
// normalizeChildResult
// ---------------------------------------------------------------------------

const NORMALIZE_REPORTS = [
  ["no-fence", "All done, nothing to report."],
  ["no-fence-empty", ""],
  ["no-fence-whitespace", "   \n\t  "],
  ["no-fence-long", "x".repeat(800)],
  ["no-fence-long-emoji", "\u{1F600}".repeat(400)],
  ["no-fence-long-mixed", "\u{1F600}".repeat(100) + "tail " + "y".repeat(700)],
  ["fence-without-json-tag", "text\n```\n{\"summary\":\"x\"}\n```"],
  ["fence-space-before-tag", "``` json\n{\"summary\":\"x\"}\n```"],
  ["fence-json-uppercase", "```JSON\n{\"status\":\"completed\",\"summary\":\"upper\"}\n```"],
  ["fence-json-mixed-case", "```Json\n{\"status\":\"completed\",\"summary\":\"mixed\"}\n```"],
  ["fence-json-tag-with-tabs", "```json\t \n{\"summary\":\"tabs\"}\n```"],
  ["two-blocks-last-wins", "```json\n{\"summary\":\"first\"}\n```\nmid\n```json\n{\"summary\":\"second\"}\n```"],
  [
    "three-blocks-last-wins",
    "```json\n{\"summary\":\"a\"}\n```\n```json\n{\"summary\":\"b\"}\n```\n```json\n{\"summary\":\"c\"}\n```",
  ],
  ["block-then-trailing-text", "```json\n{\"summary\":\"block\"}\n```\ntrailing prose"],
  ["prose-then-block", "intro prose\n```json\n{\"summary\":\"block\"}\n```"],
  ["block-only", "```json\n{\"summary\":\"only\"}\n```"],
  ["malformed-json", "```json\n{\"status\":\n```"],
  ["malformed-trailing-comma", "```json\n{\"status\":\"completed\",}\n```"],
  ["malformed-single-quotes", "```json\n{'summary':'x'}\n```"],
  ["malformed-unquoted-key", "```json\n{summary:\"x\"}\n```"],
  ["malformed-two-values", "```json\n{\"a\":1}{\"b\":2}\n```"],
  ["unclosed-fence", "```json\n{\"status\":\"completed\"}"],
  ["empty-block", "```json```"],
  ["empty-block-spaces", "```json   ```"],
  ["whitespace-block", "```json\n   \n```"],
  ["block-no-newline", "```json{\"summary\":\"tight\"}```"],
  ["block-crlf", "```json\r\n{\"summary\":\"crlf\"}\r\n```"],
  ["block-nbsp-padding", "```json\u00A0{\"summary\":\"nbsp\"}\u00A0```"],
  ["block-nel-padding", "```json\u0085{\"summary\":\"nel\"}\u0085```"],
  ["block-bom-padding", "\uFEFF```json\n{\"summary\":\"bom\"}\n```\uFEFF"],
  ["report-bom-and-nel-padding", "\uFEFF  \u0085```json\n{\"status\":\"completed\"}\n```  \uFEFF"],
  ["top-level-array", "```json\n[1,2,3]\n```"],
  ["top-level-array-of-objects", "```json\n[{\"status\":\"completed\"}]\n```"],
  ["top-level-null", "```json\nnull\n```"],
  ["top-level-number", "```json\n42\n```"],
  ["top-level-string", "```json\n\"text\"\n```"],
  ["top-level-true", "```json\ntrue\n```"],
  ["top-level-false", "```json\nfalse\n```"],
  ["inner-fence-in-string", "```json\n{\"summary\":\"a```b\"}\n```"],
  ["opening-inside-capture", "```json {a} ```json {b} ```"],
  ["duplicate-keys", "```json\n{\"summary\":\"first\",\"summary\":\"second\"}\n```"],
  ["out-of-range-number", "```json\n{\"summary\":\"n\",\"extra\":1e400}\n```"],
  ["out-of-range-number-negative", "```json\n{\"summary\":\"n\",\"extra\":-1e400}\n```"],
  ["empty-object", "```json\n{}\n```"],
  [
    "unknown-keys-only",
    fencedRaw('{"foo":1,"bar":{"deep":[1,2,3]},"baz":null}'),
  ],
  [
    "full-block",
    fenced({
      status: "completed",
      summary: "  full summary  ",
      checked: ["a.ts:1", "pnpm test \u2192 exit 0"],
      findings: [{ severity: "major", message: "  boom  ", location: "  a.ts:2  " }],
      verdict: "PASS",
    }),
  ],
];
for (const [name, report] of NORMALIZE_REPORTS) {
  add("normalizeChildResult", name, { report }, module.normalizeChildResult(report));
}

// status 别名：字符串走 trim + toLowerCase，非字符串一律 failed。
const STATUS_VALUES = [
  "completed",
  "done",
  "success",
  "succeeded",
  "passed",
  "ok",
  "blocked",
  "block",
  "stuck",
  "interrupted",
  "failed",
  "error",
  "COMPLETED",
  "Completed",
  " completed ",
  "  OK  ",
  "Ok",
  "BLOCKED",
  "Stuck",
  "DONE",
  "",
  "   ",
  "unknown-status",
  42,
  0,
  1.5,
  true,
  false,
  null,
  {},
  [],
  ["completed"],
  { value: "completed" },
];
STATUS_VALUES.forEach((value, index) => {
  const report = fencedRaw(`{"status":${JSON.stringify(value)},"summary":"s"}`);
  add(
    "normalizeChildResult",
    `status-${index}-${typeof value === "string" ? JSON.stringify(value) : JSON.stringify(value)}`,
    { report },
    module.normalizeChildResult(report),
  );
});
{
  const report = fencedRaw('{"summary":"s"}');
  add("normalizeChildResult", "status-missing", { report }, module.normalizeChildResult(report));
}

// verdict：trim + toUpperCase，只认 PASS / FAIL；FAIL + completed 降级为 failed。
const VERDICT_VALUES = [
  "PASS",
  "pass",
  " Pass ",
  "FAIL",
  "fail",
  " Fail ",
  "fAiL",
  "YES",
  "PASSED",
  "",
  "   ",
  null,
  42,
  true,
  {},
  [],
];
VERDICT_VALUES.forEach((value, index) => {
  const report = fencedRaw(
    `{"status":"completed","summary":"s","verdict":${JSON.stringify(value)}}`,
  );
  add(
    "normalizeChildResult",
    `verdict-${index}-${JSON.stringify(value)}`,
    { report },
    module.normalizeChildResult(report),
  );
});
{
  const report = fencedRaw('{"status":"completed","summary":"s"}');
  add(
    "normalizeChildResult",
    "verdict-missing",
    { report },
    module.normalizeChildResult(report),
  );
}
for (const [name, status, verdict] of [
  ["verdict-fail-status-done", "done", "FAIL"],
  ["verdict-fail-status-failed", "failed", "FAIL"],
  ["verdict-fail-status-blocked", "blocked", "FAIL"],
  ["verdict-pass-status-blocked", "blocked", "PASS"],
  ["verdict-pass-status-failed", "failed", "PASS"],
  ["verdict-fail-status-ok", "ok", "fail"],
]) {
  const report = fencedRaw(
    `{"status":${JSON.stringify(status)},"summary":"s","verdict":${JSON.stringify(verdict)}}`,
  );
  add("normalizeChildResult", name, { report }, module.normalizeChildResult(report));
}

// summary：空 / 纯空白 / 非字符串一律回落到「全文 trim 后前 600 字符」。
const SUMMARY_VALUES = [
  "",
  "   ",
  "\u00A0\u00A0",
  "\u0085",
  "\uFEFF",
  "  padded  ",
  "x".repeat(600),
  "x".repeat(601),
  "x".repeat(700),
  "\u{1F600}".repeat(300),
  "\u{1F600}".repeat(400),
  "\u{1F600}".repeat(100) + "tail",
  "line\nbreak\ttab",
  "quote\"back\\slash",
  "\u4e2d\u6587\u6458\u8981",
  "  \uFEFFtrimmed\uFEFF  ",
  42,
  null,
  true,
  {},
  [],
  ["s"],
];
SUMMARY_VALUES.forEach((value, index) => {
  const report = `Prose ${typeof value === "string" ? value.length : "n"}.\n\`\`\`json\n{"status":"completed","summary":${JSON.stringify(value)}}\n\`\`\``;
  add(
    "normalizeChildResult",
    `summary-${index}-${typeof value === "string" ? `len${value.length}` : JSON.stringify(value)}`,
    { report },
    module.normalizeChildResult(report),
  );
});
{
  const report = fencedRaw('{"status":"completed"}');
  add(
    "normalizeChildResult",
    "summary-missing",
    { report },
    module.normalizeChildResult(report),
  );
}

// findings：数组取前 20 条 **原始** 条目，message 非空才留。
const FINDING_ITEMS = [
  null,
  42,
  "str",
  true,
  [],
  [{}],
  {},
  { message: 42 },
  { message: null },
  { message: true },
  { message: "" },
  { message: "   " },
  { message: "  m  " },
  { message: "m", location: 42 },
  { message: "m", location: null },
  { message: "m", location: "" },
  { message: "m", location: "   " },
  { message: "m", location: "  L  " },
  { message: "x".repeat(400) },
  { message: "x".repeat(401) },
  { message: "  " + "x".repeat(500) + "  " },
  { message: "\u{1F600}".repeat(200) },
  { message: "m", severity: "CRITICAL" },
  { message: "m", severity: " major " },
  { message: "m", severity: "minor" },
  { message: "m", severity: "MAJOR" },
  { message: "m", severity: "Critical" },
  { message: "m", severity: "high" },
  { message: "m", severity: "" },
  { message: "m", severity: 42 },
  { message: "m", severity: null },
  { message: "m", location: "L".repeat(200) },
  { message: "m", location: "L".repeat(201) },
  { message: "m", location: "  " + "L".repeat(250) + "  " },
  { message: "m", location: "\u{1F600}".repeat(100) },
  { severity: "critical" },
  { message: "m", severity: "major", location: "L", extra: "ignored" },
];
FINDING_ITEMS.forEach((item, index) => {
  const report = fenced({ status: "completed", summary: "s", findings: [item] });
  add(
    "normalizeChildResult",
    `finding-item-${index}`,
    { report },
    module.normalizeChildResult(report),
  );
});
for (const [name, findings] of [
  ["findings-not-array-string", "nope"],
  ["findings-not-array-number", 42],
  ["findings-not-array-null", null],
  ["findings-not-array-object", { message: "m" }],
  ["findings-not-array-bool", true],
  ["findings-empty", []],
  ["findings-20", Array.from({ length: 20 }, (_, i) => ({ severity: "minor", message: `m${i}` }))],
  ["findings-21", Array.from({ length: 21 }, (_, i) => ({ severity: "minor", message: `m${i}` }))],
  ["findings-25", Array.from({ length: 25 }, (_, i) => ({ severity: "minor", message: `m${i}` }))],
  [
    "findings-20-invalid-then-5-valid",
    [
      ...Array.from({ length: 20 }, () => ({ message: "" })),
      ...Array.from({ length: 5 }, (_, i) => ({ message: `late${i}` })),
    ],
  ],
  [
    "findings-25-mixed",
    [
      null,
      { message: "keep1" },
      42,
      { message: "   " },
      { message: "keep2", severity: "critical" },
      ...Array.from({ length: 20 }, (_, i) => ({ message: `m${i}`, location: `f${i}` })),
    ],
  ],
  [
    "findings-long-message-and-location",
    [{ severity: "critical", message: "x".repeat(900), location: "L".repeat(900) }],
  ],
]) {
  const report = fenced({ status: "completed", summary: "s", findings });
  add("normalizeChildResult", name, { report }, module.normalizeChildResult(report));
}
{
  const report = fencedRaw('{"status":"completed","summary":"s"}');
  add(
    "normalizeChildResult",
    "findings-missing",
    { report },
    module.normalizeChildResult(report),
  );
}

// checked：前 20 条原始条目 → trim → 非空 → 截 200 → 按内容去重（保首次顺序）。
const CHECKED_ITEMS = [
  "a",
  " a ",
  "",
  "   ",
  42,
  null,
  true,
  {},
  [],
  ["a"],
  "x".repeat(200),
  "x".repeat(201),
  "x".repeat(250),
  "\u{1F600}".repeat(100),
  "  " + "y".repeat(300) + "  ",
  "file.ts:12",
  "pnpm test \u2192 exit 0",
  "\u4e2d\u6587",
  "\u00A0padded\u00A0",
  "\uFEFFbom\uFEFF",
];
CHECKED_ITEMS.forEach((item, index) => {
  const report = fenced({ status: "completed", summary: "s", checked: [item] });
  add(
    "normalizeChildResult",
    `checked-item-${index}`,
    { report },
    module.normalizeChildResult(report),
  );
});
for (const [name, checked] of [
  ["checked-not-array-string", "nope"],
  ["checked-not-array-number", 42],
  ["checked-not-array-null", null],
  ["checked-not-array-object", { a: 1 }],
  ["checked-not-array-bool", false],
  ["checked-empty", []],
  ["checked-20", Array.from({ length: 20 }, (_, i) => `c${i}`)],
  ["checked-21", Array.from({ length: 21 }, (_, i) => `c${i}`)],
  ["checked-25", Array.from({ length: 25 }, (_, i) => `c${i}`)],
  ["checked-dedupe", ["a", "a", "b", " a ", "b", "c", "A"]],
  ["checked-dedupe-after-truncation", ["z".repeat(250), "z".repeat(250), "z".repeat(300)]],
  [
    "checked-dedupe-across-cap",
    [...Array.from({ length: 20 }, (_, i) => `c${i}`), "c0", "c1", "c2"],
  ],
  ["checked-order-with-holes", ["", "first", "   ", "second", null, "first", "third"]],
]) {
  const report = fenced({ status: "completed", summary: "s", checked });
  add("normalizeChildResult", name, { report }, module.normalizeChildResult(report));
}
{
  const report = fencedRaw('{"status":"completed","summary":"s"}');
  add(
    "normalizeChildResult",
    "checked-missing",
    { report },
    module.normalizeChildResult(report),
  );
}

// ---------------------------------------------------------------------------
// mergeHostObservations
// ---------------------------------------------------------------------------

const MERGE_CASES = [
  ["empty", childResult(), { filesChanged: [], commands: [] }],
  [
    "dedupe-preserves-first-order",
    childResult(),
    { filesChanged: ["a", "b", "a", "c", "b", "a"], commands: [] },
  ],
  [
    "overwrites-model-self-report",
    childResult({
      filesChanged: ["model.ts"],
      commands: [{ argv: "model cmd", exitCode: 1 }],
    }),
    { filesChanged: ["host.ts"], commands: [{ argv: "host cmd", exitCode: 0 }] },
  ],
  [
    "argv-truncate-299",
    childResult(),
    { filesChanged: [], commands: [{ argv: "x".repeat(299), exitCode: 0 }] },
  ],
  [
    "argv-truncate-300",
    childResult(),
    { filesChanged: [], commands: [{ argv: "x".repeat(300), exitCode: 0 }] },
  ],
  [
    "argv-truncate-301",
    childResult(),
    { filesChanged: [], commands: [{ argv: "x".repeat(301), exitCode: 0 }] },
  ],
  [
    "argv-truncate-1000",
    childResult(),
    { filesChanged: [], commands: [{ argv: "x".repeat(1000), exitCode: 0 }] },
  ],
  [
    "argv-emoji",
    childResult(),
    { filesChanged: [], commands: [{ argv: "\u{1F600}".repeat(200), exitCode: 0 }] },
  ],
  ["argv-empty", childResult(), { filesChanged: [], commands: [{ argv: "", exitCode: 0 }] }],
  [
    "argv-unicode",
    childResult(),
    { filesChanged: [], commands: [{ argv: "\u4e2d\u6587\u547d\u4ee4 --flag", exitCode: 2 }] },
  ],
  [
    "multiple-commands",
    childResult(),
    {
      filesChanged: [],
      commands: [
        { argv: "pnpm test", exitCode: 0 },
        { argv: "pnpm lint", exitCode: 1 },
        { argv: "git status", exitCode: 0 },
      ],
    },
  ],
  [
    "exit-code-range",
    childResult(),
    {
      filesChanged: [],
      commands: [
        { argv: "a", exitCode: 0 },
        { argv: "b", exitCode: 1 },
        { argv: "c", exitCode: -1 },
        { argv: "d", exitCode: 127 },
        { argv: "e", exitCode: 255 },
        { argv: "f", exitCode: 65535 },
        { argv: "g", exitCode: 2147483647 },
      ],
    },
  ],
  [
    "dedupe-unicode",
    childResult(),
    { filesChanged: ["\u4e2d", "\u6587", "\u4e2d", "\u6587"], commands: [] },
  ],
  [
    "dedupe-long-paths",
    childResult(),
    {
      filesChanged: ["src/a.ts", "src/a.ts", "src/b.ts", "src/a.ts"],
      commands: [],
    },
  ],
  [
    "many-files",
    childResult(),
    {
      filesChanged: Array.from({ length: 50 }, (_, i) => `f${i % 25}.ts`),
      commands: [],
    },
  ],
  [
    "keeps-verdict-and-invalid-reason",
    childResult({ verdict: "PASS", valid: false, invalidReason: "OLD" }),
    { filesChanged: ["x.ts"], commands: [{ argv: "y", exitCode: 0 }] },
  ],
  [
    "keeps-blocked-status",
    childResult({ status: "blocked", summary: "stuck", blockMissing: true }),
    { filesChanged: [], commands: [] },
  ],
  [
    "keeps-failed-status",
    childResult({ status: "failed", summary: "boom", findings: [{ severity: "minor", message: "m" }] }),
    { filesChanged: ["x.ts"], commands: [] },
  ],
  [
    "keeps-checked-and-findings",
    childResult({
      checked: ["a.ts:1", "b.ts:2"],
      findings: [
        { severity: "critical", message: "m1", location: "a.ts:1" },
        { severity: "minor", message: "m2" },
      ],
    }),
    { filesChanged: ["a.ts"], commands: [{ argv: "pnpm test", exitCode: 0 }] },
  ],
];
for (const [name, result, observations] of MERGE_CASES) {
  add(
    "mergeHostObservations",
    name,
    { result, observations },
    module.mergeHostObservations(result, observations),
  );
}

// ---------------------------------------------------------------------------
// validateChildResult：13 个角色 × 规则命中 / 未命中
// ---------------------------------------------------------------------------

/** 全证据基线：juror 之外的角色带 verdict 也无妨（Node 只在 juror 分支读它）。 */
const baseline = () =>
  childResult({
    status: "completed",
    summary: "ok",
    findings: [],
    checked: ["a.ts:1"],
    verdict: "PASS",
    filesChanged: ["a.ts"],
    commands: [{ argv: "pnpm test", exitCode: 0 }],
  });

for (const role of ALL_ROLES) {
  const states = [
    ["baseline-valid", baseline()],
    ["block-missing", { ...baseline(), blockMissing: true }],
    [
      "failed-no-findings",
      childResult({
        status: "failed",
        summary: "boom",
        checked: ["a.ts:1"],
        verdict: "PASS",
        filesChanged: ["a.ts"],
        commands: [{ argv: "pnpm test", exitCode: 0 }],
      }),
    ],
    [
      "failed-with-findings",
      childResult({
        status: "failed",
        summary: "boom",
        findings: [{ severity: "major", message: "m" }],
        checked: ["a.ts:1"],
        verdict: "PASS",
        filesChanged: ["a.ts"],
        commands: [{ argv: "pnpm test", exitCode: 0 }],
      }),
    ],
    [
      "blocked",
      childResult({
        status: "blocked",
        summary: "stuck",
        checked: ["a.ts:1"],
        verdict: "PASS",
        filesChanged: ["a.ts"],
        commands: [{ argv: "pnpm test", exitCode: 0 }],
      }),
    ],
    ["empty-summary", { ...baseline(), summary: "" }],
    ["whitespace-summary", { ...baseline(), summary: "   \u00A0 " }],
    ["no-files", { ...baseline(), filesChanged: [] }],
    ["no-commands", { ...baseline(), commands: [] }],
    ["no-verdict", (() => {
      const out = baseline();
      delete out.verdict;
      return out;
    })()],
    ["verdict-fail", { ...baseline(), verdict: "FAIL" }],
    ["no-checked", { ...baseline(), checked: [] }],
  ];
  for (const [name, result] of states) {
    add(
      "validateChildResult",
      `${role}/${name}`,
      { role, result },
      module.validateChildResult(role, result),
    );
  }
}

// 规则优先级与 invalidReason 的原地覆盖
const VALIDATE_EXTRA = [
  ["priority/block-missing-beats-empty-summary", "implementer", childResult({ summary: "", blockMissing: true })],
  ["priority/block-missing-beats-failed-status", "reviewer", childResult({ status: "failed", blockMissing: true })],
  ["priority/empty-summary-beats-implementer-files", "implementer", childResult({ summary: "  ", filesChanged: [] })],
  ["priority/empty-summary-beats-verifier-commands", "verifier", childResult({ summary: "", commands: [] })],
  ["priority/empty-summary-beats-juror-verdict", "juror", childResult({ summary: "", commands: [] })],
  ["priority/juror-verdict-beats-checked", "juror", childResult({ verdict: undefined, checked: [] })],
  ["priority/juror-fail-beats-checked", "juror", childResult({ verdict: "FAIL", checked: [] })],
  ["priority/implementer-files-beats-checked", "implementer", childResult({ filesChanged: [], checked: [] })],
  ["priority/verifier-commands-beats-checked", "verifier", childResult({ commands: [], checked: [] })],
  [
    "priority/reviewer-failed-no-findings-beats-everything",
    "reviewer",
    childResult({ status: "failed", summary: "", blockMissing: true, checked: [] }),
  ],
  [
    "reason/replaces-existing-reason",
    "implementer",
    childResult({ filesChanged: [], valid: false, invalidReason: "OLD" }),
  ],
  [
    "reason/keeps-existing-reason-when-still-invalid",
    "general",
    childResult({ valid: false, invalidReason: "OLD" }),
  ],
  [
    "reason/keeps-valid-true-when-no-rule-hits",
    "general",
    childResult({ valid: true }),
  ],
  [
    "reason/blocked-keeps-existing-invalid",
    "reviewer",
    childResult({ status: "blocked", valid: false, invalidReason: "OLD" }),
  ],
  [
    "reason/juror-fail-with-failed-status-is-valid",
    "juror",
    childResult({ status: "failed", verdict: "FAIL", checked: [] }),
  ],
  [
    "reason/reviewer-blocked-without-findings-is-valid",
    "reviewer",
    childResult({ status: "blocked", findings: [] }),
  ],
  [
    "reason/evidence-role-blocked-without-checked",
    "goal-checker",
    childResult({ status: "blocked", checked: [] }),
  ],
  [
    "reason/implementer-blocked-without-files",
    "implementer",
    childResult({ status: "blocked", filesChanged: [] }),
  ],
];
for (const [name, role, result] of VALIDATE_EXTRA) {
  add(
    "validateChildResult",
    name,
    { role, result },
    module.validateChildResult(role, result),
  );
}

// ---------------------------------------------------------------------------
// buildChildResult
// ---------------------------------------------------------------------------

const GOOD_REPORT = fenced({
  status: "completed",
  summary: "did the thing",
  checked: ["a.ts:1", "pnpm test \u2192 exit 0"],
  findings: [],
  verdict: "PASS",
});
const GOOD_OBS = {
  filesChanged: ["a.ts"],
  commands: [{ argv: "pnpm test", exitCode: 0 }],
};

for (const role of ALL_ROLES) {
  add(
    "buildChildResult",
    `${role}/completed`,
    { role, report: GOOD_REPORT, turnStatus: "completed", errorMessage: null, observations: GOOD_OBS },
    module.buildChildResult({
      role,
      report: GOOD_REPORT,
      turnStatus: "completed",
      observations: GOOD_OBS,
    }),
  );
}
for (const turnStatus of [
  "completed",
  "aborted",
  "interrupted",
  "failed",
  "error",
  "timeout",
  "",
  "COMPLETED",
  "Aborted",
  "stopped",
]) {
  add(
    "buildChildResult",
    `turn-status/${turnStatus || "blank"}`,
    {
      role: "implementer",
      report: GOOD_REPORT,
      turnStatus,
      errorMessage: null,
      observations: GOOD_OBS,
    },
    module.buildChildResult({
      role: "implementer",
      report: GOOD_REPORT,
      turnStatus,
      observations: GOOD_OBS,
    }),
  );
}
const BUILD_EXTRA = [
  ["completed/no-block", "implementer", "just prose, no block", "completed", null, GOOD_OBS],
  ["completed/empty-report", "implementer", "", "completed", null, GOOD_OBS],
  ["completed/whitespace-report", "implementer", "   \n ", "completed", null, GOOD_OBS],
  ["completed/empty-observations", "implementer", GOOD_REPORT, "completed", null, { filesChanged: [], commands: [] }],
  [
    "completed/reviewer-no-checked",
    "reviewer",
    fenced({ status: "completed", summary: "s", checked: [] }),
    "completed",
    null,
    GOOD_OBS,
  ],
  [
    "completed/juror-no-verdict",
    "juror",
    fenced({ status: "completed", summary: "s", checked: ["a"] }),
    "completed",
    null,
    GOOD_OBS,
  ],
  [
    "completed/juror-verdict-fail",
    "juror",
    fenced({ status: "completed", summary: "s", checked: ["a"], verdict: "FAIL" }),
    "completed",
    null,
    GOOD_OBS,
  ],
  [
    "completed/blocked-status-in-report",
    "scoper",
    fenced({ status: "blocked", summary: "stuck" }),
    "completed",
    null,
    GOOD_OBS,
  ],
  ["aborted/empty-report", "implementer", "", "aborted", null, GOOD_OBS],
  ["aborted/whitespace-report", "implementer", "  \u00A0 ", "aborted", null, GOOD_OBS],
  ["aborted/long-report", "implementer", "x".repeat(900), "aborted", null, GOOD_OBS],
  ["aborted/emoji-report", "implementer", "\u{1F600}".repeat(400), "aborted", null, GOOD_OBS],
  ["aborted/reviewer", "reviewer", GOOD_REPORT, "aborted", null, GOOD_OBS],
  ["aborted/with-error-message", "implementer", GOOD_REPORT, "aborted", "ignored", GOOD_OBS],
  ["interrupted/empty-report", "verifier", "", "interrupted", null, GOOD_OBS],
  ["interrupted/reviewer", "reviewer", GOOD_REPORT, "interrupted", null, GOOD_OBS],
  ["failed/empty-report", "implementer", "", "failed", null, GOOD_OBS],
  ["failed/whitespace-report", "implementer", "   ", "failed", null, GOOD_OBS],
  ["failed/error-message", "implementer", GOOD_REPORT, "failed", "boom", GOOD_OBS],
  ["failed/error-message-padded", "implementer", GOOD_REPORT, "failed", "   boom   ", GOOD_OBS],
  ["failed/error-message-blank", "implementer", GOOD_REPORT, "failed", "   ", GOOD_OBS],
  ["failed/error-message-empty", "implementer", GOOD_REPORT, "failed", "", GOOD_OBS],
  ["failed/error-message-long", "implementer", GOOD_REPORT, "failed", "e".repeat(900), GOOD_OBS],
  [
    "failed/error-message-emoji",
    "implementer",
    GOOD_REPORT,
    "failed",
    "\u{1F600}".repeat(400),
    GOOD_OBS,
  ],
  ["failed/error-message-null-uses-report", "implementer", "report text", "failed", null, GOOD_OBS],
  ["failed/reviewer-no-findings", "reviewer", GOOD_REPORT, "failed", "boom", GOOD_OBS],
  ["failed/juror", "juror", GOOD_REPORT, "failed", "boom", GOOD_OBS],
  ["failed/with-observations", "verifier", GOOD_REPORT, "failed", "boom", GOOD_OBS],
];
for (const [name, role, report, turnStatus, errorMessage, observations] of BUILD_EXTRA) {
  const input = { role, report, turnStatus, errorMessage, observations };
  add(
    "buildChildResult",
    name,
    input,
    module.buildChildResult({
      role,
      report,
      turnStatus,
      ...(errorMessage === null ? {} : { errorMessage }),
      observations,
    }),
  );
}

// ---------------------------------------------------------------------------
// renderChildResult
// ---------------------------------------------------------------------------

const RENDER_CASES = [
  ["minimal", childResult()],
  ["empty-summary", childResult({ summary: "" })],
  ["blocked", childResult({ status: "blocked", summary: "stuck" })],
  ["failed", childResult({ status: "failed", summary: "boom" })],
  ["invalid-reason", childResult({ valid: false, invalidReason: "MISSING_RESULT_BLOCK" })],
  ["invalid-reason-empty-string", childResult({ valid: false, invalidReason: "" })],
  ["verdict-pass", childResult({ verdict: "PASS" })],
  ["verdict-fail", childResult({ verdict: "FAIL" })],
  ["verdict-and-reason", childResult({ verdict: "FAIL", valid: false, invalidReason: "JUROR_FAILED_CANNOT_COMPLETE" })],
  ["checked", childResult({ checked: ["a.ts:1", "pnpm test \u2192 exit 0"] })],
  ["files-changed", childResult({ filesChanged: ["a.ts", "b.ts"] })],
  ["commands", childResult({ commands: [{ argv: "pnpm test", exitCode: 0 }] })],
  ["commands-many", childResult({ commands: [{ argv: "a", exitCode: 0 }, { argv: "b", exitCode: 127 }] })],
  ["findings-one", childResult({ findings: [{ severity: "critical", message: "m" }] })],
  [
    "findings-with-location",
    childResult({
      findings: [
        { severity: "critical", message: "m1", location: "a.ts:1" },
        { severity: "major", message: "m2", location: "b.ts:2" },
        { severity: "minor", message: "m3" },
      ],
    }),
  ],
  [
    "everything",
    childResult({
      status: "completed",
      summary: "all fields",
      findings: [{ severity: "major", message: "m", location: "a.ts:1" }],
      checked: ["a.ts:1"],
      verdict: "PASS",
      filesChanged: ["a.ts"],
      commands: [{ argv: "pnpm test", exitCode: 0 }],
      valid: false,
      invalidReason: "EMPTY_SUMMARY",
    }),
  ],
  ["empty-optionals-stay-omitted", childResult({ checked: [], filesChanged: [], commands: [], findings: [] })],
  ["summary-escapes", childResult({ summary: "quote\" back\\slash\nnewline\ttab" })],
  ["summary-control-chars", childResult({ summary: "a\u0001b\u001fc\u007fd" })],
  ["summary-unicode", childResult({ summary: "\u4e2d\u6587 \u2192 \u{1F600} \u2028 \u2029" })],
  ["summary-long", childResult({ summary: "x".repeat(600) })],
  ["checked-escapes", childResult({ checked: ["a\"b", "c\\d", "e\nf"] })],
  ["files-unicode", childResult({ filesChanged: ["\u4e2d\u6587.ts", "src/\u{1F600}.ts"] })],
  ["argv-escapes", childResult({ commands: [{ argv: "echo \"hi\"\n", exitCode: 0 }] })],
  ["invalid-valid-false-no-reason", childResult({ valid: false })],
  ["blocked-with-evidence", childResult({ status: "blocked", summary: "s", checked: ["a"], filesChanged: ["b"], commands: [{ argv: "c", exitCode: 1 }] })],
];
for (const [name, result] of RENDER_CASES) {
  add("renderChildResult", name, { result }, module.renderChildResult(result));
}

// ---------------------------------------------------------------------------
// 常量与落盘
// ---------------------------------------------------------------------------

const constants = {
  childResultRoles: JSON.stringify([...module.CHILD_RESULT_ROLES]),
  evidenceRoles: JSON.stringify([...module.EVIDENCE_ROLES]),
  childResultContract: module.CHILD_RESULT_CONTRACT,
};

const caseCounts = {};
for (const entry of cases) caseCounts[entry.op] = (caseCounts[entry.op] ?? 0) + 1;

const payload = {
  meta: {
    totalCases: cases.length,
    caseCounts,
    roles: ALL_ROLES,
    invalidReasons: [
      "MISSING_RESULT_BLOCK",
      "REVIEW_FAILED_WITHOUT_FINDINGS",
      "EMPTY_SUMMARY",
      "IMPLEMENTER_COMPLETED_WITHOUT_FILE_CHANGES",
      "VERIFIER_COMPLETED_WITHOUT_COMMANDS",
      "JUROR_MISSING_VERDICT",
      "JUROR_FAILED_CANNOT_COMPLETE",
      "COMPLETED_WITHOUT_CHECKED_EVIDENCE",
    ],
  },
  constants,
  cases,
};

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(fixtureFile, JSON.stringify(payload, null, 2) + "\n", "utf8");
  console.log(
    `recorded ${cases.length} child-result cases to meowcode-rs/fixtures/child-result/child-result-contract.json`,
  );
} else if (command === "check") {
  const stored = JSON.parse(await readFile(fixtureFile, "utf8"));
  const same =
    JSON.stringify(stored.constants) === JSON.stringify(constants) &&
    JSON.stringify(stored.cases) === JSON.stringify(cases);
  console.log(same ? `${cases.length} cases match` : "child-result-contract.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
