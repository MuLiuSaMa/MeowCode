/**
 * MeowCode 自己的 MCP 配置 upsert：只写 `~/.meowcode/mcp.json` 的 mcpServers 一项，
 * HTTP + Bearer 占位符 + trust:false（上游含 csharp-exec，必须逐次审批）。
 */
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { readJson, writeJsonAtomic } = require("./project-json.cjs");

const TOKEN_ENV = "MEOWCODE_GODOT_MCP_TOKEN";

function serverIdFor(projectDir) {
  const real = path.resolve(projectDir);
  const base = path.basename(real).toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "") || "project";
  const hash = crypto.createHash("sha1").update(real).digest("hex").slice(0, 6);
  return `godot-${base}-${hash}`;
}

function buildServerConfig(port) {
  return {
    type: "http",
    url: `http://127.0.0.1:${Number(port)}/mcp`,
    headers: { Authorization: `Bearer \${${TOKEN_ENV}}` },
    trust: false,
  };
}

function mcpConfigPath(homeDir) {
  return path.join(homeDir || process.env.MEOWCODE_HOME_DIR || require("node:os").homedir(), ".meowcode", "mcp.json");
}

function upsertMcpServer(file, id, server) {
  const current = readJson(file);
  const mcpServers = current.mcpServers && typeof current.mcpServers === "object" ? current.mcpServers : {};
  mcpServers[id] = server;
  writeJsonAtomic(file, { ...current, mcpServers });
  return file;
}

function removeMcpServer(file, id) {
  if (!fs.existsSync(file)) return false;
  const current = readJson(file);
  const mcpServers = current.mcpServers;
  if (!mcpServers || typeof mcpServers !== "object" || !(id in mcpServers)) return false;
  delete mcpServers[id];
  writeJsonAtomic(file, { ...current, mcpServers });
  return true;
}

function generateToken() {
  return crypto.randomBytes(32).toString("base64url");
}

module.exports = {
  TOKEN_ENV,
  serverIdFor,
  buildServerConfig,
  mcpConfigPath,
  upsertMcpServer,
  removeMcpServer,
  generateToken,
};
