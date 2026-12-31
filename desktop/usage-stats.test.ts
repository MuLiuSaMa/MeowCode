import { mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it } from "vitest";

const { collectUsageStats } = createRequire(import.meta.url)("./usage-stats.cjs");

function localDayKey(date: Date): string {
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${year}-${month}-${day}`;
}

const dirs: string[] = [];
afterEach(async () => {
  await Promise.all(dirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

it("累计与模型分布同时计入主会话和子 Agent，重复扫描不双计", async () => {
  const base = await mkdtemp(join(tmpdir(), "meow-usage-stats-"));
  dirs.push(base);
  const sessionsDir = join(base, "sessions");
  const parentId = "11111111-1111-4111-8111-111111111111";
  const agentId = "22222222-2222-4222-8222-222222222222";
  await mkdir(join(sessionsDir, "subagents", parentId), { recursive: true });

  const now = new Date();
  const mainCreated = new Date(now.getTime() - 60 * 60_000).toISOString();
  const mainUsageAt = new Date(now.getTime() - 30 * 60_000).toISOString();
  const subCreated = new Date(now.getTime() - 10 * 60 * 60_000).toISOString();
  const subUsageAt = new Date(now.getTime() - 20 * 60_000).toISOString();

  await writeFile(
    join(sessionsDir, "parent.jsonl"),
    [
      JSON.stringify({ type: "session", id: parentId, cwd: "D:\\proj", createdAt: mainCreated }),
      JSON.stringify({
        type: "usage",
        id: "u-main",
        inputTokens: 80,
        outputTokens: 20,
        cacheReadTokens: 30,
        model: "model-a",
        timestamp: mainUsageAt,
      }),
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(
    join(sessionsDir, "subagents", parentId, `${agentId}.jsonl`),
    [
      JSON.stringify({ type: "session", id: agentId, parentSessionId: parentId, createdAt: subCreated }),
      JSON.stringify({ type: "message", message: { role: "assistant", content: "ok" } }),
      JSON.stringify({
        type: "usage",
        id: "u-sub-1",
        inputTokens: 15,
        outputTokens: 5,
        cacheReadTokens: 10,
        model: "model-b",
        timestamp: subUsageAt,
      }),
      JSON.stringify({
        type: "usage",
        id: "u-sub-2",
        inputTokens: 5,
        outputTokens: 0,
        model: "model-b",
        timestamp: subUsageAt,
      }),
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(join(sessionsDir, "notes.txt"), "ignore me", "utf8");

  // junction 指向的外部目录不应被遍历进来重复计
  const outside = join(base, "outside");
  await mkdir(outside);
  await writeFile(
    join(outside, "escaped.jsonl"),
    JSON.stringify({ type: "usage", inputTokens: 9999, outputTokens: 1, model: "model-c", timestamp: subUsageAt }) + "\n",
    "utf8",
  );
  await symlink(outside, join(sessionsDir, "subagents", "linked-dir"), "junction");

  const first = await collectUsageStats({ sessionsDir, localDayKey });
  expect(first.totalTokens).toBe(125);
  expect(first.inputTokens).toBe(100);
  expect(first.outputTokens).toBe(25);
  expect(first.cacheReadTokens).toBe(40);
  const modelA = first.models.find((m: { model: string }) => m.model === "model-a");
  const modelB = first.models.find((m: { model: string }) => m.model === "model-b");
  expect(modelA?.tokens).toBe(100);
  expect(modelB?.tokens).toBe(25);
  expect(first.models.some((m: { model: string }) => m.model === "model-c")).toBe(false);
  expect(modelA!.tokens / first.totalTokens).toBeCloseTo(0.8);
  expect(modelB!.tokens / first.totalTokens).toBeCloseTo(0.2);
  expect(first.sessions).toBe(1);
  expect(first.longestChatMs).toBe(30 * 60_000);

  const todayKey = localDayKey(now);
  expect(first.daily.find((d: { date: string }) => d.date === todayKey)?.tokens).toBe(125);

  const second = await collectUsageStats({ sessionsDir, localDayKey });
  expect(second.totalTokens).toBe(125);
  expect(second.models).toEqual(first.models);
});
