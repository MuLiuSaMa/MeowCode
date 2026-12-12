import { EventEmitter } from "node:events";
import { mkdtemp, mkdir, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import { describe, expect, it } from "vitest";

const require = createRequire(import.meta.url);
const { detectProject, dotnetReady, dotnetSdks } = require("./detect.cjs") as {
  detectProject: (dir: string) => {
    exists: boolean;
    isGodot4: boolean;
    isDotnet: boolean;
    hasCsproj: boolean;
    hasSln: boolean;
    version: string;
    errors: string[];
  };
  dotnetSdks: (options?: {
    spawnSync?: (command: string, args: string[], options?: unknown) => {
      status: number;
      stdout?: string;
    };
  }) => number[];
  dotnetReady: (sdks: number[]) => boolean;
};
const { serverIdFor, buildServerConfig } = require("./config.cjs") as {
  serverIdFor: (dir: string) => string;
  buildServerConfig: (port: number) => {
    type: string;
    url: string;
    headers: Record<string, string>;
    trust: boolean;
  };
};
const {
  ensureProjectJson,
  removeProjectPortOverride,
} = require("./project-json.cjs") as {
  ensureProjectJson: (
    dir: string,
    port: number,
    options?: { backup?: boolean },
  ) => { file: string; backup: string };
  removeProjectPortOverride: (dir: string) => { removed: boolean };
};
const { buildProject, installGodotMcp, uninstallGodotMcp } = require("./install.cjs") as {
  buildProject: (
    dir: string,
    options: {
      spawn?: (command: string, args: string[], options?: unknown) => EventEmitter;
      onLog?: (text: string) => void;
      timeoutMs?: number;
    },
  ) => Promise<{ ok: boolean; skipped?: boolean; code: number; output: string }>;
  installGodotMcp: (
    dir: string,
    options: Record<string, unknown>,
  ) => Promise<{
    serverId: string;
    port: number;
    token: string;
    mcpFile: string;
    projectPath: string;
  }>;
  uninstallGodotMcp: (
    dir: string,
    serverId: string,
    options: Record<string, unknown>,
  ) => { removedEntry: boolean; removedAddon: unknown };
};

async function tempDir(name: string): Promise<string> {
  return mkdtemp(path.join(tmpdir(), `meow-godot-${name}-`));
}

async function godotProject(
  name: string,
  options: { configVersion?: number; features?: string[]; csproj?: boolean } = {},
): Promise<string> {
  const dir = await tempDir(name);
  const configVersion = options.configVersion ?? 5;
  const features = options.features ?? (configVersion >= 5 ? ['"4.3"', '"C#"'] : []);
  await writeFile(
    path.join(dir, "project.godot"),
    [`config_version=${configVersion}`, `config/features=PackedStringArray(${features.join(", ")})`].join("\n"),
  );
  if (options.csproj !== false) {
    await writeFile(path.join(dir, "Game.csproj"), "<Project />", "utf8");
  }
  return dir;
}

function fakeSpawnSync(command: string) {
  if (command === "dotnet") {
    return { status: 0, stdout: "10.0.405 [C:\\Program Files\\dotnet\\sdk]\n" };
  }
  return { status: 1, stdout: "" };
}

async function fakeEditor(dir: string): Promise<string> {
  const editor = path.join(dir, "Godot_v4.3-stable_mono_win64.exe");
  await writeFile(editor, "", "utf8");
  return editor;
}

function fakeBuildChild(code: number, output: string) {
  const child = Object.assign(new EventEmitter(), {
    stdout: new PassThrough(),
    stderr: new PassThrough(),
    kill: () => undefined,
  });
  process.nextTick(() => {
    child.stdout.write(output);
    child.stdout.end();
    child.emit("close", code);
  });
  return child;
}

describe("Godot 工程检测", () => {
  it("识别 Godot 4 .NET 工程与 C# solution", async () => {
    const dir = await godotProject("detect");
    await writeFile(path.join(dir, "Game.sln"), "", "utf8");
    const project = detectProject(dir);
    expect(project.exists).toBe(true);
    expect(project.isGodot4).toBe(true);
    expect(project.isDotnet).toBe(true);
    expect(project.hasCsproj).toBe(true);
    expect(project.hasSln).toBe(true);
    expect(project.version).toBe("4.3");
    expect(project.errors).toEqual([]);
  });

  it("拒绝 Godot 3 与非 .NET 工程", async () => {
    const old = await godotProject("godot3", { configVersion: 4, features: ['"3.5"'], csproj: false });
    expect(detectProject(old).isGodot4).toBe(false);
    expect(detectProject(old).isDotnet).toBe(false);
    const plain = await godotProject("plain", { features: ['"4.3"'], csproj: false });
    expect(detectProject(plain).isDotnet).toBe(false);
    expect(detectProject(plain).errors.some((error) => error.includes("C#"))).toBe(true);
  });

  it("解析 dotnet SDK 主版本", () => {
    expect(dotnetSdks({ spawnSync: fakeSpawnSync })).toEqual([10]);
    expect(dotnetReady([10])).toBe(true);
    expect(dotnetReady([6])).toBe(false);
    expect(dotnetSdks({ spawnSync: () => ({ status: 1 }) })).toEqual([]);
  });
});

describe("工程配置与 MCP 条目", () => {
  it("portOverride 合并保留原字段并支持回退", async () => {
    const dir = await tempDir("port");
    await mkdir(path.join(dir, ".ai-game-dev"), { recursive: true });
    await writeFile(
      path.join(dir, ".ai-game-dev", "project.json"),
      JSON.stringify({ pin: "abc", serverTarget: "localhost" }),
      "utf8",
    );
    ensureProjectJson(dir, 39217);
    const merged = JSON.parse(
      await readFile(path.join(dir, ".ai-game-dev", "project.json"), "utf8"),
    );
    expect(merged).toMatchObject({ pin: "abc", serverTarget: "localhost", portOverride: 39217 });
    expect(removeProjectPortOverride(dir).removed).toBe(true);
    const restored = JSON.parse(
      await readFile(path.join(dir, ".ai-game-dev", "project.json"), "utf8"),
    );
    expect(restored.portOverride).toBeUndefined();
    expect(restored.pin).toBe("abc");
  });

  it("server id 稳定且每个工程不同", async () => {
    const a = await godotProject("id-a");
    const b = await godotProject("id-b");
    expect(serverIdFor(a)).toBe(serverIdFor(a));
    expect(serverIdFor(a)).not.toBe(serverIdFor(b));
    expect(serverIdFor(a)).toMatch(/^godot-.+-[0-9a-f]{6}$/);
  });

  it("MCP 配置固定 HTTP + 占位 token + trust:false", () => {
    const server = buildServerConfig(43210);
    expect(server).toMatchObject({
      type: "http",
      url: "http://127.0.0.1:43210/mcp",
      trust: false,
    });
    expect(server.headers.Authorization).toContain("${MEOWCODE_GODOT_MCP_TOKEN}");
  });
});

describe("一键安装状态机", () => {
  it("前置齐全时写 addon 配置、端口、token 与 mcp.json", async () => {
    const project = await godotProject("install");
    const toolsDir = await tempDir("tools");
    const editor = await fakeEditor(toolsDir);
    const home = await tempDir("home");
    const calls: string[][] = [];
    const result = await installGodotMcp(project, {
      env: { MEOWCODE_GODOT: editor },
      spawnSync: fakeSpawnSync,
      homeDir: home,
      cliEntry: "fake-entry",
      port: 43123,
      runCli: async (entry: string, args: string[]) => {
        calls.push([entry, ...args]);
        return { ok: true, code: 0, output: "installed" };
      },
    });
    expect(calls[0]).toEqual(["fake-entry", "install-plugin", project]);
    expect(result.port).toBe(43123);
    expect(result.token.length).toBeGreaterThan(20);
    const mcp = JSON.parse(await readFile(path.join(home, ".meowcode", "mcp.json"), "utf8"));
    expect(mcp.mcpServers[result.serverId]).toMatchObject({
      type: "http",
      url: "http://127.0.0.1:43123/mcp",
      trust: false,
    });
    const projectJson = JSON.parse(
      await readFile(path.join(project, ".ai-game-dev", "project.json"), "utf8"),
    );
    expect(projectJson.portOverride).toBe(43123);
  });

  it("缺 .NET SDK 或编辑器时拒绝安装", async () => {
    const project = await godotProject("missing");
    await expect(
      installGodotMcp(project, {
        env: {},
        spawnSync: () => ({ status: 1, stdout: "" }),
        cliEntry: "fake-entry",
        runCli: async () => ({ ok: true, code: 0, output: "" }),
      }),
    ).rejects.toMatchObject({ code: "prerequisites" });
  });

  it("启动前先 dotnet build，失败即中止，无 csproj/sln 时跳过", async () => {
    const project = await godotProject("build");
    const calls: string[][] = [];
    const ok = await buildProject(project, {
      spawn: (command, args) => {
        calls.push([command, ...args]);
        return fakeBuildChild(0, "Build succeeded");
      },
    });
    expect(ok.ok).toBe(true);
    expect(ok.skipped).not.toBe(true);
    expect(calls[0]).toEqual([
      "dotnet",
      "build",
      path.join(project, "Game.csproj"),
      "--configuration",
      "Debug",
    ]);

    const failed = await buildProject(project, {
      spawn: () => fakeBuildChild(1, "error MSB1009"),
    });
    expect(failed.ok).toBe(false);
    expect(failed.code).toBe(1);
    expect(failed.output).toContain("MSB1009");

    const plain = await godotProject("build-plain", { csproj: false });
    const skipped = await buildProject(plain, {
      spawn: () => {
        throw new Error("must not spawn without csproj/sln");
      },
    });
    expect(skipped).toMatchObject({ ok: true, skipped: true });
  });

  it("卸载默认只删 MCP 条目与 portOverride", async () => {
    const project = await godotProject("uninstall");
    const home = await tempDir("home-uninstall");
    const result = await installGodotMcp(project, {
      env: { MEOWCODE_GODOT: await fakeEditor(await tempDir("tools-uninstall")) },
      spawnSync: fakeSpawnSync,
      homeDir: home,
      cliEntry: "fake-entry",
      port: 43124,
      runCli: async () => ({ ok: true, code: 0, output: "" }),
    });
    const removed = uninstallGodotMcp(project, result.serverId, { homeDir: home });
    expect(removed.removedEntry).toBe(true);
    const mcp = JSON.parse(await readFile(path.join(home, ".meowcode", "mcp.json"), "utf8"));
    expect(mcp.mcpServers[result.serverId]).toBeUndefined();
  });
});
