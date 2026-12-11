#!/usr/bin/env node
// 执行类工具契约录制器（run_command / run_code / job）。
//
// 用法：
//   node scripts/rust-tool-exec-contract.mjs record
//
// Node 侧是唯一事实来源：工具语义一律走 `dist/agent/tools.js` 的 `executeTool`，
// 后台任务走 `dist/agent/jobs.js` 的本地 JobManager（不起真实后台服务），
// `run_code` 的写 / 命令桥用假 `HostToolBridge` 驱动。
//
// 落盘：`meowcode-rs/fixtures/tool-exec/*.json`，Rust 侧 `meow-tool-exec/tests/contract.rs`
// 逐字节比对。为了让两侧可比，这里对**非确定性**字段做归一化（时间戳、随机后缀、
// 耗时、job id、临时目录名、工作区与工作区外落点的绝对路径）；Rust 测试用同一套规则。

import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  executeTool,
  truncateMiddle,
  truncateOutput,
  shellMisuseHint,
  runCommandToolDescription,
} from "../dist/agent/tools.js";
import { commandEnv, withPythonUtf8Env, withPlainOutputEnv } from "../dist/agent/exec/env.js";
import { decodeCommandOutput, createOutputSink, getLegacyOutputLabel } from "../dist/agent/exec/encoding.js";
import { UTF8_OUTPUT_PREAMBLE, EXIT_CODE_SUFFIX, powerShellArgv } from "../dist/agent/exec/powershell.js";
import { defaultShellLabel, isPosixShellPath, posixShellArgv } from "../dist/agent/exec/posix-shell.js";
import { commandTimeoutHint } from "../dist/agent/exec/shell-guidance.js";
import { createLocalJobManager } from "../dist/agent/jobs.js";
import { jobToolDefinition, isJobTool } from "../dist/agent/job-tools.js";
import { setSandboxSettings, resetSandboxSettingsForTests } from "../dist/agent/sandbox/policy.js";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const FIXTURE_DIR = path.join(REPO_ROOT, "meowcode-rs", "fixtures", "tool-exec");

/** 工作区外的固定落点（沙箱必须拦下它）；两侧都用 `os.tmpdir()` 解析，结果一致。 */
// 用正斜杠：这段路径要嵌进 `node -e "..."` 的 JS 字符串里，反斜杠会被当成转义符吃掉。
const OUTSIDE_PATH = path.join(os.tmpdir(), "meow-exec-contract-outside.txt").split(String.fromCharCode(92)).join("/");
const OUTSIDE_DIR = path.join(os.tmpdir(), "meow-exec-contract-outside-dir").split(String.fromCharCode(92)).join("/");

const NEWLINE = String.fromCharCode(10);

// ---------------------------------------------------------------------------
// 归一化（Rust 测试里有一份逐条对应的实现）
// ---------------------------------------------------------------------------

/** `.meowcode/tool-output/<tool>-<stamp>-<rand>.log` 的文件名归一化。 */
function normalizeToolOutputNames(text) {
  return text.replace(
    /(\.meowcode[\\/]tool-output[\\/][A-Za-z0-9_]+)-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z-[0-9a-f]{8}\.log/g,
    "$1-<STAMP>-<RAND>.log",
  );
}

/** run_code / job 回执里的耗时、id 与沙箱私有 temp 名。 */
function normalizeText(text, workspace) {
  let out = text;
  if (workspace) {
    out = out.split(workspace).join("<WS>");
    out = out.split(workspace.replace(/\\/g, "\\\\")).join("<WS>");
  }
  out = normalizeToolOutputNames(out);
  out = out.replace(/\bjob-[0-9a-z]+-[0-9a-f]{6}\b/g, "job-<ID>");
  out = out.replace(/ in \d+\.\ds/g, " in <SECS>s");
  out = out.replace(/still running after \d+s/g, "still running after <SECS>s");
  out = out.replace(/\bmb-[A-Za-z0-9]{6}\b/g, "mb-<TMP>");
  out = out.split(OUTSIDE_PATH).join("<OUTSIDE>");
  out = out.split(OUTSIDE_DIR).join("<OUTSIDE_DIR>");
  return out;
}

function normalizeValue(value, workspace) {
  if (typeof value === "string") return normalizeText(value, workspace);
  if (Array.isArray(value)) return value.map((item) => normalizeValue(item, workspace));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = normalizeValue(item, workspace);
    return out;
  }
  return value;
}

/** `{{OUTSIDE}}` / `{{OUTSIDE_DIR}}` → 真实绝对路径（录制时替换，比对时再归一化回占位符）。 */
function substitutePlaceholders(value) {
  if (typeof value === "string") {
    return value.split("{{OUTSIDE_DIR}}").join(OUTSIDE_DIR).split("{{OUTSIDE}}").join(OUTSIDE_PATH);
  }
  if (Array.isArray(value)) return value.map(substitutePlaceholders);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = substitutePlaceholders(item);
    return out;
  }
  return value;
}

// ---------------------------------------------------------------------------
// 工作区与文件树
// ---------------------------------------------------------------------------

async function makeWorkspace(tag) {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), `meow-exec-${tag}-`));
  return await fs.realpath(dir);
}

