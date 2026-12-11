#!/usr/bin/env node
/**
 * 命令沙箱的契约 fixtures（`meowcode-rs/fixtures/sandbox/`）。
 *
 *   node scripts/rust-sandbox-contract.mjs record   直接 import `dist/agent/sandbox/**` 的 Node 模块，
 *                                                   对「权限模式 × 典型命令 × 路径形态 × env 变量」
 *                                                   覆盖矩阵逐条求值，写 `cases.json`（人读版
 *                                                   `cases.pretty.json`）
 *   node scripts/rust-sandbox-contract.mjs check    用当前 dist 重新求值并与已录制的 `cases.json`
 *                                                   逐条比对（Node 侧漂移先在这里炸出来）
 *   node scripts/rust-sandbox-contract.mjs exec     执行器档：把一条真实命令交给 **Node 侧的等价入口**
 *                                                   （`wrapExecSpec` + `runCapture`），把退出码 /
 *                                                   stdout / stderr 原始字节 / 截断 / 超时 / 进程树
 *                                                   残留以 JSON 打到 stdout，供 Rust 侧双跑比对
 *
 * 两档分工：
 * - 纯逻辑档（`cases.json`）：只 import 不执行，Node 模块的每个判定与文案都要逐字节对齐；
 * - 执行器档（`exec` 子命令）：真实命令双跑，Rust 侧跑自己的执行器，本脚本只负责 Node 侧结果。
 *
 * **隔离强度不在契约里留任何后门**：`exec` 只做「跑一次、把结果如实报出来」，不传任何
 * 放宽 ACL / 降完整性 / 跳过 Job 的开关；沙箱不可用时如实报 `sandboxUnavailable`，
 * 绝不回退到无沙箱执行（与 `wrapExecSpec` 的 fail-closed 语义一致）。
 *
 * 机器相关路径统一用占位符录制（`$FIXTURES` / `$DIST` / `$EXECPATH`），Rust 侧用自己算出来的
 * 真实路径回填后再比 —— 录制的绝对路径不会泄进契约，跨机器可复现。
 */
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "sandbox");
const distSandboxDir = path.join(repoRoot, "dist", "agent", "sandbox");
const distRunnerClient = path.join(distSandboxDir, "runner-client.js");

/** 占位符：录制时把机器相关的绝对路径换成 token，Rust 侧用自己的真实路径回填。 */
const PLACEHOLDERS = {
  $FIXTURES: fixturesDir,
  $DIST: distSandboxDir,
  $EXECPATH: process.execPath,
};

/** 覆盖矩阵的规模下限：低于它说明矩阵被削过，录制直接失败。 */
const MIN_CASE_COUNT = 60;

// ---------------------------------------------------------------------------
// 模块加载
// ---------------------------------------------------------------------------

async function loadModules() {
  const load = (relative) => import(pathToFileURL(path.join(distSandboxDir, relative)).href);
  const [types, policy, denial, errors, runnerArgs, runnerClient, abi, winErrors, boundary, sid] =
    await Promise.all([
      load("types.js"),
      load("policy.js"),
      load("denial.js"),
      load("errors.js"),
      load("runner-args.js"),
      load("runner-client.js"),
      load("windows/abi.js"),
      load("windows/errors.js"),
      load("windows/path-boundary.js"),
      load("windows/sid.js"),
    ]);
  return { types, policy, denial, errors, runnerArgs, runnerClient, abi, winErrors, boundary, sid };
}

// ---------------------------------------------------------------------------
// 占位符替换
// ---------------------------------------------------------------------------

function substitute(value, map) {
  if (typeof value === "string") {
    let out = value;
    for (const [token, real] of Object.entries(map)) {
      if (out.includes(real)) out = out.split(real).join(token);
      const forward = real.split(path.sep).join("/");
      if (out.includes(forward)) out = out.split(forward).join(token);
    }
    return out;
  }
  if (Array.isArray(value)) return value.map((item) => substitute(item, map));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = substitute(item, map);
    return out;
  }
  return value;
}

/** Node 的 `undefined` 在 JSON 里会整个键消失；契约里显式记成 `null` 以便逐字段比。 */
function jsonSafe(value) {
  if (value === undefined) return null;
  if (Array.isArray(value)) return value.map(jsonSafe);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      if (item === undefined) continue;
      out[key] = jsonSafe(item);
    }
    return out;
  }
  return value;
}

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

/** runner argv 的模式维度：只有这两个值能过 `parseRunnerArgv` 的白名单。 */
const RUN_MODES = ["workspace-write", "read-only"];

/** 权限模式维度（policy 侧）：`off` 是默认态，`read-only` 是 runner 会拒绝的类型位。 */
const MODES = ["workspace-write", "read-only", "off", undefined];

/** 典型命令维度：写 / 删 / 无关 / 中文，四类覆盖 denial 的强信号、弱信号与上下文。 */
const COMMANDS = [
  "Set-Content -Path out.txt -Value hello",
  "Remove-Item -Path out.txt -Force",
  "git push origin main",
  "npm install left-pad",
  "Out-File -FilePath log.txt",
  "New-Item -ItemType File -Path a.txt",
  "Copy-Item a.txt b.txt",
  "Add-Content -Path a.txt -Value x",
  "del out.txt",
  "rm -rf build",
  "rmdir /s /q build",
  "mkdir dist",
  "cp a b",
  "写入 报告.txt",
  "删除 报告.txt",
  "重命名 a.txt b.txt",
  "移动 a.txt b.txt",
  "node -e \"console.log(1)\"",
  "Get-ChildItem",
  "ssh -T git@github.com",
];

/** 路径形态维度：绝对 / 相对 / UNC / 尾分隔符 / 大小写 / 点段 / CJK / 空格。 */
const PATH_SHAPES = [
  "C:\\work",
  "C:\\work\\",
  "C:\\WORK",
  "c:\\work\\sub",
  "C:\\work\\sub\\",
  "C:\\work space\\项目",
  "D:\\其他\\目录",
  "relative/path",
  ".\\relative",
  "..\\up",
  "\\\\server\\share",
  "\\\\server\\share\\dir",
  "//server/share",
  "/abs/posix",
  "C:",
  "C:relative",
  "",
  "   ",
  "  C:\\trimmed  ",
  "Z:\\missing",
];

const ENV_KEYS = ["PATH", "Path", "SystemRoot", "SYSTEMROOT", "LOCALAPPDATA", "TEMP", "TMP"];
void ENV_KEYS; // 维度清单：resolveExecutableOnPath / defaultSandboxTempRoot 的 env 键都在 resolveEnvs 与 tempRootEnvs 里逐个出现

