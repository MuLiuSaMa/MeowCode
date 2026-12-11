#!/usr/bin/env node
/**
 * 提示词增量段与 shell 展示名的契约 fixtures（`meowcode-rs/fixtures/prompt/`）。
 *
 *   node scripts/rust-prompt-contract.mjs record   用 Node 的 prompt-segments / posix-shell 跑矩阵
 *   node scripts/rust-prompt-contract.mjs check    重跑并与 expected.json 比对
 *
 * 宿主平台与文件系统探测都做成显式参数：`defaultShellLabel` / `resolvePosixShellSync` 的
 * `env` 与 `isExecutable` 用假值注入，`buildEnvironmentSegment` 的 `today` / `shell` 也显式给，
 * 这样两边可重放（真实会话里由旁路注入真值）。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "prompt");
const hostPlatform = process.platform;

const segments = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "prompt-segments.js")).href
);
const shell = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "exec", "posix-shell.js")).href
);

const SHELL_PATHS = [
  "/bin/bash",
  "/bin/sh",
  "/usr/bin/zsh",
  "/usr/bin/fish",
  "/opt/homebrew/bin/nu",
  "bash",
  "/bin/BASH",
  "",
  "/bin/dash",
  "/bin/ksh",
  "/bin/ash",
  "/bin/mksh",
];

const ENVS = [
  {},
  { MEOWCODE_SHELL: "/opt/custom/sh" },
  { MEOWCODE_SHELL: "   " },
  { SHELL: "/usr/bin/zsh" },
  { SHELL: "/usr/bin/fish" },
  { SHELL: "zsh" },
  { SHELL: "/usr/bin/zsh", MEOWCODE_SHELL: "/opt/override" },
  { SHELL: "  /bin/dash  " },
];
const EXECUTABLES = [
  [],
  ["/bin/zsh", "/bin/bash", "/bin/sh"],
  ["/bin/bash"],
  ["/bin/sh"],
  ["/usr/bin/zsh"],
];
const PLATFORMS = ["win32", "darwin", "linux", "freebsd"];

const APPROVAL_MODES = [undefined, "read-only", "ask", "default", "auto", "full", "weird", ""];
const WORKSPACES = ["D:/repo", "/home/me/project", "C:\\Users\\me\\repo"];

function envOf(spec) {
  const env = { ...process.env };
  delete env.MEOWCODE_SHELL;
  delete env.SHELL;
  return { ...env, ...spec };
}

const executable = (list) => (filePath) => list.includes(filePath);

const cases = [];

for (const shellPath of SHELL_PATHS) {
  cases.push({ op: "isPosixShellPath", shellPath, result: shell.isPosixShellPath(shellPath) });
}

for (const envSpec of ENVS) {
  for (const list of EXECUTABLES) {
    cases.push({
      op: "resolvePosixShell",
      env: envSpec,
      executables: list,
      result: shell.resolvePosixShellSync(envOf(envSpec), executable(list)),
    });
  }
}

for (const platform of PLATFORMS) {
  for (const envSpec of ENVS) {
    for (const list of EXECUTABLES) {
      // Node 的 `defaultShellLabel` 第三参缺省是 `process.platform`，所以录制里的宿主平台就是本机；
      // 「平台等于宿主」这条分支在非 win32 宿主上才会走到，本机（win32）只能录到 win32 那一侧。
      cases.push({
        op: "defaultShellLabel",
        platform,
        hostPlatform,
        env: envSpec,
        executables: list,
        result: shell.defaultShellLabel(platform, envOf(envSpec), executable(list)),
      });
    }
  }
}

for (const workspace of WORKSPACES) {
  for (const platform of [undefined, "win32", "darwin", "linux"]) {
    for (const approvalMode of APPROVAL_MODES) {
      const facts = {
        workspace,
        ...(platform === undefined ? {} : { platform }),
        ...(approvalMode === undefined ? {} : { approvalMode }),
        today: "2026-12-05",
        shell: "pwsh",
      };
      cases.push({
        op: "buildEnvironmentSegment",
        facts,
        hostPlatform,
        env: {},
        executables: [],
        result: segments.buildEnvironmentSegment(facts),
      });
      cases.push({
        op: "buildAgentSegments",
        facts,
        hostPlatform,
        env: {},
        executables: [],
        result: segments.buildAgentSegments(facts),
      });
    }
  }
}

// shell 缺省：platform 与宿主不同（走 zsh/sh 的确定性分支），或宿主就是 win32（恒 PowerShell）
for (const platform of ["darwin", "linux", "freebsd", "win32", undefined]) {
  const facts = {
    workspace: "/w",
    ...(platform === undefined ? {} : { platform }),
    approvalMode: "auto",
    today: "2026-01-01",
  };
  cases.push({
    op: "buildEnvironmentSegment",
    facts,
    hostPlatform,
    env: {},
    executables: [],
    result: segments.buildEnvironmentSegment(facts),
  });
}

cases.push({ op: "behaviorSegment", result: segments.BEHAVIOR_SEGMENT });

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    JSON.stringify({ hostPlatform, cases }, null, 2) + "\n",
    "utf8",
  );
  console.log(`recorded ${cases.length} prompt cases to meowcode-rs/fixtures/prompt/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(cases);
  console.log(same ? `${cases.length} cases match` : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