async function applySetup(workspace, setup) {
  for (const entry of setup ?? []) {
    const target = path.join(workspace, entry.path);
    await fs.mkdir(path.dirname(target), { recursive: true });
    if (entry.binary !== undefined) {
      await fs.writeFile(target, Buffer.from(entry.binary));
    } else {
      await fs.writeFile(target, entry.content ?? "", "utf8");
    }
  }
}

async function snapshotTree(workspace, sortLog) {
  const entries = [];
  async function walk(dir, relative) {
    const items = await fs.readdir(dir, { withFileTypes: true });
    items.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const item of items) {
      const rel = relative ? `${relative}/${item.name}` : item.name;
      if (item.isDirectory()) {
        entries.push({ path: normalizeToolOutputNames(rel), kind: "dir" });
        await walk(path.join(dir, item.name), rel);
        continue;
      }
      const data = await fs.readFile(path.join(dir, item.name));
      const isText = !data.includes(0);
      let content = isText ? data.toString("utf8") : "<BINARY>";
      // readMany / Promise.all 的日志行顺序在 Node 侧不确定（真并行 IO），按行排序后比对
      if (sortLog && rel.includes("tool-output")) {
        content = content.split(NEWLINE).sort().join(NEWLINE);
      }
      entries.push({
        path: normalizeToolOutputNames(rel),
        kind: "file",
        content,
      });
    }
  }
  await walk(workspace, "");
  return entries;
}

async function cleanup(dir) {
  await fs.rm(dir, { recursive: true, force: true }).catch(() => undefined);
}

// ---------------------------------------------------------------------------
// 用例收集
// ---------------------------------------------------------------------------

const cases = [];

function push(group, id, payload) {
  cases.push({ group, id, ...payload });
}

/** 纯逻辑用例：不需要工作区。 */
function pureCase(id, call, args, output) {
  push("pure", id, { kind: "pure", call, args, output });
}

/** `ToolRunOptions` 里只有一部分能进 JSON（函数 / manager 要脱敏）。 */
function serializableOptions(options) {
  const out = {};
  if (options.sandbox) out.sandbox = options.sandbox;
  if (options.allowOutsideWorkspace) out.allowOutsideWorkspace = options.allowOutsideWorkspace;
  if (options.jobs) out.jobs = "<local>";
  // 假桥的三种行为要能区分：ok / fail / throw
  if (options.hostToolBridge) out.hostToolBridge = options.hostToolBridge.__marker ?? "<fake:ok>";
  return out;
}

/** 工具用例：在临时工作区里跑一次 `executeTool`，再记文件树。 */
async function toolCase(group, id, { tool, input, setup, options, sandbox, prepare, sortLog }) {
  const workspace = await makeWorkspace(id);
  try {
    await applySetup(workspace, setup);
    resetSandboxSettingsForTests();
    if (sandbox) setSandboxSettings(sandbox);
    const runOptions = { ...(options ?? {}) };
    if (prepare) await prepare(workspace);
    const realInput = substitutePlaceholders(input);
    const result = await executeTool(tool, realInput, workspace, runOptions);
    push(group, id, {
      kind: "tool",
      tool,
      input: normalizeValue(substitutePlaceholders(input), workspace),
      setup: setup ?? [],
      sandbox: sandbox ?? null,
      options: normalizeValue(serializableOptions(runOptions), workspace),
      sortLog: sortLog === true,
      result: normalizeValue(result, workspace),
      tree: await snapshotTree(workspace, sortLog === true),
    });
  } finally {
    await cleanup(workspace);
  }
}

/** 后台任务序列：一个本地 JobManager 上按顺序跑多步，`job_id` 记成 `job-<N>` 占位符。 */
async function jobSequenceCase(id, { steps, setup }) {
  const workspace = await makeWorkspace(id);
  const manager = createLocalJobManager();
  try {
    await applySetup(workspace, setup);
    resetSandboxSettingsForTests();
    const created = [];
    const results = [];
    for (const step of steps) {
      const input = { ...step.input };
      if (typeof input.job_id === "string" && /^job-<\d+>$/.test(input.job_id)) {
        const index = Number(input.job_id.slice(5, -1));
        input.job_id = created[index] ?? "job-missing";
      }
      const result = await executeTool(step.tool, input, workspace, { jobs: manager });
      results.push(result);
      if (step.tool === "run_command" && step.input.background === true) {
        for (const job of await manager.list()) {
          if (!created.includes(job.id)) created.push(job.id);
        }
      }
    }
    const remap = (value) => {
      if (typeof value === "string") {
        let out = value;
        created.forEach((real, index) => {
          out = out.split(real).join(`job-<${index}>`);
        });
        return out;
      }
      if (Array.isArray(value)) return value.map(remap);
      if (value && typeof value === "object") {
        const out = {};
        for (const [key, item] of Object.entries(value)) out[key] = remap(item);
        return out;
      }
      return value;
    };
    push("job", id, {
      kind: "sequence",
      steps: steps.map((step) => normalizeValue(step, workspace)),
      setup: setup ?? [],
      options: { jobs: "<local>" },
      results: remap(normalizeValue(results, workspace)),
      tree: await snapshotTree(workspace, false),
    });
  } finally {
    for (const job of await manager.list().catch(() => [])) {
      await manager.kill(job.id).catch(() => undefined);
    }
    await cleanup(workspace);
  }
}

// ---------------------------------------------------------------------------
// 1. 纯逻辑
// ---------------------------------------------------------------------------

