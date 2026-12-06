/**
 * macOS 打包配置（.dmg + .zip）。
 *
 * 复刻 electron-builder.msix.config.cjs 的模式：复用 desktop/package.json 的 build 基线，
 * 不改动任何 Windows NSIS / MSIX 配置，避免影响主平台发版与打包契约单测。
 *
 * 签名策略：
 *  - 本地/社区无 Apple Developer ID 证书（未设置 CSC_LINK / CSC_NAME）时，跳过正式签名与
 *    hardenedRuntime，避免 electron-builder 查询钥匙串报错，同时保持 Electron 预编译二进制可用；
 *  - 配置了 Developer ID 证书（CSC_LINK 或 CSC_NAME）时自动启用 hardenedRuntime 与 entitlements。
 */
const base = require("./package.json").build;

function resolveBundledRipgrep() {
  try {
    const resolved = require("@vscode/ripgrep").rgPath;
    if (process.platform === "darwin" && resolved) {
      const requestedArch = process.argv.includes("--x64")
        ? "x64"
        : process.argv.includes("--arm64")
          ? "arm64"
          : defaultArch;
      if (requestedArch !== process.arch && resolved.includes(`darwin-${process.arch}`)) {
        throw new Error(
          `Cannot cross-package macOS ${requestedArch} on ${process.arch}: bundled @vscode/ripgrep is ${resolved}. Build on a matching ${requestedArch} host or install @vscode/ripgrep-darwin-${requestedArch}.`,
        );
      }
    }
    return resolved;
  } catch (error) {
    if (error && /Cannot cross-package/.test(String(error.message))) throw error;
    return null;
  }
}

const rgPath = resolveBundledRipgrep();
const hasSigningIdentity = Boolean(process.env.CSC_LINK || process.env.CSC_NAME);
const defaultArch = process.arch === "x64" ? "x64" : "arm64";

const extraResources = (base.extraResources || [])
  .filter(
    (entry) =>
      entry &&
      entry.to !== "agent-server/ripgrep/rg.exe" &&
      entry.to !== "icons/MeowCode.ico",
  )
  .map((entry) => {
    if (entry.to === "agent-server" || entry.to === "agent-server/node_modules") {
      return {
        ...entry,
        filter: [
          ...(entry.filter || []),
          // koffi 仅用于 Windows 命令沙箱，macOS 产物无需携带其全平台原生二进制
          "!**/koffi/**",
          "!**/@koromix/koffi-*/**",
        ],
      };
    }
    return entry;
  });

if (rgPath) {
  extraResources.push({
    from: rgPath,
    to: "agent-server/ripgrep/rg",
  });
}

module.exports = {
  ...base,
  files: [
    ...(base.files || []),
    "!**/node_modules/node-pty/prebuilds/win32-*/**",
  ],
  extraResources,
  mac: {
    category: "public.app-category.developer-tools",
    icon: "../resources/icon.icns",
    artifactName: "${productName}-${version}-${arch}.${ext}",
    target: [
      { target: "dmg", arch: [defaultArch] },
      { target: "zip", arch: [defaultArch] },
    ],
    gatekeeperAssess: false,
    ...(hasSigningIdentity
      ? {
          hardenedRuntime: true,
          entitlements: "../resources/mac/entitlements.plist",
          entitlementsInherit: "../resources/mac/entitlements.plist",
        }
      : {
          identity: null,
          hardenedRuntime: false,
        }),
  },
  dmg: {
    artifactName: "${productName}-${version}-${arch}.dmg",
  },
};
