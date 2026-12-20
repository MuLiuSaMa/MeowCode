// 薄 Node 插件宿主：strict 主路下 Node 只负责「执行插件 JS」这一件事。
//
// 服务内容（Rust 通过本机回环转发 / Electron 直连）：
// - `POST /plugins/:id/rpc`：插件 UI 的 host 方法（jiti 加载的代码只能在这里跑）
// - `GET /plugins`、插件启停 / reload / MCP 凭据与 OAuth、`/marketplace/mine` 等
//   需要读插件内存态的路由（Rust 在线时原样转发到这里）
// - `/internal/*`：命令展开、动态工具定义与执行（Rust 回合的插件能力出口）
// - `GET /event`：插件宿主广播（主进程中继进 Rust 的 `/event`）
//
// 不提供：回合、会话、工具执行器（内置工具）、市场写路由——这些都在 Rust。
import { createHash, timingSafeEqual } from "node:crypto";
import { existsSync, watch, type FSWatcher } from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";

import {
  hasDynamicTool,
  isDynamicToolRequiringApproval,
  listDynamicToolDefinitions,
  listDynamicToolNames,
  runRegisteredDynamicTool,
} from "../plugins/dynamic-tools.js";
import { truncateWithSpill } from "./support/tool-output.js";
import {
  createPluginSystem,
  loadCommandIndex,
  runHook,
  type CommandIndex,
  type PluginSystem,
} from "../plugins/index.js";
import { createExtensionHost } from "../server/extensions.js";
import {
  MarketplaceError,
  backfillSkillMarkers,
  createMarketplaceStore,
} from "../server/marketplace.js";

const APP_VERSION = "1.7.5";
const TOKEN = process.env.MEOWCODE_SERVER_TOKEN?.trim() ?? "";
if (!TOKEN) {
  console.error("[plugin-host] MEOWCODE_SERVER_TOKEN is required.");
  process.exit(1);
}
const HOME_DIR = process.env.MEOWCODE_HOME_DIR || os.homedir();
const WORKSPACE = process.env.MEOWCODE_WORKSPACE ?? process.cwd();
const MAX_BODY_BYTES = 16 * 1024 * 1024;

/** 允许运行时热更新的 MCP 凭据 env（与 server.ts 同表）。 */
const MCP_CREDENTIAL_ENV_NAMES = new Set([
  "MEOWCODE_GITHUB_TOKEN",
  "MEOWCODE_GITEE_TOKEN",
  "MEOWCODE_GITCODE_TOKEN",
  "MEOWCODE_UNDERMIND_TOKEN",
  "MEOWCODE_FIGMA_TOKEN",
  "LUCKIN_MCP_TOKEN",
  "MEOWCODE_LARK_APP_ID",
  "MEOWCODE_LARK_APP_SECRET",
  "MEOWCODE_GODOT_MCP_TOKEN",
]);

function readPluginsConfigFromEnv(): { disabled: string[] } {
  try {
    const parsed = JSON.parse(process.env.MEOWCODE_PLUGINS ?? "{}") as { disabled?: unknown };
    const disabled = Array.isArray(parsed.disabled)
      ? parsed.disabled.filter((item): item is string => typeof item === "string" && !!item.trim())
      : [];
    return { disabled };
  } catch {
    return { disabled: [] };
  }
}

function sendJson(response: http.ServerResponse, status: number, value: unknown): void {
  const body = JSON.stringify(value);
  response.writeHead(status, {
    "content-type": "application/json; charset=utf-8",
    "cache-control": "no-store",
  });
  response.end(body);
}

function sendError(
  response: http.ServerResponse,
  status: number,
  code: string,
  message: string,
): void {
  sendJson(response, status, { error: { code, message } });
}

function sendMarketplaceError(response: http.ServerResponse, error: unknown): void {
  if (error instanceof MarketplaceError) {
    const status =
      error.code === "not_found"
        ? 404
        : error.code === "not_managed" || error.code === "conflict"
          ? 409
          : 400;
    sendError(response, status, error.code, error.message);
    return;
  }
  sendError(
    response,
    500,
    "marketplace_failed",
    error instanceof Error ? error.message : String(error),
  );
}

