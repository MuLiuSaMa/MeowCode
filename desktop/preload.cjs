const { contextBridge, ipcRenderer, webUtils } = require("electron");

// 会话图片资产基址：只缓存成功值；server 未就绪时返回 null，下次调用会重取
// （窗口加载早于 agent server fork，一次性 invoke 会把 null 固化成永久失败）。
// 旁路重启会换端口，所以成功值只缓存 5 秒，之后重新取一次。
const ASSET_BASE_TTL_MS = 5_000;
let assetBase = null;
let assetBaseAt = 0;
async function resolveAssetBase() {
  if (assetBase && Date.now() - assetBaseAt < ASSET_BASE_TTL_MS) return assetBase;
  try {
    const base = await ipcRenderer.invoke("meow:asset-base");
    // null 不缓存：server 起来后要能拿到
    if (base) {
      assetBase = base;
      assetBaseAt = Date.now();
    }
  } catch {
    // 主进程未就绪，下次再取
  }
  return assetBase;
}
void resolveAssetBase(); // 预热：多数情况下窗口加载完 server 已就绪

/*
 * 启动壁纸预热：同步读一次主进程里已落盘的 wallpaper，窗口首帧就能挂背景；
 * 同时把视频的首帧缩略图丢给图片缓存，视频解码还没起来时先显示这一帧。
 */
let startupWallpaper = null;
try {
  startupWallpaper = ipcRenderer.sendSync("meow:startup-wallpaper") ?? null;
} catch {
  startupWallpaper = null;
}
try {
  const activeItem =
    startupWallpaper?.items?.find((item) => item.fileName === startupWallpaper.active) ??
    startupWallpaper?.items?.[0];
  if (startupWallpaper?.enabled && activeItem?.kind === "video" && typeof Image === "function") {
    const prewarm = new Image();
    prewarm.src = `meow-media://wallpaper/${encodeURIComponent(`${activeItem.fileName}.thumb.jpg`)}`;
  }
} catch {
  // 预热失败不影响启动
}

