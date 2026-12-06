"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { execFileSync } = require("node:child_process");

/** 2052 = 中文（简体），与 scripts/brand-electron.mjs 的开发态产物保持一致 */
const VERSION_LANG = 2052;

function applyVersionInfo(file, info) {
  const ResEdit = require("resedit");
  const exe = ResEdit.NtExecutable.from(fs.readFileSync(file), { ignoreCert: true });
  const resource = ResEdit.NtExecutableResource.from(exe);
  const versionInfos = ResEdit.Resource.VersionInfo.fromEntries(resource.entries);
  const [major = 0, minor = 0, patch = 0, build = 0] = String(info.version)
    .split(".")
    .map((part) => Number.parseInt(part, 10) || 0);

  for (const versionInfo of versionInfos) {
    versionInfo.lang = VERSION_LANG;
    // 去掉 Electron 自带的英文版本字符串，只保留作者与中文资源
    for (const existing of versionInfo.getAllLanguagesForStringValues()) {
      versionInfo.removeAllStringValues(existing, false);
    }
    versionInfo.replaceAvailableLanguages([{ lang: VERSION_LANG, codepage: 1200 }]);
    versionInfo.setFileVersion(major, minor, patch, build, VERSION_LANG);
    versionInfo.setProductVersion(major, minor, patch, build, VERSION_LANG);
    versionInfo.setStringValues(
      { lang: VERSION_LANG, codepage: 1200 },
      {
        FileDescription: "MeowCode",
        ProductName: "MeowCode",
        CompanyName: info.author,
        Author: info.author,
        InternalName: "MeowCode",
        OriginalFilename: "MeowCode.exe",
        LegalCopyright: info.copyright,
        // 固定版本号只能是四段，字符串版本保留 package.json 里的三段写法
        FileVersion: String(info.version),
        ProductVersion: String(info.version),
      },
    );
    versionInfo.outputToResourceEntries(resource.entries);
  }

  resource.outputResource(exe);
  fs.writeFileSync(file, Buffer.from(exe.generate()));
}

exports.beforePack = async function beforePack() {
  const root = path.resolve(__dirname, "..");
  const target = path.join(root, ".tmp", "agent-release");
  fs.rmSync(target, { recursive: true, force: true });
  const args = [
    "--filter", "meowcode",
    "--fail-if-no-match",
    "deploy", "--prod",
    "--config.inject-workspace-packages=true",
    "--config.node-linker=hoisted",
    ".tmp/agent-release",
  ];
  if (process.platform === "win32") {
    execFileSync("cmd.exe", ["/d", "/s", "/c", `pnpm ${args.join(" ")}`], { cwd: root, stdio: "inherit" });
  } else {
    execFileSync("pnpm", args, { cwd: root, stdio: "inherit" });
  }
};
function ensureExecutable(file) {
  if (!fs.existsSync(file)) return;
  fs.chmodSync(file, 0o755);
}

function fixMacBundledExecutables(appBundle) {
  const resourcesDir = path.join(appBundle, "Contents", "Resources");
  ensureExecutable(path.join(resourcesDir, "agent-server", "ripgrep", "rg"));
  const prebuildsDir = path.join(
    resourcesDir,
    "app.asar.unpacked",
    "node_modules",
    "node-pty",
    "prebuilds",
  );
  if (fs.existsSync(prebuildsDir)) {
    for (const entry of fs.readdirSync(prebuildsDir)) {
      if (!entry.startsWith("darwin-")) continue;
      ensureExecutable(path.join(prebuildsDir, entry, "spawn-helper"));
    }
  }
}

exports.afterPack = async function afterPack(context) {
  const appInfo = context.packager?.appInfo;
  const productName = appInfo?.productName || "MeowCode";
  if (process.platform === "darwin") {
    const appBundle = path.join(context.appOutDir, `${productName}.app`);
    if (!fs.existsSync(appBundle)) return;
    fixMacBundledExecutables(appBundle);
    execFileSync(process.execPath, [path.join(__dirname, "../scripts/release-smoke.mjs"), appBundle], {
      stdio: "inherit",
    });
    return;
  }
  if (process.platform !== "win32") return;
  const exePath = path.join(context.appOutDir, `${productName}.exe`);
  if (!fs.existsSync(exePath)) return;
  const author = appInfo?.companyName || "MuLiuSaMa";
  const copyright = appInfo?.copyright || `Copyright © ${new Date().getFullYear()} ${author}`;
  applyVersionInfo(exePath, {
    author,
    copyright,
    version: appInfo?.version || "1.6.0",
  });
  execFileSync(process.execPath, [path.join(__dirname, "../scripts/release-smoke.mjs"), context.appOutDir], {
    stdio: "inherit",
  });
};
