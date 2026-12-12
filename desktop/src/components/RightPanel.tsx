import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import {
  LuArrowLeft,
  LuArrowRight,
  LuClipboardList,
  LuFile,
  LuGlobe,
  LuLayoutGrid,
  LuListChecks,
  LuMessageSquare,
  LuPlus,
  LuPuzzle,
  LuRotateCw,
  LuSparkles,
  LuTerminal,
  LuUsers,
  LuX,
} from "react-icons/lu";
import type {
  ProviderSettings,
  SpeedSample,
  SubagentRun,
  TurnMetrics,
  WorkflowRoadmap,
} from "../api";
import { normalizeAddress } from "../panel/address";
import type { SideTab, SideTabOpen } from "../panel/useSideTabs";
import { FileIcon } from "./ui/FileIcon";
import { PluginPageIcon } from "../plugins/PluginPage";
import { PluginTabView } from "../plugins/PluginTabView";
import { BrowserTab } from "./panel/BrowserTab";
import { HomeTab } from "./panel/HomeTab";
import { PlanTab } from "./panel/PlanTab";
import { PluginFrameTab } from "./panel/PluginFrameTab";
import { ReviewTab } from "./panel/ReviewTab";
import { SideChatTab } from "./panel/SideChatTab";
import { SubagentTab } from "./panel/SubagentTab";
import { SubagentsTab } from "./panel/SubagentsTab";
import { TerminalTab } from "./panel/TerminalTab";
import { WorkspaceTab } from "./panel/WorkspaceTab";
import "./RightPanel.css";

/** 页签 id 可能含 `:`（如 plugin:xxx），转成合法的 DOM id */
const domSafe = (id: string) => id.replace(/[^A-Za-z0-9_-]/g, "_");
const tabDomId = (id: string) => `mc-rtp-tab-${domSafe(id)}`;
const panelDomId = (id: string) => `mc-rtp-panel-${domSafe(id)}`;

/** 页签图标 */
function tabIcon(tab: SideTab): ReactNode {
  switch (tab.kind) {
    case "home":
      return <LuLayoutGrid size={12} />;
    case "browser":
      return <LuGlobe size={12} />;
    case "workspace":
      return tab.path ? <FileIcon path={tab.path} size={12} /> : <LuFile size={12} />;
    case "review":
      return <LuListChecks size={12} />;
    case "plan":
      return <LuClipboardList size={12} />;
    case "sidechat":
      return <LuMessageSquare size={12} />;
    case "terminal":
      return <LuTerminal size={12} />;
    case "subagent":
      return <LuSparkles size={12} />;
    case "subagents":
      return <LuUsers size={12} />;
    case "plugin":
      return <LuPuzzle size={12} />;
    case "pluginview":
      return tab.icon ? (
        <PluginPageIcon icon={tab.icon} title={tab.title} size={12} />
      ) : (
        <LuPuzzle size={12} />
      );
  }
}

