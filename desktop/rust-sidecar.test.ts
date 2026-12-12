import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { afterEach, describe, expect, it, vi } from "vitest";

const requireFromTest = createRequire(import.meta.url);
const {
  createRustSidecar,
  shouldUseSidecar,
  sidecarExecutable,
  sidecarPrimaryEnabled,
  sidecarPrimaryMode,
  nodeOnlyRoute,
  sidecarUnavailableBody,
  sidecarFailureBody,
  routeRequest,
  eventStreamBase,
} = requireFromTest("./rust-sidecar.cjs");

/**
 * 会说旁路进程协议的假进程（用 node 跑）：
 * - 启动即输出一行 ready；
 * - FAKE_MODE=exit：立刻以非零码退出，模拟起不来；
 * - FAKE_MODE=noise：ready 之前先输出一行不是协议的内容；
 * - FAKE_MODE=crash-once：ready 之后退出一次（留下 FAKE_MARKER），重启后不再崩；
 * - FAKE_MODE=hook：ready 之后发一帧 hook，供转发测试用；
 * - stdin 收到 perf 回一行快照，收到 peer 追加到 FAKE_PEER_FILE，收到 shutdown 退出。
 */
const FAKE_SIDECAR = `
const fs = require("node:fs");
const readline = require("node:readline");
const mode = process.env.FAKE_MODE ?? "";
// 非协议行：主进程会把它们记进日志，测试用这行断言 cwd 传对了
process.stdout.write("cwd=" + process.cwd() + "\\n");
if (mode === "exit") process.exit(3);
if (mode === "noise") process.stdout.write("some stray banner\\n");
process.stdout.write(JSON.stringify({ type: "ready", url: "http://127.0.0.1:49999", version: "0.0.0-test" }) + "\\n");
if (mode === "hook") {
  process.stdout.write(JSON.stringify({ type: "hook", kind: "plugins_changed" }) + "\\n");
}
if (mode === "crash-once") {
  const marker = process.env.FAKE_MARKER;
  if (marker && !fs.existsSync(marker)) {
    fs.writeFileSync(marker, "1");
    setTimeout(() => process.exit(7), 50);
  }
}
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const message = JSON.parse(line);
  if (message.type === "perf") {
    process.stdout.write(JSON.stringify({ type: "perf", rssMB: 1.5, privateMB: 1, cpu: 0 }) + "\\n");
  }
  if (message.type === "peer") {
    const file = process.env.FAKE_PEER_FILE;
    if (file) fs.appendFileSync(file, JSON.stringify(message) + "\\n");
  }
  if (message.type === "emit") {
    const file = process.env.FAKE_EMIT_FILE;
    if (file) fs.appendFileSync(file, JSON.stringify(message) + "\\n");
  }
  if (message.type === "shutdown") process.exit(0);
});
`;

let dir = "";
const started: ReturnType<typeof createRustSidecar>[] = [];

async function fakeSidecar(mode?: string) {
  dir = dir || mkdtempSync(path.join(tmpdir(), "meow-sidecar-"));
  const script = path.join(dir, `fake-${mode ?? "ok"}.cjs`);
  writeFileSync(script, FAKE_SIDECAR, "utf8");
  const warnings: string[] = [];
  const sidecar = createRustSidecar({
    exe: process.execPath,
    args: [script],
    log: { warn: (...args: unknown[]) => warnings.push(args.map(String).join(" ")) },
  });
  started.push(sidecar);
  const peerFile = path.join(dir, `peer-${mode ?? "ok"}.log`);
  const emitFile = path.join(dir, `emit-${mode ?? "ok"}.log`);
  return {
    sidecar,
    warnings,
    peerFile,
    emitFile,
    start: () =>
      sidecar.start({
        ...process.env,
        FAKE_MODE: mode ?? "",
        FAKE_MARKER: path.join(dir, "crashed"),
        FAKE_PEER_FILE: peerFile,
        FAKE_EMIT_FILE: emitFile,
      }),
  };
}

