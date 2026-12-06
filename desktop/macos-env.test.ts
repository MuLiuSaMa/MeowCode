import { createRequire } from "node:module";
import { describe, expect, it, vi } from "vitest";

const require = createRequire(import.meta.url);
const {
  PATH_MARKER,
  buildMacApplicationMenuTemplate,
  buildSshTerminalCommand,
  extractMarkedPath,
  mergePathEntries,
  resolveLoginShellPath,
  resolveSshBinary,
  syncMacLoginShellPath,
} = require("./macos-env.cjs") as {
  PATH_MARKER: string;
  buildMacApplicationMenuTemplate: (options?: { productName?: string }) => Array<{
    label: string;
    submenu: Array<{ role?: string; type?: string }>;
  }>;
  buildSshTerminalCommand: (
    binary: string,
    fields: { port: number; key: string; target: string },
    platform?: NodeJS.Platform,
  ) => string;
  extractMarkedPath: (stdout: string) => string;
  mergePathEntries: (basePath: string, extraEntries: string[], delimiter?: string) => string;
  resolveLoginShellPath: (options?: {
    env?: NodeJS.ProcessEnv;
    platform?: NodeJS.Platform;
    execFileImpl?: (...args: unknown[]) => void;
    isExecutable?: (filePath: string) => boolean;
    timeoutMs?: number;
  }) => Promise<string>;
  resolveSshBinary: (options?: {
    env?: NodeJS.ProcessEnv;
    platform?: NodeJS.Platform;
    existsSync?: (filePath: string) => boolean;
    isExecutable?: (filePath: string) => boolean;
  }) => string;
  syncMacLoginShellPath: (options?: {
    env?: NodeJS.ProcessEnv;
    platform?: NodeJS.Platform;
    execFileImpl?: (...args: unknown[]) => void;
    isExecutable?: (filePath: string) => boolean;
  }) => Promise<string>;
};

describe("macOS login shell PATH resolution", () => {
  it("extracts PATH between markers even when login rc prints banner text", () => {
    const raw = `Welcome to zsh\n${PATH_MARKER}/opt/homebrew/bin:/Users/dev/.nvm/bin:/usr/bin${PATH_MARKER}\nbye\n`;
    expect(extractMarkedPath(raw)).toBe("/opt/homebrew/bin:/Users/dev/.nvm/bin:/usr/bin");
    expect(extractMarkedPath("no markers here")).toBe("");
  });

  it("deduplicates merged PATH entries and skips malformed control-char entries", () => {
    expect(
      mergePathEntries("/opt/homebrew/bin:/usr/bin", ["/usr/bin", "/usr/local/bin", "bad\npath", ""], ":"),
    ).toBe("/opt/homebrew/bin:/usr/bin:/usr/local/bin");
  });

  it("syncs login shell PATH on darwin and leaves non-darwin untouched", async () => {
    const winEnv: NodeJS.ProcessEnv = { PATH: "C:\\Windows\\System32" };
    await syncMacLoginShellPath({ env: winEnv, platform: "win32" });
    expect(winEnv.PATH).toBe("C:\\Windows\\System32");

    const macEnv: NodeJS.ProcessEnv = { SHELL: "/bin/zsh", PATH: "/usr/bin:/bin" };
    const execFileImpl = vi.fn((_shell, _args, _opts, cb) => {
      cb(null, `motd\n${PATH_MARKER}/Users/dev/.local/bin:/opt/homebrew/bin:/usr/bin${PATH_MARKER}`);
    });
    await syncMacLoginShellPath({
      env: macEnv,
      platform: "darwin",
      execFileImpl,
      isExecutable: (candidate) => candidate === "/bin/zsh",
    });
    expect(execFileImpl).toHaveBeenCalledTimes(1);
    expect(macEnv.PATH?.split(":")).toEqual(
      expect.arrayContaining(["/Users/dev/.local/bin", "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"]),
    );
  });

  it("falls back to existing PATH + standard Homebrew/system paths if shell probe fails", async () => {
    const result = await resolveLoginShellPath({
      env: { SHELL: "/opt/homebrew/bin/fish", PATH: "/usr/bin" },
      platform: "darwin",
      execFileImpl: (_shell, _args, _opts, cb) => {
        cb(new Error("timed out"), "");
      },
      isExecutable: (candidate) => candidate === "/bin/zsh",
    });
    const parts = result.split(":");
    expect(parts).toContain("/usr/bin");
    expect(parts).toContain("/opt/homebrew/bin");
    expect(parts).toContain("/usr/local/bin");
  });
});

describe("macOS application menu", () => {
  it("provides App, Edit (clipboard/selectAll), and Window menus without DevTools", () => {
    const template = buildMacApplicationMenuTemplate({ productName: "MeowCode" });
    expect(template.map((item) => item.label)).toEqual(["MeowCode", "Edit", "Window"]);
    const allRoles = template.flatMap((menu) => menu.submenu.map((item) => item.role).filter(Boolean));
    expect(allRoles).toEqual(
      expect.arrayContaining(["about", "quit", "undo", "redo", "cut", "copy", "paste", "selectAll", "minimize", "close"]),
    );
    expect(allRoles).not.toContain("toggleDevTools");
    expect(allRoles).not.toContain("forceReload");
  });
});

describe("cross-platform SSH resolution and command building", () => {
  it("locates ssh on Windows and POSIX without cross-contamination", () => {
    expect(
      resolveSshBinary({
        platform: "win32",
        env: { SystemRoot: "C:\\Windows", PATH: "C:\\Tools" },
        existsSync: (candidate) => candidate === "C:\\Windows\\System32\\OpenSSH\\ssh.exe",
      }),
    ).toBe("C:\\Windows\\System32\\OpenSSH\\ssh.exe");

    expect(
      resolveSshBinary({
        platform: "darwin",
        env: { PATH: "/opt/homebrew/bin:/usr/bin" },
        isExecutable: (candidate) => candidate === "/usr/bin/ssh",
      }),
    ).toBe("/usr/bin/ssh");
  });

  it("formats PowerShell SSH commands on Windows and POSIX commands on macOS/Linux", () => {
    expect(
      buildSshTerminalCommand(
        "C:\\Windows\\System32\\OpenSSH\\ssh.exe",
        { port: 2222, key: "C:\\Users\\a\\.ssh\\id_ed25519", target: "dev@example.com" },
        "win32",
      ),
    ).toBe("& 'C:\\Windows\\System32\\OpenSSH\\ssh.exe' -p 2222 -i 'C:\\Users\\a\\.ssh\\id_ed25519' dev@example.com");

    expect(
      buildSshTerminalCommand(
        "/usr/bin/ssh",
        { port: 22, key: "/Users/dev/.ssh/id_ed25519", target: "dev@example.com" },
        "darwin",
      ),
    ).toBe("/usr/bin/ssh -p 22 -i '/Users/dev/.ssh/id_ed25519' dev@example.com");

    expect(
      buildSshTerminalCommand(
        "/opt/my tools/ssh",
        { port: 22, key: "/Users/o'neil/.ssh/id", target: "host;evil" },
        "darwin",
      ),
    ).toBe("'/opt/my tools/ssh' -p 22 -i '/Users/o'\\''neil/.ssh/id' 'host;evil'");
  });
});
