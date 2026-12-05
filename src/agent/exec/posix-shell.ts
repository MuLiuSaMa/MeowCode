import { accessSync, constants as fsConstants } from "node:fs";
import path from "node:path";

/** 仅接受 POSIX 兼容的 shell 作为 $SHELL 来源，避免把 fish / nushell 等非 POSIX shell 当作 -c 执行器。 */
const POSIX_SHELL_NAMES = new Set(["zsh", "bash", "sh", "dash", "ksh", "ash", "mksh"]);
const FALLBACK_POSIX_SHELLS = ["/bin/zsh", "/bin/bash", "/bin/sh"] as const;

function isExecutableSync(filePath: string): boolean {
  try {
    accessSync(filePath, fsConstants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function isPosixShellPath(shellPath: string): boolean {
  const base = path.posix.basename(shellPath).toLowerCase();
  return POSIX_SHELL_NAMES.has(base);
}

/**
 * 解析非 Windows 下的 POSIX shell 可执行路径。
 * 优先级：MEOWCODE_SHELL 显式覆盖 → $SHELL（仅当为绝对路径、POSIX 兼容且可执行）→ /bin/zsh → /bin/bash → /bin/sh。
 */
export function resolvePosixShellSync(
  env: NodeJS.ProcessEnv = process.env,
  isExecutable: (filePath: string) => boolean = isExecutableSync,
): string {
  const override = env.MEOWCODE_SHELL?.trim();
  if (override) return override;

  const userShell = env.SHELL?.trim();
  if (userShell && path.posix.isAbsolute(userShell) && isPosixShellPath(userShell) && isExecutable(userShell)) {
    return userShell;
  }

  for (const candidate of FALLBACK_POSIX_SHELLS) {
    if (isExecutable(candidate)) return candidate;
  }
  return "/bin/sh";
}

/** 非交互执行单条命令：不加载登录/交互 rc，避免 .zshrc 欢迎语污染 stdout 或拖慢每次工具调用。 */
export function posixShellArgv(command: string): string[] {
  return ["-c", command];
}

/** 环境段与工具描述使用的 shell 展示名（win32 保持 "PowerShell" 不变）。 */
export function defaultShellLabel(
  platform: NodeJS.Platform = process.platform,
  env: NodeJS.ProcessEnv = process.env,
  isExecutable: (filePath: string) => boolean = isExecutableSync,
): string {
  if (platform === "win32") return "PowerShell";
  if (platform === process.platform) {
    return path.posix.basename(resolvePosixShellSync(env, isExecutable));
  }
  return platform === "darwin" ? "zsh" : "sh";
}
