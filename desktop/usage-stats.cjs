const fs = require("node:fs");
const path = require("node:path");

async function collectSubagentFiles(dir) {
  let entries = [];
  try {
    entries = await fs.promises.readdir(dir, { withFileTypes: true });
  } catch {
    return [];
  }
  const out = [];
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...(await collectSubagentFiles(full)));
    } else if (entry.isFile() && entry.name.endsWith(".jsonl")) {
      out.push(full);
    }
  }
  return out;
}

/**
 * 设置 → 使用统计聚合：主会话 `sessions/*.jsonl` + 子 Agent `sessions/subagents/` 下的 `.jsonl`。
 * 累计、模型分布、趋势与热力图采用同一口径（落盘最终 usage 条目）；
 * 「会话数 / 最长聊天时长」只按主会话算，避免并行子任务时长抬高主聊天时长。
 */
async function collectUsageStats({ sessionsDir, localDayKey }) {
  let files = [];
  try {
    files = await fs.promises.readdir(sessionsDir);
  } catch {
    files = [];
  }
  const mainFiles = files
    .filter((name) => name.endsWith(".jsonl"))
    .map((name) => ({ full: path.join(sessionsDir, name), isSubagent: false, name }));
  const subagentFullPaths = await collectSubagentFiles(path.join(sessionsDir, "subagents"));
  const subagentFiles = subagentFullPaths.map((full) => ({
    full,
    isSubagent: true,
    name: path.basename(full),
  }));

  let inputTokens = 0;
  let outputTokens = 0;
  let cacheReadTokens = 0;
  let cacheWriteTokens = 0;
  const dayMap = new Map();
  const modelMap = new Map();
  const dayModelMap = new Map();
  const sessions = [];
  let longestChatMs = 0;

  for (const file of [...mainFiles, ...subagentFiles]) {
    let text = "";
    try {
      text = await fs.promises.readFile(file.full, "utf8");
    } catch {
      continue;
    }
    let sessionCwd = "";
    let sessionCreatedAt = "";
    let sessionTokens = 0;
    let sessionLastUsageAt = 0;
    for (const line of text.split("\n")) {
      if (!line) continue;
      if (!line.includes('"type":"usage"')) {
        if (!file.isSubagent && !sessionCreatedAt && line.includes('"type":"session"')) {
          try {
            const header = JSON.parse(line);
            sessionCwd = typeof header.cwd === "string" ? header.cwd : "";
            sessionCreatedAt = typeof header.createdAt === "string" ? header.createdAt : "";
          } catch {
            // 头部损坏时按无信息处理
          }
        }
        continue;
      }
      let entry;
      try {
        entry = JSON.parse(line);
      } catch {
        continue;
      }
      if (entry.type !== "usage") continue;
      const input = Number(entry.inputTokens) || 0;
      const output = Number(entry.outputTokens) || 0;
      const tokens = input + output;
      if (tokens <= 0) continue;
      inputTokens += input;
      outputTokens += output;
      cacheReadTokens += Number(entry.cacheReadTokens) || 0;
      cacheWriteTokens += Number(entry.cacheWriteTokens) || 0;
      sessionTokens += tokens;
      const model =
        typeof entry.model === "string" && entry.model.trim()
          ? entry.model.trim()
          : "unknown";
      modelMap.set(model, (modelMap.get(model) || 0) + tokens);
      const at = entry.timestamp ? new Date(entry.timestamp) : null;
      if (at && !Number.isNaN(at.getTime())) {
        const key = localDayKey(at);
        dayMap.set(key, (dayMap.get(key) || 0) + tokens);
        let dayModels = dayModelMap.get(key);
        if (!dayModels) {
          dayModels = new Map();
          dayModelMap.set(key, dayModels);
        }
        dayModels.set(model, (dayModels.get(model) || 0) + tokens);
        sessionLastUsageAt = Math.max(sessionLastUsageAt, at.getTime());
      }
    }
    if (!file.isSubagent && sessionTokens > 0) {
      sessions.push({
        name: path.win32.basename(sessionCwd) || file.name,
        tokens: sessionTokens,
        date: sessionCreatedAt ? localDayKey(new Date(sessionCreatedAt)) : "",
      });
      if (sessionCreatedAt) {
        const startedAt = new Date(sessionCreatedAt).getTime();
        if (Number.isFinite(startedAt) && sessionLastUsageAt > startedAt) {
          longestChatMs = Math.max(longestChatMs, sessionLastUsageAt - startedAt);
        }
      }
    }
  }

  const daily = [];
  const today = new Date();
  today.setHours(12, 0, 0, 0);
  for (let offset = 29; offset >= 0; offset -= 1) {
    const day = new Date(today);
    day.setDate(day.getDate() - offset);
    const key = localDayKey(day);
    const dayModels = dayModelMap.get(key);
    daily.push({
      date: key,
      tokens: dayMap.get(key) || 0,
      models: dayModels
        ? [...dayModels.entries()].map(([model, tokens]) => ({ model, tokens }))
        : [],
    });
  }

  const activity = [];
  for (let offset = 363; offset >= 0; offset -= 1) {
    const day = new Date(today);
    day.setDate(day.getDate() - offset);
    const key = localDayKey(day);
    activity.push({ date: key, tokens: dayMap.get(key) || 0 });
  }

  const peakDailyTokens = [...dayMap.values()].reduce((max, value) => Math.max(max, value), 0);

  let streakDays = 0;
  const cursor = new Date(today);
  if (!dayMap.get(localDayKey(cursor))) cursor.setDate(cursor.getDate() - 1);
  while (dayMap.get(localDayKey(cursor))) {
    streakDays += 1;
    cursor.setDate(cursor.getDate() - 1);
  }

  let longestStreakDays = 0;
  let streakRun = 0;
  let previousDay = null;
  for (const key of [...dayMap.keys()].sort()) {
    const date = new Date(`${key}T12:00:00`);
    if (previousDay && Math.round((date - previousDay) / 86_400_000) === 1) streakRun += 1;
    else streakRun = 1;
    longestStreakDays = Math.max(longestStreakDays, streakRun);
    previousDay = date;
  }

  const models = [...modelMap.entries()]
    .map(([model, tokens]) => ({ model, tokens }))
    .sort((a, b) => b.tokens - a.tokens);
  const longest = sessions.reduce(
    (best, item) => (!best || item.tokens > best.tokens ? item : best),
    null,
  );
  return {
    totalTokens: inputTokens + outputTokens,
    inputTokens,
    outputTokens,
    cacheReadTokens,
    cacheWriteTokens,
    sessions: sessions.length,
    activeDays: dayMap.size,
    streakDays,
    longestStreakDays,
    peakDailyTokens,
    longestChatMs,
    topModel: models[0] ?? null,
    longestSession: longest,
    activity,
    daily,
    models,
  };
}

module.exports = { collectUsageStats };