contextBridge.exposeInMainWorld("meow", {
  /** 启动时同步读到的壁纸设置：设置 IPC 返回前先用它渲染背景 */
  startupWallpaper,
  request: (path, init) => ipcRenderer.invoke("meow:request", path, init),
  /** 会话落盘图片的绝对 URL（带 query token）；server 未就绪时返回 null */
  assetUrl: (file) => {
    if (!assetBase || !file) return null;
    return `${assetBase.assetServerUrl}/session/asset?file=${encodeURIComponent(file)}&token=${encodeURIComponent(assetBase.token)}`;
  },
  /**
   * 工作区视频的流式 URL（带 query token + Range 支持，供 <video> 直接起播/拖进度）。
   * 必须同步返回：时间线重建在同步 map 里用它；server 未就绪时返回 null。
   */
  videoUrl: (relativePath, sessionId) => {
    if (!assetBase || !relativePath) return null;
    const session = sessionId ? `&sessionId=${encodeURIComponent(sessionId)}` : "";
    return `${assetBase.assetServerUrl}/workspace/stream?path=${encodeURIComponent(relativePath)}&token=${encodeURIComponent(assetBase.token)}${session}`;
  },
  /** server 基址就绪（含 token）；历史回放时同步取不到 videoUrl 的条目用它补算 */
  assetBaseReady: () => resolveAssetBase(),
  /** 插件自带面板的 URL（带 query token：iframe 带不了 Authorization 头）；server 未就绪返回 null（可重试） */
  pluginUiUrl: async (pluginId, entry = "index.html") => {
    if (!pluginId) return null;
    const base = await resolveAssetBase();
    if (!base) return null;
    return `${base.assetServerUrl ?? base.serverUrl}/plugin-ui/${encodeURIComponent(pluginId)}/${encodeURIComponent(entry)}?token=${encodeURIComponent(base.token)}`;
  },
  /** 插件槽位脚本的 URL（与面板同一个 `/plugin-ui` 资源通道，带 query token） */
  pluginClientUrl: async (pluginId, entry = "client.js") => {
    if (!pluginId) return null;
    const base = await resolveAssetBase();
    if (!base) return null;
    return `${base.assetServerUrl ?? base.serverUrl}/plugin-ui/${encodeURIComponent(pluginId)}/${encodeURIComponent(entry)}?token=${encodeURIComponent(base.token)}`;
  },
  /** 窗口是否启用了系统亚克力背板（渲染层据此把 body/root 画成透明） */
  acrylic: process.argv.includes("--meow-backdrop=acrylic"),
  /** 拖入/选中的本地文件 → 绝对路径（Electron 32+ 的 File.path 已移除，改走 webUtils） */
  getFilePath: (file) => {
    try {
      return webUtils.getPathForFile(file) || null;
    } catch {
      return null;
    }
  },
  /** 输入框「添加文件夹」：系统目录选择器，取消返回空数组 */
  pickAttachmentFolders: () => ipcRenderer.invoke("meow:pick-attachment-folders"),
  getSettings: () => ipcRenderer.invoke("meow:get-settings"),
  saveSettings: (settings) => ipcRenderer.invoke("meow:save-settings", settings),
  /** 服务商列表增删改：只写盘 + 热更新 server（不重启，不中断对话） */
  saveProviders: (payload) => ipcRenderer.invoke("meow:save-providers", payload),
  /** 插件启停（写 settings.plugins 后热更新 server，不中断对话） */
  setPluginsState: (payload) => ipcRenderer.invoke("meow:set-plugins-state", payload),
  /** Claude Code hooks：启停/运行方式/工作区范围（热更新，不重启 agent server） */
  saveHooksSettings: (payload) => ipcRenderer.invoke("meow:save-hooks-settings", payload),
  /** 打开已知的 Claude Code hooks 配置文件（layer: user/project/local） */
  openHooksFile: (layer) => ipcRenderer.invoke("meow:open-hooks-file", layer),
  /** GitHub MCP 的 OAuth 设备流：token 只在主进程加密保存，渲染层只拿状态/设备码 */
  githubAuthStatus: () => ipcRenderer.invoke("meow:github-auth-status"),
  githubDeviceStart: () => ipcRenderer.invoke("meow:github-device-start"),
  githubDevicePoll: (flowId) => ipcRenderer.invoke("meow:github-device-poll", flowId),
  githubDisconnect: () => ipcRenderer.invoke("meow:github-disconnect"),
  /** 手工 Token（Gitee/GitCode PAT、Figma 访问令牌：主进程校验后加密保存并热更新 MCP） */
  setMcpCredentials: (payload) => ipcRenderer.invoke("meow:set-mcp-credentials", payload),
  /** 清除手工令牌（解除授权：删本机存储并热更新 MCP） */
  clearMcpToken: (payload) => ipcRenderer.invoke("meow:clear-mcp-token", payload),
  /** Gitee / GitCode OAuth（浏览器授权，Client Secret 只存本机） */
  oauthStatus: () => ipcRenderer.invoke("meow:oauth-status"),
  oauthSaveApp: (payload) => ipcRenderer.invoke("meow:oauth-save-app", payload),
  oauthConnectStart: (payload) => ipcRenderer.invoke("meow:oauth-connect-start", payload),
  oauthConnectPoll: (payload) => ipcRenderer.invoke("meow:oauth-connect-poll", payload),
  oauthConnectCancel: (payload) => ipcRenderer.invoke("meow:oauth-connect-cancel", payload),
  oauthDisconnect: (payload) => ipcRenderer.invoke("meow:oauth-disconnect", payload),
  /** 社区市场（GitCode 收录仓库）：当前登录名 / 提交条目 / 删除条目 */
  communityUser: () => ipcRenderer.invoke("meow:community-user"),
  communitySubmit: (payload) => ipcRenderer.invoke("meow:community-submit", payload),
  communityDelete: (payload) => ipcRenderer.invoke("meow:community-delete", payload),
  onCommunityProgress: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:community-progress", wrapped);
    return () => ipcRenderer.removeListener("meow:community-progress", wrapped);
  },
  /** 窗口/页签/面板/草稿等界面状态（主进程防抖原子写） */
  getUiState: () => ipcRenderer.invoke("meow:get-ui-state"),
  saveUiState: (patch) => ipcRenderer.invoke("meow:save-ui-state", patch),
  pickWorkspace: () => ipcRenderer.invoke("meow:pick-workspace"),
  /** 应用数据目录；改过位置时返回当前生效的自定义目录 */
  getDataLocation: () => ipcRenderer.invoke("meow:get-data-location"),
  /** 选择新的数据目录（原生文件夹选择框）；取消返回 null */
  pickDataDirectory: () => ipcRenderer.invoke("meow:pick-data-directory"),
  /** 选择工作树根目录（原生文件夹选择框）；取消返回 null */
  pickWorktreeRoot: () => ipcRenderer.invoke("meow:pick-worktree-root"),
  /** 复制必要数据并重启应用；removeSource 时成功后删除旧位置的数据 */
  changeDataLocation: (target, options) =>
    ipcRenderer.invoke("meow:change-data-location", target, options),
  /** 工作区目录是否仍然存在（被删除时输入框上方回退成「选择工作区」） */
  workspaceExists: (target) => ipcRenderer.invoke("meow:workspace-exists", target),
  /** 只写 provider 偏好（思考强度），不重启 agent server */
  saveProviderPrefs: (prefs) => ipcRenderer.invoke("meow:save-provider-prefs", prefs),
  onEvent: (listener) => {
    const wrapped = (_event, payload) => {
      // 主进程合帧：一批高频增量打包成 { batch: [...] }，逐条回放；
      // 单条事件保持原 payload（向后兼容旧主进程格式）
      if (payload && Array.isArray(payload.batch)) {
        for (const item of payload.batch) listener(item);
        return;
      }
      listener(payload);
    };
    ipcRenderer.on("meow:event", wrapped);
    return () => ipcRenderer.removeListener("meow:event", wrapped);
  },

  // ---- 自绘标题栏的窗口操作 ----
  minimizeWindow: () => ipcRenderer.invoke("meow:window-minimize"),
  /** 手动拖动：开始/结束窗口移动（标题栏公告等可拖区域用） */
  startWindowDrag: () => ipcRenderer.invoke("meow:window-start-drag"),
  endWindowDrag: () => ipcRenderer.invoke("meow:window-end-drag"),
  toggleMaximizeWindow: () => ipcRenderer.invoke("meow:window-toggle-maximize"),
  closeWindow: () => ipcRenderer.invoke("meow:window-close"),
  getWindowState: () => ipcRenderer.invoke("meow:window-state"),
  onWindowStateChange: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:window-state", wrapped);
    return () => ipcRenderer.removeListener("meow:window-state", wrapped);
  },

  // ---- 公告（标题栏上方的公告条） ----
  getAnnouncement: () => ipcRenderer.invoke("meow:announcement"),
  /** 关闭公告（主进程按 id 落盘，重启/换环境仍保持关闭） */
  dismissAnnouncement: (id) => ipcRenderer.invoke("meow:announcement-dismiss", id),
  onAnnouncement: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:announcement", wrapped);
    return () => ipcRenderer.removeListener("meow:announcement", wrapped);
  },

  // ---- 赞助者名单（关于页；主进程拉取 + 缓存） ----
  getSponsors: () => ipcRenderer.invoke("meow:sponsors"),
  /** 主动刷新一次；失败时主进程保留旧名单 */
  refreshSponsors: () => ipcRenderer.invoke("meow:sponsors-refresh"),
  onSponsors: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:sponsors", wrapped);
    return () => ipcRenderer.removeListener("meow:sponsors", wrapped);
  },

  // ---- 轻量偏好：主题 / 关闭方式（只写盘，不重启 agent server）----
  savePreferences: (prefs) => ipcRenderer.invoke("meow:save-preferences", prefs),
  /** 轻量偏好已保存的广播（悬浮岛据此跟随主题/语言；主窗口自身不依赖它） */
  onPreferencesChanged: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:preferences-changed", wrapped);
    return () => ipcRenderer.removeListener("meow:preferences-changed", wrapped);
  },

  /** 通知里回复投递失败：把草稿还原进输入框并提示原因 */
  onNotificationReplyFailed: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:notification-reply-failed", wrapped);
    return () => ipcRenderer.removeListener("meow:notification-reply-failed", wrapped);
  },
  /** 已导入的自定义字体（外观设置用），返回 [{family, url}] */
  listCustomFonts: () => ipcRenderer.invoke("meow:list-custom-fonts"),
  /** 弹系统对话框选字体文件并导入（拷贝到 userData/fonts） */
  importFont: () => ipcRenderer.invoke("meow:import-font"),
  /** 删除已导入的自定义字体（清记录 + 删文件） */
  removeCustomFont: (family) => ipcRenderer.invoke("meow:remove-custom-font", family),
  /** 导入一张或多张图片 / 视频到背景库（拷贝到 userData/wallpapers） */
  importWallpapers: (kind) => ipcRenderer.invoke("meow:import-wallpapers", { kind }),
  /** 从背景库删掉一项（清记录 + 删文件） */
  removeWallpaper: (fileName) => ipcRenderer.invoke("meow:remove-wallpaper", { fileName }),
  /** 保存视频壁纸首帧缩略图：下次启动先显示这一帧，避免开窗黑一段 */
  saveWallpaperThumbnail: (fileName, dataUrl) =>
    ipcRenderer.invoke("meow:save-wallpaper-thumbnail", fileName, dataUrl),
  /** 导出会话：主进程弹保存框、拉 server 内容并写盘，返回最终路径 */
  exportSession: (payload) => ipcRenderer.invoke("meow:export-session", payload),
  /** 托盘菜单「设置…」触发，主进程通知渲染层切到设置页 */
  onOpenSettings: (listener) => {
    const wrapped = () => listener();
    ipcRenderer.on("meow:open-settings", wrapped);
    return () => ipcRenderer.removeListener("meow:open-settings", wrapped);
  },

  // ---- 托盘菜单的最近会话 / 新对话 ----
  /** 会话列表或当前会话变化后推送：主进程据此重建托盘菜单（只用于展示） */
  syncTraySessions: (payload) => ipcRenderer.invoke("meow:tray-sessions", payload),
  /** 托盘里点了某个会话：切过去（主进程已把窗口唤到前台） */
  onTraySwitchSession: (listener) => {
    const wrapped = (_event, filePath) => listener(filePath);
    ipcRenderer.on("meow:tray-switch-session", wrapped);
    return () => ipcRenderer.removeListener("meow:tray-switch-session", wrapped);
  },
  /** 托盘里点了「新对话」 */
  onTrayNewSession: (listener) => {
    const wrapped = () => listener();
    ipcRenderer.on("meow:tray-new-session", wrapped);
    return () => ipcRenderer.removeListener("meow:tray-new-session", wrapped);
  },
  /** 订阅就绪握手：主进程把窗口加载期间排队的托盘动作补发过来 */
  notifyTrayReady: () => ipcRenderer.invoke("meow:tray-ready"),

  // ---- 关闭确认：closeAction=ask 时主进程唤起自绘弹窗，选择经 respondClose 回主进程 ----
  onCloseRequest: (listener) => {
    const wrapped = () => listener();
    ipcRenderer.on("meow:close-request", wrapped);
    return () => ipcRenderer.removeListener("meow:close-request", wrapped);
  },
  respondClose: (choice, remember) => ipcRenderer.invoke("meow:close-decision", choice, remember),

  // ---- 系统声音律动（原生 WASAPI 助手）----
  audioPulseSupported: process.platform === "win32",
  audioPulseStart: () => ipcRenderer.invoke("meow:audio-pulse-start"),
  audioPulseStop: () => ipcRenderer.invoke("meow:audio-pulse-stop"),
  onAudioPulse: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:audio-pulse", wrapped);
    return () => ipcRenderer.removeListener("meow:audio-pulse", wrapped);
  },

  // ---- 应用信息（关于页）----
  getAppInfo: () => ipcRenderer.invoke("meow:get-app-info"),
  /** 商店版（MSIX）：更新交给 Microsoft Store，界面不出现检查更新入口 */
  storeManaged: ipcRenderer.sendSync("meow:store-managed") === true,
  /** 检查更新：主进程拉 GitCode releases（渲染进程直连会被 CORS 拦） */
  checkUpdate: () => ipcRenderer.invoke("meow:check-update"),
  /** 下载更新包：主进程流式下载并广播 meow:update-progress */
  downloadUpdate: (payload) => ipcRenderer.invoke("meow:download-update", payload),
  /** 打开已下载的安装包（Windows 会顺带退出应用） */
  openInstaller: (filePath) => ipcRenderer.invoke("meow:open-installer", filePath),
  /** 下载进度 */
  onUpdateProgress: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:update-progress", wrapped);
    return () => ipcRenderer.removeListener("meow:update-progress", wrapped);
  },

  // ---- 内置 Godot MCP（市场卡片一键安装）----
  godotMcpPickProject: () => ipcRenderer.invoke("meow:godot-mcp-pick-project"),
  godotMcpPickEditor: () => ipcRenderer.invoke("meow:godot-mcp-pick-editor"),
  godotMcpDetect: (projectDir) => ipcRenderer.invoke("meow:godot-mcp-detect", projectDir),
  godotMcpInstall: (projectDir) => ipcRenderer.invoke("meow:godot-mcp-install", projectDir),
  godotMcpLaunch: (projectDir) => ipcRenderer.invoke("meow:godot-mcp-launch", projectDir),
  godotMcpWait: (payload) => ipcRenderer.invoke("meow:godot-mcp-wait", payload),
  godotMcpUninstall: (payload) => ipcRenderer.invoke("meow:godot-mcp-uninstall", payload),
  godotMcpCancel: () => ipcRenderer.invoke("meow:godot-mcp-cancel"),
  onGodotMcpProgress: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:godot-mcp-progress", wrapped);
    return () => ipcRenderer.removeListener("meow:godot-mcp-progress", wrapped);
  },

  /** 模型规则：主进程定期从 ZCode 内置配置同步（档位 / 上下文 / 输出 / 图片输入） */
  getModelProfiles: () => ipcRenderer.invoke("meow:model-profiles"),
  onModelProfiles: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:model-profiles", wrapped);
    return () => ipcRenderer.removeListener("meow:model-profiles", wrapped);
  },

  /** 第二路目录：models.dev（ZCode 没收录的新模型靠它） */
  getModelsDev: () => ipcRenderer.invoke("meow:models-dev"),
  onModelsDev: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:models-dev", wrapped);
    return () => ipcRenderer.removeListener("meow:models-dev", wrapped);
  },

  /** 在资源管理器中打开目录（项目行菜单），返回错误信息或 null */
  openPath: (target) => ipcRenderer.invoke("meow:open-path", target),
  openWith: (target) => ipcRenderer.invoke("meow:open-with", target),
  detectOpenWith: (target) => ipcRenderer.invoke("meow:detect-open-with", target),
  openWithIcons: (exes) => ipcRenderer.invoke("meow:open-with-icons", exes),
  openWithApp: (exe, target) => ipcRenderer.invoke("meow:open-with-app", exe, target),
  showInFolder: (target, workspace) => ipcRenderer.invoke("meow:show-in-folder", target, workspace),
  /** 文件页签右键菜单：删除到回收站；返回错误信息或 null */
  workspaceTrash: (relative) => ipcRenderer.invoke("meow:workspace-trash", relative),
  /** 文件页签右键菜单：把复制过的文件粘贴到目标目录 */
  workspacePaste: (sourceRelative, destDirRelative, copySuffix) =>
    ipcRenderer.invoke("meow:workspace-paste", sourceRelative, destDirRelative, copySuffix),
  /** 设置 → 存储：磁盘占用统计（force = 跳过快取缓存重新扫描） */
  storageUsage: (force) => ipcRenderer.invoke("meow:storage-usage", force === true),
  /** 设置 → 工作树：列出托管的工作树 */
  worktreesList: () => ipcRenderer.invoke("meow:worktrees-list"),
  /** 设置 → 工作树：手动删除一份托管工作树 */
  worktreeDelete: (target, referencedPaths) =>
    ipcRenderer.invoke("meow:worktree-delete", target, referencedPaths),
  /** 设置 → 连接：拼 ssh 命令行 / 无交互测试 / 选择私钥 */
  sshCommand: (connection) => ipcRenderer.invoke("meow:ssh-command", connection),
  sshTest: (connection) => ipcRenderer.invoke("meow:ssh-test", connection),
  pickPrivateKey: () => ipcRenderer.invoke("meow:pick-private-key"),
  /** 设置 → 使用统计：本地会话 usage 聚合（force = 跳过快取缓存） */
  usageStats: (force) => ipcRenderer.invoke("meow:usage-stats", force === true),

  /** 用系统默认浏览器打开 http/https 链接，返回错误信息或 null */
  openExternal: (url) => ipcRenderer.invoke("meow:open-external", url),

  // ---- 自动化（定时任务）----
  listAutomations: () => ipcRenderer.invoke("meow:automations-list"),
  saveAutomation: (input) => ipcRenderer.invoke("meow:automations-save", input),
  deleteAutomation: (id) => ipcRenderer.invoke("meow:automations-delete", id),
  toggleAutomation: (id, enabled) => ipcRenderer.invoke("meow:automations-toggle", id, enabled),
  runAutomationNow: (id) => ipcRenderer.invoke("meow:automations-run-now", id),
  /** 打开某次运行的历史会话（唤起主窗口并切过去） */
  openAutomationSession: (sessionId) => ipcRenderer.invoke("meow:automations-open-session", sessionId),
  /** 任意变更（含调度器触发/结算）后的全量广播：渲染层据此刷新列表 */
  onAutomationsChanged: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:automations-changed", wrapped);
    return () => ipcRenderer.removeListener("meow:automations-changed", wrapped);
  },

  // ---- 终端（右侧面板终端页签）----
  /** 原生窗口标题跟随当前会话：任务栏 / Alt-Tab 里能认出是哪个对话 */
  setWindowTitle: (title) => ipcRenderer.send("meow:set-window-title", title),
  termCreate: (options) => ipcRenderer.invoke("meow:term-create", options),
  termWrite: (id, data) => ipcRenderer.invoke("meow:term-write", id, data),
  termResize: (id, cols, rows) => ipcRenderer.invoke("meow:term-resize", id, cols, rows),
  termKill: (id) => ipcRenderer.invoke("meow:term-kill", id),
  termAttach: (id) => ipcRenderer.invoke("meow:term-attach", id),
  termRead: (id, offset) => ipcRenderer.invoke("meow:term-read", id, offset),
  termList: () => ipcRenderer.invoke("meow:term-list"),
  onEnsureJobTab: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:job-ensure-tab", wrapped);
    return () => ipcRenderer.removeListener("meow:job-ensure-tab", wrapped);
  },
  onTermData: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:term-data", wrapped);
    return () => ipcRenderer.removeListener("meow:term-data", wrapped);
  },
  onTermExit: (listener) => {
    const wrapped = (_event, payload) => listener(payload);
    ipcRenderer.on("meow:term-exit", wrapped);
    return () => ipcRenderer.removeListener("meow:term-exit", wrapped);
  },

});
