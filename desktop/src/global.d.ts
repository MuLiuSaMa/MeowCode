import type {
  AppInfo,
  CommunitySubmitPayload,
  GithubAuthStatus,
  GithubDevicePollResult,
  GithubDeviceStartResult,
  MeowEvent,
  UpdateCheckResult,
  UpdateProgress,
  OauthConnectPollResult,
  OauthConnectStartResult,
  OauthPlatform,
  OauthPlatformStatus,
  OauthSaveAppPayload,
  OauthVerifyResult,
  WallpaperSettings,
  Preferences,
  SetMcpCredentialsResult,
  GodotMcpChecks,
  GodotMcpDetectResult,
  GodotMcpInstallResult,
  GodotMcpProgress,
  Settings,
  UiState,
  Automation,
  AutomationInput,
  SshConnection,
} from "./api";

type UiStatePatch = Omit<Partial<UiState>, "drafts"> & {
  drafts?: Record<string, { text: string; updatedAt: string } | null>;
};

/** 公告（主进程拉取 notice_meowcode.json → 标题栏上方的公告条） */
type AnnouncementPayload = {
  id: string;
  title: string;
  content: string;
  date: string;
  url: string;
  version: number;
};

/** 赞助者名单（主进程拉取 sponsors.json；只含昵称，不含金额） */
type SponsorsPayload = {
  updateTime: string;
  names: string[];
};

/** 主进程从 ZCode 内置配置同步来的模型规则（精简后的 modelRules）。 */
type ModelProfilesPayload = {
  revision: number | null;
  fetchedAt: number;
  profiles: Array<{
    match: string;
    values?: string[];
    contextWindow?: number;
    maxOutputTokens?: number;
    supportsImage?: boolean;
  }>;
};

/** 第二路目录：models.dev 展平后的 id → 精简规格。 */
type ModelsDevPayload = {
  fetchedAt: number;
  models: Record<
    string,
    {
      contextWindow: number;
      maxOutputTokens?: number;
      supportsImage?: boolean;
      levels?: string[];
    }
  >;
};

