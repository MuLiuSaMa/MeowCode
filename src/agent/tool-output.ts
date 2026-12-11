/**
 * 工具输出的落盘与清理。
 *
 * 单独成模块的原因：`code-mode.ts` 也要把沙箱日志落到同一个目录并参与 7 天清理，
 * 而它反过来 import `tools.ts` 会形成循环依赖。路径校验仍走 `paths.ts` 的
 * realpath 边界 —— 输出目录同样可能被替换成指向外部的 junction。
 */
import { randomUUID } from "node:crypto";
import { promises as fs } from "node:fs";
import path from "node:path";
import { estimateTokens } from "./context.js";
import { canonicalPathSync, resolveToolPath } from "./paths.js";
import { truncateToTokens } from "./tool-budget.js";

const OUTPUT_TRUNCATE_TOKENS = 3_000;

/**
 * 通用截断收口：超预算就把完整文本落盘，并在头尾之间留一条可续读指针。
 * 插件宿主（MCP / 插件动态工具）与子 Agent 报告共用。
 */
export async function truncateWithSpill(
  workspace: string,
  tool: string,
  text: string,
  maxTokens = OUTPUT_TRUNCATE_TOKENS,
): Promise<{ output: string; truncated: boolean; spilled?: string }> {
  if (estimateTokens(text) <= maxTokens) return { output: text, truncated: false };
  const saved = await persistToolOutput(workspace, tool, text).catch(() => null);
  const truncated = truncateToTokens(text, maxTokens, {
    note: (omitted, original) =>
      saved
        ? `... [${omitted} of ${original} tokens omitted; full output saved to ${saved} — read that path with read_file (offset/limit)]`
        : `... [${omitted} of ${original} tokens omitted; narrow the result or re-run with a smaller scope]`,
  });
  return {
    output: truncated.text,
    truncated: truncated.truncated,
    ...(saved ? { spilled: saved } : {}),
  };
}

export const TOOL_OUTPUT_DIR = path.join(".meowcode", "tool-output");
export const TOOL_OUTPUT_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;

/** 超过预算的完整工具输出落到工作区，模型可用 read_file 继续读取。 */
export async function persistToolOutput(
  workspace: string,
  tool: string,
  text: string,
): Promise<string> {
  return await persistToolOutputBytes(workspace, tool, Buffer.from(text, "utf8"));
}

/** 二进制版本：MCP blob 等非文本内容按原始字节落盘。 */
export async function persistToolOutputBytes(
  workspace: string,
  tool: string,
  data: Buffer,
): Promise<string> {
  const dir = await resolveToolPath(workspace, TOOL_OUTPUT_DIR);
  await fs.mkdir(dir, { recursive: true });
  const stamp = new Date().toISOString().replace(/[:.]/g, "-");
  const file = path.join(dir, `${tool}-${stamp}-${randomUUID().slice(0, 8)}.log`);
  await fs.writeFile(file, data);
  await cleanupToolOutput(dir);
  // dir 来自 realpath；workspace 可能是短路径 / junction，直接 relative 会得到一串 ..
  return path.relative(canonicalPathSync(workspace), file).split(path.sep).join("/");
}

/** 删除超过保留期的落盘文件；并发删除或文件已消失都不影响本次调用。 */
async function cleanupToolOutput(dir: string): Promise<void> {
  const cutoff = Date.now() - TOOL_OUTPUT_RETENTION_MS;
  try {
    const entries = await fs.readdir(dir, { withFileTypes: true });
    await Promise.all(
      entries
        .filter((entry) => entry.isFile())
        .map(async (entry) => {
          const file = path.join(dir, entry.name);
          try {
            const stat = await fs.stat(file);
            if (stat.mtimeMs < cutoff) await fs.unlink(file);
          } catch {
            // 并发清理或文件已消失不影响本次输出
          }
        }),
    );
  } catch {
    // 清理失败不应阻断工具结果
  }
}

/**
 * 供其它落盘方（run_code 沙箱日志）复用同一套保留策略。
 * 不落新文件、只清理旧文件，所以失败一律吞掉。
 */
export async function sweepToolOutput(workspace: string): Promise<void> {
  try {
    const dir = await resolveToolPath(workspace, TOOL_OUTPUT_DIR);
    await cleanupToolOutput(dir);
  } catch {
    // 目录不存在或越界：无需清理
  }
}