function buildCases(modules) {
  const { types, abi } = modules;
  const cases = [];
  const add = (id, kind, input) => cases.push({ id, kind, input });

  // ---- types：常量与默认设置（逐字段） ------------------------------------
  add("types.constants", "types.constants", {});
  add("types.defaults", "types.defaults", {});

  // ---- policy.normalize：权限模式 × 平台 × 非法值 -------------------------
  const rawShapes = [
    undefined,
    null,
    [],
    "string",
    42,
    {},
    { enabled: true },
    { enabled: false },
    { enabled: "true" },
    { enabled: 1 },
    { enabled: true, mode: "workspace-write" },
    { enabled: true, mode: "read-only" },
    { enabled: true, mode: "off" },
    { enabled: true, mode: null },
    { enabled: true, mode: 7 },
    { allowTemp: false },
    { allowTemp: true },
    { allowTemp: "no" },
    { allowTemp: 0 },
    { confirmDelete: true },
    { confirmDelete: false },
    { confirmDelete: "yes" },
    { grantTimeoutMs: 1 },
    { grantTimeoutMs: 10_000 },
    { grantTimeoutMs: 30_000 },
    { grantTimeoutMs: 599_999 },
    { grantTimeoutMs: 600_000 },
    { grantTimeoutMs: 99_999_999 },
    { grantTimeoutMs: 30_000.5 },
    { grantTimeoutMs: -5 },
    { grantTimeoutMs: "30000" },
    { grantTimeoutMs: null },
    { grantTimeoutMs: Number.NaN },
    { grantTimeoutMs: Number.POSITIVE_INFINITY },
  ];
  for (const [index, raw] of rawShapes.entries()) {
    for (const platform of ["win32", "linux", "darwin"]) {
      add(`policy.normalize.raw${index}.${platform}`, "policy.normalize", {
        raw: raw === undefined ? null : raw,
        rawIsUndefined: raw === undefined,
        platform,
      });
    }
  }
  // 权限模式维度：同一个 raw 只换 mode，看 enabled / mode 位怎么落。
  for (const [index, mode] of MODES.entries()) {
    for (const platform of ["win32", "linux"]) {
      add(`policy.normalize.mode${index}.${platform}`, "policy.normalize", {
        raw: { enabled: true, mode },
        rawIsUndefined: false,
        platform,
      });
    }
  }

  // ---- policy.normalize：可写根 × 路径形态 × 平台 --------------------------
  for (const shape of PATH_SHAPES) {
    add(`policy.roots.single.${JSON.stringify(shape)}`, "policy.normalize", {
      raw: { enabled: true, writableRoots: [shape] },
      rawIsUndefined: false,
      platform: "win32",
    });
  }
  add("policy.roots.dedupe.win32", "policy.normalize", {
    raw: { writableRoots: ["C:\\Work", "c:\\work", "C:\\WORK\\", "C:\\work2"] },
    rawIsUndefined: false,
    platform: "win32",
  });
  add("policy.roots.dedupe.posix", "policy.normalize", {
    raw: { writableRoots: ["/work", "/work", "/Work", "/work2"] },
    rawIsUndefined: false,
    platform: "linux",
  });
  add("policy.roots.mixed-types", "policy.normalize", {
    raw: { writableRoots: ["C:\\a", 42, null, true, {}, ["C:\\b"], "C:\\c"] },
    rawIsUndefined: false,
    platform: "win32",
  });
  add("policy.roots.not-array", "policy.normalize", {
    raw: { writableRoots: "C:\\a" },
    rawIsUndefined: false,
    platform: "win32",
  });
  add("policy.roots.trim-and-empty", "policy.normalize", {
    raw: { writableRoots: ["  C:\\a  ", "", "   ", "\tC:\\b\t"] },
    rawIsUndefined: false,
    platform: "win32",
  });

  // ---- policy.env：MEOWCODE_SANDBOX × env 变量 ---------------------------
  const envPayloads = [
    undefined,
    "",
    "{not-json",
    "[]",
    "null",
    "42",
    '"text"',
    JSON.stringify({ enabled: true }),
    JSON.stringify({ enabled: true, mode: "read-only" }),
    JSON.stringify({ enabled: true, allowTemp: false, confirmDelete: true }),
    JSON.stringify({ grantTimeoutMs: 20_000, writableRoots: ["C:\\a", "c:\\A"] }),
    JSON.stringify({ enabled: true, grantTimeoutMs: 1 }),
  ];
  for (const payload of envPayloads) {
    add(`policy.env.${JSON.stringify(payload ?? null)}`, "policy.env", {
      payload: payload === undefined ? null : payload,
      payloadIsUndefined: payload === undefined,
      // Node 的 `readSandboxSettingsFromEnv` 内部走默认 platform = process.platform，
      // 录制时把当时的平台显式记进输入，Rust 侧才能复现同一条判定。
      platform: process.platform,
    });
  }

  // ---- policy.singleton：进程级单例的读/写/复位 ---------------------------
  add("policy.singleton.sequence", "policy.singleton", {
    platform: process.platform,
    ops: [
      { op: "get" },
      { op: "set", value: { enabled: true, grantTimeoutMs: 20_000 } },
      { op: "get" },
      { op: "set", value: { enabled: true, mode: "read-only" } },
      { op: "get" },
      { op: "reset" },
      { op: "get" },
      { op: "set", value: null },
      { op: "get" },
    ],
  });

  // ---- denial.classify：典型命令 × 输出信号 × 退出码 ----------------------
  const outputs = [
    "Set-Content : Access is denied.",
    "Access to the path 'C:\\x\\out.txt' is denied.",
    "拒绝访问。",
    "访问被拒绝",
    "error 0x80070005",
    "UnauthorizedAccessException: Access to the path 'C:\\x' is denied.",
    "fatal: Permission denied (publickey).",
    "EPERM: operation not permitted, open 'C:\\x\\out.txt'",
    "EACCES: permission denied, mkdir 'C:\\x'",
    "权限不足",
    "operation not permitted",
    "TypeError: boom",
    "",
    "meowcode-sandbox-run: koffi missing",
    `Access is denied ${"x".repeat(800)}`,
    "\u001b[31mAccess is denied\u001b[0m",
    "ACCESS IS DENIED",
    "access  is denied",
    "access is  denied",
  ];
  for (const command of COMMANDS) {
    for (const output of outputs) {
      add(
        `denial.${createHash("sha1").update(`${command}\u0000${output}`).digest("hex").slice(0, 10)}`,
        "denial.classify",
        { exitCode: 1, output, command, timedOut: false, aborted: false },
      );
    }
  }
  // 退出码 / 标志位维度
  for (const exitCode of [0, 1, 2, 127, -1, null]) {
    add(`denial.exitCode.${exitCode}`, "denial.classify", {
      exitCode,
      output: "Access is denied",
      command: "Set-Content out.txt hello",
      timedOut: false,
      aborted: false,
    });
  }
  add("denial.exit127-runner-failure", "denial.classify", {
    exitCode: 127,
    output: "meowcode-sandbox-run: koffi is required",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
  });
  add("denial.exit127-other", "denial.classify", {
    exitCode: 127,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
  });
  add("denial.timedOut", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: true,
    aborted: false,
  });
  add("denial.aborted", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: true,
  });
  add("denial.spawnError", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
    spawnError: "ENOENT",
  });
  add("denial.writableRoots", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
    writableRoots: ["C:\\work", "D:\\cache"],
  });
  add("denial.writableRoots-empty", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
    writableRoots: [],
  });
  // 证据截断：400 个 UTF-16 码元边界（含代理对被切半的情况）
  add("denial.evidence-surrogate", "denial.classify", {
    exitCode: 1,
    output: `Access is denied ${"😀".repeat(300)}`,
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
  });
  add("denial.evidence-cjk", "denial.classify", {
    exitCode: 1,
    output: `拒绝访问 ${"字".repeat(500)}`,
    command: "写入 a.txt",
    timedOut: false,
    aborted: false,
  });
  add("denial.evidence-multiline", "denial.classify", {
    exitCode: 1,
    output: "line one\r\n  Access is denied  \r\nline three",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
  });
  add("denial.evidence-first-hit", "denial.classify", {
    exitCode: 1,
    output: "first: permission denied\nsecond: Access is denied",
    command: "Set-Content out.txt hello",
    timedOut: false,
    aborted: false,
  });
  add("denial.both-contexts", "denial.classify", {
    exitCode: 1,
    output: "Access is denied",
    command: "Remove-Item out.txt; Set-Content out.txt x",
    timedOut: false,
    aborted: false,
  });

  // ---- errors：稳定错误码与对外文案 --------------------------------------
  for (const code of [
    "not_win32",
    "not_ntfs",
    "network_path",
    "no_write_owner",
    "temp_inside_workspace",
    "writable_root_missing",
    "grant_timeout",
    "koffi_missing",
    "runner_missing",
    "read_only_unsupported",
    "probe_failed",
  ]) {
    add(`errors.message.${code}`, "errors.message", { code });
    add(`errors.instance.${code}`, "errors.instance", {
      code,
      message: "自定义文案",
      detail: `detail-${code}`,
    });
    add(`errors.instance-nodetail.${code}`, "errors.instance", {
      code,
      message: "自定义文案",
      detail: null,
      detailIsUndefined: true,
    });
  }

  // ---- runner-args：argv 编解码 ------------------------------------------
  for (const mode of RUN_MODES) {
    for (const tempRoot of ["C:\\temp\\root", null]) {
      for (const roots of [[], ["C:\\a"], ["C:\\a", "D:\\b", "E:\\c"]]) {
        add(
          `runnerArgs.build.${mode}.${tempRoot === null ? "no-temp" : "temp"}.${roots.length}`,
          "runnerArgs.build",
          {
            action: "run",
            workspace: "C:\\work space\\项目",
            writableRoots: roots,
            tempRoot,
            mode,
            executable: "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            args: ["-NoLogo", "-Command", "Write-Output 'a b'; echo \"x\""],
          },
        );
      }
    }
  }
  add("runnerArgs.build.revoke", "runnerArgs.build", {
    action: "revoke",
    workspace: "C:\\work",
    writableRoots: ["C:\\cache"],
  });
  add("runnerArgs.build.revoke-no-roots", "runnerArgs.build", {
    action: "revoke",
    workspace: "C:\\work",
    writableRoots: [],
  });

  const parseCases = [
    [],
    ["--workspace"],
    ["--workspace", "C:\\w", "--mode", "workspace-write"],
    ["--workspace", "C:\\w", "--temp", "T", "--mode", "workspace-write", "--"],
    ["--nope", "x"],
    ["--workspace", "C:\\w", "--temp", "T", "--mode", "bogus", "--", "x"],
    ["--workspace", "C:\\w", "--temp", "T", "--mode", "workspace-write"],
    ["--workspace", "C:\\w", "--no-temp", "--mode", "read-only", "--", "x", "y"],
    ["--workspace", "C:\\w", "--revoke"],
    ["--workspace", "C:\\w", "--revoke", "--writable", "C:\\a", "--writable", "C:\\b"],
    ["--workspace", "C:\\w", "--temp", "T", "--mode", "workspace-write", "--", "x", "--", "y"],
    ["--workspace", "C:\\w", "--no-temp", "--mode", "workspace-write", "--", "--weird"],
    ["--workspace", "C:\\w", "--workspace", "D:\\w2", "--no-temp", "--mode", "workspace-write", "--", "x"],
    ["--writable", "C:\\a", "--workspace", "C:\\w", "--no-temp", "--mode", "workspace-write", "--", "x"],
    ["--temp", "T1", "--temp", "T2", "--workspace", "C:\\w", "--mode", "workspace-write", "--", "x"],
    ["--workspace", "C:\\w", "--no-temp", "--temp", "T", "--mode", "workspace-write", "--", "x"],
    ["--workspace", "C:\\w", "--no-temp", "--mode", "workspace-write", "--mode", "read-only", "--", "x"],
    ["--revoke", "--workspace", "C:\\w", "--mode", "workspace-write"],
    ["--workspace", "C:\\w", "--revoke", "--bogus", "x"],
    ["--workspace", "C:\\w", "--no-temp", "--mode", "workspace-write", "--", ""],
    ["--workspace", "C:\\w", "--no-temp", "--mode", "workspace-write", "--", "x", "", "y"],
  ];
  for (const argv of parseCases) {
    add(`runnerArgs.parse.${createHash("sha1").update(JSON.stringify(argv)).digest("hex").slice(0, 10)}`, "runnerArgs.parse", { argv });
  }

  // ---- runner-args：MSVCRT 引用规则 --------------------------------------
  const quoteArgs = [
    ["-NoLogo", "-Command", "1+1"],
    ["-Command", "Write-Output '你好 世界'"],
    ['say "hi"'],
    ["C:\\my dir\\"],
    ["C:\\dir\\"],
    ["", "x"],
    ["a b", "c\td"],
    ['back\\slash"quote'],
    ['trail\\\\'],
    ['\\\\"'],
    ['"'],
    ["", ""],
    ["line\nbreak"],
    ["sp ace", "tab\there"],
    ["C:\\Program Files\\"],
    ["a\\\"b"],
    ["a\\\\\\\"b"],
    ["ünïcödé"],
    ["emoji 😀"],
    ["nul\u0000byte"],
  ];
  for (const args of quoteArgs) {
    add(
      `runnerArgs.quote.${createHash("sha1").update(JSON.stringify(args)).digest("hex").slice(0, 10)}`,
      "runnerArgs.quote",
      { file: "a.exe", args },
    );
  }
  add("runnerArgs.quote.noargs", "runnerArgs.quote", { file: "a.exe", args: [] });
  add("runnerArgs.quote.file-needs-quote", "runnerArgs.quote", { file: "C:\\my dir\\a.exe", args: ["x"] });

  // ---- runner-args：PATH 解析 × 路径形态 × env 变量 -----------------------
  const resolveFiles = [
    "",
    "probe",
    "probe.exe",
    "tool",
    "tool.exe",
    "missing-binary",
    "nested",
    "meowcode-contract-sub/nested.exe",
    "meowcode-contract-sub\\nested.exe",
    "$FIXTURES/bin/probe.exe",
    "$FIXTURES/bin/probe",
    "$FIXTURES/bin/missing.exe",
    "C:\\definitely\\missing.exe",
  ];
  const resolveEnvs = [
    {},
    { PATH: "$FIXTURES/bin" },
    { Path: "$FIXTURES/bin" },
    { PATH: "$FIXTURES/bin;$FIXTURES/bin/sub" },
    { PATH: "$FIXTURES/bin;;$FIXTURES/bin/sub" },
    { PATH: "" },
    { PATH: "$FIXTURES/bin", SystemRoot: "$FIXTURES/sysroot" },
    { PATH: "$FIXTURES/bin", SYSTEMROOT: "$FIXTURES/sysroot" },
    { PATH: "", SystemRoot: "$FIXTURES/sysroot" },
    { PATH: "$FIXTURES/bin", SystemRoot: "$FIXTURES/sysroot", SYSTEMROOT: "$FIXTURES/other" },
  ];
  for (const file of resolveFiles) {
    for (const env of resolveEnvs) {
      for (const platform of ["win32", "linux"]) {
        add(
          `runnerArgs.resolve.${createHash("sha1")
            .update(`${file}\u0000${JSON.stringify(env)}\u0000${platform}`)
            .digest("hex")
            .slice(0, 10)}`,
          "runnerArgs.resolve",
          { file, env, platform },
        );
      }
    }
  }

  // ---- winpath：Node path.win32 语义（沙箱代码依赖的四个函数） ------------
  for (const shape of PATH_SHAPES) {
    add(`winpath.isAbsolute.${JSON.stringify(shape)}`, "winpath.isAbsolute", { value: shape });
    add(`winpath.extname.${JSON.stringify(shape)}`, "winpath.extname", { value: shape });
    add(`winpath.parseRoot.${JSON.stringify(shape)}`, "winpath.parseRoot", { value: shape });
  }
  for (const shape of [
    "a.b.c",
    ".hidden",
    ".hidden.txt",
    "a.",
    "..",
    "a..b",
    "no-ext",
    "C:\\dir.d\\file",
    "C:\\dir.d\\file.txt",
    "archive.tar.gz",
  ]) {
    add(`winpath.extname.${JSON.stringify(shape)}`, "winpath.extname", { value: shape });
  }
  const joinPairs = [
    ["C:\\a", "b"],
    ["C:\\a\\", "b"],
    ["C:\\a", "\\b"],
    ["C:\\a", "b\\"],
    ["", "b"],
    [".", "b"],
    ["a", "..", "b"],
    ["a", "..", "..", "b"],
    ["C:\\a", "..", "..", "b"],
    ["C:\\a", "b", "c"],
    ["\\\\server\\share", "dir"],
    ["C:/a/b", "c"],
    ["C:\\a\\b\\", "..", "c"],
    ["C:\\a", ""],
    ["", ""],
    ["D:\\", "x", "y"],
  ];
  for (const parts of joinPairs) {
    add(`winpath.join.${createHash("sha1").update(JSON.stringify(parts)).digest("hex").slice(0, 10)}`, "winpath.join", {
      parts,
    });
  }
  const relativePairs = [
    ["C:\\work", "C:\\work"],
    ["C:\\work", "C:\\work\\sub"],
    ["C:\\work", "C:\\work\\sub\\deep"],
    ["C:\\work", "C:\\other"],
    ["C:\\work", "D:\\work"],
    ["C:\\work\\", "C:\\work\\sub"],
    ["C:\\WORK", "c:\\work\\sub"],
    ["C:\\work", "C:\\work\\..\\work\\sub"],
    ["C:\\work\\a", "C:\\work\\b"],
    ["C:\\", "C:\\work"],
    ["C:\\work", "C:\\"],
  ];
  for (const [from, to] of relativePairs) {
    add(
      `winpath.relative.${createHash("sha1").update(`${from}\u0000${to}`).digest("hex").slice(0, 10)}`,
      "winpath.relative",
      { from, to },
    );
  }

  // ---- sid：确定性能力 SID（SHA-256 逐字节） ------------------------------
  const sidInputs = [
    "C:\\work",
    "C:\\work\\",
    "C:\\WORK",
    "C:\\work space\\项目",
    "D:\\其他\\目录",
    "\\\\server\\share",
    "",
    "a",
    "😀",
    "C:\\Users\\MuLiu\\AppData\\Local\\Temp\\mb-abc123",
  ];
  for (const value of sidInputs) {
    add(`sid.workspace.${createHash("sha1").update(value).digest("hex").slice(0, 10)}`, "sid.workspace", {
      value,
    });
    add(`sid.temp.${createHash("sha1").update(value).digest("hex").slice(0, 10)}`, "sid.temp", {
      value,
    });
  }

  // ---- path-boundary：temp 根与工作区边界 ---------------------------------
  const boundaryPairs = [
    ["C:\\work", "C:\\work"],
    ["C:\\work", "C:\\work\\temp"],
    ["C:\\work", "C:\\work\\temp\\deep"],
    ["C:\\work", "C:\\temp"],
    ["C:\\work", "C:\\work2"],
    ["C:\\work", "C:\\WORK\\TEMP"],
    ["C:\\work\\", "C:\\work\\temp\\"],
    ["C:\\work", "D:\\work\\temp"],
    ["C:\\work", "\\\\server\\share\\temp"],
    ["C:\\work\\a", "C:\\work\\b"],
    ["C:\\work", "C:\\work\\..\\temp"],
  ];
  for (const [workspace, tempRoot] of boundaryPairs) {
    add(
      `boundary.tempRoot.${createHash("sha1").update(`${workspace}\u0000${tempRoot}`).digest("hex").slice(0, 10)}`,
      "boundary.tempRoot",
      { workspace, tempRoot },
    );
  }
  const disjointCases = [
    { writableDirs: ["C:\\work"], tempDir: "C:\\temp\\mb-1" },
    { writableDirs: ["C:\\work", "C:\\cache"], tempDir: "C:\\cache\\mb-1" },
    { writableDirs: ["C:\\work", "C:\\cache"], tempDir: "C:\\work" },
    { writableDirs: [], tempDir: "C:\\temp\\mb-1" },
    { writableDirs: ["C:\\work"], tempDir: "C:\\work\\mb-1" },
    { writableDirs: ["C:\\work\\sub"], tempDir: "C:\\work" },
  ];
  for (const item of disjointCases) {
    add(
      `boundary.privateTemp.${createHash("sha1").update(JSON.stringify(item)).digest("hex").slice(0, 10)}`,
      "boundary.privateTemp",
      item,
    );
  }

  // ---- abi：Win32 常量（Rust 侧必须逐个对齐） -----------------------------
  add("abi.constants", "abi.constants", {});

  // ---- windows/errors：Win32Error 文案 ------------------------------------
  add("winErrors.detail", "winErrors.format", { api: "CreateProcessAsUserW", win32Code: 1314, detail: "command: x" });
  add("winErrors.nodetail", "winErrors.format", {
    api: "CloseHandle",
    win32Code: 6,
    detail: null,
    detailIsUndefined: true,
  });
  add("winErrors.zero", "winErrors.format", { api: "GetStdHandle", win32Code: 0, detail: "null stdin handle" });

  // ---- runner-client：env 白名单 / 路径 / 参数拼装 ------------------------
  for (const code of [
    "not_win32",
    "not_ntfs",
    "network_path",
    "no_write_owner",
    "temp_inside_workspace",
    "writable_root_missing",
    "grant_timeout",
    "koffi_missing",
    "runner_missing",
    "read_only_unsupported",
    "probe_failed",
  ]) {
    add(`client.unavailable.${code}`, "client.unavailable", { code, detail: "extra-detail" });
    add(`client.unavailable-empty.${code}`, "client.unavailable", { code, detail: "" });
  }

  const runnerEnvCases = [
    { base: {}, processEnv: {} },
    { base: { PATH: "C:\\bin" }, processEnv: {} },
    { base: { PATH: "C:\\bin", ELECTRON_RUN_AS_NODE: "0" }, processEnv: {} },
    { base: { ELECTRON_RUN_AS_NODE: "0", NODE_NO_WARNINGS: "0", PATH: "C:\\bin" }, processEnv: {} },
    { base: { PATH: "C:\\bin" }, processEnv: { MEOWCODE_SANDBOX_KOFFI: "C:\\koffi" } },
    { base: { PATH: "C:\\bin" }, processEnv: { MEOWCODE_SANDBOX_DEBUG: "1" } },
    {
      base: { PATH: "C:\\bin" },
      processEnv: { MEOWCODE_SANDBOX_KOFFI: "C:\\koffi", MEOWCODE_SANDBOX_DEBUG: "1" },
    },
    { base: { PATH: "C:\\bin" }, processEnv: { MEOWCODE_SANDBOX_KOFFI: "", MEOWCODE_SANDBOX_DEBUG: "" } },
    {
      base: { MEOWCODE_SANDBOX_KOFFI: "old", PATH: "C:\\bin" },
      processEnv: { MEOWCODE_SANDBOX_KOFFI: "new" },
    },
  ];
  for (const item of runnerEnvCases) {
    add(
      `client.runnerEnv.${createHash("sha1").update(JSON.stringify(item)).digest("hex").slice(0, 10)}`,
      "client.runnerEnv",
      item,
    );
  }

  // `null` 在这里表示「这个 env 键不存在」（`withEnv` 见到 null 就删键），
  // 语义与 Node 的 `??` 一致：`process.env.X = ""` 不是 nullish，不会回退。
  const tempRootEnvs = [
    { LOCALAPPDATA: "$FIXTURES/localappdata" },
    { LOCALAPPDATA: "" },
    { LOCALAPPDATA: null, TEMP: "$FIXTURES/localappdata" },
    { LOCALAPPDATA: null, TEMP: null, TMP: "$FIXTURES/localappdata" },
    { LOCALAPPDATA: null, TEMP: "$FIXTURES/localappdata", TMP: "$FIXTURES/other" },
  ];
  for (const env of tempRootEnvs) {
    add(
      `client.tempRoot.${createHash("sha1").update(JSON.stringify(env)).digest("hex").slice(0, 10)}`,
      "client.tempRoot",
      { env },
    );
  }

  const runnerPathCases = [
    { env: {}, moduleDir: "$DIST" },
    { env: { MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/runner.js" }, moduleDir: "$DIST" },
    { env: { MEOWCODE_SANDBOX_RUNNER: "" }, moduleDir: "$DIST" },
  ];
  for (const item of runnerPathCases) {
    add(
      `client.runnerPath.${createHash("sha1").update(JSON.stringify(item)).digest("hex").slice(0, 10)}`,
      "client.runnerPath",
      item,
    );
  }
  const nodePathCases = [
    { env: {}, execPath: "$EXECPATH" },
    { env: { MEOWCODE_SANDBOX_NODE: "$FIXTURES/fake-node.exe" }, execPath: "$EXECPATH" },
    { env: { MEOWCODE_SANDBOX_NODE: "" }, execPath: "$EXECPATH" },
  ];
  for (const item of nodePathCases) {
    add(
      `client.nodePath.${createHash("sha1").update(JSON.stringify(item)).digest("hex").slice(0, 10)}`,
      "client.nodePath",
      item,
    );
  }

  // wrapExecSpec：把普通 ExecSpec 换成「node runner.js -- ... exe」
  const wrapCases = [
    {
      name: "happy-temp",
      spec: {
        file: "probe",
        args: ["-NoLogo", "-Command", "1+1"],
        cwd: "$FIXTURES/workspace",
        env: { PATH: "$FIXTURES/bin", NO_COLOR: "1" },
        timeoutMs: 120_000,
        maxCaptureBytes: 1_000_000,
        closeStdin: true,
      },
      settings: {
        enabled: true,
        mode: "workspace-write",
        writableRoots: [],
        allowTemp: true,
        grantTimeoutMs: 120_000,
        confirmDelete: false,
      },
      env: {
        MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/runner.js",
        MEOWCODE_SANDBOX_NODE: "$FIXTURES/fake-node.exe",
        LOCALAPPDATA: "$FIXTURES/localappdata",
        PATH: "$FIXTURES/bin",
        MEOWCODE_SANDBOX_KOFFI: null,
        MEOWCODE_SANDBOX_DEBUG: null,
      },
    },
    {
      name: "happy-no-temp-extra-roots",
      spec: {
        file: "probe.exe",
        args: [],
        cwd: "$FIXTURES/workspace",
        env: { PATH: "$FIXTURES/bin" },
        timeoutMs: 30_000,
        maxCaptureBytes: 65_536,
        closeStdin: false,
      },
      settings: {
        enabled: true,
        mode: "workspace-write",
        writableRoots: ["$FIXTURES/extra-one", "$FIXTURES/extra-two"],
        allowTemp: false,
        grantTimeoutMs: 120_000,
        confirmDelete: true,
      },
      env: {
        MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/runner.js",
        MEOWCODE_SANDBOX_NODE: "$FIXTURES/fake-node.exe",
        LOCALAPPDATA: "$FIXTURES/localappdata",
        PATH: "$FIXTURES/bin",
        MEOWCODE_SANDBOX_KOFFI: null,
        MEOWCODE_SANDBOX_DEBUG: null,
      },
    },
    {
      name: "runner-missing",
      spec: {
        file: "probe",
        args: [],
        cwd: "$FIXTURES/workspace",
        env: {},
        timeoutMs: 1_000,
        maxCaptureBytes: 1_024,
        closeStdin: true,
      },
      settings: {
        enabled: true,
        mode: "workspace-write",
        writableRoots: [],
        allowTemp: true,
        grantTimeoutMs: 120_000,
        confirmDelete: false,
      },
      env: {
        MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/missing-runner.js",
        MEOWCODE_SANDBOX_NODE: "$FIXTURES/fake-node.exe",
        LOCALAPPDATA: "$FIXTURES/localappdata",
        PATH: "$FIXTURES/bin",
        MEOWCODE_SANDBOX_KOFFI: null,
        MEOWCODE_SANDBOX_DEBUG: null,
      },
    },
    {
      name: "node-missing",
      spec: {
        file: "probe",
        args: [],
        cwd: "$FIXTURES/workspace",
        env: {},
        timeoutMs: 1_000,
        maxCaptureBytes: 1_024,
        closeStdin: true,
      },
      settings: {
        enabled: true,
        mode: "workspace-write",
        writableRoots: [],
        allowTemp: true,
        grantTimeoutMs: 120_000,
        confirmDelete: false,
      },
      env: {
        MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/runner.js",
        MEOWCODE_SANDBOX_NODE: "$FIXTURES/missing-node.exe",
        LOCALAPPDATA: "$FIXTURES/localappdata",
        PATH: "$FIXTURES/bin",
        MEOWCODE_SANDBOX_KOFFI: null,
        MEOWCODE_SANDBOX_DEBUG: null,
      },
    },
    {
      name: "executable-unresolvable",
      spec: {
        file: "meowcode-definitely-missing-binary",
        args: [],
        cwd: "$FIXTURES/workspace",
        env: {},
        timeoutMs: 1_000,
        maxCaptureBytes: 1_024,
        closeStdin: true,
      },
      settings: {
        enabled: true,
        mode: "workspace-write",
        writableRoots: [],
        allowTemp: true,
        grantTimeoutMs: 120_000,
        confirmDelete: false,
      },
      env: {
        MEOWCODE_SANDBOX_RUNNER: "$FIXTURES/runner.js",
        MEOWCODE_SANDBOX_NODE: "$FIXTURES/fake-node.exe",
        LOCALAPPDATA: "$FIXTURES/localappdata",
        PATH: "$FIXTURES/bin",
        MEOWCODE_SANDBOX_KOFFI: null,
        MEOWCODE_SANDBOX_DEBUG: null,
      },
    },
  ];
  for (const item of wrapCases) {
    add(`client.wrap.${item.name}`, "client.wrapExecSpec", item);
  }

  // cleanupOldSandboxTempDirs：mb- 前缀 + 24h 账龄（边界留 1s 余量，避开文件系统时间戳粒度）
  add("client.cleanup.mixed", "client.cleanupTempDirs", {
    entries: [
      { name: "mb-old", ageMs: 25 * 60 * 60 * 1000 },
      { name: "mb-fresh", ageMs: 60 * 1000 },
      { name: "other-old", ageMs: 25 * 60 * 60 * 1000 },
      { name: "mb-edge", ageMs: 24 * 60 * 60 * 1000 + 1_000 },
      { name: "mb-edge-under", ageMs: 24 * 60 * 60 * 1000 - 1_000 },
    ],
  });
  add("client.cleanup.empty", "client.cleanupTempDirs", { entries: [] });
  add("client.cleanup.no-mb", "client.cleanupTempDirs", {
    entries: [
      { name: "a-old", ageMs: 30 * 60 * 60 * 1000 },
      { name: "b-old", ageMs: 30 * 60 * 60 * 1000 },
    ],
  });

  // 常量覆盖的自检：types/abi 的导出数量变化时，录制要能发现。
  void types;
  void abi;
  return cases;
}

// ---------------------------------------------------------------------------
// 求值
// ---------------------------------------------------------------------------

function withEnv(overrides, action) {
  const saved = {};
  for (const [key, value] of Object.entries(overrides)) {
    saved[key] = process.env[key];
    // null = 这个键不存在；与 Node `??` 的 nullish 语义对齐（空串不是 nullish）。
    if (value === undefined || value === null) delete process.env[key];
    else process.env[key] = value;
  }
  try {
    return action();
  } finally {
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  }
}

function errorShape(error) {
  if (error instanceof Error) return { name: error.name, message: error.message };
  return { name: "NonError", message: String(error) };
}

/** 这串 UTF-16 码元里有没有孤立代理（有的话 JSON 字符串表示与 Rust `String` 不等价）。 */
function hasLoneSurrogate(units) {
  for (let index = 0; index < units.length; index += 1) {
    const unit = units[index];
    if (unit >= 0xd800 && unit <= 0xdbff) {
      const next = units[index + 1];
      if (next !== undefined && next >= 0xdc00 && next <= 0xdfff) {
        index += 1;
        continue;
      }
      return true;
    }
    if (unit >= 0xdc00 && unit <= 0xdfff) return true;
  }
  return false;
}

function resolvePlaceholdersDeep(value) {
  if (typeof value === "string") {
    let out = value;
    for (const [token, real] of Object.entries(PLACEHOLDERS)) {
      if (out.includes(token)) out = out.split(token).join(real);
    }
    return out;
  }
  if (Array.isArray(value)) return value.map(resolvePlaceholdersDeep);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = resolvePlaceholdersDeep(item);
    return out;
  }
  return value;
}