function recordPure() {
  const middleInputs = [
    ["short", "hello world"],
    ["empty", ""],
    ["one-line", "single line"],
    ["crlf", "a\r\nb\r\nc"],
    ["long-ascii", "x".repeat(4000)],
    ["long-lines", Array.from({ length: 400 }, (_, i) => `line ${i}`).join("\n")],
    ["long-cjk", "中文输出".repeat(1200)],
    ["mixed", `${"a".repeat(2000)}\n${"中".repeat(2000)}\n${"z".repeat(2000)}`],
    ["surrogate", "😀".repeat(1500)],
    ["trailing-newline", `${"y".repeat(3000)}\n`],
  ];
  for (const [name, text] of middleInputs) {
    pureCase(`truncateMiddle:${name}`, "truncateMiddle", [text], truncateMiddle(text));
    pureCase(`truncateMiddle:${name}:budget-50`, "truncateMiddle", [text, 50], truncateMiddle(text, 50));
  }

  for (const [name, text] of [
    ["short", "hello"],
    ["long", "q".repeat(9000)],
    ["cjk", "中".repeat(4000)],
  ]) {
    pureCase(`truncateOutput:${name}`, "truncateOutput", [text], truncateOutput(text));
  }

  const decodeInputs = [
    ["ascii", Buffer.from("plain ascii\n", "utf8"), undefined],
    ["empty", Buffer.alloc(0), undefined],
    ["utf8-cjk", Buffer.from("中文输出\n", "utf8"), undefined],
    ["utf8-bom", Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from("after bom", "utf8")]), undefined],
    ["gbk-single", Buffer.from([0xd6, 0xd0]), "gb18030"],
    ["gbk-line", Buffer.from([0xd6, 0xd0, 0x0a]), "gb18030"],
    [
      "gbk-mixed",
      Buffer.concat([Buffer.from("utf8中", "utf8"), Buffer.from([0x0a]), Buffer.from([0xd6, 0xd0])]),
      "gb18030",
    ],
    ["gbk-no-label", Buffer.from([0xd6, 0xd0]), undefined],
    ["invalid-utf8", Buffer.from([0xff, 0xfe, 0x41]), undefined],
    ["incomplete-tail", Buffer.concat([Buffer.from("中", "utf8"), Buffer.from([0xe4, 0xb8])]), undefined],
    ["crlf", Buffer.from("a\r\nb\r\n", "utf8"), undefined],
    ["latin1-bytes", Buffer.from([0x61, 0xe9, 0x62]), "gb18030"],
  ];
  for (const [name, buffer, label] of decodeInputs) {
    pureCase(
      `decodeCommandOutput:${name}`,
      "decodeCommandOutput",
      [Array.from(buffer), label ?? null],
      decodeCommandOutput(buffer, label),
    );
  }

  const envInputs = [
    ["safe", { PATH: "p", TEMP: "t", HOME: "h", SYSTEMROOT: "r" }],
    ["credentials", { MY_API_KEY: "k", GITHUB_TOKEN: "t", AWS_REGION: "cn" }],
    ["prefixes", { KUBECONFIG: "k", NETRC: "n", PGPASSFILE: "p", NPM_CONFIG_REGISTRY: "r" }],
    ["meowcode", { MEOWCODE_SANDBOX: "{}", MeowCode_X: "1", PATH: "p" }],
    ["word-boundary", { KEYFOO: "a", AKEY: "b", MY_KEY_VALUE: "c", KEY: "d" }],
    ["empty", {}],
  ];
  for (const [name, env] of envInputs) {
    pureCase(`commandEnv:${name}`, "commandEnv", [env], commandEnv(env));
  }
  for (const [name, env] of [
    ["case-variants", { pythonutf8: "0", PythonIoEncoding: "latin1", PATH: "p" }],
    ["clean", { PATH: "p" }],
  ]) {
    pureCase(`withPythonUtf8Env:${name}`, "withPythonUtf8Env", [env], withPythonUtf8Env({ ...env }));
  }
  for (const [name, env] of [
    ["color-vars", { FORCE_COLOR: "1", CLICOLOR: "1", COLORTERM: "truecolor", PATH: "p" }],
    ["clean", { PATH: "p" }],
  ]) {
    pureCase(`withPlainOutputEnv:${name}`, "withPlainOutputEnv", [env], withPlainOutputEnv({ ...env }));
  }

  const misuseInputs = [
    ["win-not-recognized", "foo : The term 'foo' is not recognized as the name of a cmdlet", "win32"],
    ["win-not-recognized-7", "The term 'foo' is not recognized as a name of a cmdlet", "win32"],
    ["win-and-separator", "The token '&&' is not a valid statement separator", "win32"],
    ["win-and-separator-2", "'&&' is not a valid separator", "win32"],
    ["win-bash-builtin", "sudo: not recognized", "win32"],
    ["win-bash-builtin-newline", "ok\n  export FOO=1", "win32"],
    ["win-none", "everything is fine", "win32"],
    ["win-word-only", "chmodx is fine", "win32"],
    ["posix-powershell-cmd", "Get-Content: command not found", "linux"],
    ["posix-not-found-tail", "bash: line 1: Get-ChildItem: command not found", "linux"],
    ["posix-none", "ls: command not found", "linux"],
    ["posix-plain", "ok", "linux"],
  ];
  for (const [name, output, platform] of misuseInputs) {
    pureCase(
      `shellMisuseHint:${name}`,
      "shellMisuseHint",
      [output, platform],
      shellMisuseHint(output, platform) ?? null,
    );
  }
  for (const platform of ["win32", "linux", "darwin"]) {
    pureCase(`commandTimeoutHint:${platform}`, "commandTimeoutHint", [platform], commandTimeoutHint(platform));
    pureCase(
      `runCommandToolDescription:${platform}`,
      "runCommandToolDescription",
      [platform],
      runCommandToolDescription(platform),
    );
  }

  for (const [name, command] of [
    ["simple", "Get-ChildItem"],
    ["with-quotes", "Write-Output 'a b'"],
    ["multiline", "Write-Output 'a'\nWrite-Output 'b'"],
    ["empty", ""],
  ]) {
    pureCase(`powerShellArgv:${name}`, "powerShellArgv", [command], powerShellArgv(command));
    pureCase(`posixShellArgv:${name}`, "posixShellArgv", [command], posixShellArgv(command));
  }
  pureCase("UTF8_OUTPUT_PREAMBLE", "UTF8_OUTPUT_PREAMBLE", [], UTF8_OUTPUT_PREAMBLE);
  pureCase("EXIT_CODE_SUFFIX", "EXIT_CODE_SUFFIX", [], EXIT_CODE_SUFFIX);

  for (const shell of ["/bin/zsh", "/bin/bash", "/bin/sh", "/usr/bin/fish", "/opt/nushell", "zsh", "SH", "/bin/dash"]) {
    pureCase(
      `isPosixShellPath:${shell.replace(/[^a-z0-9]/gi, "_")}`,
      "isPosixShellPath",
      [shell],
      isPosixShellPath(shell),
    );
  }
  for (const platform of ["win32", "linux", "darwin", "freebsd"]) {
    pureCase(`defaultShellLabel:${platform}`, "defaultShellLabel", [platform], defaultShellLabel(platform));
  }

  const sinkScenarios = [
    ["under-limit", 100, [Buffer.from("hello")]],
    ["exactly-limit", 10, [Buffer.from("0123456789")]],
    ["over-limit", 40, [Buffer.from("0123456789"), Buffer.from("abcdefghij"), Buffer.from("klmnopqrst")]],
    ["tail-line-aligned", 40, [Buffer.from("0123456789\nabcdefghij\nklmnopqrst\nuvwxyz")]],
    ["single-chunk-over", 16, [Buffer.from("0123456789abcdefghij")]],
    ["empty", 100, []],
  ];
  for (const [name, limit, chunks] of sinkScenarios) {
    const sink = createOutputSink(limit);
    for (const chunk of chunks) sink.push(chunk);
    pureCase(`createOutputSink:${name}`, "createOutputSink", [limit, chunks.map((c) => Array.from(c))], {
      buffer: Array.from(sink.buffer()),
      tail: Array.from(sink.tail()),
      omittedBytes: sink.omittedBytes,
      capped: sink.capped,
    });
  }

  pureCase("jobToolDefinition", "jobToolDefinition", [], jobToolDefinition);
  for (const name of ["job", "run_command", "run_code", "", "Job"]) {
    pureCase(`isJobTool:${name || "empty"}`, "isJobTool", [name], isJobTool(name));
  }
}

