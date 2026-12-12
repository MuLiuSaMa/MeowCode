import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { afterEach, describe, expect, it, vi } from "vitest";

const requireFromTest = createRequire(import.meta.url);
const { createPerfMonitor } = requireFromTest("./perf-monitor.cjs");

type Handler = (...args: unknown[]) => void;

function fakeApp(metrics: unknown[] = []) {
  const handlers = new Map<string, Handler>();
  return {
    getAppMetrics: () => metrics,
    on: (name: string, handler: Handler) => {
      handlers.set(name, handler);
    },
    emit: (name: string, ...args: unknown[]) => handlers.get(name)?.(...args),
    handlerCount: () => handlers.size,
  };
}

const silent = { warn: () => undefined };

let dir = "";
afterEach(() => {
  if (dir) rmSync(dir, { recursive: true, force: true });
  dir = "";
});

describe("perf monitor", () => {
  it("aggregates process metrics and flushes one line per sample", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp([
      { pid: 1, type: "Browser", cpu: { percentCPUUsage: 1.2 }, memory: { workingSetSize: 2048 } },
      { pid: 2, type: "Tab", cpu: { percentCPUUsage: 3.4 }, memory: { workingSetSize: 1024 } },
    ]);
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });

    monitor.sample();
    const [row] = monitor.snapshot();
    expect(row.cpu).toBeCloseTo(4.6);
    // workingSetSize 是 KB：2048 + 1024 = 3MB
    expect(row.rssMB).toBe(3);
    expect(row.procs).toHaveLength(2);
    expect(row.procs[1]).toMatchObject({ pid: 2, type: "Tab", rssMB: 1 });

    await monitor.flush();
    const files = readdirSync(dir).filter((name) => name.endsWith(".jsonl"));
    expect(files).toHaveLength(1);
    const lines = readFileSync(path.join(dir, files[0]), "utf8").trim().split("\n");
    expect(lines).toHaveLength(1);
    expect(JSON.parse(lines[0]).procs).toHaveLength(2);
  });

  it("keeps the ring buffer bounded", () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp([
      { pid: 1, type: "Browser", cpu: { percentCPUUsage: 0 }, memory: { workingSetSize: 0 } },
    ]);
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });
    for (let index = 0; index < 400; index += 1) monitor.sample();
    expect(monitor.snapshot()).toHaveLength(360);
  });

  it("marks sustained high CPU but not a single spike", () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const metrics = [
      { pid: 1, type: "Browser", cpu: { percentCPUUsage: 40 }, memory: { workingSetSize: 0 } },
    ];
    const app = fakeApp(metrics);
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });

    monitor.sample();
    monitor.sample();
    expect(monitor.snapshot().at(-1).note).toBeUndefined();
    monitor.sample();
    expect(monitor.snapshot().at(-1).note).toBe("cpu-high");
  });

  it("skips sampling when telemetry is off", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp([
      { pid: 1, type: "Browser", cpu: { percentCPUUsage: 9 }, memory: { workingSetSize: 1024 } },
    ]);
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => false, log: silent });
    monitor.sample();
    expect(monitor.snapshot()).toHaveLength(0);
    await monitor.flush();
    expect(readdirSync(dir)).toHaveLength(0);
  });

  it("records renderer crashes and rate-limits reload", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });
    monitor.start();

    const reload = vi.fn();
    const contents = { reload, getOSProcessId: () => 42 };
    app.emit("render-process-gone", {}, contents, { reason: "crashed", exitCode: 1 });
    app.emit("render-process-gone", {}, contents, { reason: "crashed", exitCode: 1 });
    await monitor.stop();

    expect(reload).toHaveBeenCalledTimes(1);
    const crashLog = readFileSync(path.join(dir, "crashes.jsonl"), "utf8");
    const rows = crashLog.trim().split("\n").map((line) => JSON.parse(line));
    expect(rows.filter((row) => row.kind === "render-process-gone")).toHaveLength(2);
    expect(rows.some((row) => row.kind === "renderer-reload")).toBe(true);
  });

  it("does not reload on a clean exit", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });
    monitor.start();
    const reload = vi.fn();
    app.emit("render-process-gone", {}, { reload }, { reason: "clean-exit", exitCode: 0 });
    await monitor.stop();
    expect(reload).not.toHaveBeenCalled();
  });

  it("adds the agent server from the child probe to procs and totals", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp([
      { pid: 1, type: "Browser", cpu: { percentCPUUsage: 1 }, memory: { workingSetSize: 2048 } },
    ]);
    const probe = vi.fn(async () => ({ rssMB: 150, heapUsedMB: 40, heapTotalMB: 60, externalMB: 5, cpu: 2.5 }));
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => true,
      log: silent,
      child: { pid: () => 4242, probe },
    });

    // 还没探针过：只有 Electron 自己的进程
    monitor.sample();
    expect(monitor.snapshot()[0].procs).toHaveLength(1);

    await monitor.pollChild();
    monitor.sample();
    const row = monitor.snapshot()[1];
    expect(row.procs.at(-1)).toMatchObject({ pid: 4242, type: "agent-server", rssMB: 150, cpu: 2.5 });
    // 2MB（Electron）+ 150MB（agent server）
    expect(row.rssMB).toBe(152);
    expect(row.cpu).toBeCloseTo(3.5);

    await monitor.flush();
    const file = readdirSync(dir).find((name) => name.endsWith(".jsonl")) ?? "";
    const lines = readFileSync(path.join(dir, file), "utf8").trim().split("\n");
    expect(JSON.parse(lines.at(-1) ?? "{}").procs.at(-1)).toMatchObject({ type: "agent-server" });
  });

  it("drops the stale agent server snapshot once the pid changes", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    let pid = 4242;
    let resolveProbe: (value: unknown) => void = () => undefined;
    const probe = vi.fn(
      () =>
        new Promise((resolve) => {
          resolveProbe = resolve;
        }),
    );
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => true,
      log: silent,
      child: { pid: () => pid, probe },
    });

    // 探针还没回，服务就重启了：回来的快照属于旧进程，不能记到新进程头上
    const polling = monitor.pollChild();
    // probe() 在微任务里才被调用：先让出一拍，拿到真正的 resolver 再回数据
    await Promise.resolve();
    expect(probe).toHaveBeenCalledTimes(1);
    pid = 4243;
    resolveProbe({ rssMB: 150, heapUsedMB: 40, heapTotalMB: 60, externalMB: 5, cpu: 2.5 });
    await polling;
    monitor.sample();
    expect(monitor.snapshot()[0].procs).toHaveLength(0);
  });

  it("ignores a malformed agent server snapshot instead of logging NaN", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => true,
      log: silent,
      child: { pid: () => 4242, probe: async () => ({ rssMB: "big", cpu: "x" }) },
    });
    await monitor.pollChild();
    monitor.sample();
    expect(monitor.snapshot()[0].procs).toHaveLength(0);
  });

  it("writes lifecycle notes as their own kind-tagged line", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const monitor = createPerfMonitor({ app, dir, isEnabled: () => true, log: silent });
    monitor.sample();
    monitor.note("server-ready", { ms: 812, pid: 4242 });
    await monitor.flush();
    const file = readdirSync(dir).find((name) => name.endsWith(".jsonl")) ?? "";
    const lines = readFileSync(path.join(dir, file), "utf8").trim().split("\n").map((line) => JSON.parse(line));
    expect(lines).toHaveLength(2);
    expect(lines[1]).toMatchObject({ kind: "server-ready", ms: 812, pid: 4242 });
    expect(lines[0].kind).toBeUndefined();
  });

  it("does not probe the agent server when telemetry is off", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const probe = vi.fn(async () => ({ rssMB: 150 }));
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => false,
      log: silent,
      child: { pid: () => 4242, probe },
    });
    await monitor.pollChild();
    expect(probe).not.toHaveBeenCalled();
  });

  it("samples several background processes with their own type labels", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const agentProbe = vi.fn(async () => ({ rssMB: 85, cpu: 1 }));
    const sidecarProbe = vi.fn(async () => ({ rssMB: 9, cpu: 0.5 }));
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => true,
      log: silent,
      child: [
        { pid: () => 111, probe: agentProbe },
        { type: "rust-sidecar", pid: () => 222, probe: sidecarProbe },
      ],
    });

    await monitor.pollChild();
    monitor.sample();
    const row = monitor.snapshot()[0];
    expect(row.procs).toHaveLength(2);
    expect(row.procs[0]).toMatchObject({ pid: 111, type: "agent-server", rssMB: 85 });
    expect(row.procs[1]).toMatchObject({ pid: 222, type: "rust-sidecar", rssMB: 9 });
    expect(row.rssMB).toBe(94);
    expect(row.cpu).toBeCloseTo(1.5);
  });

  it("keeps the other background probe when one of them fails", async () => {
    dir = mkdtempSync(path.join(tmpdir(), "meow-perf-"));
    const app = fakeApp();
    const monitor = createPerfMonitor({
      app,
      dir,
      isEnabled: () => true,
      log: silent,
      child: [
        { pid: () => 111, probe: async () => ({ rssMB: 85, cpu: 1 }) },
        { type: "rust-sidecar", pid: () => 222, probe: async () => null },
      ],
    });

    await monitor.pollChild();
    monitor.sample();
    const row = monitor.snapshot()[0];
    expect(row.procs).toHaveLength(1);
    expect(row.procs[0]).toMatchObject({ type: "agent-server", rssMB: 85 });
    expect(row.rssMB).toBe(85);
  });
});
