import { createRequire } from "node:module";
import { describe, expect, it } from "vitest";

const requireFromTest = createRequire(import.meta.url);
const { SIDECAR_ROUTES, eventStreamBase, primaryReroute, routeRequest } = requireFromTest(
  "./rust-sidecar.cjs",
);

const NODE_BASE = "http://127.0.0.1:40000";
const SIDECAR_BASE = "http://127.0.0.1:49999";
const PRIMARY = { MEOWCODE_SIDECAR_PRIMARY: "1" } as const;
const OFF = { MEOWCODE_SIDECAR_PRIMARY: "0" } as const;

/** 判定点只用到 `url()`（诊断体）与 `urlOrWait(ms)`（取地址），其余方法可以不给。 */
function sidecar(url: string | null) {
  const waits: number[] = [];
  return {
    waits,
    url: () => url,
    urlOrWait: async (waitMs: number) => {
      waits.push(waitMs ?? 0);
      return url;
    },
  };
}

/** Node 地址的替身：记录被调用次数，用来断言「没有回落」。 */
function nodeBase() {
  const calls = { count: 0 };
  return {
    calls,
    fn: async () => {
      calls.count += 1;
      return NODE_BASE;
    },
  };
}

describe("main path switch · off", () => {
  it("resolves the event stream to the Node server and never asks the sidecar", async () => {
    const node = nodeBase();
    const side = sidecar(SIDECAR_BASE);
    await expect(
      eventStreamBase({ sidecar: side, env: OFF, waitMs: 300, nodeBase: node.fn }),
    ).resolves.toEqual({ base: NODE_BASE, via: "node" });
    expect(side.waits).toEqual([]);
    expect(node.calls.count).toBe(1);
  });

  it("leaves prompt submission on the Node server", async () => {
    const node = nodeBase();
    const side = sidecar(SIDECAR_BASE);
    await expect(
      routeRequest({
        requestPath: "/session/prompt",
        init: { method: "POST" },
        sidecar: side,
        env: OFF,
        waitMs: 300,
        nodeBase: node.fn,
      }),
    ).resolves.toEqual({ base: NODE_BASE, via: "node" });
    expect(side.waits).toEqual([]);
  });

  it("does not reroute for an explicit falsy switch value", async () => {
    for (const value of ["", "0", "off", "no"]) {
      const env = { MEOWCODE_SIDECAR_PRIMARY: value };
      expect(primaryReroute("/event", { method: "GET" }, env), value).toBe(false);
      expect(primaryReroute("/session/prompt", { method: "POST" }, env), value).toBe(false);
      const node = nodeBase();
      await expect(
        eventStreamBase({ sidecar: sidecar(SIDECAR_BASE), env, waitMs: 0, nodeBase: node.fn }),
      ).resolves.toEqual({ base: NODE_BASE, via: "node" });
      expect(node.calls.count).toBe(1);
    }
  });

  it("reroutes nothing at all while the switch is off", () => {
    // 路由表里的路径不算「改道」（那是旁路阶段的既有行为）
    expect(primaryReroute("/sessions", { method: "GET" }, OFF)).toBe(false);
    expect(primaryReroute("/git/status", undefined, OFF)).toBe(false);
    expect(primaryReroute("/event", { method: "GET" }, OFF)).toBe(false);
    expect(primaryReroute("/session/prompt", { method: "POST" }, OFF)).toBe(false);
  });
});