// ---------------------------------------------------------------------------
// 2. run_command（无沙箱）
// ---------------------------------------------------------------------------

async function recordRunCommand() {
  const basic = [
    ["echo", { command: "echo hello" }],
    ["echo-empty", { command: "echo ''" }],
    ["node-print", { command: "node -e \"console.log('from node')\"" }],
    ["node-no-newline", { command: "node -e \"process.stdout.write('abc')\"" }],
    ["node-stderr", { command: "node -e \"console.error('to stderr')\"" }],
    ["node-both", { command: "node -e \"console.log('out');console.error('err')\"" }],
    ["exit-zero", { command: "node -e \"process.exit(0)\"" }],
    ["exit-one", { command: "node -e \"process.exit(1)\"" }],
    ["exit-three", { command: "node -e \"process.exit(3)\"" }],
    ["exit-255", { command: "node -e \"process.exit(255)\"" }],
    ["no-output", { command: "node -e \"\"" }],
    ["multiline", { command: "node -e \"console.log('a');console.log('b');console.log('c')\"" }],
    ["cjk", { command: "node -e \"console.log('中文输出')\"" }],
    ["emoji", { command: "node -e \"console.log('😀🎉')\"" }],
    ["ansi", { command: "node -e \"console.log('\\u001b[31mred\\u001b[0m')\"" }],
    ["ansi-partial", { command: "node -e \"process.stdout.write('a\\u001b[38;5;196mb')\"" }],
    ["crlf", { command: "node -e \"process.stdout.write('a\\r\\nb\\r\\n')\"" }],
    ["gbk-bytes", { command: "node -e \"process.stdout.write(Buffer.from([0xd6,0xd0]))\"" }],
    ["gbk-line", { command: "node -e \"process.stdout.write(Buffer.from([0xd6,0xd0,0x0a]))\"" }],
    // 非法字节 + 旧码页回退不在契约里：ICU（Node）与 encoding_rs（Rust）对「非法字节之后
    // 还能不能继续吃后面的合法 GBK 序列」处理不同（0xFF 0xFE 0x41 → Node 给 U+FFFD U+FA0D，
    // encoding_rs 只给一个 U+FFFD）。合法 GBK 字节（gbk-bytes / gbk-line）逐字节一致。
    ["write-file", { command: "node -e \"require('fs').writeFileSync('made.txt','x')\"" }],
    ["empty-command", { command: "" }],
    ["blank-command", { command: "   " }],
    ["timeout-clamp-low", { command: "echo hi", timeout_ms: 10 }],
    ["timeout-clamp-high", { command: "echo hi", timeout_ms: 9_999_999 }],
    ["timeout-non-number", { command: "echo hi", timeout_ms: "abc" }],
    ["timeout-null", { command: "echo hi", timeout_ms: null }],
    ["sleep-hint", { command: "echo Start-Sleep -Seconds 5" }],
    ["sleep-hint-small", { command: "echo Start-Sleep -Seconds 1" }],
    ["sleep-hint-posix", { command: "echo sleep 30" }],
    ["sleep-hint-timeout", { command: "echo timeout /t 10" }],
    ["misuse-and", { command: "node -e \"console.log(\\\"The token '&&' is not a valid statement separator\\\")\"" }],
    ["misuse-bash-builtin", { command: "node -e \"console.log('sudo: not recognized')\"" }],
    ["misuse-none", { command: "echo fine" }],
    ["env-no-color", { command: "node -e \"console.log(process.env.NO_COLOR + '|' + process.env.TERM + '|' + process.env.PYTHONUTF8)\"" }],
    ["env-no-secret", { command: "node -e \"console.log(String(process.env.MEOWCODE_SANDBOX))\"" }],
    ["cwd-is-workspace", { command: "node -e \"console.log(require('fs').readdirSync('.').length >= 0)\"" }],
    ["stdin-closed", { command: "node -e \"process.stdin.on('data',()=>{});process.stdin.on('end',()=>console.log('eof'))\"" }],
  ];
  for (const [id, input] of basic) {
    await toolCase("run-command", id, { tool: "run_command", input });
  }

  await toolCase("run-command", "long-output-tokens", {
    tool: "run_command",
    input: { command: "node -e \"for(let i=0;i<4000;i++)console.log('line '+i)\"" },
  });
  await toolCase("run-command", "long-output-cjk", {
    tool: "run_command",
    input: { command: "node -e \"for(let i=0;i<3000;i++)console.log('中文行 '+i)\"" },
  });
  await toolCase("run-command", "capped-output", {
    tool: "run_command",
    input: { command: "node -e \"process.stdout.write('x'.repeat(1500000))\"" },
  });
  await toolCase("run-command", "capped-stderr", {
    tool: "run_command",
    input: { command: "node -e \"process.stderr.write('y'.repeat(1200000))\"" },
  });

  await toolCase("run-command", "timeout-kill", {
    tool: "run_command",
    input: { command: "node -e \"setTimeout(()=>{},60000)\"", timeout_ms: 1200 },
  });
  await toolCase("run-command", "timeout-with-output", {
    tool: "run_command",
    input: { command: "node -e \"console.log('before');setTimeout(()=>{},60000)\"", timeout_ms: 1200 },
  });
}