afterEach(async () => {
  for (const sidecar of started.splice(0)) await sidecar.stop();
  if (dir) rmSync(dir, { recursive: true, force: true });
  dir = "";
});

describe("rust sidecar route table", () => {
  it("routes only the exact routes the contract tests cover", () => {
    expect(shouldUseSidecar("/sessions")).toBe(true);
    expect(shouldUseSidecar("/sessions", { method: "GET" })).toBe(true);
    expect(shouldUseSidecar("/sessions/search?q=parser&limit=5")).toBe(true);
    expect(shouldUseSidecar("/sessions/search")).toBe(true);
    // 方法或路径差一点就不走旁路
    expect(shouldUseSidecar("/sessions", { method: "POST" })).toBe(false);
    expect(shouldUseSidecar("/sessions/title", { method: "PUT" })).toBe(false);
    expect(shouldUseSidecar("/sessions/branch")).toBe(false);
    expect(shouldUseSidecar("/session/checkpoints")).toBe(true);
    expect(shouldUseSidecar("/session")).toBe(false);
    expect(shouldUseSidecar(123)).toBe(false);
    // 大小写：HTTP 方法不区分，路径区分
    expect(shouldUseSidecar("/sessions", { method: "get" })).toBe(true);
    expect(shouldUseSidecar("/Sessions")).toBe(false);
    // 当前会话的历史走旁路；带 sessionId 的查询要在 Node 的活跃 runtime 里找，不走
    expect(shouldUseSidecar("/session/messages")).toBe(true);
    expect(shouldUseSidecar("/session/messages?x=1")).toBe(true);
    expect(shouldUseSidecar("/session/messages#", { method: "GET" })).toBe(true);
    expect(shouldUseSidecar("/session/messages?sessionId=abc")).toBe(false);
    expect(shouldUseSidecar("/session/messages?foo=1&sessionId=&bar=2")).toBe(false);
    expect(shouldUseSidecar("/session/messages", { method: "POST" })).toBe(false);
  });

  it("routes the two resource paths that carry their token in the query", () => {
    expect(shouldUseSidecar("/session/asset?file=a/b.png&token=t")).toBe(true);
    expect(shouldUseSidecar("/workspace/stream?path=x.mp4")).toBe(true);
    expect(shouldUseSidecar("/workspace/stream?path=x.mp4&sessionId=s")).toBe(true);
    // 只读资源：其它方法不走旁路
    expect(shouldUseSidecar("/session/asset", { method: "POST" })).toBe(false);
    expect(shouldUseSidecar("/workspace/stream", { method: "HEAD" })).toBe(false);
    // 插件 UI 面板也走旁路（前缀接管，任意方法；Node 该分支同样不判方法）
    expect(shouldUseSidecar("/plugin-ui/demo/index.html")).toBe(true);
    expect(shouldUseSidecar("/plugin-ui/demo/a/b.js?v=1", { method: "POST" })).toBe(true);
    // 只有 `/plugin-ui/` 前缀才算，裸路径仍归 Node
    expect(shouldUseSidecar("/plugin-ui")).toBe(false);
  });

  it("routes the plugin KV storage by pattern but leaves rpc on Node", () => {
    expect(shouldUseSidecar("/plugins/demo/storage")).toBe(true);
    expect(shouldUseSidecar("/plugins/demo/storage", { method: "POST" })).toBe(true);
    expect(shouldUseSidecar("/plugins/demo/storage", { method: "DELETE" })).toBe(true);
    // 只认这三个方法：PUT 归 Node（Node 那边也没有 PUT，会回 404）
    expect(shouldUseSidecar("/plugins/demo/storage", { method: "PUT" })).toBe(false);
    // 带参路径按位置对齐，多一层就不算
    expect(shouldUseSidecar("/plugins/demo/storage/x")).toBe(false);
    expect(shouldUseSidecar("/plugins/storage")).toBe(false);
    // 插件代码执行仍在 Node
    expect(shouldUseSidecar("/plugins/demo/rpc", { method: "POST" })).toBe(false);
  });

  it("routes the workspace file viewer but leaves the ripgrep listing on Node", () => {
    expect(shouldUseSidecar("/workspace/dir")).toBe(true);
    expect(shouldUseSidecar("/workspace/dir?path=sub")).toBe(true);
    expect(shouldUseSidecar("/workspace/file?path=a.ts")).toBe(true);
    expect(shouldUseSidecar("/workspace/raw?path=a.png")).toBe(true);
    // Ctrl+P 的文件清单走 ripgrep 子进程，刻意不迁
    expect(shouldUseSidecar("/workspace/files")).toBe(false);
    // 只读：其它方法不走旁路
    expect(shouldUseSidecar("/workspace/file", { method: "POST" })).toBe(false);
  });

  it("routes every memory route, including the writes", () => {
    expect(shouldUseSidecar("/memory")).toBe(true);
    expect(shouldUseSidecar("/memory?cwd=D:/w")).toBe(true);
    expect(shouldUseSidecar("/memory", { method: "DELETE" })).toBe(true);
    expect(shouldUseSidecar("/memory/file?scope=user&name=x")).toBe(true);
    expect(shouldUseSidecar("/memory/file", { method: "PUT" })).toBe(true);
    expect(shouldUseSidecar("/memory/file", { method: "DELETE" })).toBe(true);
    // 没列进路由表的方法不走旁路
    expect(shouldUseSidecar("/memory", { method: "POST" })).toBe(false);
    expect(shouldUseSidecar("/memory", { method: "PUT" })).toBe(false);
    // 记忆只认这两个路径
    expect(shouldUseSidecar("/memory/files")).toBe(false);
    expect(shouldUseSidecar("/memories")).toBe(false);
  });

  it("routes the rule reads and writes", () => {
    expect(shouldUseSidecar("/rules")).toBe(true);
    expect(shouldUseSidecar("/rules?cwd=D:/w")).toBe(true);
    expect(shouldUseSidecar("/rules/file?name=x")).toBe(true);
    // 写也接管：失效指令缓存靠 Rust → 主进程 → Node 的 hook 帧
    expect(shouldUseSidecar("/rules/file", { method: "PUT" })).toBe(true);
    expect(shouldUseSidecar("/rules/file", { method: "DELETE" })).toBe(true);
    expect(shouldUseSidecar("/rules", { method: "POST" })).toBe(false);
  });

  it("routes the skill discovery", () => {
    expect(shouldUseSidecar("/skills")).toBe(true);
    expect(shouldUseSidecar("/skills?cwd=D:/w")).toBe(true);
    // 只读路由：别的方法不走旁路
    expect(shouldUseSidecar("/skills", { method: "POST" })).toBe(false);
    expect(shouldUseSidecar("/skill")).toBe(false);
  });

  it("routes the third-party source reads and the install write", () => {
    expect(shouldUseSidecar("/marketplace/thirdparty")).toBe(true);
    expect(shouldUseSidecar("/marketplace/thirdparty?source=clawhub&refresh=1")).toBe(true);
    expect(shouldUseSidecar("/marketplace/thirdparty/detail?id=x")).toBe(true);
    // 写路由也已接管（Rust 写完发 hook，Node 侧不重载插件）
    expect(shouldUseSidecar("/marketplace/thirdparty/install", { method: "POST" })).toBe(true);
    // 不是真实路由的方法/路径组合不走旁路
    expect(shouldUseSidecar("/marketplace/thirdparty/detail", { method: "POST" })).toBe(false);
  });

  it("routes the official marketplace and community reads but leaves the writes on Node", () => {
    expect(shouldUseSidecar("/marketplace")).toBe(true);
    expect(shouldUseSidecar("/marketplace?refresh=1")).toBe(true);
    expect(shouldUseSidecar("/marketplace/detail?id=x")).toBe(true);
    expect(shouldUseSidecar("/marketplace/community")).toBe(true);
    expect(shouldUseSidecar("/marketplace/community/detail?author=a&name=n")).toBe(true);
    // 读插件系统内存态的 /marketplace/mine 仍留在 Node
    expect(shouldUseSidecar("/marketplace/mine")).toBe(false);
  });

  it("routes the market writes but leaves mine and mcp-installed on Node", () => {
    for (const path of [
      "/marketplace/install",
      "/marketplace/uninstall",
      "/marketplace/community/install",
      "/marketplace/thirdparty/install",
      "/marketplace/manual/import",
      "/marketplace/manual/mcp",
      "/marketplace/manual/mcp-toggle",
      "/marketplace/mcp/remove",
    ]) {
      expect(shouldUseSidecar(path, { method: "POST" }), path).toBe(true);
      // 只接受 POST
      expect(shouldUseSidecar(path), path).toBe(false);
    }
    // 读插件系统内存态的路由仍留在 Node
    expect(shouldUseSidecar("/marketplace/mine")).toBe(false);
    expect(shouldUseSidecar("/marketplace/mcp/installed")).toBe(false);
  });

  it("routes the import writes", () => {
    expect(shouldUseSidecar("/import/apply-one", { method: "POST" })).toBe(true);
    expect(shouldUseSidecar("/import/apply", { method: "POST" })).toBe(true);
    expect(shouldUseSidecar("/import/apply")).toBe(false);
  });

  it("routes all fifteen git routes, commit-message included", () => {
    for (const [method, path] of [
      ["GET", "/git/status"],
      ["GET", "/git/diff"],
      ["POST", "/git/stage"],
      ["POST", "/git/unstage"],
      ["POST", "/git/discard"],
      ["POST", "/git/commit"],
      ["GET", "/git/commit"],
      ["GET", "/git/branches"],
      ["POST", "/git/branches/switch"],
      ["POST", "/git/branches/create"],
      ["GET", "/git/log"],
      ["POST", "/git/pull"],
      ["POST", "/git/push"],
      ["POST", "/git/resolve"],
      // 2026-12-06：生成提交信息改由旁路做（素材取自已暂存改动，纯函数层逐字节对齐）
      ["POST", "/git/commit-message"],
    ] as const) {
      expect(shouldUseSidecar(path, { method }), `${method} ${path}`).toBe(true);
    }
    // 查询串不影响路由匹配
    expect(shouldUseSidecar("/git/diff?scope=index&path=a.ts")).toBe(true);
    expect(shouldUseSidecar("/git/log?limit=20&skip=40")).toBe(true);
  });

  it("routes every harness route, including the writes", () => {
    expect(shouldUseSidecar("/harness/list")).toBe(true);
    expect(shouldUseSidecar("/harness/list?workspace=D:/w")).toBe(true);
    expect(shouldUseSidecar("/harness/architecture?id=custom-1", { method: "DELETE" })).toBe(true);
    expect(shouldUseSidecar("/harness")).toBe(true);
    expect(shouldUseSidecar("/harness?workspace=D:/w")).toBe(true);
    expect(shouldUseSidecar("/harness", { method: "PUT" })).toBe(true);
    expect(shouldUseSidecar("/harness/create", { method: "POST" })).toBe(true);
    expect(shouldUseSidecar("/harness/rename", { method: "POST" })).toBe(true);
    // 没列进路由表的方法不走旁路
    expect(shouldUseSidecar("/harness", { method: "POST" })).toBe(false);
    expect(shouldUseSidecar("/harness/architecture")).toBe(false);
  });
});

