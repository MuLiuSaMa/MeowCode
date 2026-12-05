import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, expect, it } from "vitest";
import {
  defaultShellLabel,
  isPosixShellPath,
  posixShellArgv,
  resolvePosixShellSync,
} from "./posix-shell.js";
import { runShellCommand } from "./shell.js";

describe("posix-shell resolution", () => {
  it("recognizes POSIX-compatible shell basenames and rejects non-POSIX shells", () => {
    for (const ok of ["/bin/zsh", "/bin/bash", "/bin/sh", "/usr/bin/dash", "/opt/homebrew/bin/zsh"]) {
      expect(isPosixShellPath(ok)).toBe(true);
    }
    for (const bad of ["/opt/homebrew/bin/fish", "/usr/local/bin/nu", "/bin/csh", "/bin/tcsh"]) {
      expect(isPosixShellPath(bad)).toBe(false);
    }
  });

  it("prefers MEOWCODE_SHELL override over $SHELL and fallbacks", () => {
    const resolved = resolvePosixShellSync(
      { MEOWCODE_SHELL: "/custom/bin/zsh", SHELL: "/bin/bash" },
      () => false,
    );
    expect(resolved).toBe("/custom/bin/zsh");
  });

  it("uses $SHELL when it is absolute, POSIX-compatible, and executable", () => {
    const resolved = resolvePosixShellSync(
      { SHELL: "/opt/homebrew/bin/bash" },
      (candidate) => candidate === "/opt/homebrew/bin/bash",
    );
    expect(resolved).toBe("/opt/homebrew/bin/bash");
  });

  it("falls back past non-POSIX $SHELL (e.g. fish) to /bin/zsh -> /bin/bash -> /bin/sh", () => {
    expect(
      resolvePosixShellSync(
        { SHELL: "/opt/homebrew/bin/fish" },
        (candidate) => candidate === "/bin/zsh" || candidate === "/bin/sh",
      ),
    ).toBe("/bin/zsh");

    expect(
      resolvePosixShellSync(
        { SHELL: "/opt/homebrew/bin/fish" },
        (candidate) => candidate === "/bin/bash" || candidate === "/bin/sh",
      ),
    ).toBe("/bin/bash");

    expect(resolvePosixShellSync({ SHELL: "relative/zsh" }, () => false)).toBe("/bin/sh");
  });

  it("formats non-interactive -c argv", () => {
    expect(posixShellArgv("echo hi && pwd")).toEqual(["-c", "echo hi && pwd"]);
  });

  it("returns platform-appropriate shell labels", () => {
    expect(defaultShellLabel("win32")).toBe("PowerShell");
    expect(
      defaultShellLabel("darwin", { SHELL: "/bin/zsh" }, (candidate) => candidate === "/bin/zsh"),
    ).toBe("zsh");
    expect(
      defaultShellLabel("linux", { SHELL: "/bin/bash" }, (candidate) => candidate === "/bin/bash"),
    ).toBe(process.platform === "linux" ? "bash" : "sh");
  });
});

describe.skipIf(process.platform === "win32")("runShellCommand on POSIX", () => {
  it("runs commands via POSIX shell with exit codes, UTF-8, NO_COLOR, and EOF stdin", async () => {
    const workspace = await mkdtemp(path.join(tmpdir(), "meowcode-posix-shell-"));
    try {
      const ok = await runShellCommand({
        workspace,
        command: "printf '中文|%s|%s' \"$NO_COLOR\" \"$TERM\"",
      });
      expect(ok.code).toBe(0);
      expect(ok.stdoutText).toBe("中文|1|dumb");

      const fail = await runShellCommand({ workspace, command: "exit 7" });
      expect(fail.code).toBe(7);

      const eof = await runShellCommand({ workspace, command: "read -r line || echo EOF" });
      expect(eof.timedOut).toBe(false);
      expect(eof.stdoutText).toContain("EOF");
    } finally {
      await rm(workspace, { recursive: true, force: true });
    }
  });
});
