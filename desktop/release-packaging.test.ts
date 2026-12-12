import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { describe, expect, it, vi } from "vitest";

const desktop = path.dirname(fileURLToPath(import.meta.url));
const root = path.dirname(desktop);
const source = readFileSync(path.join(desktop, "brand-packaged.cjs"), "utf8");
const requireFromTest = createRequire(import.meta.url);

/** 直接读 PNG 的 IHDR（16..23 字节）：够验证商店资源图的尺寸契约。 */
function pngSize(file: string): { width: number; height: number } {
  const buffer = readFileSync(file);
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

function loadHooks(
  platformOrEnv: NodeJS.Platform | Record<string, string> = "win32",
  extraFs: Record<string, unknown> = {},
) {
  const platform = typeof platformOrEnv === "string" ? platformOrEnv : "win32";
  const env = typeof platformOrEnv === "string" ? {} : platformOrEnv;
  const execFileSync = vi.fn();
  const rmSync = vi.fn();
  const chmodSync = vi.fn();
  const mkdirSync = vi.fn();
  const copyFileSync = vi.fn();
  const warn = vi.fn();
  const exports: Record<string, (...args: unknown[]) => Promise<void>> = {};
  vm.runInNewContext(source, {
    exports,
    __dirname: desktop,
    process: { platform, execPath: platform === "win32" ? "node.exe" : "node", env },
    Buffer,
    console: { warn },
    require(id: string) {
      if (id === "node:path") return path;
      if (id === "node:child_process") return { execFileSync };
      if (id === "node:fs") return {
        rmSync,
        chmodSync,
        mkdirSync,
        copyFileSync,
        existsSync: () => true,
        readdirSync: () => [],
        readFileSync: () => Buffer.alloc(0),
        writeFileSync: vi.fn(),
        ...extraFs,
      };
      if (id === "resedit") return {
        NtExecutable: { from: () => ({ generate: () => new ArrayBuffer(0) }) },
        NtExecutableResource: { from: () => ({ entries: [], outputResource: vi.fn() }) },
        Resource: { VersionInfo: { fromEntries: () => [] } },
      };
      throw new Error(`Unexpected module ${id}`);
    },
  });
  return { ...exports, execFileSync, rmSync, chmodSync, mkdirSync, copyFileSync, warn };
}

describe("release packaging", () => {
  it("deploys locked production dependencies instead of copying only compiled files", async () => {
    const hooks = loadHooks();
    await hooks.beforePack();
    expect(hooks.rmSync).toHaveBeenCalledWith(path.join(root, ".tmp", "agent-release"), { recursive: true, force: true });
    expect(hooks.execFileSync).toHaveBeenCalledWith("cmd.exe", [
      "/d", "/s", "/c",
      "pnpm --filter meowcode --fail-if-no-match deploy --prod --config.inject-workspace-packages=true --config.node-linker=hoisted .tmp/agent-release",
    ], { cwd: root, stdio: "inherit" });
  });

  it("fails packaging if deployment fails", async () => {
    const hooks = loadHooks();
    hooks.execFileSync.mockImplementation(() => { throw new Error("deploy failed"); });
    await expect(hooks.beforePack()).rejects.toThrow("deploy failed");
  });

  it("builds the Rust sidecar and stages the exe for extraResources", async () => {
    const hooks = loadHooks();
    await hooks.beforePack();
    expect(hooks.execFileSync).toHaveBeenCalledWith(
      "cargo",
      ["build", "--release", "--manifest-path", "meowcode-rs/Cargo.toml"],
      { cwd: root, stdio: "inherit" },
    );
    // 暂存目录故意在 .tmp/agent-release 之外：那条 extraResources 不做文件过滤，
    // 放进去会让 exe 在 agent-server/rust 与 agent-server-rust 各出现一份
    expect(hooks.copyFileSync).toHaveBeenCalledWith(
      path.join(root, "meowcode-rs", "target", "release", "meow-agent-server.exe"),
      path.join(root, ".tmp", "agent-rust", "meow-agent-server.exe"),
    );
  });

  it("fails packaging when the Rust toolchain is missing", async () => {
    const hooks = loadHooks();
    hooks.execFileSync.mockImplementation((command: string) => {
      if (command === "cargo") throw new Error("cargo not found");
    });
    await expect(hooks.beforePack()).rejects.toThrow("Rust 旁路编译失败");
  });

  it("skips the Rust sidecar only when explicitly asked", async () => {
    const hooks = loadHooks({ MEOWCODE_SKIP_RUST: "1" });
    await hooks.beforePack();
    expect(hooks.execFileSync).not.toHaveBeenCalledWith("cargo", expect.anything(), expect.anything());
    expect(hooks.warn).toHaveBeenCalled();
  });

  it("runs the isolated smoke check on the actual packaged directory", async () => {
    const hooks = loadHooks();
    const appOutDir = path.join(desktop, "release", "win-unpacked");
    await hooks.afterPack({ appOutDir, packager: { appInfo: { productName: "MeowCode", version: "1.0.0" } } });
    expect(hooks.execFileSync).toHaveBeenCalledWith("node.exe", [path.join(root, "scripts", "release-smoke.mjs"), appOutDir], { stdio: "inherit" });
  });

  it("aligns shipped runtime files and the main-process entrypoint", () => {
    const pkg = JSON.parse(readFileSync(path.join(desktop, "package.json"), "utf8"));
    const agent = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));
    const main = readFileSync(path.join(desktop, "main.cjs"), "utf8");
    expect(agent.files).toEqual(["dist"]);
    expect(pkg.build.beforePack).toBe("./brand-packaged.cjs");
    expect(pkg.build.afterPack).toBe("./brand-packaged.cjs");
    expect(pkg.build.files).toContain("*.cjs");
    // Electron 只为应用现有语言保留 locale，未覆盖的语言在 Chromium 内建界面上回退 en-US
    expect(pkg.build.electronLanguages).toEqual([
      "zh-CN",
      "zh-TW",
      "en-US",
      "ja",
      "ko",
      "ru",
      "de",
      "fr",
      "es",
      "es-419",
      "pt-BR",
      "pt-PT",
      "hi",
    ]);
    // 根依赖只保留运行时真正被加载的：插件宿主（MCP SDK + jiti）与主进程的 godot-cli
    expect(Object.keys(agent.dependencies).sort()).toEqual([
      "@modelcontextprotocol/sdk",
      "godot-cli",
      "jiti",
    ]);
    // 渲染层依赖由 Vite 打进 renderer/，不能再留在 dependencies：electron-builder 会
    // 自动把 production deps 复制进 asar，等于双份（实测多出 289.8MB）。只有主进程
    // 真正 require 的包才该留在这里。
    expect(Object.keys(pkg.dependencies).sort()).toEqual(["cron-parser", "node-pty"]);
    const agentResource = pkg.build.extraResources.find(
      (entry: { to?: string }) => entry.to === "agent-server",
    );
    expect(agentResource?.from).toBe("../.tmp/agent-release");
    // 部署的 node_modules 只带运行时文件：类型声明/源码映射/测试夹具不进安装包，
    // 否则 5 千多个碎文件会让 Inno 的「提取文件」一步拖很久
    expect(agentResource?.filter).toContain("!**/*.d.ts");
    expect(agentResource?.filter).toContain("!**/@mixmark-io/domino/test/**");
    const modulesResource = pkg.build.extraResources.find(
      (entry: { to?: string }) => entry.to === "agent-server/node_modules",
    );
    expect(modulesResource?.from).toBe("../.tmp/agent-release/node_modules");
    expect(modulesResource?.filter).toContain("!**/pdfjs-dist/build/**");
    // Node 只剩薄插件宿主（完整 Node 服务端已删）
    expect(main).toContain('path.join(process.resourcesPath, "agent-server", "dist", "plugin-host", "main.js")');
    // Node 服务端与 Rust 旁路共用同一个 cwd：相对路径两边必须解析到同一个目录
    expect(main).toContain("const serverCwd = devRepoRoot() ?? process.resourcesPath");
    expect(main).toContain("cwd: serverCwd");
    expect(main).not.toContain("cwd: devRepoRoot() ?? app.getAppPath()");
  });

  it("ships a Microsoft Store MSIX target without touching the NSIS release", () => {
    const pkg = JSON.parse(readFileSync(path.join(desktop, "package.json"), "utf8"));
    expect(pkg.scripts["package:msix"]).toBe(
      "pnpm build && node ../scripts/package-win.mjs --win --x64 --config electron-builder.msix.config.cjs",
    );
    // 常规发版仍是 NSIS，互不影响
    expect(pkg.build.win.target).toEqual([{ target: "nsis", arch: ["x64"] }]);

    const msix = requireFromTest(path.join(desktop, "electron-builder.msix.config.cjs"));
    expect(msix.win.target).toEqual([{ target: "appx", arch: ["x64"] }]);
    expect(msix.directories.buildResources).toBe("../resources");
    expect(msix.appx.artifactName).toBe("${productName}-${version}-${arch}.msix");
    // 商店身份：缺省值与 Partner Center 产品标识一致，仍可被环境变量覆盖
    expect(msix.appx.identityName).toBe(
      process.env.MEOWCODE_MSIX_IDENTITY_NAME || "MuLiuSaMa.MeowCode",
    );
    expect(msix.appx.publisher).toBe(
      process.env.MEOWCODE_MSIX_PUBLISHER || "CN=30F199CB-855A-42F4-96A9-F43088B508BF",
    );
    expect(msix.appx.publisherDisplayName).toBe(
      process.env.MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME || "MuLiu_SaMa",
    );

    // 资源图尺寸必须与 AppxManifest 的引用匹配（electron-builder 只按文件名映射）
    const assets: Record<string, [number, number]> = {
      "Square44x44Logo.png": [44, 44],
      "Square150x150Logo.png": [150, 150],
      "StoreLogo.png": [50, 50],
      "Wide310x150Logo.png": [310, 150],
    };
    for (const [name, [width, height]] of Object.entries(assets)) {
      expect(pngSize(path.join(root, "resources", "appx", name))).toEqual({ width, height });
    }

    // 本地侧载：测试签名脚本由根 package.json 暴露，只清自己创建的证书
    const agentPkg = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));
    expect(agentPkg.scripts["test:msix"]).toContain("scripts/msix-test-sign.ps1");
    const signScript = readFileSync(path.join(root, "scripts", "msix-test-sign.ps1"), "utf8");
    expect(signScript).toContain("-NoInstall");
    expect(signScript).toContain("signtool");
    expect(signScript).toContain("created-cert.txt");
  });

  it("ships a macOS DMG/ZIP target without touching the Windows release", async () => {
    const pkg = JSON.parse(readFileSync(path.join(desktop, "package.json"), "utf8"));
    const rootPkg = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));
    expect(pkg.scripts["package:mac"]).toBe(
      "pnpm build && electron-builder --mac --config electron-builder.mac.config.cjs",
    );
    expect(pkg.scripts["package:mac:arm64"]).toContain("--arm64");
    expect(pkg.scripts["package:mac:x64"]).toContain("--x64");
    expect(rootPkg.scripts["package:mac"]).toContain("package:mac");
    expect(rootPkg.scripts["make:mac-icons"]).toBe("node scripts/make-mac-icons.mjs");

    const macConfig = requireFromTest(path.join(desktop, "electron-builder.mac.config.cjs"));
    expect(macConfig.mac.icon).toBe("../resources/icon.icns");
    expect(macConfig.mac.artifactName).toBe("${productName}-${version}-${arch}.${ext}");
    expect(macConfig.dmg.artifactName).toBe("${productName}-${version}-${arch}.dmg");
    expect(macConfig.files).toContain("!**/node_modules/node-pty/prebuilds/win32-*/**");
    // macOS 产物不包含 Windows 专用资源与 koffi 沙箱依赖，且包含内置 ripgrep
    expect(
      macConfig.extraResources.some((entry: { to?: string }) => entry.to === "agent-server/ripgrep/rg"),
    ).toBe(true);
    expect(
      macConfig.extraResources.some((entry: { to?: string }) => entry.to === "agent-server/ripgrep/rg.exe"),
    ).toBe(false);
    expect(
      macConfig.extraResources.some((entry: { to?: string }) => entry.to === "icons/MeowCode.ico"),
    ).toBe(false);
    const agentRes = macConfig.extraResources.find(
      (entry: { to?: string }) => entry.to === "agent-server/node_modules",
    );
    expect(agentRes?.filter).toContain("!**/koffi/**");
    expect(agentRes?.filter).toContain("!**/@koromix/koffi-*/**");

    // 模拟 darwin + 不带 --arm64/--x64 参数加载配置，防止 defaultArch TDZ 导致静默丢失 rg
    const macConfigSource = readFileSync(path.join(desktop, "electron-builder.mac.config.cjs"), "utf8");
    const loadMacConfigInVm = (argv: string[], rgPath: string) => {
      const mod: { exports: Record<string, unknown> } = { exports: {} };
      vm.runInNewContext(macConfigSource, {
        module: mod,
        exports: mod.exports,
        process: { platform: "darwin", arch: "arm64", argv, env: {} },
        require(id: string) {
          if (id === "./package.json") return pkg;
          if (id === "@vscode/ripgrep") return { rgPath };
          throw new Error(`Unexpected module ${id}`);
        },
      });
      return mod.exports as { extraResources: Array<{ from?: string; to?: string }> };
    };
    const simulated = loadMacConfigInVm(
      ["node", "electron-builder", "--mac"],
      "/fake/@vscode/ripgrep-darwin-arm64/bin/rg",
    );
    expect(simulated.extraResources).toContainEqual({
      from: "/fake/@vscode/ripgrep-darwin-arm64/bin/rg",
      to: "agent-server/ripgrep/rg",
    });
    expect(() =>
      loadMacConfigInVm(
        ["node", "electron-builder", "--mac", "--x64"],
        "/fake/@vscode/ripgrep-darwin-arm64/bin/rg",
      ),
    ).toThrow(/Cannot cross-package macOS x64 on arm64/);

    // macOS 图标与权限清单文件存在且格式正确
    const icnsHeader = readFileSync(path.join(root, "resources", "icon.icns")).subarray(0, 4).toString("ascii");
    expect(icnsHeader).toBe("icns");
    expect(pngSize(path.join(root, "resources", "tray", "tray.png"))).toEqual({ width: 18, height: 18 });
    expect(pngSize(path.join(root, "resources", "tray", "tray@2x.png"))).toEqual({ width: 36, height: 36 });
    const entitlements = readFileSync(path.join(root, "resources", "mac", "entitlements.plist"), "utf8");
    expect(entitlements).toContain("com.apple.security.cs.disable-library-validation");

    // darwin afterPack 为 rg 与 node-pty spawn-helper 补执行权限并跑 .app 冒烟校验
    const hooks = loadHooks("darwin", { readdirSync: () => ["darwin-arm64", "darwin-x64"] });
    const appOutDir = path.join(desktop, "release", "mac-arm64");
    const appBundle = path.join(appOutDir, "MeowCode.app");
    await hooks.afterPack({ appOutDir, packager: { appInfo: { productName: "MeowCode", version: "1.7.0" } } });
    expect(hooks.chmodSync).toHaveBeenCalledWith(
      path.join(appBundle, "Contents", "Resources", "agent-server", "ripgrep", "rg"),
      0o755,
    );
    expect(hooks.chmodSync).toHaveBeenCalledWith(
      path.join(
        appBundle,
        "Contents",
        "Resources",
        "app.asar.unpacked",
        "node_modules",
        "node-pty",
        "prebuilds",
        "darwin-arm64",
        "spawn-helper",
      ),
      0o755,
    );
    expect(hooks.execFileSync).toHaveBeenCalledWith(
      "node",
      [path.join(root, "scripts", "release-smoke.mjs"), appBundle],
      { stdio: "inherit" },
    );
  });
});