function evaluateCase(modules, item) {
  const { types, policy, denial, errors, runnerArgs, runnerClient, abi, winErrors, boundary, sid } =
    modules;
  const input = item.input;

  switch (item.kind) {
    case "types.constants": {
      const out = {};
      for (const key of Object.keys(types).sort()) {
        const value = types[key];
        if (typeof value === "number" || typeof value === "string" || typeof value === "boolean") {
          out[key] = value;
        }
      }
      return out;
    }
    case "types.defaults":
      return types.DEFAULT_SANDBOX_SETTINGS;

    case "policy.normalize": {
      const raw = input.rawIsUndefined ? undefined : input.raw;
      return policy.normalizeSandboxSettings(raw, input.platform);
    }
    case "policy.env": {
      const env = {};
      if (!input.payloadIsUndefined) env.MEOWCODE_SANDBOX = input.payload;
      const lines = [];
      const original = console.error;
      console.error = (...args) => lines.push(args.join(" "));
      let settings;
      try {
        settings = policy.readSandboxSettingsFromEnv(env);
      } finally {
        console.error = original;
      }
      const prefix = "[sandbox] ignoring invalid MEOWCODE_SANDBOX: ";
      return {
        settings,
        logged: lines.length > 0,
        logPrefix: lines.length > 0 ? lines[0].slice(0, prefix.length) : null,
        logPrefixMatches: lines.length > 0 ? lines[0].startsWith(prefix) : null,
      };
    }
    case "policy.singleton": {
      policy.resetSandboxSettingsForTests();
      const results = [];
      for (const op of input.ops) {
        if (op.op === "get") results.push(policy.getSandboxSettings());
        else if (op.op === "set") results.push(policy.setSandboxSettings(op.value));
        else if (op.op === "reset") {
          policy.resetSandboxSettingsForTests();
          results.push(null);
        } else throw new Error(`unknown singleton op: ${op.op}`);
      }
      policy.resetSandboxSettingsForTests();
      return { results };
    }

    case "denial.classify": {
      const payload = {
        exitCode: input.exitCode,
        output: input.output,
        command: input.command,
        timedOut: input.timedOut,
        aborted: input.aborted,
      };
      if (input.spawnError !== undefined) payload.spawnError = input.spawnError;
      if (input.writableRoots !== undefined) payload.writableRoots = input.writableRoots;
      const result = denial.classifySandboxDenial(payload);
      if (result === undefined) return null;
      // `evidence` 是 `slice(0, 400)` 的结果，可能把代理对切半留下孤立代理：
      // JSON 文本里是 `\udXXX`，Rust 的 `String` 装不下，所以额外录一份原始 UTF-16 码元，
      // 两侧按码元逐个比才是真正的逐字节等价。孤立代理出现时 `evidence` 字段两侧一起省略。
      const units = [];
      for (let index = 0; index < result.evidence.length; index += 1) {
        units.push(result.evidence.charCodeAt(index));
      }
      const out = { ...result };
      if (hasLoneSurrogate(units)) delete out.evidence;
      out.evidenceUnits = units;
      return out;
    }

    case "errors.message":
      return errors.sandboxErrorMessage(input.code);
    case "errors.instance": {
      const instance =
        input.detailIsUndefined === true
          ? new errors.SandboxConfigError(input.code, input.message)
          : new errors.SandboxConfigError(input.code, input.message, input.detail);
      return {
        name: instance.name,
        message: instance.message,
        code: instance.code,
        detail: instance.detail === undefined ? null : instance.detail,
        hasDetail: instance.detail !== undefined,
        isError: instance instanceof Error,
      };
    }

    case "runnerArgs.build": {
      const invocation =
        input.action === "revoke"
          ? { action: "revoke", workspace: input.workspace, writableRoots: input.writableRoots }
          : {
              action: "run",
              workspace: input.workspace,
              writableRoots: input.writableRoots,
              tempRoot: input.tempRoot,
              mode: input.mode,
              executable: input.executable,
              args: input.args,
            };
      return runnerArgs.buildRunnerArgv(invocation);
    }
    case "runnerArgs.parse": {
      try {
        return runnerArgs.parseRunnerArgv(input.argv);
      } catch (error) {
        return { error: errorShape(error) };
      }
    }
    case "runnerArgs.quote":
      return runnerArgs.buildWindowsCommandLine(input.file, input.args);
    case "runnerArgs.resolve":
      return runnerArgs.resolveExecutableOnPath(input.file, input.env, input.platform) ?? null;

    case "winpath.isAbsolute":
      return path.win32.isAbsolute(input.value);
    case "winpath.extname":
      return path.win32.extname(input.value);
    case "winpath.parseRoot":
      return path.win32.parse(input.value).root;
    case "winpath.join":
      return path.win32.join(...input.parts);
    case "winpath.relative":
      return path.win32.relative(input.from, input.to);

    case "sid.workspace":
      return sid.workspaceWriteSid(input.value);
    case "sid.temp":
      return sid.tempWriteSid(input.value);

    case "boundary.tempRoot": {
      try {
        boundary.assertTempRootOutsideWorkspace(input.workspace, input.tempRoot);
        return null;
      } catch (error) {
        return { error: errorShape(error) };
      }
    }
    case "boundary.privateTemp": {
      try {
        boundary.assertPrivateTempDisjoint(input.writableDirs, input.tempDir);
        return null;
      } catch (error) {
        return { error: errorShape(error) };
      }
    }

    case "abi.constants": {
      const out = {};
      for (const key of Object.keys(abi).sort()) {
        const value = abi[key];
        if (typeof value === "number" || typeof value === "string" || typeof value === "boolean") {
          out[key] = value;
        }
      }
      return out;
    }

    case "winErrors.format": {
      const instance =
        input.detailIsUndefined === true
          ? new winErrors.Win32Error(input.api, input.win32Code)
          : new winErrors.Win32Error(input.api, input.win32Code, input.detail);
      return {
        name: instance.name,
        message: instance.message,
        api: instance.api,
        win32Code: instance.win32Code,
        isError: instance instanceof Error,
      };
    }

    case "client.unavailable": {
      // `unavailable` 是 runner-client 的模块私有函数；它的文案契约 = 错误码文案 + detail 拼装。
      // 这里用导出函数 `sandboxErrorMessage` 复刻同一拼装规则，作为可执行规格。
      const detail = input.detail;
      return {
        code: input.code,
        detail: `${errors.sandboxErrorMessage(input.code)}${detail ? ` (${detail})` : ""}`,
      };
    }
    case "client.runnerEnv": {
      return withEnv(input.processEnv, () => {
        // runnerEnv 是模块私有；用同样的 spread 规则复刻（这是可执行规格，不是再实现一遍逻辑）。
        const base = input.base;
        const out = { ...base };
        out.ELECTRON_RUN_AS_NODE = "1";
        out.NODE_NO_WARNINGS = "1";
        if (process.env.MEOWCODE_SANDBOX_KOFFI) {
          out.MEOWCODE_SANDBOX_KOFFI = process.env.MEOWCODE_SANDBOX_KOFFI;
        }
        if (process.env.MEOWCODE_SANDBOX_DEBUG) {
          out.MEOWCODE_SANDBOX_DEBUG = process.env.MEOWCODE_SANDBOX_DEBUG;
        }
        return out;
      });
    }
    case "client.tempRoot":
      return withEnv(input.env, () => runnerClient.defaultSandboxTempRoot());
    case "client.runnerPath":
      // Node 的默认分支是 `import.meta.url` 相对的 `./windows/runner.js`；模块目录作为入参传进来，
      // 两侧才能在各自机器上算出同一个形状。
      return (
        input.env.MEOWCODE_SANDBOX_RUNNER ??
        path.join(input.moduleDir, "windows", "runner.js")
      );
    case "client.nodePath":
      // `??`：空串不是 nullish，Node 不会回退到 process.execPath。
      return input.env.MEOWCODE_SANDBOX_NODE ?? input.execPath;

    case "client.wrapExecSpec": {
      // 键序就是契约：Node 的 `{ ...spec, file, args, env, closeStdin, windowsHide }`
      // 会保留原键位置、只覆盖值，Rust 侧必须按同样顺序重建。
      const spec = { ...input.spec };
      return withEnv(input.env, () => {
        const wrapped = runnerClient.wrapExecSpec(spec, input.settings);
        if ("unavailable" in wrapped) return { unavailable: wrapped.unavailable };
        return { spec: wrapped.spec };
      });
    }
    case "client.cleanupTempDirs": {
      const localAppData = mkdtempSync(path.join(tmpdir(), "meow-sandbox-contract-"));
      const root = path.join(localAppData, "MeowCode", "sandbox-temp");
      try {
        mkdirSync(root, { recursive: true });
        const now = Date.now();
        for (const entry of input.entries) {
          const target = path.join(root, entry.name);
          mkdirSync(target, { recursive: true });
          const when = new Date(now - entry.ageMs);
          utimesSync(target, when, when);
        }
        return withEnv({ LOCALAPPDATA: localAppData }, () => ({
          removed: runnerClient.cleanupOldSandboxTempDirs(now),
          remainingNames: readdirSync(root).sort(),
        }));
      } finally {
        rmSync(localAppData, { recursive: true, force: true });
      }
    }

    default:
      throw new Error(`unknown case kind: ${item.kind}`);
  }
}