describe("main path switch · on", () => {
  it("connects the event stream to the sidecar and passes the wait budget through", async () => {
    const node = nodeBase();
    const side = sidecar(SIDECAR_BASE);
    await expect(
      eventStreamBase({ sidecar: side, env: PRIMARY, waitMs: 300, nodeBase: node.fn }),
    ).resolves.toEqual({ base: SIDECAR_BASE, via: "sidecar" });
    expect(side.waits).toEqual([300]);
    expect(node.calls.count).toBe(0);
  });

  it("submits prompts to the sidecar", async () => {
    const node = nodeBase();
    const side = sidecar(SIDECAR_BASE);
    await expect(
      routeRequest({
        requestPath: "/session/prompt",
        init: { method: "POST" },
        sidecar: side,
        env: PRIMARY,
        waitMs: 300,
        nodeBase: node.fn,
      }),
    ).resolves.toEqual({ base: SIDECAR_BASE, via: "sidecar" });
    expect(node.calls.count).toBe(0);
  });

  it("does not fall back to Node for the event stream when the sidecar is not ready", async () => {
    const node = nodeBase();
    const side = sidecar(null);
    const route = await eventStreamBase({
      sidecar: side,
      env: PRIMARY,
      waitMs: 300,
      nodeBase: node.fn,
    });
    expect(route.via).toBe("sidecar-primary");
    expect(route.base).toBeUndefined();
    expect(route.unavailable.error).toMatchObject({
      code: "sidecar_unavailable",
      reason: "not_ready",
      method: "GET",
      path: "/event",
      sidecar: { primary: true, ready: false },
    });
    expect(node.calls.count).toBe(0);
  });

  it("does not fall back to Node for prompts when the sidecar is not ready", async () => {
    const node = nodeBase();
    const route = await routeRequest({
      requestPath: "/session/prompt?retry=1",
      init: { method: "POST" },
      sidecar: sidecar(null),
      env: PRIMARY,
      waitMs: 300,
      nodeBase: node.fn,
    });
    expect(route.via).toBe("sidecar-primary");
    expect(route.unavailable.error).toMatchObject({
      code: "sidecar_unavailable",
      reason: "not_ready",
      method: "POST",
      path: "/session/prompt",
    });
    expect(node.calls.count).toBe(0);
  });

  it("reroutes every implemented path, not just the session entry points", () => {
    expect(primaryReroute("/event", { method: "GET" }, PRIMARY)).toBe(true);
    expect(primaryReroute("/session/prompt", { method: "post" }, PRIMARY)).toBe(true);
    expect(primaryReroute("/session/switch", { method: "POST" }, PRIMARY)).toBe(true);
    expect(primaryReroute("/workspace/files", { method: "GET" }, PRIMARY)).toBe(true);
    // 路由表里已有的路径不算「改道」（旁路阶段就在接）
    expect(primaryReroute("/sessions", { method: "GET" }, PRIMARY)).toBe(false);
    // 只留给 Node：插件 rpc（要 JS 宿主）与 CORS 预检
    expect(primaryReroute("/plugins/extension-authoring/rpc", { method: "POST" }, PRIMARY)).toBe(
      false,
    );
    expect(primaryReroute("/event", { method: "OPTIONS" }, PRIMARY)).toBe(false);
    expect(primaryReroute(123, { method: "POST" }, PRIMARY)).toBe(false);
  });

  it("sends implemented paths to the sidecar and leaves only node-only paths to Node", async () => {
    for (const [requestPath, init] of [
      ["/session/switch", { method: "POST" }],
      ["/event", { method: "GET" }],
    ] as const) {
      const node = nodeBase();
      const side = sidecar(SIDECAR_BASE);
      const route = await routeRequest({
        requestPath,
        init,
        sidecar: side,
        env: PRIMARY,
        waitMs: 300,
        nodeBase: node.fn,
      });
      expect(route, requestPath).toEqual({ base: SIDECAR_BASE, via: "sidecar" });
      expect(node.calls.count).toBe(0);
    }

    const node = nodeBase();
    const route = await routeRequest({
      requestPath: "/plugins/extension-authoring/rpc",
      init: { method: "POST" },
      sidecar: sidecar(SIDECAR_BASE),
      env: PRIMARY,
      waitMs: 300,
      nodeBase: node.fn,
    });
    expect(route).toEqual({ base: NODE_BASE, via: "node" });
    expect(node.calls.count).toBe(1);
  });

  it("keeps the token out of the unavailable diagnostic body", async () => {
    const route = await routeRequest({
      requestPath: "/session/prompt?token=super-secret-query-token",
      init: { method: "POST", headers: { authorization: "Bearer super-secret-header-token" } },
      sidecar: sidecar(null),
      env: PRIMARY,
      waitMs: 0,
      nodeBase: nodeBase().fn,
    });
    expect(route.unavailable.error.path).toBe("/session/prompt");
    const serialized = JSON.stringify(route.unavailable);
    expect(serialized).not.toContain("super-secret-query-token");
    expect(serialized).not.toContain("super-secret-header-token");
    expect(serialized).not.toContain("token=");
  });

  it("keeps the cutover paths out of the sidecar route table", () => {
    // 这两条只在主路模式下改道；路由表是旁路阶段（开关关闭）也要生效的契约清单
    for (const cutoverPath of ["/event", "/session/prompt"]) {
      expect(SIDECAR_ROUTES.some((route: { path: string }) => route.path === cutoverPath)).toBe(
        false,
      );
    }
  });
});