// ---------------------------------------------------------------------------
// 3. run_command（沙箱 enforce）
// ---------------------------------------------------------------------------

async function recordRunCommandSandbox() {
  const enabled = { enabled: true, writableRoots: [], allowTemp: true };
  const prepareOutside = async () => {
    await fs.writeFile(OUTSIDE_PATH, "outside\n", "utf8");
    // 目录必须先不存在，`mkdir` 才会真的去创建并撞上沙箱
    await fs.rm(OUTSIDE_DIR, { recursive: true, force: true }).catch(() => undefined);
  };

  const cases = [
    ["write-inside", { command: "node -e \"require('fs').writeFileSync('inside.txt','ok');console.log('done')\"" }],
    ["read-inside", { command: "node -e \"console.log(require('fs').readFileSync('seed.txt','utf8'))\"" }],
    ["write-outside", { command: "node -e \"require('fs').writeFileSync('{{OUTSIDE}}','x')\"" }],
    ["delete-outside", { command: "node -e \"require('fs').unlinkSync('{{OUTSIDE}}')\"" }],
    ["mkdir-outside", { command: "node -e \"require('fs').mkdirSync('{{OUTSIDE_DIR}}')\"" }],
    ["copy-outside", { command: "node -e \"require('fs').copyFileSync('seed.txt','{{OUTSIDE}}')\"" }],
    ["plain-exit", { command: "node -e \"process.exit(4)\"" }],
    ["echo", { command: "echo sandboxed" }],
    ["no-output", { command: "node -e \"\"" }],
  ];
  for (const [id, input] of cases) {
    await toolCase("run-command-sandbox", id, {
      tool: "run_command",
      input,
      setup: [{ path: "seed.txt", content: "seed\n" }],
      sandbox: enabled,
      prepare: prepareOutside,
    });
  }

  // 沙箱关闭时同一批命令照常执行（对照组）
  await toolCase("run-command-sandbox", "disabled-write-inside", {
    tool: "run_command",
    input: { command: "node -e \"require('fs').writeFileSync('inside.txt','ok');console.log('done')\"" },
    setup: [{ path: "seed.txt", content: "seed\n" }],
  });
  await toolCase("run-command-sandbox", "disabled-write-outside", {
    tool: "run_command",
    input: { command: "node -e \"require('fs').writeFileSync('{{OUTSIDE}}','x');console.log('written')\"" },
    setup: [{ path: "seed.txt", content: "seed\n" }],
    prepare: prepareOutside,
  });
}