describe("rust sidecar", () => {
  it("is off when MEOWCODE_RUST_SERVER=off, and honours an explicit path", () => {
    expect(sidecarExecutable({ MEOWCODE_RUST_SERVER: "off" })).toBeNull();
    expect(sidecarExecutable({ MEOWCODE_RUST_SERVER: " OFF " })).toBeNull();
    expect(sidecarExecutable({ MEOWCODE_RUST_SERVER: " D:/x/meow-agent-server.exe " })).toBe(
      "D:/x/meow-agent-server.exe",
    );
    // 关闭时 start() 直接返回 null，不会去拉起任何进程
    const off = createRustSidecar({ log: { warn: () => undefined } });
    started.push(off);
    void off.start({ MEOWCODE_RUST_SERVER: "off" }).then((url) => expect(url).toBeNull());
  });

  it("falls back to the packaged or dev build when no explicit path is set", () => {
    // 没配环境变量时按「打包内 > 开发态」找。本机可能两者都没有，所以只断言「要么 null，
    // 要么是一个真实存在的文件」——不能断言 null：跑过 pnpm build:rust 的开发机会命中。
    const resolved = sidecarExecutable({});
    expect(resolved === null || existsSync(resolved)).toBe(true);
  });

  it("reports the url from the ready line and stops through stdin", async () => {
    const { sidecar, start } = await fakeSidecar();
    const url = await start();
    expect(url).toBe("http://127.0.0.1:49999");
    expect(sidecar.version()).toBe("0.0.0-test");
    // 已就绪时再 start 不会拉起第二个进程
    expect(await start()).toBe(url);

    await sidecar.stop();
    expect(sidecar.url()).toBeNull();
    expect(sidecar.version()).toBeNull();
  });

  it("shares one startup between concurrent callers", async () => {
    const { start } = await fakeSidecar();
    const [first, second, third] = await Promise.all([start(), start(), start()]);
    expect(new Set([first, second, third]).size).toBe(1);
    expect(first).toBe("http://127.0.0.1:49999");
  });

  it("urlOrWait() returns the url at once when ready and waits while starting", async () => {
    const { sidecar, start } = await fakeSidecar();
    // 还没拉起：没有可等的东西，立刻 null（调用方回落到 Node）
    expect(await sidecar.urlOrWait(300)).toBeNull();

    const starting = start();
    // 拉起中：等到 ready 再返回，启动期首屏的只读请求因此能落在旁路上
    expect(await sidecar.urlOrWait(5_000)).toBe("http://127.0.0.1:49999");
    expect(await starting).toBe("http://127.0.0.1:49999");
    // 已就绪：立刻返回，不等
    expect(await sidecar.urlOrWait(0)).toBe("http://127.0.0.1:49999");
  });

  it("urlOrWait() gives up when the sidecar is too slow, leaving Node to serve", async () => {
    // FAKE_MODE=exit：拉起立刻失败，等的结果是 null 而不是抛错
    const { sidecar, start } = await fakeSidecar("exit");
    const starting = start();
    expect(await sidecar.urlOrWait(5_000)).toBeNull();
    expect(await starting).toBeNull();
  });

  it("falls back to null when the sidecar exits before becoming ready", async () => {
    const { sidecar, start } = await fakeSidecar("exit");
    expect(await start()).toBeNull();
    expect(sidecar.url()).toBeNull();
    expect(sidecar.version()).toBeNull();
  });

  it("restarts with backoff after an unexpected exit once it has been ready", async () => {
    const { sidecar, start, warnings } = await fakeSidecar("crash-once");
    expect(await start()).toBe("http://127.0.0.1:49999");
    // 第一次退避 1s：崩掉之后应自动拉起并重新就绪，url 回到可用状态
    await vi.waitFor(
      () => {
        expect(warnings.some((line) => line.includes("restarting in 1000ms"))).toBe(true);
        expect(sidecar.url()).toBe("http://127.0.0.1:49999");
      },
      { timeout: 8_000, interval: 50 },
    );
  });

  it("does not retry a sidecar that never became ready", async () => {
    const { start, warnings } = await fakeSidecar("exit");
    expect(await start()).toBeNull();
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(warnings.some((line) => line.includes("restarting in"))).toBe(false);
  });

  it("treats output that is not a protocol message as noise, not as ready", async () => {
    const { sidecar, start, warnings } = await fakeSidecar("noise");
    expect(await start()).toBe("http://127.0.0.1:49999");
    expect(warnings.some((line) => line.includes("some stray banner"))).toBe(true);
    expect(sidecar.url()).toBe("http://127.0.0.1:49999");
  });

  it("forwards hook frames verbatim to the attached sink", async () => {
    const { sidecar, start, warnings } = await fakeSidecar("hook");
    const seen: unknown[] = [];
    sidecar.setHookSink((frame: unknown) => seen.push(frame));
    expect(await start()).toBe("http://127.0.0.1:49999");
    await vi.waitFor(() => {
      expect(seen).toEqual([{ type: "hook", kind: "plugins_changed" }]);
    });
    expect(warnings.some((line) => line.includes("no sink"))).toBe(false);
  });

  it("warns once instead of failing when a hook arrives with no sink", async () => {
    const { start, warnings } = await fakeSidecar("hook");
    expect(await start()).toBe("http://127.0.0.1:49999");
    await vi.waitFor(() => {
      expect(warnings.some((line) => line.includes("no sink is attached"))).toBe(true);
    });
  });

  it("forwards the plugin host peer url to the rust process", async () => {
    const { sidecar, start, peerFile } = await fakeSidecar();
    expect(await start()).toBe("http://127.0.0.1:49999");
    // 尾斜杠被剥掉：Rust 侧拼路径时不会出现 `//plugins`
    sidecar.setPeer("http://127.0.0.1:8123/");
    await vi.waitFor(() => {
      expect(readFileSync(peerFile, "utf8")).toContain(
        JSON.stringify({ type: "peer", url: "http://127.0.0.1:8123" }),
      );
    });
    // Node 退出 / 重启中：改发 null，Rust 回落本地静态兜底
    sidecar.setPeer(null);
    await vi.waitFor(() => {
      const lines = readFileSync(peerFile, "utf8").trim().split("\n");
      expect(JSON.parse(lines.at(-1) ?? "{}")).toEqual({ type: "peer", url: null });
    });
  });

  it("forwards Node-side events into the rust process", async () => {
    const { sidecar, start, emitFile } = await fakeSidecar();
    expect(await start()).toBe("http://127.0.0.1:49999");
    expect(sidecar.emit({ type: "plugins_changed", sessionId: "s1" })).toBe(true);
    await vi.waitFor(() => {
      expect(readFileSync(emitFile, "utf8")).toContain(
        JSON.stringify({ type: "emit", event: { type: "plugins_changed", sessionId: "s1" } }),
      );
    });
    // 旁路停了就丢帧，不排队、不抛错
    await sidecar.stop();
    expect(sidecar.emit({ type: "plugins_changed" })).toBe(false);
  });

  it("spawns with the given cwd so relative paths resolve like the Node server", async () => {
    const { sidecar, warnings } = await fakeSidecar();
    expect(await sidecar.start(process.env, { cwd: dir })).toBe("http://127.0.0.1:49999");
    expect(warnings.some((line) => line.includes(`cwd=${dir}`))).toBe(true);
  });

  it("resolves null instead of throwing when the executable is missing", async () => {
    const warnings: string[] = [];
    const sidecar = createRustSidecar({
      exe: path.join(tmpdir(), "definitely-not-here", "meow-agent-server.exe"),
      log: { warn: (...args: unknown[]) => warnings.push(args.map(String).join(" ")) },
    });
    started.push(sidecar);
    expect(await sidecar.start(process.env)).toBeNull();
    expect(warnings.some((line) => line.includes("failed to start"))).toBe(true);
    await expect(sidecar.stop()).resolves.toBeUndefined();
  });

  it("stop() is a no-op when nothing is running", async () => {
    const sidecar = createRustSidecar({ log: { warn: () => undefined } });
    await expect(sidecar.stop()).resolves.toBeUndefined();
  });
});