declare global {
  interface Window {
    meow: {
      request(path: string, init?: RequestInit): Promise<unknown>;
      /** 系统声音律动：原生 WASAPI 助手是否可用（仅 Windows） */
      audioPulseSupported: boolean;
      audioPulseStart(): Promise<{ ok: boolean; error?: string }>;
      audioPulseStop(): Promise<{ ok: boolean }>;
      onAudioPulse(
        listener: (payload: {
          type: "ready" | "bands" | "error";
          bands?: number[];
          message?: string;
          sampleRate?: number;
          channels?: number;
          bits?: number;
        }) => void,
      ): () => void;
    /** 会话落盘图片的绝对 URL（带 query token）；server 未就绪或非桌面环境返回 null */
    assetUrl?(file: string): string | null;
      /** 工作区视频的流式 URL（带 query token + Range）；server 未就绪或非桌面环境返回 null */
      videoUrl?(relativePath: string, sessionId?: string): string | null;
      /** server 基址与 token 就绪（同步 videoUrl / assetUrl 返回 null 时用它补算）；
       *  assetServerUrl 是图片/视频专用基址（旁路优先），serverUrl 仍是 Node（plugin-ui 用） */
      assetBaseReady?(): Promise<{ serverUrl: string; assetServerUrl: string; token: string } | null>;
      /** 插件自带面板的 URL（带 query token）；server 未就绪或非桌面环境返回 null（可重试） */
      pluginUiUrl?(pluginId: string, entry?: string): Promise<string | null>;
      /** 插件槽位脚本（ui/client.js）的 URL；与面板共用 `/plugin-ui` 资源通道 */
      pluginClientUrl?(pluginId: string, entry?: string): Promise<string | null>;
      /** 窗口启用了系统亚克力背板：body/root 要画成透明才能露出毛玻璃 */
      readonly acrylic: boolean;
      /** 拖入/选中的本地文件 → 绝对路径（非 Electron 环境返回 null） */
      getFilePath(file: File): string | null;
      /** 输入框「添加文件夹」：系统目录选择器，取消返回空数组 */
      pickAttachmentFolders?(): Promise<string[]>;
      /** preload 启动时同步读到的壁纸设置：设置 IPC 返回前先渲染背景 */
      startupWallpaper: WallpaperSettings | null;
      getSettings(): Promise<Settings>;
      saveSettings(settings: Settings): Promise<Settings>;
      /** 服务商列表增删改：只写盘 + 热更新 server（不重启，不中断运行中的对话） */
      saveProviders(payload: {
        providers: NonNullable<Settings["providers"]>;
        providerId?: string;
      }): Promise<Settings>;
      /** 插件启停（写 settings.plugins 后热更新 server，不中断运行中的对话） */
      setPluginsState(payload: { disabled: string[] }): Promise<Settings>;
      /** Claude Code hooks：启停/运行方式/工作区范围（热更新，不重启 agent server） */
      saveHooksSettings(payload: {
        enabled: boolean;
        runMode: "auto" | "ask";
        includeWorkspace: boolean;
      }): Promise<Settings>;
      /** 打开已知的 Claude Code hooks 配置文件（路径由主进程解析） */
      openHooksFile(layer: "user" | "project" | "local"): Promise<{
        ok: boolean;
        path?: string;
        missing?: boolean;
        error?: string;
      }>;
      /** GitHub MCP 的 OAuth 连接状态（不含 token） */
      githubAuthStatus(): Promise<GithubAuthStatus>;
      /** 开始 GitHub 设备流授权（返回一次性用户码） */
      githubDeviceStart(): Promise<GithubDeviceStartResult>;
      /** 轮询设备流授权结果 */
      githubDevicePoll(flowId: string): Promise<GithubDevicePollResult>;
      /** 解除本机 GitHub 授权（清 token 并重载 MCP） */
      githubDisconnect(): Promise<{ auth: GithubAuthStatus; warning?: string }>;
      /** 保存手工 Token（Gitee/GitCode PAT、Figma 访问令牌：校验通过后加密保存并热更新 MCP） */
      setMcpCredentials(payload: { env: Record<string, string> }): Promise<SetMcpCredentialsResult>;
      /** 清除手工令牌（解除授权：删本机存储并热更新 MCP） */
      /** names：手动凭据条目的全部 env 名（飞书等双凭据一次清整组） */
      clearMcpToken(payload: { names: string[] }): Promise<SetMcpCredentialsResult>;
      /** Gitee/GitCode OAuth 连接状态（不含 token/secret） */
      oauthStatus(): Promise<Record<OauthPlatform, OauthPlatformStatus>>;
      /** 保存平台的 OAuth 应用凭据（Client ID 留空=用内置应用；client secret 加密存本机） */
      oauthSaveApp(payload: OauthSaveAppPayload): Promise<{ ok: boolean; message?: string }>;
      /** 校验平台的 Client ID / Client Secret 是否配对（不换 token，只探针） */
      oauthVerifyApp(payload: {
        platform: OauthPlatform;
        clientId?: string;
        clientSecret?: string;
      }): Promise<OauthVerifyResult>;
      /** 开始平台 OAuth 浏览器授权（返回授权页地址） */
      oauthConnectStart(payload: { platform: OauthPlatform }): Promise<OauthConnectStartResult>;
      /** 轮询平台 OAuth 授权结果 */
      oauthConnectPoll(payload: { platform: OauthPlatform }): Promise<OauthConnectPollResult>;
      /** 取消进行中的平台 OAuth 授权 */
      oauthConnectCancel(payload: { platform: OauthPlatform }): Promise<{ ok: boolean }>;
      /** 解除平台 OAuth（清 token 并重载 MCP；回退到手工 PAT） */
      oauthDisconnect(payload: { platform: OauthPlatform }): Promise<{ warning?: string }>;
      /** 社区市场：当前 GitCode 社区登录名（未连接返回 loggedIn: false） */
      communityUser(): Promise<{ loggedIn: boolean; login: string | null }>;
      /** 社区市场：一键提交条目（fork → 分支 → 上传 → PR），返回 PR 链接 */
      communitySubmit(payload: CommunitySubmitPayload): Promise<{ ok: boolean; prUrl?: string; message?: string }>;
      /** 社区市场：发起删除自己的条目（生成删除 PR） */
      communityDelete(payload: {
        id: string;
        type: "skill" | "plugin" | "mcp";
        name: string;
        author?: string;
      }): Promise<{ ok: boolean; prUrl?: string; message?: string }>;
      /** 订阅社区提交/删除的进度消息；返回取消订阅 */
      onCommunityProgress(listener: (payload: { message: string }) => void): () => void;
      /** 窗口/页签/面板/草稿等界面状态（主进程防抖原子写） */
      getUiState(): Promise<UiState>;
      saveUiState(patch: UiStatePatch): Promise<{ ok: boolean }>;
      pickWorkspace(): Promise<string | null>;
      /** 应用数据目录；改过位置时返回当前生效的自定义目录 */
      getDataLocation(): Promise<{ path: string; defaultPath: string }>;
      /** 选择新的数据目录（原生文件夹选择框）；取消返回 null */
      pickDataDirectory(): Promise<string | null>;
      /** 选择工作树根目录（原生文件夹选择框）；取消返回 null */
      pickWorktreeRoot(): Promise<string | null>;
      /** 复制必要数据并重启应用；removeSource 时成功后删除旧位置的数据 */
      changeDataLocation(
        target: string,
        options?: { removeSource?: boolean },
      ): Promise<{
        ok: boolean;
        code?: "same_path" | "not_empty" | "invalid_target" | "copy_failed";
        message?: string;
        restarting?: boolean;
      }>;
      /** 工作区目录是否仍然存在（被删除时输入框上方回退成「选择工作区」） */
      workspaceExists(target: string): Promise<boolean>;
      /** 只写 provider 偏好（思考强度 / 激活模型），不重启 agent server */
      saveProviderPrefs(prefs: {
        providers?: Array<{ id: string; reasoningEffort?: string; enabled?: boolean }>;
        providerId?: string;
        /** 记忆总开关（实时生效走 /config/memory）：关掉后不蒸馏、不注入、不下发记忆工具 */
        memoryEnabled?: boolean;
        /** 自我学习开关（实时生效走 /config/learning） */
        selfLearning?: boolean;
        /** 供应商故障转移开关（实时生效走 /config/provider-fallback） */
        providerFallback?: boolean;
        /** 辅助任务模型 providerId（实时生效走 /config/aux-model）；null = 跟随主模型 */
        auxProviderId?: string | null;
        /** 网络代理模式（实时生效走 /config/proxy） */
        proxyMode?: "direct" | "system" | "manual";
        /** manual 模式下的代理地址 */
        proxyUrl?: string;
        /** 命令沙箱设置（实时生效走 PUT /config/sandbox） */
        sandbox?: {
          enabled?: boolean;
          mode?: "workspace-write";
          writableRoots?: string[];
          allowTemp?: boolean;
          grantTimeoutMs?: number;
          confirmDelete?: boolean;
        };
      }): Promise<Settings>;
      onEvent(listener: (event: MeowEvent) => void): () => void;
      /** 模型规则：主进程定期从 ZCode 内置配置同步（档位 / 上下文 / 输出 / 图片输入） */
      getModelProfiles(): Promise<ModelProfilesPayload | null>;
      onModelProfiles(listener: (payload: ModelProfilesPayload) => void): () => void;
      /** 第二路目录：models.dev（新模型靠它，ZCode 的表更新很慢） */
      getModelsDev(): Promise<ModelsDevPayload | null>;
      onModelsDev(listener: (payload: ModelsDevPayload) => void): () => void;

      /** 自绘标题栏的窗口操作 */
      minimizeWindow(): Promise<void>;
      /** 开始/结束窗口移动（拖动标题栏公告等自定义可拖区域时调用） */
      startWindowDrag(): Promise<boolean>;
      endWindowDrag(): Promise<boolean>;
      toggleMaximizeWindow(): Promise<boolean>;
      closeWindow(): Promise<void>;
      getWindowState(): Promise<{ isMaximized: boolean }>;
      onWindowStateChange(listener: (state: { isMaximized: boolean }) => void): () => void;

      /** 公告：当前公告（没有则为 null）与更新广播 */
      getAnnouncement(): Promise<AnnouncementPayload | null>;
      /** 关闭公告：主进程按 id 落盘，重启后仍保持关闭 */
      dismissAnnouncement(id: string): Promise<null>;
      onAnnouncement(listener: (payload: AnnouncementPayload | null) => void): () => void;

      /** 赞助者名单：当前缓存 / 主动刷新 / 更新广播 */
      getSponsors(): Promise<SponsorsPayload | null>;
      refreshSponsors(): Promise<SponsorsPayload | null>;
      onSponsors(listener: (payload: SponsorsPayload | null) => void): () => void;

      /** 轻量偏好：主题 / 关闭方式（只写盘，不重启 agent server；读取走 getSettings） */
      savePreferences(prefs: Partial<Preferences>): Promise<Preferences>;
      /** 轻量偏好已保存的广播（主窗口自身不依赖它） */
      onPreferencesChanged(listener: (prefs: Settings) => void): () => void;

      /** 通知里回复投递失败：把草稿还原进输入框并提示原因 */
      onNotificationReplyFailed(
        listener: (payload: { sessionId: string; text: string; error: string }) => void,
      ): () => void;
      /** 已导入的自定义字体（外观设置用） */
      listCustomFonts(): Promise<Array<{ family: string; url: string }>>;
      /** 弹系统对话框选字体文件并导入；family 为导入后的展示名 */
      importFont(): Promise<{ ok: boolean; canceled?: boolean; family?: string }>;
      /** 删除已导入的自定义字体 */
      removeCustomFont(family: string): Promise<{ ok: boolean }>;
      /** 导入一张或多张图片 / 视频到背景库；返回更新后的背景设置 */
      importWallpapers(kind: "image" | "video"): Promise<{
        ok: boolean;
        canceled?: boolean;
        error?: string;
        imported?: number;
        wallpaper?: WallpaperSettings | null;
      }>;
      /** 从背景库删掉一项（清记录 + 删文件） */
      removeWallpaper(fileName: string): Promise<{ ok: boolean; wallpaper?: WallpaperSettings | null }>;
      /** 保存视频壁纸首帧缩略图：下次启动先显示这一帧，避免开窗黑一段 */
      saveWallpaperThumbnail(
        fileName: string,
        dataUrl: string,
      ): Promise<{ ok: boolean; message?: string }>;
      /** 导出会话：主进程弹保存框 → 拉 server 内容 → 写盘；filePath 为最终落盘路径 */
      exportSession(payload: {
        filePath: string;
        title?: string;
        format?: "markdown" | "html" | "json";
        includeThinking?: boolean;
        includeTools?: boolean;
        inlineImages?: boolean;
      }): Promise<{ ok: boolean; canceled?: boolean; filePath?: string; bytes?: number; error?: string }>;
      /** 托盘菜单「设置…」触发，切到设置页 */
      onOpenSettings(listener: () => void): () => void;
      /** 推送最近会话给托盘菜单（主进程只做展示与分发；列表或当前会话变化时调用） */
      syncTraySessions(payload: {
        sessions: Array<{
          filePath: string;
          title: string | null;
          createdAt: string;
          messageCount: number;
        }>;
        activeFilePath: string | null;
        /** 当前会话 id：主进程据此判断「前台但看的是别的会话」时仍要弹通知 */
        activeSessionId?: string | null;
      }): Promise<{ ok: boolean }>;
      /** 托盘里点了某个会话（主进程已把窗口唤到前台）：切过去 */
      onTraySwitchSession(listener: (filePath: string) => void): () => void;
      /** 托盘里点了「新对话」 */
      onTrayNewSession(listener: () => void): () => void;
      /** 订阅就绪握手：主进程把窗口加载期间排队的托盘动作补发过来 */
      notifyTrayReady(): Promise<{ ok: boolean }>;

      /** 关闭确认（closeAction=ask）：主进程唤起自绘弹窗，选择回传主进程 */
      onCloseRequest(listener: () => void): () => void;
      respondClose(choice: "tray" | "quit" | "cancel", remember: boolean): Promise<void>;

      /** 应用信息（关于页） */
      getAppInfo(): Promise<AppInfo>;
      /** 商店版（MSIX）：更新由 Microsoft Store 接管，界面隐藏自动检查与手动检查入口 */
      readonly storeManaged: boolean;
      /** 检查更新：主进程请求 GitCode releases 并比较版本 */
      checkUpdate(): Promise<UpdateCheckResult>;
      /** 下载更新包（主进程流式下载） */
      downloadUpdate(payload: { url: string; fileName: string }): Promise<{ path: string; size: number }>;
      /** 打开已下载的安装包 */
      openInstaller(filePath: string): Promise<{ launched: boolean; quit: boolean }>;
      /** 下载进度 */
      onUpdateProgress(listener: (progress: UpdateProgress) => void): () => void;

      /** 内置 Godot MCP：选择工程目录 */
      godotMcpPickProject(): Promise<{ ok: boolean; path?: string }>;
      /** 内置 Godot MCP：选择 .NET 编辑器路径 */
      godotMcpPickEditor(): Promise<{ ok: boolean; path?: string }>;
      /** 内置 Godot MCP：检测工程/编辑器/SDK */
      godotMcpDetect(projectDir: string): Promise<GodotMcpDetectResult>;
      /** 内置 Godot MCP：安装 addon + 写端口/令牌/MCP 配置 */
      godotMcpInstall(projectDir: string): Promise<GodotMcpInstallResult>;
      /** 用 Custom 模式 + 强制 token 启动 Godot 编辑器 */
      godotMcpLaunch(projectDir: string): Promise<{ ok: boolean; pid?: number; message?: string; output?: string }>;
      /** 轮询本地 MCP 端点 */
      godotMcpWait(payload: { serverId: string; port: number; timeoutMs?: number }): Promise<{
        ok: boolean;
        status?: number;
        reason?: string;
        authMismatch?: boolean;
      }>;
      /** 移除 MeowCode 连接（可选同时从工程移除 addon） */
      godotMcpUninstall(payload: { projectDir: string; serverId: string; removeAddon?: boolean }): Promise<{
        ok: boolean;
        message?: string;
        removedEntry?: boolean;
      }>;
      godotMcpCancel(): Promise<{ ok: boolean }>;
      onGodotMcpProgress(listener: (progress: GodotMcpProgress) => void): () => void;

      /** 在资源管理器中打开目录（项目行菜单），返回错误信息或 null */
      openPath(target: string): Promise<string | null>;
      /** 系统「打开方式」应用选择器；返回错误信息或 null */
      openWith(target: string): Promise<string | null>;
      /** 扫描系统里能打开该文件的应用（Windows 注册表 + 图标） */
      detectOpenWith(target: string): Promise<{
        default: {
          name: string;
          exe: string;
          icon?: string | null;
          default?: boolean;
          recommended?: boolean;
        } | null;
        apps: Array<{
          name: string;
          exe: string;
          icon?: string | null;
          default?: boolean;
          recommended?: boolean;
        }>;
        /** Windows 资源管理器图标（data URL）；非 Windows 为 null */
        explorerIcon?: string | null;
      }>;
      /** 异步补全应用图标：exe 路径 → data URL / null */
      openWithIcons(exes: string[]): Promise<Record<string, string | null>>;
      /** 用检测到的具体应用打开文件 */
      openWithApp(exe: string, target: string): Promise<string | null>;
      /** 在系统文件管理器中定位文件 */
      showInFolder(target: string, workspace?: string): Promise<string | null>;
      /** 文件页签右键菜单：删除到回收站；返回错误信息或 null */
      workspaceTrash(relative: string): Promise<string | null>;
      /** 文件页签右键菜单：把复制过的文件粘贴到目标目录 */
      workspacePaste(
        sourceRelative: string,
        destDirRelative: string,
        copySuffix: string,
      ): Promise<{ ok: true; path: string } | { ok: false; error: string }>;
      /** 设置 → 存储：磁盘占用统计（字节；force 跳过快取缓存） */
      storageUsage(force?: boolean): Promise<{
        path: string;
        total: number;
        categories: {
          chats: number;
          subagents: number;
          archived: number;
          worktrees: number;
          other: number;
        };
      }>;
      /** 设置 → 工作树：托管的工作树列表 */
      worktreesList(): Promise<{
        root: string;
        defaultRoot: string;
        items: Array<{ name: string; path: string; createdAt: string }>;
      }>;
      /** 设置 → 工作树：删除一份托管工作树；返回错误信息或 null */
      worktreeDelete(target: string, referencedPaths: string[]): Promise<string | null>;
      /** 设置 → 连接：拼出可执行的 ssh 命令行 */
      sshCommand(
        connection: SshConnection,
      ): Promise<{ ok: true; command: string } | { ok: false; error: string }>;
      /** 设置 → 连接：无交互测试（BatchMode，仅密钥/Agent） */
      sshTest(connection: SshConnection): Promise<{ ok: boolean; error?: string }>;
      /** 设置 → 连接：选择私钥文件 */
      pickPrivateKey(): Promise<string | null>;
      /** 设置 → 使用统计：本地会话 usage 聚合（force 跳过快取缓存） */
      usageStats(force?: boolean): Promise<{
        totalTokens: number;
        inputTokens: number;
        outputTokens: number;
        cacheReadTokens: number;
        cacheWriteTokens: number;
        sessions: number;
        activeDays: number;
        streakDays: number;
        longestStreakDays: number;
        peakDailyTokens: number;
        longestChatMs: number;
        topModel: { model: string; tokens: number } | null;
        longestSession: { name: string; tokens: number; date: string } | null;
        activity: Array<{ date: string; tokens: number }>;
        daily: Array<{
          date: string;
          tokens: number;
          models: Array<{ model: string; tokens: number }>;
        }>;
        models: Array<{ model: string; tokens: number }>;
      }>;
      /** 用系统默认浏览器打开 http/https 链接 */
      openExternal(url: string): Promise<string | null>;

      /** 自动化（定时任务）：列表 / 保存 / 删除 / 启停 / 立即运行 / 打开历史会话 */
      listAutomations(): Promise<Automation[]>;
      saveAutomation(input: AutomationInput): Promise<Automation>;
      deleteAutomation(id: string): Promise<boolean>;
      toggleAutomation(id: string, enabled: boolean): Promise<Automation>;
      runAutomationNow(id: string): Promise<boolean>;
      openAutomationSession(sessionId: string): Promise<void>;
      /** 任意变更（含调度器触发/结算）后的全量广播：渲染层据此刷新列表 */
      onAutomationsChanged(listener: (list: Automation[]) => void): () => void;

      /** 终端（右侧面板终端页签） */
      /** 原生窗口标题跟随当前会话（任务栏 / Alt-Tab 用）；空串回退到应用名 */
      setWindowTitle(title: string): void;
      termCreate(options: {
        cwd?: string;
        cols: number;
        rows: number;
        command?: string;
      }): Promise<{ id: string; shell: string }>;
      termWrite(id: string, data: string): Promise<void>;
      termResize(id: string, cols: number, rows: number): Promise<void>;
      termKill(id: string): Promise<void>;
      termAttach(id: string): Promise<{
        id: string;
        shell: string;
        cwd: string;
        command: string | null;
        cols: number;
        rows: number;
        startedAt: string;
        data: string;
        offset: number;
        bufferStart: number;
        exited: boolean;
        code: number | null;
      } | null>;
      termRead(id: string, offset?: number): Promise<{
        id: string;
        data: string;
        offset: number;
        bufferStart: number;
        truncated: boolean;
        exited: boolean;
        code: number | null;
      } | null>;
      /** 主进程里还活着的 PTY（含 agent 后台任务），用于窗口重载后补列表 */
      termList(): Promise<
        Array<{
          id: string;
          shell: string;
          cwd: string;
          command: string | null;
          startedAt: string;
          exited: boolean;
          code: number | null;
        }>
      >;
      /** agent 启动后台任务：主进程请求打开/聚焦对应的终端页签 */
      onEnsureJobTab(listener: (payload: { id: string; command: string }) => void): () => void;
      onTermData(listener: (payload: { id: string; data: string }) => void): () => void;
      onTermExit(listener: (payload: { id: string; code: number }) => void): () => void;
    };
  }
}

export {};
