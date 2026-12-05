import { defaultShellLabel } from "./posix-shell.js";

/**
 * run_command 工具描述：Windows 保持原有 PowerShell 约束逐字节一致，
 * 非 Windows 切换为非交互 POSIX shell 语义。
 */
export function runCommandToolDescription(platform: NodeJS.Platform = process.platform): string {
  if (platform === "win32") {
    return (
      "Run a PowerShell command in the workspace. Routine commands run automatically; only destructive ones (disk, registry, shutdown) ask first. Long output keeps head and tail; full log is saved under .meowcode/tool-output/. When the command sandbox is enabled, writes outside the workspace and configured extra roots are blocked; a blocked command may ask once to retry outside the sandbox. A command that is still running at its timeout is not killed: it becomes a background job and you get its id, so long builds and test suites can be waited on with job wait. background=true starts a long-running job (dev server, watcher) in a terminal and returns immediately. " +
      // 这段是给模型看的写法约束：系统提示词按 token 预算只留了「怎么搜/怎么读」，
      // 只在真要下命令时才需要读到的东西放这里。
      "This is PowerShell, not bash: no rm -rf / export / cat / grep -r — use Remove-Item -Recurse -Force, $env:NAME='value', Get-Content, Select-String. Windows PowerShell 5.1 has no && or ||: chain with ';'. There is no stdin, so interactive prompts (Read-Host, pause, git commit without -m) hang until the timeout. " +
      // 改文件走专用工具：这是实测过的毁文件路径，一句话指路，细节在主提示词里
      "Edit files with edit_file/multi_edit, never by piping through PowerShell (Get-Content | Set-Content, Out-File and '>' rewrite every byte and can truncate the target). For many files at once use run_code or the project's own formatter. The shell is for build/test/run and for projecting large output (Select-Object, Select-String)."
    );
  }
  const shellName = defaultShellLabel(platform);
  return (
    `Run a shell command in the workspace (${shellName} -c). Routine commands run automatically; only destructive ones (disk, system, shutdown) ask first. Long output keeps head and tail; full log is saved under .meowcode/tool-output/. A command that is still running at its timeout is not killed: it becomes a background job and you get its id, so long builds and test suites can be waited on with job wait. background=true starts a long-running job (dev server, watcher) in a terminal and returns immediately. ` +
    "Commands run in a non-interactive POSIX shell with no stdin, so interactive prompts (read, password prompts, git commit without -m) hang until the timeout. " +
    "Edit files with edit_file/multi_edit, never by overwriting through shell redirection unless creating a generated artifact. For many files at once use run_code or the project's own formatter. The shell is for build/test/run and for projecting large output (head, tail, grep)."
  );
}

/**
 * 命令语法写错时的定向纠错。
 *
 * 系统提示词里的 BASE 只剩 2 token 余量，塞不进 PowerShell 速查；工具描述能放一小段，
 * 但真正省 token 的做法是「只在写错的那一次付一行」—— 本仓已有这个范式
 * （write_file refused、use offset=N、Hint: oldString contains "123: "）。
 */
const WINDOWS_SHELL_MISUSE_HINTS: Array<{ pattern: RegExp; hint: string }> = [
  {
    pattern: /is not recognized as the name of a cmdlet|The term '[^']*' is not recognized/i,
    hint: "PowerShell doesn't have that command: Get-ChildItem (ls/find), Get-Content (cat/head/tail), Select-String (grep), Remove-Item -Recurse -Force (rm -rf), Copy-Item/Move-Item (cp/mv).",
  },
  {
    pattern: /'&&' is not a valid separator|unexpected token '&&'|token '&&' is not a valid statement separator/i,
    hint: "Windows PowerShell 5.1 has no && / ||: chain the steps with ';' (or make separate run_command calls).",
  },
  {
    pattern: /(^|\n)\s*(export|sudo|chmod|chown|apt|apt-get|brew)\b/i,
    hint: "Bash built-ins don't exist here: set env vars with $env:NAME='value', and there is no sudo (the process already runs as you).",
  },
];

const POSIX_SHELL_MISUSE_HINTS: Array<{ pattern: RegExp; hint: string }> = [
  {
    pattern:
      /(?:command not found|not found)[^\n]*(?:Get-ChildItem|Get-Content|Select-String|Remove-Item|Write-Output|Set-Content|Copy-Item|Move-Item)|(?:Get-ChildItem|Get-Content|Select-String|Remove-Item|Write-Output|Set-Content|Copy-Item|Move-Item)\s*:\s*(?:command )?not found/i,
    hint: "This is a POSIX shell, not PowerShell: use ls/find, cat/head/tail, grep/rg, rm -rf, cp/mv, and export NAME=value.",
  },
];

export function shellMisuseHint(
  output: string,
  platform: NodeJS.Platform = process.platform,
): string | undefined {
  const rules = platform === "win32" ? WINDOWS_SHELL_MISUSE_HINTS : POSIX_SHELL_MISUSE_HINTS;
  for (const { pattern, hint } of rules) {
    if (pattern.test(output)) return hint;
  }
  return undefined;
}

/** 超时最常见的原因就是命令在等 stdin（而这条执行面没有 stdin 通道）。 */
export function commandTimeoutHint(platform: NodeJS.Platform = process.platform): string {
  return platform === "win32"
    ? "If it was waiting for input (Read-Host, pause, a password prompt, git commit without -m), there is no stdin — pass the flags instead. If it is a dev server or watcher, use background=true."
    : "If it was waiting for input (read, a password prompt, git commit without -m), there is no stdin — pass the flags instead. If it is a dev server or watcher, use background=true.";
}