// ---------------------------------------------------------------------------
// 4. job（本地 JobManager）
// ---------------------------------------------------------------------------

async function recordJob() {
  const statics = [
    ["list-empty", [{ tool: "job", input: { action: "list" } }]],
    ["unknown-action", [{ tool: "job", input: { action: "bogus" } }]],
    ["unknown-action-with-id", [{ tool: "job", input: { action: "bogus", job_id: "job-x" } }]],
    ["missing-job-id", [{ tool: "job", input: { action: "output" } }]],
    ["missing-job-id-input", [{ tool: "job", input: { action: "input", job_id: "  " } }]],
    ["missing-job-id-wait", [{ tool: "job", input: { action: "wait" } }]],
    ["missing-job-id-kill", [{ tool: "job", input: { action: "kill" } }]],
    ["not-found", [{ tool: "job", input: { action: "output", job_id: "job-nope" } }]],
    ["not-found-offset", [{ tool: "job", input: { action: "output", job_id: "job-nope", offset: 5 } }]],
    ["wait-not-found", [{ tool: "job", input: { action: "wait", job_id: "job-nope", timeout_ms: 1000 } }]],
    ["wait-not-found-output", [{ tool: "job", input: { action: "wait", job_id: "job-nope", until: "output", timeout_ms: 1000 } }]],
    ["kill-not-found", [{ tool: "job", input: { action: "kill", job_id: "job-nope" } }]],
    ["resize-missing-cols", [{ tool: "job", input: { action: "resize", job_id: "job-nope" } }]],
    ["resize-out-of-range", [{ tool: "job", input: { action: "resize", job_id: "job-nope", cols: 5, rows: 5 } }]],
    ["resize-rows-out-of-range", [{ tool: "job", input: { action: "resize", job_id: "job-nope", cols: 80, rows: 500 } }]],
    ["resize-cols-too-many", [{ tool: "job", input: { action: "resize", job_id: "job-nope", cols: 501, rows: 24 } }]],
    ["resize-not-found", [{ tool: "job", input: { action: "resize", job_id: "job-nope", cols: 80, rows: 24 } }]],
    ["resize-zero-rows", [{ tool: "job", input: { action: "resize", job_id: "job-nope", cols: 80, rows: 0 } }]],
    ["input-missing-data", [{ tool: "job", input: { action: "input", job_id: "job-nope" } }]],
    ["input-empty-data", [{ tool: "job", input: { action: "input", job_id: "job-nope", data: "" } }]],
    ["action-missing", [{ tool: "job", input: {} }]],
    ["action-number", [{ tool: "job", input: { action: 7 } }]],
  ];
  for (const [id, steps] of statics) {
    await jobSequenceCase(id, { steps });
  }

  await jobSequenceCase("lifecycle", {
    steps: [
      { tool: "run_command", input: { command: "node -e \"console.log('JOB-OK')\"", background: true } },
      { tool: "job", input: { action: "list" } },
      { tool: "job", input: { action: "wait", job_id: "job-<0>", timeout_ms: 15_000 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>" } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", offset: 0 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", offset: 3 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", offset: 999_999 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", max_chars: 200 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", max_chars: 1 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>", max_chars: "abc" } },
      { tool: "job", input: { action: "wait", job_id: "job-<0>", until: "output", timeout_ms: 5_000 } },
      { tool: "job", input: { action: "input", job_id: "job-<0>", data: "hello" } },
      { tool: "job", input: { action: "resize", job_id: "job-<0>", cols: 100, rows: 30 } },
      { tool: "job", input: { action: "kill", job_id: "job-<0>" } },
      { tool: "job", input: { action: "output", job_id: "job-<0>" } },
      { tool: "job", input: { action: "list" } },
    ],
  });

  await jobSequenceCase("two-jobs", {
    steps: [
      { tool: "run_command", input: { command: "node -e \"console.log('FIRST')\"", background: true } },
      { tool: "run_command", input: { command: "node -e \"console.log('SECOND')\"", background: true } },
      { tool: "job", input: { action: "list" } },
      { tool: "job", input: { action: "output", job_id: "job-<0>" } },
      { tool: "job", input: { action: "output", job_id: "job-<1>" } },
    ],
  });

  await jobSequenceCase("running-job", {
    steps: [
      {
        tool: "run_command",
        input: { command: "node -e \"console.log('SLOW');setTimeout(()=>{},30000)\"", background: true },
      },
      { tool: "job", input: { action: "wait", job_id: "job-<0>", timeout_ms: 1200 } },
      { tool: "job", input: { action: "output", job_id: "job-<0>" } },
      { tool: "job", input: { action: "wait", job_id: "job-<0>", until: "output", timeout_ms: 5_000 } },
      { tool: "job", input: { action: "list" } },
      { tool: "job", input: { action: "kill", job_id: "job-<0>" } },
      { tool: "job", input: { action: "output", job_id: "job-<0>" } },
    ],
  });

  // 后台任务不可用（没有 jobs 选项）
  await toolCase("job", "background-unavailable", {
    tool: "run_command",
    input: { command: "echo hi", background: true },
  });
  await toolCase("job", "job-unavailable", {
    tool: "job",
    input: { action: "list" },
  });
}

// ---------------------------------------------------------------------------
// 5. run_code
// ---------------------------------------------------------------------------

function fakeBridge(behaviour = "ok") {
  const bridge = async (tool, args) => {
    if (behaviour === "throw") throw new Error(`bridge refused ${tool}`);
    if (behaviour === "fail") return { ok: false, output: `denied ${tool}` };
    return { ok: true, output: `fake:${tool}:${JSON.stringify(args)}` };
  };
  bridge.__marker = `<fake:${behaviour}>`;
  return bridge;
}

async function recordRunCode() {
  const setup = [
    { path: "a.txt", content: "alpha\nbeta\n" },
    { path: "b.txt", content: "gamma\n" },
    { path: "sub/c.txt", content: "delta\n" },
    { path: "bin.dat", binary: [0, 1, 2, 3] },
  ];

  // `*` 后缀 = 该用例的沙箱日志行顺序在 Node 侧不确定（真并行 IO），按行排序后比对
  const snippets = [
    ["return-string", "return \"hello\";"],
    ["return-number", "return 42;"],
    ["return-bool", "return true;"],
    ["return-null", "return null;"],
    ["return-undefined", "const x = 1;"],
    ["return-object", "return { a: 1, b: \"two\", c: [3] };"],
    ["return-array", "return [1, 2, 3];"],
    ["return-nested", "return { list: [{ k: \"v\" }], n: null };"],
    ["return-long", "return \"z\".repeat(20000);"],
    ["return-cjk-long", "return \"中\".repeat(15000);"],
    ["console-log", "console.log(\"hi\", 1, { a: 2 }); return \"ok\";"],
    ["console-warn", "console.warn(\"warned\"); return \"ok\";"],
    ["console-error", "console.error(\"bad\"); return \"ok\";"],
    ["console-info", "console.info(\"info\"); return \"ok\";"],
    ["console-long-arg", "console.log(\"x\".repeat(800)); return 1;"],
    ["console-undefined", "console.log(undefined); return 1;"],
    ["console-circular", "const o = {}; o.self = o; console.log(o); return 1;"],
    ["throw-error", "throw new Error(\"boom\");"],
    ["throw-string", "throw \"plain string\";"],
    ["throw-object", "throw { code: 7 };"],
    ["async-await", "const v = await Promise.resolve(7); return v;"],
    ["meow-read", "return await meow.read(\"a.txt\");"],
    ["meow-read-cjk", "return await meow.read(\"b.txt\");"],
    ["meow-read-missing", "return await meow.read(\"nope.txt\");"],
    ["meow-read-directory", "return await meow.read(\"sub\");"],
    ["meow-read-binary", "return await meow.read(\"bin.dat\");"],
    ["meow-read-empty-arg", "return await meow.read(\"\");"],
    ["meow-read-non-string", "return await meow.read(42);"],
    ["meow-read-outside", "return await meow.read(\"../escape.txt\");"],
    ["meow-readMany", "return await meow.readMany([\"a.txt\"]);"],
    ["meow-readMany-two*", "return await meow.readMany([\"a.txt\", \"b.txt\"]);"],
    ["meow-readMany-missing*", "return await meow.readMany([\"a.txt\", \"nope.txt\"]);"],
    ["meow-readMany-not-array", "return await meow.readMany(\"a.txt\");"],
    ["meow-readMany-empty", "return await meow.readMany([]);"],
    ["meow-readMany-numbers*", "return await meow.readMany([1, 2]);"],
    ["meow-listDir", "return await meow.listDir();"],
    ["meow-listDir-sub", "return await meow.listDir(\"sub\");"],
    ["meow-listDir-missing", "return await meow.listDir(\"nope\");"],
    ["meow-listDir-non-string", "return await meow.listDir(7);"],
    ["meow-grep", "return await meow.grep(\"alpha\");"],
    ["meow-grep-none", "return await meow.grep(\"zzz\");"],
    ["meow-grep-case-insensitive", "return await meow.grep(\"ALPHA\", { caseSensitive: false });"],
    ["meow-grep-fixed", "return await meow.grep(\"alpha\", { fixed: true });"],
    ["meow-grep-path", "return await meow.grep(\"delta\", { path: \"sub\" });"],
    ["meow-grep-empty", "return await meow.grep(\"\");"],
    ["meow-glob", "return await meow.glob(\"*.txt\");"],
    ["meow-glob-none", "return await meow.glob(\"*.md\");"],
    ["meow-glob-path", "return await meow.glob(\"*.txt\", { path: \"sub\" });"],
    ["meow-glob-max", "return await meow.glob(\"*.txt\", { maxResults: 1 });"],
    ["meow-glob-empty", "return await meow.glob(\"  \");"],
    ["meow-write", "return await meow.write(\"out.txt\", \"written\");"],
    ["meow-write-force", "return await meow.write(\"out.txt\", \"x\", { force: true });"],
    ["meow-write-non-string-content", "return await meow.write(\"out.txt\", 5);"],
    ["meow-edit", "return await meow.edit(\"a.txt\", \"alpha\", \"ALPHA\");"],
    ["meow-edit-replace-all", "return await meow.edit(\"a.txt\", \"a\", \"A\", { replaceAll: true });"],
    ["meow-edit-missing-old", "return await meow.edit(\"a.txt\", \"\", \"x\");"],
    ["meow-multiEdit", "return await meow.multiEdit([{ path: \"a.txt\", oldString: \"alpha\", newString: \"A\" }]);"],
    ["meow-multiEdit-empty", "return await meow.multiEdit([]);"],
    ["meow-multiEdit-not-array", "return await meow.multiEdit(\"x\");"],
    ["meow-run", "return await meow.run(\"echo hi\");"],
    ["meow-run-empty", "return await meow.run(\"\");"],
    // `meow.nope()` 的报错措辞由 JS 引擎决定：V8 给 "TypeError: meow.nope is not a function"，
    // QuickJS 只给 "TypeError: not a function"。桥本身没有 unknown 分支可达（沙箱工厂只挂九个方法）。
    ["meow-no-require", "return typeof require;"],
    ["meow-no-process", "return typeof process;"],
    ["meow-no-fetch", "return typeof fetch;"],
    ["meow-call-cap", "for (let i = 0; i < 250; i++) await meow.read(\"a.txt\"); return 1;"],
    ["meow-multiple-calls", "const a = await meow.read(\"a.txt\"); const b = await meow.read(\"b.txt\"); return a.length + b.length;"],
    ["meow-then-chain", "return meow.read(\"a.txt\").then((t) => t.length);"],
    ["meow-promise-all*", "const rs = await Promise.all([meow.read(\"a.txt\"), meow.read(\"b.txt\")]); return rs.map((r) => r.length);"],
  ];

  for (const [rawId, code] of snippets) {
    const sortLog = rawId.endsWith("*");
    const id = sortLog ? rawId.slice(0, -1) : rawId;
    await toolCase("run-code", id, {
      tool: "run_code",
      input: { code },
      setup,
      options: { hostToolBridge: fakeBridge("ok") },
      sortLog,
    });
  }

  for (const [id, code] of [
    ["bridge-fail-write", "return await meow.write(\"out.txt\", \"x\");"],
    ["bridge-fail-run", "return await meow.run(\"echo hi\");"],
    ["bridge-fail-edit", "return await meow.edit(\"a.txt\", \"a\", \"b\");"],
  ]) {
    await toolCase("run-code", id, {
      tool: "run_code",
      input: { code },
      setup,
      options: { hostToolBridge: fakeBridge("fail") },
    });
  }
  for (const [id, code] of [
    ["bridge-throw-write", "return await meow.write(\"out.txt\", \"x\");"],
    ["bridge-throw-run", "return await meow.run(\"echo hi\");"],
  ]) {
    await toolCase("run-code", id, {
      tool: "run_code",
      input: { code },
      setup,
      options: { hostToolBridge: fakeBridge("throw") },
    });
  }
  for (const [id, code] of [
    ["no-bridge-write", "return await meow.write(\"out.txt\", \"x\");"],
    ["no-bridge-edit", "return await meow.edit(\"a.txt\", \"a\", \"b\");"],
    [
      "no-bridge-multiEdit",
      "return await meow.multiEdit([{ path: \"a.txt\", oldString: \"a\", newString: \"b\" }]);",
    ],
    ["no-bridge-run", "return await meow.run(\"echo hi\");"],
    ["no-bridge-read-still-works", "return await meow.read(\"a.txt\");"],
  ]) {
    await toolCase("run-code", id, {
      tool: "run_code",
      input: { code },
      setup,
    });
  }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

async function main() {
  const mode = process.argv[2] ?? "record";
  if (mode !== "record") {
    console.error("用法：node scripts/rust-tool-exec-contract.mjs record");
    process.exit(1);
  }

  // 让两侧用同一份 rg（Node 默认从 @vscode/ripgrep 解析，Rust 没有这个模块）
  const { rgPath } = await import("@vscode/ripgrep");
  process.env.MEOWCODE_RIPGREP_PATH = rgPath;

  const legacyLabel = await getLegacyOutputLabel();

  recordPure();
  await recordRunCommand();
  await recordRunCommandSandbox();
  await recordJob();
  await recordRunCode();

  await fs.mkdir(FIXTURE_DIR, { recursive: true });
  const groups = new Map();
  for (const entry of cases) {
    if (!groups.has(entry.group)) groups.set(entry.group, []);
    groups.get(entry.group).push(entry);
  }
  for (const [group, entries] of groups) {
    const payload = {
      group,
      recordedAt: "2026-12-05T00:00:00.000Z",
      platform: process.platform,
      ripgrepPath: process.env.MEOWCODE_RIPGREP_PATH,
      legacyOutputLabel: legacyLabel ?? null,
      outsidePath: OUTSIDE_PATH,
      outsideDir: OUTSIDE_DIR,
      cases: entries,
    };
    await fs.writeFile(path.join(FIXTURE_DIR, `${group}.json`), `${JSON.stringify(payload, null, 2)}\n`, "utf8");
    console.log(`${group}: ${entries.length} 条`);
  }
  console.log(`total: ${cases.length} 条`);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
