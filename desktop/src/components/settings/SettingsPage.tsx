import { Fragment, useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import {
  LuArchive,
  LuBrain,
  LuCable,
  LuChartColumn,
  LuFolder,
  LuGitFork,
  LuGlobe,
  LuHardDrive,
  LuHistory,
  LuImport,
  LuInfo,
  LuKeyboard,
  LuListChecks,
  LuPalette,
  LuBoxes,
  LuSettings,
  LuShield,
  LuShieldCheck,
  LuSparkles,
  LuUsers,
  LuWebhook,
} from "react-icons/lu";
import {
  setInstructionSettings,
  type AppInfo,
  type Preferences,
  type ProviderSettings,
  type SessionSummary,
  type Settings,
  type SshConnection,
  type ThemePalette,
  type UpdateInfo,
  type WallpaperKind,
  type WallpaperSettings,
} from "../../api";
import { AboutSection } from "./AboutSection";
import { AgentSettingsSection } from "./AgentSettingsSection";
import { AppearanceSection } from "./AppearanceSection";
import { ApprovalsSection } from "./ApprovalsSection";
import { ArchiveSection } from "./ArchiveSection";
import { ConnectionsSection } from "./ConnectionsSection";
import { DataImportSection } from "./DataImportSection";
import { GeneralSection } from "./GeneralSection";
import { HooksSection } from "./HooksSection";
import { LearningSection } from "./LearningSection";
import { MemorySection } from "./MemorySection";
import { ModelsSection } from "./ModelsSection";
import { ProjectsSection } from "./ProjectsSection";
import { RewindSection } from "./RewindSection";
import { RulesSection } from "./RulesSection";
import { SandboxSection } from "./SandboxSection";
import { ShortcutsSection } from "./ShortcutsSection";
import { StorageSection } from "./StorageSection";
import { UsageStatsSection } from "./UsageStatsSection";
import { WebSearchSection } from "./WebSearchSection";
import { WorktreeSection } from "./WorktreeSection";
import "./SettingsPage.css";

import { LuPuzzle } from "react-icons/lu";
import { PluginContribution, PluginWrap } from "../../plugins/PluginSlot";
import { usePluginSlot } from "../../plugins/runtime";

export type CoreSettingsSectionId =
  | "general"
  | "appearance"
  | "shortcuts"
  | "projects"
  | "worktree"
  | "rewind"
  | "rules"
  | "approvals"
  | "hooks"
  | "sandbox"
  | "dataImport"
  | "storage"
  | "connections"
  | "usage"
  | "agents"
  | "webSearch"
  | "models"
  | "memory"
  | "learning"
  | "archive"
  | "about";

/** 插件贡献的分区 id：plugin:<pluginId>:<entryId>。 */
export type SettingsSectionId = CoreSettingsSectionId | `plugin:${string}`;

/** 表里只存 key：模块顶层调 t() 会在 import 期求值，切语言不刷新。 */
const SECTIONS: Array<{
  id: CoreSettingsSectionId;
  labelKey: string;
  icon: typeof LuSettings;
  divider?: boolean;
  /** 实验性分区：导航里挂一个小标记，避免用户以为它是稳定能力 */
  beta?: boolean;
}> = [
  { id: "general", labelKey: "sections.general", icon: LuSettings },
  { id: "appearance", labelKey: "sections.appearance", icon: LuPalette },
  { id: "shortcuts", labelKey: "sections.shortcuts", icon: LuKeyboard },
  { id: "projects", labelKey: "sections.projects", icon: LuFolder },
  { id: "storage", labelKey: "sections.storage", icon: LuHardDrive },
  { id: "connections", labelKey: "sections.connections", icon: LuCable },
  { id: "usage", labelKey: "sections.usage", icon: LuChartColumn },
  { id: "agents", labelKey: "sections.agents", icon: LuUsers },
  { id: "models", labelKey: "sections.models", icon: LuBoxes, divider: true },
  { id: "webSearch", labelKey: "sections.webSearch", icon: LuGlobe },
  { id: "memory", labelKey: "sections.memory", icon: LuBrain },
  { id: "learning", labelKey: "sections.learning", icon: LuSparkles, beta: true },
  { id: "archive", labelKey: "sections.archive", icon: LuArchive },
  { id: "worktree", labelKey: "sections.worktree", icon: LuGitFork },
  { id: "rewind", labelKey: "sections.rewind", icon: LuHistory },
  { id: "rules", labelKey: "sections.rules", icon: LuListChecks },
  { id: "approvals", labelKey: "sections.approvals", icon: LuShieldCheck },
  { id: "hooks", labelKey: "sections.hooks", icon: LuWebhook },
  { id: "sandbox", labelKey: "sections.sandbox", icon: LuShield, beta: true },
  { id: "dataImport", labelKey: "sections.dataImport", icon: LuImport },
  { id: "about", labelKey: "sections.about", icon: LuInfo, divider: true },
];

/**
 * 设置页导航栏 —— 放在 AppShell 的 conversations 槽位，即「对话列表」的位置。
 * 设置视图下对话列表与右侧检查器都不渲染，内容面板整个让给设置正文。
 */
export function SettingsNav({
  section,
  onSection,
}: {
  section: SettingsSectionId;
  onSection: (id: SettingsSectionId) => void;
}) {
  const { t } = useTranslation("settings");
  const pluginSections = usePluginSlot("settings.sections");
  /**
   * 导航项之间用上下方向键移动焦点，Home / End 跳首尾。
   * 只移焦点不切换：22 个分区里切一次要重渲染整块正文，箭头扫过就切换太吵。
   */
  const handleNavKeyDown = (event: ReactKeyboardEvent<HTMLUListElement>) => {
    if (!["ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) return;
    const items = Array.from(
      event.currentTarget.querySelectorAll<HTMLButtonElement>(".mc-settings__navitem"),
    );
    if (!items.length) return;
    const current = items.findIndex((item) => item === document.activeElement);
    const next =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? items.length - 1
          : event.key === "ArrowDown"
            ? (current + 1) % items.length
            : (current - 1 + items.length) % items.length;
    event.preventDefault();
    items[next]?.focus();
  };
  return (
    <nav className="mc-panel mc-panel--conversations mc-settings__nav" aria-label={t("nav.ariaLabel")}>
      <h1 className="mc-settings__heading">{t("nav.heading")}</h1>
      <ul className="mc-settings__navlist" onKeyDown={handleNavKeyDown}>
        {SECTIONS.map((item) => (
          <Fragment key={item.id}>
            {item.divider ? <li className="mc-settings__navdivider" role="presentation" /> : null}
            <li>
              <button
                type="button"
                className="mc-settings__navitem"
                data-active={section === item.id}
                aria-current={section === item.id ? "page" : undefined}
                onClick={() => onSection(item.id)}
              >
                <item.icon size={15} />
                {t(item.labelKey)}
                {item.beta ? <span className="mc-settings__navbeta">BETA</span> : null}
              </button>
            </li>
          </Fragment>
        ))}
        {pluginSections.map((contribution) => {
          const id = `plugin:${contribution.pluginId}:${contribution.entry.id}` as SettingsSectionId;
          return (
            <li key={id}>
              <button
                type="button"
                className="mc-settings__navitem"
                data-active={section === id}
                aria-current={section === id ? "page" : undefined}
                onClick={() => onSection(id)}
              >
                <LuPuzzle size={15} />
                {contribution.entry.title ?? contribution.entry.id}
              </button>
            </li>
          );
        })}
      </ul>
    </nav>
  );
}

/** 设置页正文 —— 占据主内容面板（对话视图里是 header + 消息 + 输入区的那块）。 */
export function SettingsBody({
  section,
  settings: _settings,
  preferences,
  themePalette,
  appInfo,
  providers,
  activeProviderId,
  effort,
  turnRunning,
  sessions,
  archivedSessions,
  workspace,
  projects,
  activeProject,
  projectNames,
  onAddProject,
  onRenameProject,
  onRemoveProject,
  onRemoveProjects,
  onUnarchiveSession,
  onDeleteArchivedSession,
  onDeleteAllArchived,
  onDeleteSessions,
  onOpenSection,
  onConnectSsh,
  onSavePreferences,
  onSaveProviders,
  onToggleProvider,
  onChangeEffort,
  updateRelease,
  onUpdateDiscovered,
  onOpenUpdate,
  fontFamily,
  codeFontFamily,
  customFonts,
  onFontChange,
  onCodeFontChange,
  onImportFont,
  onRemoveFont,
  wallpaper,
  onImportWallpaper,
  onRemoveWallpaper,
  onWallpaperChange,
  onToast,
  onReloadSessions,
}: {
  section: SettingsSectionId;
  settings: Settings | null;
  preferences: Preferences;
  /**
   * 当前实际生效的配色（App 的 themePalette）。
   * 不用 preferences.palette：那是落盘回执，读它会让选中态比界面慢一拍，
   * 回执里漏字段时更会「界面换了、选中态不动」。
   */
  themePalette: ThemePalette;
  appInfo: AppInfo | null;
  providers: ProviderSettings[];
  activeProviderId: string;
  effort: string;
  /** 任意会话有回合在跑：保存模型会重启 agent 服务，需要确认 */
  turnRunning: boolean;
  /** 会话列表（用于把归档路径还原成可读条目） */
  sessions: SessionSummary[];
  archivedSessions: string[];
  /** 当前工作区（会话 cwd 优先）：记忆分区里「项目记忆」跟随它 */
  workspace: string | null;
  /** 已添加的项目（工作区）列表 */
  projects: string[];
  /** 当前项目（会话 cwd 优先，其次默认工作区） */
  activeProject: string;
  projectNames: Record<string, string>;
  onAddProject: () => void;
  /** 只改显示名；空名恢复文件夹名 */
  onRenameProject: (cwd: string, name: string) => void;
  /** 只从列表隐藏，不删除会话与磁盘文件 */
  onRemoveProject: (cwd: string) => void;
  /** 批量移除：一次写入 */
  onRemoveProjects?: (cwds: string[]) => void;
  onUnarchiveSession: (filePath: string) => void;
  /** 删除单个归档会话（文件一起删） */
  onDeleteArchivedSession: (filePath: string) => void;
  /** 删除全部归档会话（文件一起删） */
  onDeleteAllArchived: () => void;
  /** 删除任意会话文件（存储页的「清理旧聊天」用，返回真正删掉的路径） */
  onDeleteSessions: (filePaths: string[]) => Promise<string[]>;
  /** 设置分区内跳转（存储页的管理入口跳到工作树 / 归档） */
  onOpenSection: (section: SettingsSectionId) => void;
  /** 设置 → 连接：打开一条 SSH 终端 */
  onConnectSsh: (connection: SshConnection) => void;
  onSavePreferences: (prefs: Partial<Preferences>) => void;
  onSaveProviders: (providers: ProviderSettings[], activeId?: string) => void;
  /** 启用/停用单个模型：轻量保存，不重启 agent server */
  onToggleProvider: (providerId: string, enabled: boolean) => void;
  onChangeEffort: (providerId: string, value: string) => void;
  /** 已发现的新版本（App 启动静默检查的结果，关于页按钮据此变样） */
  updateRelease: UpdateInfo | null;
  /** 关于页手动检查发现新版本：只记录，不弹窗 */
  onUpdateDiscovered: (release: UpdateInfo) => void;
  /** 打开更新弹窗（下载 + 安装） */
  onOpenUpdate: () => void;
  /** 界面字体（空串 = 默认 MiSans） */
  fontFamily: string;
  /** 代码字体（空串 = 默认等宽栈） */
  codeFontFamily: string;
  /** 已导入的自定义字体展示名 */
  customFonts: string[];
  onFontChange: (value: string) => void;
  onCodeFontChange: (value: string) => void;
  /** 导入字体文件；返回导入后的展示名（取消/失败返回 null） */
  onImportFont: () => Promise<string | null>;
  /** 删除已导入的字体；删除成功返回 true（当前选中的字体被删时外观页自行重置） */
  onRemoveFont: (family: string) => Promise<boolean>;
  /** 自定义背景（外观页用）；null = 无背景 */
  wallpaper: WallpaperSettings | null;
  onImportWallpaper: (kind: WallpaperKind) => void;
  onRemoveWallpaper: (fileName: string) => void;
  onWallpaperChange: (patch: Partial<WallpaperSettings>) => void;
  /** 右上角轻提示（如「已是最新版本」） */
  onToast: (text: string) => void;
  /** 数据导入落盘后刷新会话列表（导入的摘要会话要立刻出现在侧栏） */
  onReloadSessions: () => void;
}) {
  const pluginSections = usePluginSlot("settings.sections");
  const bodyRef = useRef<HTMLDivElement>(null);
  const scrollIdleRef = useRef<number | null>(null);
  /*
   * 滚动期间给正文挂 data-scrolling：CSS 会把列表行的 hover 过渡暂时改瞬切。
   * 指针压在页面上滚动时，模型行会逐张从光标下经过，每张都会开局一次 160ms
   * 底色过渡 —— 滚动时等于连环重绘（与 ProviderPickerDialog 同一套处理）。
   */
  useEffect(() => {
    const el = bodyRef.current;
    if (!el) return;
    const markScrolling = () => {
      if (el.dataset.scrolling !== "true") el.dataset.scrolling = "true";
      if (scrollIdleRef.current !== null) window.clearTimeout(scrollIdleRef.current);
      scrollIdleRef.current = window.setTimeout(() => {
        scrollIdleRef.current = null;
        delete el.dataset.scrolling;
      }, 140);
    };
    el.addEventListener("wheel", markScrolling, { passive: true });
    el.addEventListener("scroll", markScrolling, { passive: true });
    return () => {
      el.removeEventListener("wheel", markScrolling);
      el.removeEventListener("scroll", markScrolling);
      if (scrollIdleRef.current !== null) window.clearTimeout(scrollIdleRef.current);
    };
  }, []);
  const updateInstructionSettings = async (
    patch: Partial<Pick<Preferences, "includeAgentsMd" | "includeClaudeMd">>,
  ) => {
    try {
      await setInstructionSettings(patch);
      onSavePreferences(patch);
    } catch (error) {
      onToast(error instanceof Error ? error.message : String(error));
    }
  };

  const body: Record<CoreSettingsSectionId, ReactNode> = {
    general: (
      <GeneralSection
        closeAction={preferences.closeAction}
        onCloseAction={(value) => onSavePreferences({ closeAction: value })}
        language={preferences.language ?? "system"}
        onLanguage={(value) => onSavePreferences({ language: value })}
        speechStyle={preferences.speechStyle ?? "normal"}
        onSpeechStyleChange={(value) => onSavePreferences({ speechStyle: value })}
        progressPillDismiss={preferences.progressPillDismiss ?? "commit"}
        onProgressPillDismissChange={(value) => onSavePreferences({ progressPillDismiss: value })}
        silentUpdate={preferences.silentUpdate ?? true}
        onSilentUpdateChange={(value) => onSavePreferences({ silentUpdate: value })}
        notifications={preferences.notifications ?? true}
        onNotificationsChange={(value) => onSavePreferences({ notifications: value })}
        announcements={preferences.announcements ?? true}
        onAnnouncementsChange={(value) => onSavePreferences({ announcements: value })}
        showViewTabs={preferences.showViewTabs ?? true}
        onShowViewTabsChange={(value) => onSavePreferences({ showViewTabs: value })}
        navAudioPulse={preferences.navAudioPulse ?? false}
        onNavAudioPulseChange={(value) => onSavePreferences({ navAudioPulse: value })}
        nextPromptSuggestions={preferences.nextPromptSuggestions ?? false}
        onNextPromptSuggestionsChange={(value) =>
          onSavePreferences({ nextPromptSuggestions: value })
        }
        botContributor={preferences.botContributor ?? false}
        onBotContributorChange={(value) => onSavePreferences({ botContributor: value })}
        defaultPermissionMode={preferences.defaultPermissionMode ?? "auto"}
        onDefaultPermissionModeChange={(value) =>
          onSavePreferences({ defaultPermissionMode: value })
        }
        interjectMode={preferences.interjectMode ?? "queue"}
        onInterjectModeChange={(value) => onSavePreferences({ interjectMode: value })}
        providers={providers}
        onToast={onToast}
      />
    ),
    appearance: (
      <AppearanceSection
        preference={preferences.theme}
        onPreference={(value) => onSavePreferences({ theme: value })}
        palette={themePalette}
        onPalette={(value) => onSavePreferences({ palette: value })}
        fontFamily={fontFamily}
        codeFontFamily={codeFontFamily}
        customFonts={customFonts}
        onFontChange={onFontChange}
        onCodeFontChange={onCodeFontChange}
        onImportFont={onImportFont}
        onRemoveFont={onRemoveFont}
        wallpaper={wallpaper}
        onImportWallpaper={onImportWallpaper}
        onRemoveWallpaper={onRemoveWallpaper}
        onWallpaperChange={onWallpaperChange}
      />
    ),
    shortcuts: <ShortcutsSection />,
    projects: (
      <ProjectsSection
        projects={projects}
        activeProject={activeProject}
        projectNames={projectNames}
        onAddProject={onAddProject}
        onRenameProject={onRenameProject}
        onRemoveProject={onRemoveProject}
        onRemoveProjects={onRemoveProjects}
      />
    ),
    worktree: (
      <WorktreeSection
        fetchUpstream={preferences.worktreeFetchUpstream ?? false}
        onFetchUpstreamChange={(value) =>
          onSavePreferences({ worktreeFetchUpstream: value })
        }
        autoCleanup={preferences.worktreeAutoCleanup ?? true}
        onAutoCleanupChange={(value) =>
          onSavePreferences({ worktreeAutoCleanup: value })
        }
        maxKeep={preferences.worktreeMaxKeep ?? 15}
        onMaxKeepChange={(value) => onSavePreferences({ worktreeMaxKeep: value })}
        root={preferences.worktreeRoot ?? ""}
        onRootChange={(value) => onSavePreferences({ worktreeRoot: value })}
        confirmDelete={preferences.worktreeConfirmDelete ?? true}
        onConfirmDeleteChange={(value) =>
          onSavePreferences({ worktreeConfirmDelete: value })
        }
        sessions={sessions}
        onToast={onToast}
      />
    ),
    rewind: (
      <RewindSection
        enabled={preferences.rewindSnapshots ?? true}
        onEnabledChange={(value) => onSavePreferences({ rewindSnapshots: value })}
        keepCheckpoints={preferences.rewindKeepCheckpoints ?? 120}
        onKeepCheckpointsChange={(value) =>
          onSavePreferences({ rewindKeepCheckpoints: value })
        }
        maxTotalMb={preferences.rewindMaxTotalMb ?? 512}
        onMaxTotalMbChange={(value) => onSavePreferences({ rewindMaxTotalMb: value })}
      />
    ),
    rules: (
      <RulesSection
        workspace={workspace}
        includeAgentsMd={preferences.includeAgentsMd ?? true}
        onIncludeAgentsMdChange={(value) =>
          void updateInstructionSettings({ includeAgentsMd: value })
        }
        includeClaudeMd={preferences.includeClaudeMd ?? true}
        onIncludeClaudeMdChange={(value) =>
          void updateInstructionSettings({ includeClaudeMd: value })
        }
        onToast={onToast}
      />
    ),
    hooks: <HooksSection turnRunning={turnRunning} onToast={onToast} />,
    approvals: <ApprovalsSection workspace={workspace} onToast={onToast} />,
    sandbox: <SandboxSection onToast={onToast} />,
    dataImport: <DataImportSection onToast={onToast} onImported={onReloadSessions} />,
    models: (
      <ModelsSection
        providers={providers}
        activeProviderId={activeProviderId}
        effort={effort}
        turnRunning={turnRunning}
        onChange={onSaveProviders}
        onChangeEffort={onChangeEffort}
        onToggleProvider={onToggleProvider}
      />
    ),
    memory: <MemorySection workspace={workspace} onToast={onToast} />,
    learning: <LearningSection onToast={onToast} />,
    archive: (
      <ArchiveSection
        sessions={sessions}
        archivedSessions={archivedSessions}
        onUnarchive={onUnarchiveSession}
        onDelete={onDeleteArchivedSession}
        onDeleteAll={onDeleteAllArchived}
      />
    ),
    storage: (
      <StorageSection
        sessions={sessions}
        archivedSessions={archivedSessions}
        onDeleteSessions={onDeleteSessions}
        onOpenSection={onOpenSection}
        onToast={onToast}
      />
    ),
    connections: (
      <ConnectionsSection
        connections={_settings?.sshConnections ?? []}
        onChange={(list) => onSavePreferences({ sshConnections: list })}
        onConnect={onConnectSsh}
        onToast={onToast}
      />
    ),
    usage: <UsageStatsSection />,
    agents: (
      <AgentSettingsSection
        workspace={workspace ?? undefined}
        limits={preferences.agentProfileLimits ?? {}}
        onLimitsChange={(limits) => onSavePreferences({ agentProfileLimits: limits })}
        onToast={onToast}
      />
    ),
    webSearch: (
      <WebSearchSection
        searchProvider={preferences.webSearchProvider ?? "auto"}
        onSearchProviderChange={(value) => onSavePreferences({ webSearchProvider: value })}
        fetchProvider={preferences.webFetchProvider ?? "auto"}
        onFetchProviderChange={(value) => onSavePreferences({ webFetchProvider: value })}
        sendOriginalQuestion={preferences.webSearchSendOriginalQuestion ?? true}
        onSendOriginalQuestionChange={(value) =>
          onSavePreferences({ webSearchSendOriginalQuestion: value })
        }
        hasDeepseekApiKey={_settings?.hasWebDeepseekApiKey ?? false}
        onSaveDeepseekApiKey={(value) =>
          onSavePreferences({ webDeepseekApiKey: value })
        }
      />
    ),
    about: (
      <AboutSection
        appInfo={appInfo}
        updateRelease={updateRelease}
        onUpdateDiscovered={onUpdateDiscovered}
        onOpenUpdate={onOpenUpdate}
        onToast={onToast}
      />
    ),
  };

  // 插件分区：plugin:<pluginId>:<entryId>，按 id 精确取一条贡献
  const pluginContribution = (() => {
    if (!section.startsWith("plugin:")) return null;
    const rest = section.slice("plugin:".length);
    const separator = rest.indexOf(":");
    if (separator <= 0) return null;
    const pluginId = rest.slice(0, separator);
    const entryId = rest.slice(separator + 1);
    return (
      pluginSections.find(
        (contribution) =>
          contribution.pluginId === pluginId && contribution.entry.id === entryId,
      ) ?? null
    );
  })();

  return (
    <PluginWrap name="settings.view" props={{ section }}>
      <div className="mc-settings__body" ref={bodyRef}>
        {pluginContribution ? (
          <PluginContribution contribution={pluginContribution} props={{}} />
        ) : (
          body[section as CoreSettingsSectionId]
        )}
      </div>
    </PluginWrap>
  );
}