function isAuthorized(header: string | string[] | undefined): boolean {
  if (typeof header !== "string") return false;
  const actual = createHash("sha256").update(header).digest();
  const expected = createHash("sha256").update(`Bearer ${TOKEN}`).digest();
  return timingSafeEqual(actual, expected);
}

async function readJsonBody<T>(request: http.IncomingMessage): Promise<T> {
  const chunks: Buffer[] = [];
  let total = 0;
  for await (const chunk of request) {
    const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    total += buffer.length;
    if (total > MAX_BODY_BYTES) throw new Error("request body is too large");
    chunks.push(buffer);
  }
  const text = Buffer.concat(chunks).toString("utf8");
  if (!text.trim()) return {} as T;
  return JSON.parse(text) as T;
}

// ---- 事件广播：主进程把这里的帧经 stdin 灌进 Rust 的 /event ----

const sseClients = new Set<http.ServerResponse>();
let lastSeq = 0;

function broadcast(payload: Record<string, unknown>): void {
  lastSeq += 1;
  const frame = `id: ${lastSeq}\ndata: ${JSON.stringify(payload)}\n\n`;
  for (const client of sseClients) {
    try {
      client.write(frame);
    } catch {
      sseClients.delete(client);
    }
  }
}

async function main(): Promise<void> {
  const { disabled } = readPluginsConfigFromEnv();
  let reloadIndex: (options?: { restartMcp?: boolean }) => Promise<void> = async () => undefined;
  const extensionHost = createExtensionHost({
    homeDir: HOME_DIR,
    onSkillCreated: () => undefined,
    onPluginsChanged: async (id) => {
      await reloadIndex({ restartMcp: false });
      const descriptor = pluginSystem.descriptors().find((item) => item.id === id);
      return {
        ...(descriptor?.toolNames?.length ? { toolNames: descriptor.toolNames } : {}),
        ...(descriptor?.error ? { error: descriptor.error } : {}),
      };
    },
  });
  const pluginSystem: PluginSystem = await createPluginSystem({
    workspace: WORKSPACE,
    homeDir: HOME_DIR,
    blockOnMcp: false,
    host: extensionHost,
    ...(disabled.length > 0 ? { disabled } : {}),
  });
  void pluginSystem.mcpReady.then(() => {
    console.log("[plugin-host] mcp background startup finished");
  });
  let commandIndex: CommandIndex = await loadCommandIndex({
    workspace: WORKSPACE,
    homeDir: HOME_DIR,
    registry: pluginSystem.registry,
  });
  const marketplace = createMarketplaceStore(process.env.MEOWCODE_MARKETPLACE_DIR);
  let mineBackfillDone = false;
  let explicitPluginReloadAt = 0;

  // reload 会「先 unregisterAll 再重新加载」：并发触发（hook + 设置页）会交错注册，
  // 后一次注册撞上前一次尚未清空的表 → 「already registered」。统一串行化。
  let reloadChain: Promise<unknown> = Promise.resolve();
  function serializedReload<T>(task: () => Promise<T>): Promise<T> {
    const next = reloadChain.then(task, task);
    reloadChain = next.catch(() => undefined);
    return next;
  }

  const reloadAfterMarketChange = (options?: { restartMcp?: boolean }): Promise<void> =>
    serializedReload(async () => {
      explicitPluginReloadAt = Date.now();
      await pluginSystem.reload(options);
      commandIndex = await loadCommandIndex({
        workspace: WORKSPACE,
        homeDir: HOME_DIR,
        registry: pluginSystem.registry,
      });
      broadcast({ type: "plugins_changed" });
    });
  reloadIndex = reloadAfterMarketChange;

  // 手改插件文件自动热重载（与 server.ts 同口径；测试环境关闭）
  const watchers: FSWatcher[] = [];
  let watchTimer: NodeJS.Timeout | null = null;
  if (!process.env.VITEST && process.env.NODE_ENV !== "test") {
    for (const root of [
      path.join(WORKSPACE, ".meowcode", "plugins"),
      path.join(HOME_DIR, ".meowcode", "plugins"),
    ]) {
      if (!existsSync(root)) continue;
      try {
        watchers.push(
          watch(root, { recursive: true }, () => {
            if (Date.now() - explicitPluginReloadAt < 800) return;
            if (watchTimer) clearTimeout(watchTimer);
            watchTimer = setTimeout(() => {
              watchTimer = null;
              void reloadAfterMarketChange().catch(() => undefined);
            }, 350);
            watchTimer.unref?.();
          }),
        );
      } catch {
        // 监听失败不影响宿主
      }
    }
  }

  const pluginUiErrors = new Map<string, Array<{ message: string; slot?: string; at: string }>>();

  const server = http.createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", `http://127.0.0.1:${request.socket.localPort}`);
    const pathname = url.pathname;

    // CORS 预检（插件 iframe 跨源）
    if (request.method === "OPTIONS") {
      response.writeHead(204, {
        "access-control-allow-origin": "*",
        "access-control-allow-methods": "GET, POST, PUT, DELETE, OPTIONS",
        "access-control-allow-headers": "authorization, content-type",
      });
      response.end();
      return;
    }
    if (!isAuthorized(request.headers.authorization)) {
      sendError(response, 401, "unauthorized", "Missing or invalid server token.");
      return;
    }

    try {
      if (pathname === "/global/health" && request.method === "GET") {
        sendJson(response, 200, { healthy: true, version: APP_VERSION });
        return;
      }

      if (pathname === "/event" && request.method === "GET") {
        response.writeHead(200, {
          "content-type": "text/event-stream",
          "cache-control": "no-store",
          connection: "keep-alive",
        });
        response.write(
          `data: ${JSON.stringify({ type: "server.connected", version: APP_VERSION, lastSeq })}\n\n`,
        );
        sseClients.add(response);
        const heartbeat = setInterval(() => {
          try {
            response.write(": ping\n\n");
          } catch {
            clearInterval(heartbeat);
            sseClients.delete(response);
          }
        }, 15_000);
        heartbeat.unref?.();
        request.on("close", () => {
          clearInterval(heartbeat);
          sseClients.delete(response);
        });
        return;
      }

      // ---- Rust 主路的内部出口 ----
      if (pathname === "/internal/command-resolve" && request.method === "POST") {
        const body = await readJsonBody<{ text?: string }>(request);
        const text = typeof body.text === "string" ? body.text : "";
        try {
          sendJson(response, 200, { expanded: await commandIndex.resolve(text) });
        } catch (error) {
          sendJson(response, 200, {
            error: error instanceof Error ? error.message : String(error),
          });
        }
        return;
      }

      if (pathname === "/internal/plugins/tools" && request.method === "GET") {
        const definitions = listDynamicToolDefinitions();
        const requiresApproval: Record<string, boolean> = {};
        for (const name of listDynamicToolNames()) {
          requiresApproval[name] = isDynamicToolRequiringApproval(name);
        }
        sendJson(response, 200, { definitions, requiresApproval });
        return;
      }

      if (pathname === "/internal/hooks/has" && request.method === "POST") {
        const body = await readJsonBody<{ name?: string }>(request).catch(
          () => ({}) as { name?: string },
        );
        const name = typeof body.name === "string" ? body.name : "";
        const has = name ? pluginSystem.registry.hasHooks(name as never) : false;
        sendJson(response, 200, { has });
        return;
      }

      if (pathname === "/internal/hooks/run" && request.method === "POST") {
        const body = await readJsonBody<{
          name?: string;
          event?: unknown;
          context?: unknown;
        }>(request).catch(() => ({}) as { name?: string; event?: unknown; context?: unknown });
        const name = typeof body.name === "string" ? body.name : "";
        if (!name) {
          sendError(response, 400, "invalid_request", "name is required.");
          return;
        }
        try {
          const result = await runHook(
            pluginSystem.registry,
            name as never,
            (body.event ?? {}) as never,
            body.context as never,
          );
          sendJson(response, 200, { result: result ?? null });
        } catch {
          sendJson(response, 200, { result: null });
        }
        return;
      }

      if (pathname === "/internal/tools/execute" && request.method === "POST") {
        const body = await readJsonBody<{
          name?: string;
          input?: unknown;
          workspace?: string;
          allowOutsideWorkspace?: boolean;
          vision?: boolean;
        }>(request);
        const name = typeof body.name === "string" ? body.name : "";
        const workspace = typeof body.workspace === "string" ? body.workspace : "";
        if (!name || !hasDynamicTool(name)) {
          sendError(response, 404, "not_found", "That tool is not registered by the plugin host.");
          return;
        }
        if (!workspace) {
          sendError(response, 400, "invalid_request", "workspace must not be empty.");
          return;
        }
        const raw = await runRegisteredDynamicTool(name, body.input ?? {}, workspace, {
          allowOutsideWorkspace: body.allowOutsideWorkspace === true,
          vision: body.vision === true,
        });
        if (!raw) {
          sendError(response, 404, "not_found", "That tool is not registered by the plugin host.");
          return;
        }
        const shaped = await truncateWithSpill(workspace, name, raw.output);
        sendJson(response, 200, {
          ...raw,
          output: shaped.output,
          truncated: shaped.truncated,
          ...(shaped.spilled ? { spilled: shaped.spilled } : {}),
        });
        return;
      }

      // ---- 插件注册表 / 运行态 ----
      if (pathname === "/plugins" && request.method === "GET") {
        sendJson(response, 200, {
          plugins: pluginSystem.descriptors(),
          errors: pluginSystem.errors(),
          mcp: pluginSystem.mcp.statuses(),
          mcpErrors: pluginSystem.mcpErrors(),
          commands: commandIndex.commands(),
        });
        return;
      }

      if (pathname === "/plugins/disabled" && request.method === "POST") {
        const body = await readJsonBody<{ disabled?: unknown }>(request).catch(
          () => ({}) as { disabled?: unknown },
        );
        if (!Array.isArray(body.disabled)) {
          sendError(response, 400, "invalid_request", "disabled must be an array");
          return;
        }
        const next = body.disabled.filter(
          (item): item is string => typeof item === "string" && item.trim().length > 0,
        );
        try {
          pluginSystem.setDisabled(next);
          await reloadAfterMarketChange();
          sendJson(response, 200, {
            plugins: pluginSystem.descriptors(),
            errors: pluginSystem.errors(),
            mcp: pluginSystem.mcp.statuses(),
            commands: commandIndex.commands(),
          });
        } catch (error) {
          sendError(
            response,
            500,
            "reload_failed",
            error instanceof Error ? error.message : String(error),
          );
        }
        return;
      }

      if (pathname === "/plugins/reload" && request.method === "POST") {
        try {
          await serializedReload(async () => {
            await pluginSystem.reload({ restartMcp: true });
            commandIndex = await loadCommandIndex({
              workspace: WORKSPACE,
              homeDir: HOME_DIR,
              registry: pluginSystem.registry,
            });
          });
          sendJson(response, 200, {
            plugins: pluginSystem.descriptors(),
            errors: pluginSystem.errors(),
            mcp: pluginSystem.mcp.statuses(),
            commands: commandIndex.commands(),
          });
        } catch (error) {
          sendError(
            response,
            500,
            "reload_failed",
            error instanceof Error ? error.message : String(error),
          );
        }
        return;
      }

      if (pathname === "/plugins/mcp-credentials" && request.method === "POST") {
        const body = await readJsonBody<{ env?: Record<string, unknown> }>(request);
        const entries = Object.entries(body.env ?? {});
        if (entries.length === 0) {
          sendError(response, 400, "invalid_request", "env is required");
          return;
        }
        for (const [name, value] of entries) {
          if (!MCP_CREDENTIAL_ENV_NAMES.has(name)) {
            sendError(response, 400, "invalid_request", `unsupported credential env: ${name}`);
            return;
          }
          if (value !== null && typeof value !== "string") {
            sendError(response, 400, "invalid_request", `${name} must be a string or null`);
            return;
          }
        }
        for (const [name, value] of entries) {
          const text = typeof value === "string" ? value.trim() : "";
          if (text) process.env[name] = text;
          else delete process.env[name];
        }
        try {
          await serializedReload(async () => {
            await pluginSystem.reload({ restartMcp: true });
            commandIndex = await loadCommandIndex({
              workspace: WORKSPACE,
              homeDir: HOME_DIR,
              registry: pluginSystem.registry,
            });
          });
          sendJson(response, 200, {
            ok: true,
            plugins: pluginSystem.descriptors(),
            errors: pluginSystem.errors(),
            mcp: pluginSystem.mcp.statuses(),
            commands: commandIndex.commands(),
          });
        } catch (error) {
          sendError(
            response,
            500,
            "reload_failed",
            error instanceof Error ? error.message : String(error),
          );
        }
        return;
      }

      if (pathname === "/plugins/mcp/authorize" && request.method === "POST") {
        const body = await readJsonBody<{ name?: unknown; force?: unknown }>(request);
        if (typeof body.name !== "string" || !body.name.trim()) {
          sendError(response, 400, "invalid_request", "name is required");
          return;
        }
        try {
          await pluginSystem.mcp.authorize(body.name.trim(), { force: body.force === true });
          sendJson(response, 200, { ok: true, mcp: pluginSystem.mcp.statuses() });
        } catch (error) {
          sendError(
            response,
            500,
            "authorize_failed",
            error instanceof Error ? error.message : String(error),
          );
        }
        return;
      }

      if (pathname === "/plugins/mcp/revoke" && request.method === "POST") {
        const body = await readJsonBody<{ name?: unknown }>(request);
        if (typeof body.name !== "string" || !body.name.trim()) {
          sendError(response, 400, "invalid_request", "name is required");
          return;
        }
        try {
          await pluginSystem.mcp.revoke(body.name.trim());
          sendJson(response, 200, { ok: true, mcp: pluginSystem.mcp.statuses() });
        } catch (error) {
          sendError(
            response,
            500,
            "revoke_failed",
            error instanceof Error ? error.message : String(error),
          );
        }
        return;
      }

      if (pathname === "/marketplace/mine" && request.method === "GET") {
        if (!mineBackfillDone) {
          mineBackfillDone = true;
          await backfillSkillMarkers(HOME_DIR).catch(() => undefined);
        }
        const base = await marketplace.mineList({ homeDir: HOME_DIR });
        const descriptors = new Map(pluginSystem.descriptors().map((item) => [item.id, item]));
        const mcpStatuses = pluginSystem.mcp.statuses();
        sendJson(response, 200, {
          skills: base.skills,
          plugins: base.plugins.map((entry) => {
            const descriptor = descriptors.get(entry.id);
            return {
              ...entry,
              displayName: descriptor?.displayName,
              description: descriptor?.description,
              enabled: descriptor?.enabled ?? false,
              error: descriptor?.error,
            };
          }),
          mcp: base.mcp.map((entry) => {
            const status = mcpStatuses[entry.id];
            return {
              ...entry,
              mcpStatus: status?.status,
              toolCount: status?.toolCount,
              error: status?.error,
              missingEnv: status?.missingEnv,
            };
          }),
        });
        return;
      }

      if (pathname === "/marketplace/mcp/installed" && request.method === "GET") {
        try {
          sendJson(
            response,
            200,
            await marketplace.installedMcpList({ homeDir: HOME_DIR }),
          );
        } catch (error) {
          sendMarketplaceError(response, error);
        }
        return;
      }

      const pluginUiErrorMatch = /^\/plugins\/([^/]+)\/ui-error$/.exec(pathname);
      if (pluginUiErrorMatch && request.method === "POST") {
        const pluginId = decodeURIComponent(pluginUiErrorMatch[1]);
        const body = await readJsonBody<{ message?: unknown; slot?: unknown }>(request).catch(
          () => ({}) as { message?: unknown; slot?: unknown },
        );
        const message =
          typeof body.message === "string" && body.message
            ? body.message.slice(0, 2000)
            : "unknown ui error";
        const slot = typeof body.slot === "string" ? body.slot.slice(0, 200) : undefined;
        const list = pluginUiErrors.get(pluginId) ?? [];
        list.push({ message, at: new Date().toISOString(), ...(slot ? { slot } : {}) });
        if (list.length > 20) list.splice(0, list.length - 20);
        pluginUiErrors.set(pluginId, list);
        sendJson(response, 200, { ok: true });
        return;
      }

      const pluginRpcMatch = /^\/plugins\/([^/]+)\/rpc$/.exec(pathname);
      if (pluginRpcMatch && request.method === "POST") {
        const pluginId = decodeURIComponent(pluginRpcMatch[1]);
        const descriptor = pluginSystem.descriptors().find((item) => item.id === pluginId);
        if (!descriptor || !descriptor.enabled) {
          sendError(response, 404, "not_found", "plugin not found");
          return;
        }
        if (descriptor.manifest && !descriptor.manifest.permissions.includes("rpc")) {
          sendError(response, 403, "forbidden", 'plugin did not declare the "rpc" permission');
          return;
        }
        const body = await readJsonBody<{ method?: unknown; args?: unknown; sessionId?: unknown }>(
          request,
        );
        const method = typeof body.method === "string" ? body.method : "";
        if (!method) {
          sendError(response, 400, "invalid_request", "method is required");
          return;
        }
        const entry = pluginSystem.registry.getRpc(pluginId, method);
        if (!entry) {
          sendError(response, 404, "not_found", `rpc method "${method}" is not registered`);
          return;
        }
        try {
          const result = await entry.handler(body.args, {
            pluginId,
            workspace: WORKSPACE,
            ...(typeof body.sessionId === "string" ? { sessionId: body.sessionId } : {}),
          });
          sendJson(response, 200, { ok: true, result });
        } catch (error) {
          sendJson(response, 200, {
            ok: false,
            error: error instanceof Error ? error.message : String(error),
          });
        }
        return;
      }

      sendError(response, 404, "not_found", "Not found.");
    } catch (error) {
      sendError(
        response,
        500,
        "internal",
        error instanceof Error ? error.message : String(error),
      );
    }
  });

  // ---- 进程控制（与 server.ts 同协议） ----
  const shutdown = (): void => {
    for (const watcher of watchers) watcher.close();
    void pluginSystem.dispose().finally(() => process.exit(0));
  };
  process.on("message", (message: unknown) => {
    const type = (message as { type?: string } | null)?.type;
    if (type === "shutdown") {
      shutdown();
      return;
    }
    if (type === "hook") {
      const kind = (message as { kind?: unknown } | null)?.kind;
      if (kind === "plugins_changed") {
        void reloadAfterMarketChange({ restartMcp: false }).catch(() => undefined);
      } else if (kind === "git_changed") {
        broadcast({ type: "git_changed" });
      }
      return;
    }
    if (type === "perf" && process.connected) {
      const usage = process.memoryUsage();
      process.send?.({
        type: "perf",
        rssMB: Math.round(usage.rss / 1048576),
        heapUsedMB: Math.round(usage.heapUsed / 1048576),
        heapTotalMB: Math.round(usage.heapTotal / 1048576),
        externalMB: Math.round(usage.external / 1048576),
        cpu: 0,
      });
    }
  });
  process.on("disconnect", shutdown);

  const port = Number(process.env.MEOWCODE_SERVER_PORT ?? 0) || 0;
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, "127.0.0.1", () => resolve());
  });
  const address = server.address();
  if (!address || typeof address === "string") {
    throw new Error("plugin host did not listen on a TCP port");
  }
  const baseUrl = `http://127.0.0.1:${address.port}`;
  process.stdout.write(`plugin host listening on ${baseUrl}\n`);
  process.send?.({ type: "ready", url: baseUrl, version: APP_VERSION });
}

void main().catch((error: unknown) => {
  console.error(
    "[plugin-host] failed to start:",
    error instanceof Error ? error.stack ?? error.message : String(error),
  );
  process.exit(1);
});