export function RightPanel({
  tabs,
  activeId,
  onActivate,
  onClose,
  onOpen,
  onOpenPalette,
  onOpenSearch,
  onOpenWorkspace,
  onOpenFile,
  onPatchTab,
  subagentRuns,
  onEnsureSubagent,
  onOpenSubagent,
  onStopSubagent,
  onContinueSubagent,
  onSteerSubagent,
  workspace,
  session,
  metrics,
  speedSamples,
  provider,
  providers,
  interjectMode,
  onManageModels,
  toolCount,
  planPath,
  planWriting,
  planDocVersion,
  roadmap,
}: {
  tabs: SideTab[];
  activeId: string;
  onActivate: (id: string) => void;
  onClose: (id: string) => void;
  onOpen: (request: SideTabOpen) => void;
  /** 打开文件快开面板（Ctrl+P） */
  onOpenPalette: () => void;
  /** 打开会话全文检索弹窗（Ctrl+K） */
  onOpenSearch: () => void;
  onOpenWorkspace: (cwd: string) => void;
  /** 在「文件」页签里选中文件（树点击 / 快开选中） */
  onOpenFile: (path: string) => void;
  /** 浏览器页签回写标题 / 地址 */
  onPatchTab: (id: string, patch: { title?: string; url?: string }) => void;
  /** 子 Agent 页签的实时状态（按 agentId） */
  subagentRuns: Record<string, SubagentRun>;
  onEnsureSubagent: (agentId: string) => void;
  onOpenSubagent: (agentId: string) => void;
  onStopSubagent: (agentId: string) => void;
  onContinueSubagent: (agentId: string, message: string) => Promise<void>;
  onSteerSubagent: (agentId: string, message: string) => Promise<void>;
  workspace?: string;
  session: { id: string; cwd: string } | null;
  /** 最近一次 AI 回合的响应统计（会话信息） */
  metrics: TurnMetrics | null;
  /** 实时生成速度曲线：最近若干次模型调用（时间正序） */
  speedSamples: SpeedSample[];
  provider?: ProviderSettings;
  /** 全部服务商（侧边聊天的模型选择用） */
  providers: ProviderSettings[];
  /** 打开 设置 → 模型（侧边聊天模型弹层的「管理模型」） */
  onManageModels: () => void;
  /** 插话方式：直接传给侧聊发送链路 */
  interjectMode?: "queue" | "steer";
  toolCount: number;
  /** 计划文档（工作区相对路径）与写入状态：计划页签据此预览 plans/ 下的 Markdown */
  planPath?: string | null;
  planWriting?: boolean;
  planDocVersion?: number;
  /** 治理 roadmap 快照（当前会话）；计划页签顶部展示 lanes 与 gate 状态 */
  roadmap?: WorkflowRoadmap | null;
}) {
  const { t } = useTranslation("chat");
  const activeTab = tabs.find((tab) => tab.id === activeId) ?? tabs[0];
  /** 顶部搜索栏只属于「新标签页」；其他页签各有自己的上下文 */
  const isHome = activeTab?.kind === "home";
  const [address, setAddress] = useState("");
  const tabsRef = useRef<HTMLDivElement | null>(null);
  const [tabsDragging, setTabsDragging] = useState(false);
  const tabsDragRef = useRef({
    active: false,
    startX: 0,
    startScroll: 0,
    moved: false,
  });
  const suppressTabsClickRef = useRef(false);

  // 滚轮横向滚动页签栏（原生滚动条已隐藏，普通竖向滚轮默认不会动它）
  useEffect(() => {
    const bar = tabsRef.current;
    if (!bar) return;
    const onWheel = (event: WheelEvent) => {
      if (bar.scrollWidth <= bar.clientWidth) return;
      const raw =
        Math.abs(event.deltaX) > Math.abs(event.deltaY) ? event.deltaX : event.deltaY;
      if (!raw) return;
      event.preventDefault();
      const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? bar.clientWidth : 1;
      bar.scrollLeft += raw * unit;
    };
    bar.addEventListener("wheel", onWheel, { passive: false });
    return () => bar.removeEventListener("wheel", onWheel);
  }, []);

  const startTabsDrag = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0 || event.pointerType !== "mouse") return;
    tabsDragRef.current = {
      active: true,
      startX: event.clientX,
      startScroll: event.currentTarget.scrollLeft,
      moved: false,
    };
    // 先不捕获指针：普通点击必须继续落到页签/新建按钮上。
    // 真正超过拖动阈值后才在 move 里捕获。
  };

  const moveTabsDrag = (event: ReactPointerEvent<HTMLDivElement>) => {
    const drag = tabsDragRef.current;
    if (!drag.active) return;
    const delta = event.clientX - drag.startX;
    if (!drag.moved && Math.abs(delta) < 5) return;
    if (!drag.moved) {
      drag.moved = true;
      setTabsDragging(true);
      event.currentTarget.setPointerCapture(event.pointerId);
    }
    event.currentTarget.scrollLeft = drag.startScroll - delta;
    event.preventDefault();
  };

  const endTabsDrag = (event: ReactPointerEvent<HTMLDivElement>) => {
    const drag = tabsDragRef.current;
    if (!drag.active) return;
    drag.active = false;
    if (drag.moved) {
      suppressTabsClickRef.current = true;
      // 指针在非按钮区域松开时不会有 click；下一拍自动复位，避免吞掉后续正常点击
      window.setTimeout(() => {
        suppressTabsClickRef.current = false;
      }, 0);
    }
    setTabsDragging(false);
    try {
      event.currentTarget.releasePointerCapture(event.pointerId);
    } catch {
      // 指针已释放
    }
  };

  /** 拖动结束后浏览器仍会补一次 click：吃掉它，避免误切换/误关闭页签。 */
  const handleTabsClickCapture = (event: ReactMouseEvent<HTMLDivElement>) => {
    if (!suppressTabsClickRef.current) return;
    suppressTabsClickRef.current = false;
    event.preventDefault();
    event.stopPropagation();
  };

  /**
   * 页签栏的方向键：左右在页签间移动焦点，Home / End 跳首尾。
   * 只移焦点不切换（手动激活）—— 页签内容有浏览器/终端这类重资源，
   * 箭头扫过就加载会很难受；Enter / Space 由按钮自己处理。
   */
  const handleTabsKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
    const buttons = Array.from(
      tabsRef.current?.querySelectorAll<HTMLButtonElement>(".mc-rtp__tabmain") ?? [],
    );
    if (!buttons.length) return;
    const current = buttons.findIndex((button) => button === document.activeElement);
    const next =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? buttons.length - 1
          : event.key === "ArrowRight"
            ? (current + 1) % buttons.length
            : (current - 1 + buttons.length) % buttons.length;
    event.preventDefault();
    buttons[next]?.focus();
  };

  /** 新标签页的搜索栏提交：新开浏览器页签（地址栏随后由浏览器页签自带） */
  const submitAddress = () => {
    const value = address.trim();
    if (!value) return;
    setAddress("");
    onOpen({ kind: "browser", url: normalizeAddress(value) });
  };

  const handleBrowserMeta = useCallback(
    (id: string, meta: { title?: string; url?: string }) => {
      onPatchTab(id, meta);
    },
    [onPatchTab],
  );

  return (
    <aside className="mc-panel mc-panel--inspector mc-rtp">
      {/* 页签栏：滚轮横滚 + 按住拖动滚动 */}
      <div
        ref={tabsRef}
        className="mc-rtp__tabs"
        role="tablist"
        aria-label={t("rightPanel.tabsAria")}
        data-dragging={tabsDragging ? "true" : undefined}
        onKeyDown={handleTabsKeyDown}
        onPointerDown={startTabsDrag}
        onPointerMove={moveTabsDrag}
        onPointerUp={endTabsDrag}
        onPointerCancel={endTabsDrag}
        onPointerLeave={() => {
          // 没达到拖动阈值就移出：取消这次候选拖动，不影响按钮点击
          if (!tabsDragRef.current.moved) tabsDragRef.current.active = false;
        }}
        onClickCapture={handleTabsClickCapture}
      >
        {tabs.map((tab) => (
          <div
            key={tab.id}
            className="mc-rtp__tab"
            data-active={tab.id === activeId}
            data-tab={tab.kind}
            role="presentation"
            onMouseDown={(event) => {
              // 中键按在标签上会触发 Chromium 自动滚动；先按住默认行为
              if (event.button === 1) event.preventDefault();
            }}
            onAuxClick={(event) => {
              if (event.button !== 1 || tab.kind === "home") return;
              event.preventDefault();
              onClose(tab.id);
            }}
          >
            <button
              type="button"
              className="mc-rtp__tabmain"
              id={tabDomId(tab.id)}
              role="tab"
              aria-selected={tab.id === activeId}
              aria-controls={panelDomId(tab.id)}
              // roving tabindex：整个页签栏只占一个 Tab 停靠点，方向键在页签间移动
              tabIndex={tab.id === activeId ? 0 : -1}
              title={tab.title}
              onClick={() => onActivate(tab.id)}
            >
              <span className="mc-rtp__tabicon">{tabIcon(tab)}</span>
              <span className="mc-rtp__tabtitle mc-truncate">{tab.title}</span>
            </button>
            {tab.kind !== "home" ? (
              <button
                type="button"
                className="mc-rtp__tabclose"
                aria-label={t("rightPanel.closeTab")}
                onClick={() => onClose(tab.id)}
              >
                <LuX size={12} />
              </button>
            ) : null}
          </div>
        ))}
        <button type="button" className="mc-rtp__tabadd" aria-label={t("rightPanel.newTab")} onClick={() => onActivate("home")}>
          <LuPlus size={14} />
        </button>
      </div>

      {/* 工具栏：只有新标签页有 */}
      {isHome ? (
        <div className="mc-rtp__toolbar">
          <button type="button" className="mc-rtp__navbtn" aria-label={t("rightPanel.back")} disabled>
            <LuArrowLeft size={14} />
          </button>
          <button type="button" className="mc-rtp__navbtn" aria-label={t("rightPanel.forward")} disabled>
            <LuArrowRight size={14} />
          </button>
          <button type="button" className="mc-rtp__navbtn" aria-label={t("rightPanel.reload")} disabled>
            <LuRotateCw size={13} />
          </button>
          <input
            className="mc-rtp__address"
            value={address}
            placeholder={t("rightPanel.addressPlaceholder")}
            onChange={(event) => setAddress(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") submitAddress();
            }}
          />
        </div>
      ) : null}

      {/* 内容：页签常挂载，非激活隐藏（webview / 终端保活） */}
      <div className="mc-rtp__body" data-home={isHome}>
        {tabs.map((tab) => (
          <div
            key={tab.id}
            className="mc-rtp__tabbody"
            data-kind={tab.kind}
            data-hidden={tab.id !== activeId}
            id={panelDomId(tab.id)}
            role="tabpanel"
            aria-labelledby={tabDomId(tab.id)}
          >
            {tab.kind === "home" ? (
              <HomeTab
                onOpen={onOpen}
                onOpenPalette={onOpenPalette}
                onOpenSearch={onOpenSearch}
                onOpenWorkspace={onOpenWorkspace}
                workspace={workspace}
                session={session}
                metrics={metrics}
                speedSamples={speedSamples}
                provider={provider}
                toolCount={toolCount}
              />
            ) : tab.kind === "review" ? (
              <ReviewTab sessionId={session?.id} />
            ) : tab.kind === "plan" ? (
              <PlanTab
                path={planPath}
                writing={planWriting}
                version={planDocVersion}
                workspace={workspace}
                roadmap={roadmap}
              />
            ) : tab.kind === "workspace" ? (
              <WorkspaceTab file={tab.path} workspace={workspace} onSelect={onOpenFile} />
            ) : tab.kind === "browser" ? (
              <BrowserTab tabId={tab.id} url={tab.url} onMeta={handleBrowserMeta} />
            ) : tab.kind === "terminal" ? (
              <TerminalTab active={tab.id === activeId} cwd={workspace} termId={tab.termId} />
            ) : tab.kind === "subagents" ? (
              <SubagentsTab
                runs={Object.values(subagentRuns).filter(
                  (run) => run.parentSessionId === session?.id,
                )}
                onOpen={onOpenSubagent}
                onStop={onStopSubagent}
              />
            ) : tab.kind === "subagent" ? (
              <SubagentTab
                agentId={tab.agentId}
                run={subagentRuns[tab.agentId]}
                onEnsure={onEnsureSubagent}
                onStop={onStopSubagent}
                onContinue={onContinueSubagent}
                onSteer={onSteerSubagent}
                onOpenFile={onOpenFile}
              />
            ) : tab.kind === "plugin" ? (
              <PluginFrameTab
                pluginId={tab.pluginId}
                active={tab.id === activeId}
                sessionId={session?.id}
              />
            ) : tab.kind === "pluginview" ? (
              <PluginTabView
                pluginId={tab.pluginId}
                tabId={tab.tabId}
                sessionId={session?.id}
                workspace={workspace}
              />
            ) : (
              <SideChatTab
                interjectMode={interjectMode}
                active={tab.id === activeId}
                cwd={workspace}
                providers={providers}
                activeProviderId={provider?.id ?? ""}
                onManageModels={onManageModels}
                onOpenFile={onOpenFile}
              />
            )}
          </div>
        ))}
      </div>
    </aside>
  );
}
