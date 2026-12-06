#!/usr/bin/env node
/**
 * macOS 图标资源生成：从 resources/icon.png 的完整 Logo 按尺寸重采样，生成：
 *  - resources/icon.icns（纯 JS 打包 Apple ICNS PNG chunk，跨平台可运行，无需 iconutil）
 *  - resources/tray/tray.png（18px）与 resources/tray/tray@2x.png（36px Retina 菜单栏图标）
 *
 * 与 scripts/make-app-icon.mjs 保持一致：不做裁切、镜像或改绘。
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { encodePng, readPng, resample } from "./lib/icon-png.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const sourcePath = path.join(repoRoot, "resources", "icon.png");
const icnsOutPath = path.join(repoRoot, "resources", "icon.icns");
const trayDir = path.join(repoRoot, "resources", "tray");

/** Apple ICNS PNG-backed OSType 映射（macOS 10.7+ 全系支持，含 Retina @2x 槽位）。 */
const ICNS_ENTRIES = [
  { type: "icp4", size: 16 },
  { type: "icp5", size: 32 },
  { type: "icp6", size: 64 },
  { type: "ic07", size: 128 },
  { type: "ic08", size: 256 },
  { type: "ic09", size: 512 },
  { type: "ic10", size: 1024 },
  { type: "ic11", size: 32 }, // 16x16@2x
  { type: "ic12", size: 64 }, // 32x32@2x
  { type: "ic13", size: 256 }, // 128x128@2x
  { type: "ic14", size: 512 }, // 256x256@2x
];

function packIcns(chunks) {
  const blocks = chunks.map(({ type, data }) => {
    const header = Buffer.alloc(8);
    header.write(type, 0, 4, "ascii");
    header.writeUInt32BE(8 + data.length, 4);
    return Buffer.concat([header, data]);
  });
  const totalSize = 8 + blocks.reduce((sum, block) => sum + block.length, 0);
  const fileHeader = Buffer.alloc(8);
  fileHeader.write("icns", 0, 4, "ascii");
  fileHeader.writeUInt32BE(totalSize, 4);
  return Buffer.concat([fileHeader, ...blocks]);
}

function main() {
  const src = readPng(sourcePath);
  if (src.width !== src.height) {
    throw new Error(`resources/icon.png 必须是正方形，当前 ${src.width}x${src.height}`);
  }
  const pngBySize = new Map();
  const pngFor = (size) => {
    if (!pngBySize.has(size)) {
      const image = size === src.width ? src : resample(src, size);
      pngBySize.set(size, encodePng(image));
    }
    return pngBySize.get(size);
  };

  const icns = packIcns(
    ICNS_ENTRIES.map(({ type, size }) => ({
      type,
      data: pngFor(size),
    })),
  );
  fs.writeFileSync(icnsOutPath, icns);

  fs.mkdirSync(trayDir, { recursive: true });
  fs.writeFileSync(path.join(trayDir, "tray.png"), pngFor(18));
  fs.writeFileSync(path.join(trayDir, "tray@2x.png"), pngFor(36));

  console.log(
    `[make-mac-icons] resources/icon.icns (${Math.round(icns.length / 1024)} KB) + resources/tray/tray{,@2x}.png`,
  );
}

try {
  main();
} catch (error) {
  console.error("[make-mac-icons]", error);
  process.exitCode = 1;
}
