/**
 * Windows 任务栏角标（`win.setOverlayIcon`）的纯图片生成逻辑，不依赖 Electron，方便单测。
 * 画一个红色圆盘 + 白色数字；超过 99 显示 99+。主进程负责按计数换成 nativeImage。
 */

const zlib = require("node:zlib");

/** 3x5 点阵：任务栏角标在 100% DPI 下只有 16px，数字必须一眼可辨。 */
const GLYPHS = {
  "0": ["111", "101", "101", "101", "111"],
  "1": ["010", "110", "010", "010", "111"],
  "2": ["111", "001", "111", "100", "111"],
  "3": ["111", "001", "111", "001", "111"],
  "4": ["101", "101", "111", "001", "001"],
  "5": ["111", "100", "111", "001", "111"],
  "6": ["111", "100", "111", "101", "111"],
  "7": ["111", "001", "001", "001", "001"],
  "8": ["111", "101", "111", "101", "111"],
  "9": ["111", "101", "111", "001", "111"],
  "+": ["000", "010", "111", "010", "000"],
};

const BADGE_RED = [229, 72, 77]; // #E5484D，与界面 danger 同色

/** 角标文案：0 不显示角标；1–99 原样；再大用 99+。 */
function badgeLabel(count) {
  const value = Math.floor(Number(count));
  if (!Number.isFinite(value) || value <= 0) return "";
  return value > 99 ? "99+" : String(value);
}

function glyphRows(label) {
  return label.split("").map((char) => GLYPHS[char] ?? null);
}

/** 圆盘内该点是否落在某个字形笔画上（未命中返回 false）。 */
function sampleGlyph(rows, label, size, px, py) {
  const columns = label.length * 3 + (label.length - 1);
  const cell = Math.min(size * 0.12, (size * 0.72) / columns, (size * 0.54) / 5);
  const width = columns * cell;
  const height = 5 * cell;
  const left = (size - width) / 2;
  const top = (size - height) / 2;
  const gx = Math.floor((px - left) / cell);
  const gy = Math.floor((py - top) / cell);
  if (gx < 0 || gy < 0 || gx >= columns || gy >= 5) return false;
  // 字符之间留一列空白
  const charIndex = Math.floor(gx / 4);
  const column = gx % 4;
  if (column >= 3) return false;
  const glyph = rows[charIndex];
  if (!glyph) return false;
  return glyph[gy][column] === "1";
}

/**
 * 渲染一张 RGBA 角标图。每个像素做 4x4 子采样，圆盘与数字边缘才有抗锯齿；
 * 同一套参数同时给 16/32/48 三种尺寸，系统按 DPI 选最清晰的一张。
 */
function renderBadgeRgba(label, size) {
  const pixels = Buffer.alloc(size * size * 4);
  const rows = glyphRows(label);
  const center = size / 2;
  const radius = size * 0.47;
  const samples = 4;
  for (let y = 0; y < size; y += 1) {
    for (let x = 0; x < size; x += 1) {
      let inside = 0;
      let text = 0;
      for (let sy = 0; sy < samples; sy += 1) {
        for (let sx = 0; sx < samples; sx += 1) {
          const px = x + (sx + 0.5) / samples;
          const py = y + (sy + 0.5) / samples;
          const dx = px - center;
          const dy = py - center;
          if (dx * dx + dy * dy > radius * radius) continue;
          inside += 1;
          if (sampleGlyph(rows, label, size, px, py)) text += 1;
        }
      }
      if (!inside) continue;
      const total = samples * samples;
      // 白色文字压在红盘上：按子样本比例混色，得到抗锯齿的字边
      const red = BADGE_RED[0] + ((255 - BADGE_RED[0]) * text) / inside;
      const green = BADGE_RED[1] + ((255 - BADGE_RED[1]) * text) / inside;
      const blue = BADGE_RED[2] + ((255 - BADGE_RED[2]) * text) / inside;
      const at = (y * size + x) * 4;
      pixels[at] = Math.round(red);
      pixels[at + 1] = Math.round(green);
      pixels[at + 2] = Math.round(blue);
      pixels[at + 3] = Math.round((inside / total) * 255);
    }
  }
  return pixels;
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buffer) {
  let crc = 0xffffffff;
  for (const byte of buffer) {
    crc = CRC_TABLE[(crc ^ byte) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const length = Buffer.alloc(4);
  length.writeUInt32BE(data.length, 0);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body), 0);
  return Buffer.concat([length, body, crc]);
}

/** RGBA → PNG（8-bit RGBA，无滤波）：nativeImage 只吃 PNG/JPEG，主进程没有 canvas。 */
function encodePng(rgba, size) {
  const stride = size * 4 + 1;
  const raw = Buffer.alloc(stride * size);
  for (let y = 0; y < size; y += 1) {
    raw[y * stride] = 0;
    rgba.copy(raw, y * stride + 1, y * size * 4, (y + 1) * size * 4);
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // RGBA
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    pngChunk("IHDR", ihdr),
    pngChunk("IDAT", zlib.deflateSync(raw, { level: 9 })),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

function renderBadgePng(count, size) {
  const label = badgeLabel(count);
  if (!label || !Number.isInteger(size) || size <= 0) return Buffer.alloc(0);
  return encodePng(renderBadgeRgba(label, size), size);
}

module.exports = { badgeLabel, renderBadgePng };