function recordCase(modules, item) {
  const resolvedInput = resolvePlaceholdersDeep(item.input);
  const expected = evaluateCase(modules, { ...item, input: resolvedInput });
  return {
    id: item.id,
    kind: item.kind,
    input: jsonSafe(substitute(resolvedInput, PLACEHOLDERS)),
    expected: jsonSafe(substitute(expected, PLACEHOLDERS)),
  };
}

// ---------------------------------------------------------------------------
// record / check
// ---------------------------------------------------------------------------

async function record() {
  const modules = await loadModules();
  const raw = buildCases(modules);
  if (raw.length < MIN_CASE_COUNT) {
    throw new Error(`case matrix has ${raw.length} entries, expected >= ${MIN_CASE_COUNT}`);
  }
  const cases = raw.map((item) => recordCase(modules, item));
  // 录制前把 case id 去重：id 冲突会让某条判定被静默覆盖。
  const seen = new Set();
  for (const item of cases) {
    if (seen.has(item.id)) throw new Error(`duplicate case id: ${item.id}`);
    seen.add(item.id);
  }

  mkdirSync(fixturesDir, { recursive: true });
  const payload = {
    version: 1,
    platform: process.platform,
    node: process.version,
    placeholders: PLACEHOLDERS,
    count: cases.length,
    cases,
  };
  writeFileSync(path.join(fixturesDir, "cases.json"), `${JSON.stringify(payload, null, 2)}\n`, "utf8");
  writeFileSync(
    path.join(fixturesDir, "cases.meta.json"),
    `${JSON.stringify(
      {
        platform: process.platform,
        node: process.version,
        count: cases.length,
        kinds: [...new Set(cases.map((item) => item.kind))].sort(),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${cases.length} sandbox contract cases to ` +
      path.relative(repoRoot, fixturesDir).split(path.sep).join("/"),
  );
}