describe("sidecar primary mode", () => {
  const nodeBase = () => Promise.resolve("http://127.0.0.1:40000");

  it("is on by default and only off when explicitly disabled", () => {
    // 默认「接管」：未设置 = strict（Rust 是唯一服务端，不回落 Node）
    expect(sidecarPrimaryEnabled({})).toBe(true);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: "" })).toBe(false);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: "0" })).toBe(false);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: "off" })).toBe(false);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: "1" })).toBe(true);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: " ON " })).toBe(true);
    expect(sidecarPrimaryEnabled({ MEOWCODE_SIDECAR_PRIMARY: "true" })).toBe(true);
  });

  it("falls back to Node for a routed path when the switch is off", async () => {
    // 旁路没拉起（urlOrWait 立刻 null）：开关关闭时与旁路阶段一致，命中路径回落 Node
    const { sidecar } = await fakeSidecar("exit");
    let asked = 0;
    const route = await routeRequest({
      requestPath: "/sessions",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "off" },
      waitMs: 10,
      nodeBase: () => {
        asked += 1;
        return nodeBase();
      },
    });
    expect(route).toEqual({ base: "http://127.0.0.1:40000", via: "node" });
    expect(asked).toBe(1);
  });

  it("returns 502 instead of falling back in strict mode", async () => {
    const { sidecar } = await fakeSidecar("exit");
    let asked = 0;
    const route = await routeRequest({
      requestPath: "/sessions?limit=5",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 10,
      nodeBase: () => {
        asked += 1;
        return nodeBase();
      },
    });
    // 主路模式：不碰 Node，直接给 502 的诊断体
    expect(asked).toBe(0);
    expect(route.via).toBe("sidecar-primary");
    expect(route.base).toBeUndefined();
    expect(route.unavailable.error.code).toBe("sidecar_unavailable");
    expect(route.unavailable.error.reason).toBe("not_ready");
    expect(route.unavailable.error.method).toBe("GET");
    expect(route.unavailable.error.path).toBe("/sessions");
    expect(route.unavailable.error.sidecar).toMatchObject({ primary: true, ready: false });
  });

  it("still uses the sidecar in primary mode when it is ready", async () => {
    const { sidecar, start } = await fakeSidecar();
    expect(await start()).toBe("http://127.0.0.1:49999");
    const route = await routeRequest({
      requestPath: "/rules",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 0,
      nodeBase,
    });
    expect(route).toEqual({ base: "http://127.0.0.1:49999", via: "sidecar" });
  });

  it("takes over every implemented path, not just the sidecar table", async () => {
    const { sidecar, start } = await fakeSidecar();
    expect(await start()).toBe("http://127.0.0.1:49999");
    // 主路模式 = 整张表：会话入口（/event、/session/prompt）与路由表之外的写路由都改道
    for (const [requestPath, init] of [
      ["/session/switch", { method: "POST" }],
      ["/workspace/files", { method: "GET" }],
      ["/event", { method: "GET" }],
      ["/session/prompt", { method: "POST" }],
    ] as const) {
      const route = await routeRequest({
        requestPath,
        init,
        sidecar,
        env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
        waitMs: 10,
        nodeBase,
      });
      expect(route, requestPath).toEqual({ base: "http://127.0.0.1:49999", via: "sidecar" });
    }
  });

  it("keeps plugin rpc on Node even in primary mode", async () => {
    const { sidecar, start } = await fakeSidecar();
    expect(await start()).toBe("http://127.0.0.1:49999");
    // 插件 rpc 要 JS 宿主，Rust 没实现（gaps §1）：strict 也不改道
    const route = await routeRequest({
      requestPath: "/plugins/extension-authoring/rpc",
      init: { method: "POST" },
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 10,
      nodeBase,
    });
    expect(route).toEqual({ base: "http://127.0.0.1:40000", via: "node" });
    expect(nodeOnlyRoute("/plugins/extension-authoring/rpc", { method: "POST" })).toBe(true);
    expect(nodeOnlyRoute("/plugins/extension-authoring/storage", { method: "POST" })).toBe(false);
  });

  it("falls back to Node when the sidecar never came up in graceful mode", async () => {
    const { sidecar } = await fakeSidecar("exit");
    const route = await routeRequest({
      requestPath: "/session/prompt",
      init: { method: "POST" },
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "graceful" },
      waitMs: 10,
      nodeBase,
    });
    expect(route).toEqual({ base: "http://127.0.0.1:40000", via: "node" });
    // 默认已切 strict；graceful 变成显式过渡档
    expect(sidecarPrimaryMode({})).toBe("strict");
    expect(sidecarPrimaryMode({ MEOWCODE_SIDECAR_PRIMARY: "graceful" })).toBe("graceful");
    expect(sidecarPrimaryMode({ MEOWCODE_SIDECAR_PRIMARY: "1" })).toBe("strict");
    expect(sidecarPrimaryMode({ MEOWCODE_SIDECAR_PRIMARY: "off" })).toBe("off");
  });

  it("waits for the first sidecar boot in strict mode before giving up", async () => {
    // 首屏请求早于旁路拉起：等闸门放行后再看一眼，旁路此时已经就绪
    const { sidecar, start } = await fakeSidecar();
    let waited = 0;
    const route = await routeRequest({
      requestPath: "/sessions",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 0,
      nodeBase,
      waitForSidecar: async () => {
        waited += 1;
        await start();
      },
    });
    expect(waited).toBe(1);
    expect(route).toEqual({ base: "http://127.0.0.1:49999", via: "sidecar" });
  });

  it("still reports 502 in strict mode when the sidecar never came up after waiting", async () => {
    const { sidecar } = await fakeSidecar("exit");
    let waited = 0;
    const route = await routeRequest({
      requestPath: "/sessions",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 0,
      nodeBase,
      waitForSidecar: async () => {
        waited += 1;
      },
    });
    expect(waited).toBe(1);
    expect(route.via).toBe("sidecar-primary");
    expect(route.unavailable.error.code).toBe("sidecar_unavailable");
    expect(route.unavailable.error.reason).toBe("not_ready");
  });

  it("does not wait for the first boot when the primary switch is off", async () => {
    // 回落档不等：等闸门只会把 Node 兜底白拖慢
    const { sidecar } = await fakeSidecar("exit");
    let waited = 0;
    const route = await routeRequest({
      requestPath: "/sessions",
      init: undefined,
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "off" },
      waitMs: 10,
      nodeBase,
      waitForSidecar: async () => {
        waited += 1;
      },
    });
    expect(waited).toBe(0);
    expect(route).toEqual({ base: "http://127.0.0.1:40000", via: "node" });
  });

  it("hands the first-boot gate to the event stream", async () => {
    const { sidecar, start } = await fakeSidecar();
    let waited = 0;
    const route = await eventStreamBase({
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 0,
      nodeBase,
      waitForSidecar: async () => {
        waited += 1;
        await start();
      },
    });
    expect(waited).toBe(1);
    expect(route).toEqual({ base: "http://127.0.0.1:49999", via: "sidecar" });
  });

  it("keeps the query token out of the diagnostic body", async () => {
    const { sidecar } = await fakeSidecar("exit");
    const route = await routeRequest({
      requestPath: "/session/asset?file=a.png&token=super-secret-query-token",
      init: { headers: { authorization: "Bearer super-secret-header-token" } },
      sidecar,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      waitMs: 0,
      nodeBase,
    });
    expect(route.unavailable.error.path).toBe("/session/asset");
    const serialized = JSON.stringify(route.unavailable);
    expect(serialized).not.toContain("super-secret-query-token");
    expect(serialized).not.toContain("super-secret-header-token");
    expect(serialized).not.toContain("token=");
  });

  it("reports a failed sidecar request with only the error code", () => {
    const body = sidecarUnavailableBody({
      requestPath: "/git/status?token=super-secret-query-token",
      init: undefined,
      sidecar: { url: () => null, pid: () => 123, version: () => "1.7.0" },
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      reason: "not_ready",
    });
    expect(body.error.sidecar).toEqual({
      primary: true,
      ready: false,
      pid: 123,
      version: "1.7.0",
    });

    const failure = sidecarFailureBody({
      requestPath: "/git/status",
      init: undefined,
      sidecar: null,
      env: { MEOWCODE_SIDECAR_PRIMARY: "1" },
      error: Object.assign(new Error("fetch failed"), { cause: { code: "ECONNREFUSED" } }),
    });
    expect(failure.error.reason).toBe("request_failed");
    expect(failure.error.detail).toBe("ECONNREFUSED");
    // 原始 message 可能夹带 URL，不进诊断体
    expect(JSON.stringify(failure)).not.toContain("fetch failed");
  });
});
