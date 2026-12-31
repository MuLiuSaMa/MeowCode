import { mkdir, mkdtemp, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, it } from "vitest";

const { resolveChatFile } = createRequire(import.meta.url)("./chat-file.cjs");

it("仅定位工作区内的现有文件，目录链接不能越界", async () => {
  const base = await mkdtemp(join(tmpdir(), "meow-chat-file-"));
  try {
    const root = join(base, "demo");
    const outside = join(base, "demo-other");
    await mkdir(root);
    await mkdir(outside);
    const file = join(root, "月报 2026.xlsx");
    await writeFile(file, "");
    await writeFile(join(outside, "report.xlsx"), "");
    await symlink(outside, join(root, "link"), process.platform === "win32" ? "junction" : "dir");
    expect(await resolveChatFile(root, file)).toBe(await realpath(file));
    expect(await resolveChatFile(root, join(root, "missing.md"))).toBeNull();
    expect(await resolveChatFile(root, join(outside, "report.xlsx"))).toBeNull();
    expect(await resolveChatFile(root, join(root, "link", "report.xlsx"))).toBeNull();
    expect(await resolveChatFile(root, root)).toBeNull();
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});