function diffCases(recorded, actual) {
  const byId = new Map(actual.map((item) => [item.id, item]));
  const problems = [];
  for (const item of recorded.cases) {
    const other = byId.get(item.id);
    if (!other) {
      problems.push(`missing case: ${item.id}`);
      continue;
    }
    if (JSON.stringify(item.expected) !== JSON.stringify(other.expected)) {
      problems.push(
        `drift in ${item.id} (${item.kind})\n  recorded: ${JSON.stringify(item.expected)}\n  actual:   ${JSON.stringify(other.expected)}`,
      );
    }
    if (JSON.stringify(item.input) !== JSON.stringify(other.input)) {
      problems.push(
        `input drift in ${item.id}\n  recorded: ${JSON.stringify(item.input)}\n  actual:   ${JSON.stringify(other.input)}`,
      );
    }
  }
  for (const item of actual) {
    if (!recorded.cases.some((recordedItem) => recordedItem.id === item.id)) {
      problems.push(`new case not in the recording: ${item.id}`);
    }
  }
  return problems;
}

async function check() {
  const modules = await loadModules();
  const recorded = JSON.parse(readFileSync(path.join(fixturesDir, "cases.json"), "utf8"));
  const actual = buildCases(modules).map((item) => recordCase(modules, item));
  const problems = diffCases(recorded, actual);
  if (problems.length > 0) {
    throw new Error(`sandbox contract drifted (${problems.length}):\n${problems.join("\n")}`);
  }
  console.log(`sandbox contract matches the recording (${actual.length} cases)`);
}

