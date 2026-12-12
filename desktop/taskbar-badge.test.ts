import { createRequire } from "node:module";
import { describe, expect, it } from "vitest";
import { inflateSync } from "node:zlib";

type TaskbarBadgeModule = {
  badgeLabel: (count: unknown) => string;
  renderBadgePng: (count: number, size: number) => Buffer;
};

const require = createRequire(import.meta.url);
const { badgeLabel, renderBadgePng } =
  require("./taskbar-badge.cjs") as TaskbarBadgeModule;

function pngChunks(png: Buffer): Array<{ type: string; data: Buffer }> {
  const chunks: Array<{ type: string; data: Buffer }> = [];
  let offset = 8;
  while (offset + 12 <= png.length) {
    const length = png.readUInt32BE(offset);
    const type = png.toString("ascii", offset + 4, offset + 8);
    const data = png.subarray(offset + 8, offset + 8 + length);
    chunks.push({ type, data });
    offset += 12 + length;
    if (type === "IEND") break;
  }
  return chunks;
}

describe("taskbar badge", () => {
  it("caps the label at 99+ and hides zero", () => {
    expect(badgeLabel(0)).toBe("");
    expect(badgeLabel(-3)).toBe("");
    expect(badgeLabel(Number.NaN)).toBe("");
    expect(badgeLabel(1)).toBe("1");
    expect(badgeLabel(42)).toBe("42");
    expect(badgeLabel(99)).toBe("99");
    expect(badgeLabel(100)).toBe("99+");
    expect(badgeLabel(1234)).toBe("99+");
  });

  it("renders a valid RGBA PNG at the requested size", () => {
    const png = renderBadgePng(7, 32);
    expect(png.subarray(0, 8)).toEqual(
      Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    );
    const chunks = pngChunks(png);
    expect(chunks.map((chunk) => chunk.type)).toEqual(["IHDR", "IDAT", "IEND"]);
    const ihdr = chunks[0].data;
    expect(ihdr.readUInt32BE(0)).toBe(32);
    expect(ihdr.readUInt32BE(4)).toBe(32);
    expect(ihdr[8]).toBe(8);
    expect(ihdr[9]).toBe(6);

    const raw = inflateSync(Buffer.concat(chunks.filter((c) => c.type === "IDAT").map((c) => c.data)));
    expect(raw.length).toBe(32 * (32 * 4 + 1));
    expect(raw[0]).toBe(0);
    // 角标不是全透明：红色圆盘 + 白色数字都要出现
    let red = 0;
    let white = 0;
    for (let at = 1; at < raw.length; at += 4) {
      const r = raw[at];
      const g = raw[at + 1];
      const b = raw[at + 2];
      const a = raw[at + 3];
      if (!a) continue;
      if (r > g + 80 && r > b + 80) red += 1;
      if (r > 240 && g > 240 && b > 240) white += 1;
    }
    expect(red).toBeGreaterThan(0);
    expect(white).toBeGreaterThan(0);
  });

  it("returns no image for zero or invalid sizes", () => {
    expect(renderBadgePng(0, 16).length).toBe(0);
    expect(renderBadgePng(5, 0).length).toBe(0);
  });
});