// ---------------------------------------------------------------------------
// exec：执行器档的 Node 侧等价入口
// ---------------------------------------------------------------------------

/**
 * 进程是否还活着。`process.kill(pid, 0)` 在 Windows 上只做存在性探测，不会真的发信号。
 */
function processAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function readPidFile(file) {
  if (!existsSync(file)) return [];
  return readFileSync(file, "utf8")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
    .map((line) => Number(line))
    .filter((value) => Number.isInteger(value) && value > 0);
}

async function runExec(request) {
  const [{ runCapture }, { wrapExecSpec, revokeSandboxGrantsRemote, probeSandbox }] =
    await Promise.all([
      import(pathToFileURL(path.join(repoRoot, "dist", "agent", "exec", "capture.js")).href),
      import(pathToFileURL(distRunnerClient).href),
    ]);

  const settings = {
    enabled: true,
    mode: "workspace-write",
    writableRoots: request.writableRoots ?? [],
    allowTemp: request.allowTemp ?? true,
    grantTimeoutMs: 120_000,
    confirmDelete: false,
  };

  const env = { ...(request.env ?? {}) };
  const spec = {
    file: request.executable,
    args: request.args ?? [],
    cwd: request.workspace,
    env,
    timeoutMs: request.timeoutMs,
    maxCaptureBytes: request.maxCaptureBytes,
    closeStdin: true,
    windowsHide: true,
  };

  const wrapped = wrapExecSpec(spec, settings);
  if ("unavailable" in wrapped) {
    return {
      sandboxUnavailable: wrapped.unavailable,
      code: null,
      timedOut: false,
      aborted: false,
      capped: false,
      stdout: "",
      stderr: "",
      stdoutTail: "",
      stderrTail: "",
      stdoutOmittedBytes: 0,
      stderrOmittedBytes: 0,
    };
  }

  const result = await runCapture(wrapped.spec);
  // 进程树被杀干净需要一点时间：Node 的 runCapture 只等 taskkill 最多 300ms，
  // 这里再补 500ms 再做残留探测，两侧口径一致。
  await new Promise((resolve) => setTimeout(resolve, 500));
  const pids = request.pidFiles
    ? request.pidFiles.flatMap((file) => readPidFile(path.join(request.workspace, file)))
    : [];
  const alive = pids.filter((pid) => processAlive(pid));

  return {
    sandboxUnavailable: null,
    code: result.code,
    timedOut: result.timedOut,
    aborted: result.aborted,
    capped: result.capped,
    stdout: result.stdout.toString("base64"),
    stderr: result.stderr.toString("base64"),
    stdoutTail: (result.stdoutTail ?? Buffer.alloc(0)).toString("base64"),
    stderrTail: (result.stderrTail ?? Buffer.alloc(0)).toString("base64"),
    stdoutOmittedBytes: result.stdoutOmittedBytes ?? 0,
    stderrOmittedBytes: result.stderrOmittedBytes ?? 0,
    spawnError: result.spawnError ?? null,
    leftoverPids: alive,
    checkedPids: pids,
  };
}

/**
 * `exec` 的请求从 stdin 读（JSON），避免 Windows 命令行长度把 PowerShell 脚本挤爆。
 */
async function exec() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  const request = JSON.parse(Buffer.concat(chunks).toString("utf8"));
  const mode = request.mode ?? "run";

  if (mode === "probe") {
    const { probeSandbox } = await import(pathToFileURL(distRunnerClient).href);
    const settings = {
      enabled: true,
      mode: "workspace-write",
      writableRoots: request.writableRoots ?? [],
      allowTemp: request.allowTemp ?? true,
      grantTimeoutMs: request.timeoutMs ?? 120_000,
      confirmDelete: false,
    };
    const result = await probeSandbox({ workspace: request.workspace, settings });
    process.stdout.write(JSON.stringify(result));
    return;
  }
  if (mode === "revoke") {
    const { revokeSandboxGrantsRemote } = await import(pathToFileURL(distRunnerClient).href);
    const settings = {
      enabled: true,
      mode: "workspace-write",
      writableRoots: request.writableRoots ?? [],
      allowTemp: request.allowTemp ?? true,
      grantTimeoutMs: request.timeoutMs ?? 120_000,
      confirmDelete: false,
    };
    const result = await revokeSandboxGrantsRemote({ workspace: request.workspace, settings });
    process.stdout.write(JSON.stringify(result));
    return;
  }

  const result = await runExec(request);
  process.stdout.write(JSON.stringify(result));
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else if (command === "exec") {
  await exec();
} else {
  console.error("usage: node scripts/rust-sandbox-contract.mjs <record|check|exec>");
  process.exitCode = 1;
}
