import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuPlus } from "react-icons/lu";
import {
  api,
  type ChatMessage,
  type ContextUsage,
  type PlanState,
  type ProviderSettings,
  type QueuedPrompt,
  type SessionMode,
  type TimelineItem,
  type TimelineTool,
} from "../../api";
import { ApprovalDialog } from "../ApprovalDialog";
import { ContextWarningBanner } from "../ContextWarningBanner";
import { Composer, type ComposerImage, type PermissionMode } from "../Composer";
import { MessageList } from "../MessageList";
import {
  clearRunningCompaction,
  markCompactionCompleted,
  markCompactionStarted,
  timelineFromHistory,
} from "../../timeline";
import "./SideChatTab.css";

let sideItemSeq = 0;
function nextSideKey(prefix: string): string {
  sideItemSeq += 1;
  return `side-${prefix}-${sideItemSeq}`;
}

/**
 * 侧边聊天页签：与主聊天完全同款——相同的消息卡片（思考/工具/错误）、计划悬浮胶囊、
 * 压缩横幅、完整 Composer（模型选择、思考档位、权限、上下文占用与压缩）。
 * 会话跑在服务端独立 runtime 上（/side/*），事件按自己的 sessionId 过滤。
 */
export function SideChatTab({
  active,
  cwd,
  providers,
  activeProviderId,
  interjectMode,
  onManageModels,
  onOpenFile,
}: {
  active: boolean;
  /** 插话方式：steer = 回合进行中发送直接中止当前对话 */
  interjectMode?: "queue" | "steer";
  cwd?: string;
  providers: ProviderSettings[];
  /** 主会话当前选择的模型：新建侧边会话时默认跟随 */
  activeProviderId: string;
  /** 打开 设置 → 模型（模型弹层底部「管理模型」） */
  onManageModels: () => void;
  /** read_file 工具行点击 → 右侧「文件」页签打开 */
  onOpenFile?: (path: string) => void;
}) {
  const { t } = useTranslation("panel");
  const [sideId, setSideId] = useState<string | null>(null);
  const [providerId, setProviderId] = useState("");
  const [sideEffort, setSideEffort] = useState("");
  const [permissionMode, setPermissionMode] = useState<PermissionMode>("auto");
  /** 会话模式（plan / goal）与主对话各自独立 */
  const [chatMode, setChatMode] = useState<SessionMode>("default");
  /** 计划文档路径：非空时 Composer 顶部显示确认面板 */
  const [planDocPath, setPlanDocPath] = useState<string | null>(null);
  /** 事件回调里读当前模式（闭包里的 chatMode 会过期） */
  const chatModeRef = useRef<SessionMode>("default");
  useEffect(() => {
    chatModeRef.current = chatMode;
  }, [chatMode]);
  const [recoveredPrompts, setRecoveredPrompts] = useState<QueuedPrompt[]>([]);
  const [timeline, setTimeline] = useState<TimelineItem[]>([]);
  const [plan, setPlan] = useState<PlanState | null>(null);
  const [compacting, setCompacting] = useState(false);
  const [contextUsage, setContextUsage] = useState<ContextUsage | null>(null);
  const [contextWarningDismissed, setContextWarningDismissed] = useState(false);
  const [input, setInput] = useState("");
  const [streaming, setStreaming] = useState(false);
  const [reconnectView, setReconnectView] = useState<{
    phase: "started" | "recovered";
    attempt: number;
    maxAttempts: number;
  } | null>(null);
  const [queuedPrompts, setQueuedPrompts] = useState<QueuedPrompt[]>([]);
  const queuedPromptsRef = useRef<QueuedPrompt[]>([]);
  const [steeringQueueId, setSteeringQueueId] = useState<string | null>(null);
  const steeringQueueIdRef = useRef<string | null>(null);
  const setSteering = useCallback((id: string | null) => {
    steeringQueueIdRef.current = id;
    setSteeringQueueId(id);
  }, []);
  /** 正在输入框里编辑的排队消息：文本独立于草稿 */
  const [queuedEdit, setQueuedEdit] = useState<{ id: string; text: string } | null>(null);
  const queuedEditRef = useRef<{ id: string; text: string } | null>(null);
  const updateQueuedEdit = useCallback((next: { id: string; text: string } | null) => {
    queuedEditRef.current = next;
    setQueuedEdit(next);
  }, []);
  useEffect(() => {
    const editing = queuedEditRef.current;
    if (!editing) return;
    if (queuedPrompts.some((item) => item.id === editing.id)) return;
    queuedEditRef.current = null;
    setQueuedEdit(null);
  }, [queuedPrompts]);
  const [failure, setFailure] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [approval, setApproval] = useState<{
    callId: string;
    tool: string;
    input: unknown;
    diff?: string;
    risk?: { level: "medium" | "high"; categories?: string[]; reasons: string[] };
  } | null>(null);
  const ensuringRef = useRef(false);
  const cwdRef = useRef(cwd);
  useEffect(() => {
    cwdRef.current = cwd;
  }, [cwd]);
  /** 主会话当前模型（ref 版本，避免闭包过期） */
  const mainProviderRef = useRef(activeProviderId);
  useEffect(() => {
    mainProviderRef.current = activeProviderId;
  }, [activeProviderId]);

  const sideProvider = providers.find((item) => item.id === providerId);
  /** 会话记住的 provider 已被删除或停用：不静默换模型，先让用户重新选择 */
  const sideProviderUnavailable = Boolean(providerId) && (!sideProvider || sideProvider.enabled === false);

  const refreshContext = useCallback(async () => {
    try {
      setContextUsage(await api<ContextUsage>("/side/session/context"));
    } catch {
      // 侧边 runtime 未就绪时保留旧值
    }
  }, []);

  const pushError = useCallback((message: string) => {
    setTimeline((items) => [...items, { kind: "error", key: nextSideKey("error"), message }]);
  }, []);

  const enqueueQueuedPrompt = useCallback((item: QueuedPrompt) => {
    queuedPromptsRef.current = [...queuedPromptsRef.current, item];
    setQueuedPrompts(queuedPromptsRef.current);
  }, []);

  const dropQueuedPrompt = useCallback((id: string) => {
    queuedPromptsRef.current = queuedPromptsRef.current.filter((item) => item.id !== id);
    setQueuedPrompts(queuedPromptsRef.current);
    if (steeringQueueIdRef.current === id) setSteering(null);
  }, [setSteering]);

  const clearQueuedPrompts = useCallback(() => {
    queuedPromptsRef.current = [];
    setQueuedPrompts([]);
    setSteering(null);
  }, [setSteering]);

  const beginQueuedEdit = useCallback(
    (id: string) => {
      const item = queuedPromptsRef.current.find((entry) => entry.id === id);
      if (!item) return;
      updateQueuedEdit({ id, text: item.text });
    },
    [updateQueuedEdit],
  );

  const cancelQueuedEdit = useCallback(() => updateQueuedEdit(null), [updateQueuedEdit]);

  const reorderQueuedPrompt = useCallback(
    async (id: string, beforeId: string | null) => {
      const items = queuedPromptsRef.current;
      const from = items.findIndex((item) => item.id === id);
      if (from < 0 || id === beforeId) return;
      const rest = items.filter((item) => item.id !== id);
      const to = beforeId === null ? rest.length : rest.findIndex((item) => item.id === beforeId);
      if (to < 0) return;
      const next = [...rest.slice(0, to), items[from], ...rest.slice(to)];
      if (next.every((item, index) => item === items[index])) return;
      queuedPromptsRef.current = next;
      setQueuedPrompts(next);
      try {
        await api("/side/session/queue/reorder", {
          method: "POST",
          body: JSON.stringify({ id, beforeId }),
        });
      } catch (error) {
        queuedPromptsRef.current = items;
        setQueuedPrompts(items);
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [pushError],
  );

  const completeQueuedPrompt = useCallback((id: string) => {
    const item = queuedPromptsRef.current.find((entry) => entry.id === id);
    queuedPromptsRef.current = queuedPromptsRef.current.filter((entry) => entry.id !== id);
    setQueuedPrompts(queuedPromptsRef.current);
    if (steeringQueueIdRef.current === id) setSteering(null);
    if (!item) return;
    setTimeline((items) => [
      ...items,
      { kind: "message", key: nextSideKey("user"), role: "user", content: item.text },
    ]);
  }, [setSteering]);

  const removeQueuedPrompt = useCallback(
    async (id: string) => {
      try {
        await api("/side/session/queue/remove", {
          method: "POST",
          body: JSON.stringify({ id }),
        });
        dropQueuedPrompt(id);
      } catch (error) {
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [dropQueuedPrompt, pushError],
  );

  const steerQueuedPrompt = useCallback(
    async (id: string) => {
      if (steeringQueueIdRef.current) return;
      setSteering(id);
      try {
        await api("/side/session/steer", { method: "POST", body: JSON.stringify({ id }) });
        const items = queuedPromptsRef.current;
        if (items.some((item) => item.id === id)) {
          const target = items.find((item) => item.id === id);
          if (target) {
            queuedPromptsRef.current = [target, ...items.filter((item) => item.id !== id)];
            setQueuedPrompts(queuedPromptsRef.current);
          }
        } else if (steeringQueueIdRef.current === id) {
          setSteering(null);
        }
      } catch (error) {
        if (steeringQueueIdRef.current === id) setSteering(null);
        if (queuedPromptsRef.current.some((item) => item.id === id)) {
          pushError(error instanceof Error ? error.message : String(error));
        }
      }
    },
    [pushError, setSteering],
  );


  useEffect(() => {
    if (!contextUsage?.recommendedCompaction) setContextWarningDismissed(false);
  }, [contextUsage?.recommendedCompaction]);

  // 首次激活时准备好侧边会话：服务端已有则复用（含历史），否则新建
  useEffect(() => {
    if (!active || sideId || ensuringRef.current) return;
    ensuringRef.current = true;
    void (async () => {
      try {
        let id: string;
        let history: ChatMessage[] = [];
        let compaction:
          | { messageIndex: number; summary?: string; status?: "completed" | "interrupted" | "failed" }
          | Array<{
              messageIndex: number;
              summary?: string;
              status?: "completed" | "interrupted" | "failed";
            }>
          | null = null;
        let isCompacting = false;
        let interrupted = false;
        let recovered: QueuedPrompt[] = [];
        try {
          const current = await api<{
            id: string;
            providerId?: string;
            compacting?: boolean;
            lastTurn?: { status: string } | null;
            recoveredPrompts?: QueuedPrompt[];
            mode?: SessionMode;
          }>("/side/session");
          id = current.id;
          if (current.providerId) setProviderId(current.providerId);
          setChatMode(current.mode ?? "default");
          chatModeRef.current = current.mode ?? "default";
          setPlanDocPath(null);
          isCompacting = Boolean(current.compacting);
          interrupted = current.lastTurn?.status === "interrupted";
          recovered = current.recoveredPrompts ?? [];
          const messages = await api<{
            messages: ChatMessage[];
            compaction?: { messageIndex: number; summary: string } | null;
            compactions?: Array<{
              messageIndex: number;
              summary?: string;
              status?: "completed" | "interrupted" | "failed";
            }>;
          }>("/side/session/messages");
          history = messages.messages;
          compaction =
            messages.compactions?.length ? messages.compactions : (messages.compaction ?? null);
        } catch {
          const created = await api<{ id: string; providerId?: string }>("/side/session/new", {
            method: "POST",
            body: JSON.stringify({
              cwd: cwdRef.current,
              providerId: mainProviderRef.current || undefined,
            }),
          });
          id = created.id;
          if (created.providerId) setProviderId(created.providerId);
        }
        setSideId(id);
        setRecoveredPrompts(recovered);
        const loadedTimeline = timelineFromHistory(history, nextSideKey, compaction, null, null, null, id);
        if (interrupted) {
          loadedTimeline.push({
            kind: "notice",
            key: nextSideKey("notice"),
            message: t("sidechat.interruptedNotice"),
          });
        }
        if (isCompacting) {
          setCompacting(true);
          loadedTimeline.push({
            kind: "compaction",
            key: nextSideKey("compaction"),
            running: true,
          });
        }
        setTimeline(loadedTimeline);
        setFailure(null);
        try {
          const permissions = await api<{ mode: PermissionMode }>("/side/session/permissions");
          setPermissionMode(permissions.mode);
        } catch {
          // 保持默认
        }
        void refreshContext();
      } catch (error) {
        setFailure(error instanceof Error ? error.message : String(error));
      } finally {
        ensuringRef.current = false;
      }
    })();
  }, [active, sideId, refreshContext, t]);

  // providerId 变化时同步思考档位（侧边改动只在本地，不写入全局设置）
  useEffect(() => {
    const target = providers.find((item) => item.id === providerId);
    if (target) setSideEffort(target.reasoningEffort ?? "");
  }, [providerId, providers]);

  // 订阅本侧边会话的事件（与主聊天同款的时间线处理，只认自己的 sessionId）
  useEffect(() => {
    if (!sideId) return;
    const unsubscribe = window.meow.onEvent((event) => {
      if (!("sessionId" in event) || event.sessionId !== sideId) return;
      if (event.type === "session_mode") {
        const mode = event.mode ?? "default";
        chatModeRef.current = mode;
        setChatMode(mode);
        if (mode !== "plan") setPlanDocPath(null);
        return;
      }
      if (event.type === "plan_documented") {
        if (event.path && chatModeRef.current === "plan") setPlanDocPath(event.path);
        return;
      }
      if (event.type === "reconnect") {
        if (event.phase === "started") {
          setReconnectView({
            phase: "started",
            attempt: event.attempt ?? 1,
            maxAttempts: event.maxAttempts ?? 5,
          });
        } else {
          setReconnectView(null);
        }
        return;
      }
      if (event.type === "turn_complete" || event.type === "error") {
        setReconnectView(null);
      }
      const compactionKey =
        event.type === "compaction_started" || event.type === "compaction_completed"
          ? nextSideKey("compaction")
          : "";

      setTimeline((items) => {
        const next = [...items];
        switch (event.type) {
          case "thinking_delta": {
            const last = next.at(-1);
            if (last?.kind === "message" && last.role === "assistant" && last.streaming) {
              next[next.length - 1] = { ...last, thinking: (last.thinking ?? "") + (event.delta ?? "") };
            } else {
              next.push({
                kind: "message",
                key: nextSideKey("thinking"),
                role: "assistant",
                content: "",
                thinking: event.delta ?? "",
                streaming: true,
              });
            }
            break;
          }
          case "assistant_delta": {
            const last = next.at(-1);
            const thinkingMs = event.thinkingMs;
            if (last?.kind === "message" && last.role === "assistant" && last.streaming) {
              next[next.length - 1] = {
                ...last,
                content: last.content + (event.delta ?? ""),
                ...(thinkingMs !== undefined ? { thinkingMs } : {}),
              };
            } else {
              next.push({
                kind: "message",
                key: nextSideKey("assistant"),
                role: "assistant",
                content: event.delta ?? "",
                ...(thinkingMs !== undefined ? { thinkingMs } : {}),
                streaming: true,
              });
            }
            break;
          }
          case "thinking_complete": {
            const last = next.at(-1);
            if (last?.kind === "message" && last.role === "assistant") {
              next[next.length - 1] = { ...last, thinkingMs: event.thinkingMs };
            }
            break;
          }
          case "message_complete": {
            const last = next.at(-1);
            if (last?.kind === "message" && last.role === "assistant" && last.streaming) {
              next[next.length - 1] = {
                ...last,
                content: event.text ?? last.content,
                thinking: event.reasoning ?? last.thinking,
                ...(event.thinkingMs !== undefined ? { thinkingMs: event.thinkingMs } : {}),
                streaming: false,
              };
            } else {
              next.push({
                kind: "message",
                key: nextSideKey("assistant"),
                role: "assistant",
                content: event.text ?? "",
                thinking: event.reasoning,
                ...(event.thinkingMs !== undefined ? { thinkingMs: event.thinkingMs } : {}),
              });
            }
            break;
          }
          case "tool_started": {
            next.push({
              kind: "tool",
              key: nextSideKey("tool"),
              callId: event.callId ?? "",
              tool: event.tool ?? "",
              input: event.input,
            });
            break;
          }
          case "tool_output": {
            const index = next.findIndex((item) => item.kind === "tool" && item.callId === event.callId);
            if (index >= 0) {
              const item = next[index] as TimelineTool;
              next[index] = { ...item, output: event.output ?? "", truncated: event.truncated };
            }
            break;
          }
          case "tool_finished": {
            const index = next.findIndex((item) => item.kind === "tool" && item.callId === event.callId);
            if (index >= 0) {
              const item = next[index] as TimelineTool;
              next[index] = { ...item, ok: event.ok };
            }
            break;
          }
          case "compaction_started":
            return markCompactionStarted(next, compactionKey);
          case "compaction_completed":
            return markCompactionCompleted(next, compactionKey, event.summary ?? "");
          case "compaction_failed":
            return clearRunningCompaction(next);
          default:
            break;
        }
        return next;
      });

      if (event.type === "message_start") {
        setStreaming(true);
        if (event.queuedId) completeQueuedPrompt(event.queuedId);
      }
      if (event.type === "message_complete") setStreaming(queuedPromptsRef.current.length > 0);
      if (event.type === "turn_complete") {
        setStreaming(queuedPromptsRef.current.length > 0);
        setCompacting(false);
        setTimeline((items) => clearRunningCompaction(items));
        void refreshContext();
      }
      if (event.type === "compaction_started") setCompacting(true);
      if (event.type === "compaction_completed") {
        setCompacting(false);
        void refreshContext();
      }
      if (event.type === "compaction_failed") {
        setCompacting(false);
        void refreshContext();
      }
      if (event.type === "approval_required") {
        setApproval({
          callId: event.callId ?? "",
          tool: event.tool ?? "",
          input: event.input,
          ...(event.diff ? { diff: event.diff } : {}),
          ...(event.risk ? { risk: event.risk } : {}),
        });
      }
      if (event.type === "plan_updated") {
        setPlan({
          steps: event.steps ?? [],
          ...(event.explanation ? { explanation: event.explanation } : {}),
        });
      }
      if (event.type === "error") {
        pushError(event.message ?? "Agent error");
        setCompacting(false);
      }
    });
    return unsubscribe;
  }, [sideId, refreshContext, pushError, completeQueuedPrompt]);

  const waiting = useMemo(() => {
    if (!streaming) return false;
    const last = timeline.at(-1);
    return !(last?.kind === "message" && last.role === "assistant");
  }, [streaming, timeline]);
  const hasSentMessage = useMemo(
    () => timeline.some((item) => item.kind === "message" && item.role === "user"),
    [timeline],
  );

  const send = useCallback(async (
    overrideText?: string,
    recoveredId?: string,
    images?: ComposerImage[],
  ) => {
    const editing = queuedEditRef.current;
    const text = (overrideText ?? (editing ? editing.text : input)).trim();
    if ((!text && !images?.length) || !sideId) return;
    if (compacting) return;
    // 编辑排队消息：原位替换；目标已不在队列就按普通新消息发送
    if (editing) {
      if (queuedPromptsRef.current.some((item) => item.id === editing.id)) {
        try {
          await api("/side/session/queue/edit", {
            method: "POST",
            body: JSON.stringify({ id: editing.id, message: text }),
          });
          queuedPromptsRef.current = queuedPromptsRef.current.map((item) =>
            item.id === editing.id ? { ...item, text } : item,
          );
          setQueuedPrompts(queuedPromptsRef.current);
          updateQueuedEdit(null);
        } catch (error) {
          pushError(error instanceof Error ? error.message : String(error));
        }
        return;
      }
      updateQueuedEdit(null);
    }
    if (overrideText === undefined) setInput("");
    // steer 模式：回合进行中发送直接中断当前对话（服务端 interrupt），不进队列
    const steerInterrupt = streaming && interjectMode === "steer";
    let queueId: string | undefined;
    let userKey: string | undefined;
    if (streaming && !steerInterrupt) {
      queueId = nextSideKey("queued");
      enqueueQueuedPrompt({ id: queueId, text });
    } else {
      const timelineImages = images?.map(({ mimeType, dataUrl, name }) => ({
        mimeType,
        dataUrl,
        ...(name ? { name } : {}),
      }));
      const key = nextSideKey("user");
      userKey = key;
      setTimeline((items) => [
        ...items,
        {
          kind: "message",
          key,
          role: "user",
          content: text,
          ...(timelineImages?.length ? { images: timelineImages } : {}),
        },
      ]);
    }
    try {
      await api("/side/session/prompt", {
        method: "POST",
        body: JSON.stringify({
          message: text,
          ...(queueId ? { queueId } : {}),
          ...(steerInterrupt ? { interrupt: true } : {}),
          ...(images?.length
            ? { images: images.map(({ mimeType, data }) => ({ mimeType, data })) }
            : {}),
        }),
      });
      setStreaming(true);
      if (recoveredId) {
        setRecoveredPrompts((items) => items.filter((item) => item.id !== recoveredId));
        void api("/side/session/recovered/discard", {
          method: "POST",
          body: JSON.stringify({ id: recoveredId }),
        }).catch(() => undefined);
      }
    } catch (error) {
      if (queueId) dropQueuedPrompt(queueId);
      if (userKey) setTimeline((items) => items.filter((item) => item.key !== userKey));
      setInput((current) => (current ? current : text));
      pushError(error instanceof Error ? error.message : String(error));
      if (!streaming) setStreaming(false);
    }
  }, [
    input,
    streaming,
    compacting,
    sideId,
    interjectMode,
    enqueueQueuedPrompt,
    dropQueuedPrompt,
    pushError,
    updateQueuedEdit,
  ]);

  const stop = useCallback(() => {
    clearQueuedPrompts();
    void api("/side/session/abort", { method: "POST" }).catch((error) =>
      pushError(error instanceof Error ? error.message : String(error)),
    );
  }, [clearQueuedPrompts, pushError]);

  const manualCompact = useCallback(async () => {
    try {
      await api("/side/session/compact", { method: "POST" });
    } catch (error) {
      pushError(error instanceof Error ? error.message : String(error));
    }
  }, [pushError]);

  const changePermissionMode = useCallback(
    async (mode: PermissionMode) => {
      setPermissionMode(mode);
      try {
        await api("/side/session/permissions", { method: "PUT", body: JSON.stringify({ mode }) });
      } catch (error) {
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [pushError],
  );

  /** 切换侧边会话模式：乐观更新徽章，失败只提示不回落。 */
  const changeChatMode = useCallback(
    async (mode: SessionMode) => {
      chatModeRef.current = mode;
      setChatMode(mode);
      if (mode !== "plan") setPlanDocPath(null);
      try {
        await api("/side/session/mode", { method: "PUT", body: JSON.stringify({ mode }) });
      } catch (error) {
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [pushError],
  );

  /** 计划确认：先退出计划模式（后端顺序等待），再发实施指令。 */
  const confirmPlan = useCallback(async () => {
    const docPath = planDocPath;
    await changeChatMode("default");
    await send(
      docPath
        ? t("sidechat.planConfirmedWithPath", { path: docPath })
        : t("sidechat.planConfirmed"),
    );
  }, [changeChatMode, planDocPath, send, t]);

  const changeActiveProvider = useCallback(
    async (nextId: string) => {
      if (!providers.some((item) => item.id === nextId)) return;
      const previous = providerId;
      setProviderId(nextId);
      try {
        await api("/side/session/model", { method: "PUT", body: JSON.stringify({ provider: nextId }) });
      } catch (error) {
        setProviderId((current) => (current === nextId ? previous : current));
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [providers, providerId, pushError],
  );

  const changeEffort = useCallback(
    async (value: string) => {
      const target = providers.find((item) => item.id === providerId);
      if (!target) return;
      const previous = sideEffort;
      setSideEffort(value);
      try {
        await api("/side/session/model", {
          method: "PUT",
          body: JSON.stringify({
            provider: target.id,
            modelId: target.model,
            reasoningEffort: value || null,
          }),
        });
      } catch (error) {
        setSideEffort((current) => (current === value ? previous : current));
        pushError(error instanceof Error ? error.message : String(error));
      }
    },
    [providers, providerId, sideEffort, pushError],
  );

  const newSession = useCallback(async () => {
    if (busy) return;
    setBusy(true);
    try {
      const created = await api<{ id: string; providerId?: string }>("/side/session/new", {
        method: "POST",
        body: JSON.stringify({
          cwd: cwdRef.current,
          providerId: mainProviderRef.current || undefined,
        }),
      });
      setSideId(created.id);
      if (created.providerId) setProviderId(created.providerId);
      setTimeline([]);
      setPlan(null);
      setRecoveredPrompts([]);
      setCompacting(false);
      setContextUsage(null);
      setContextWarningDismissed(false);
      setStreaming(false);
      clearQueuedPrompts();
      setPermissionMode("auto");
      setChatMode("default");
      chatModeRef.current = "default";
      setPlanDocPath(null);
      setApproval(null);
      setFailure(null);
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  }, [busy]);

  const respondApproval = async (approved: boolean) => {
    if (!approval) return;
    const current = approval;
    setApproval(null);
    try {
      await api("/side/approval/response", {
        method: "POST",
        body: JSON.stringify({ callId: current.callId, approved }),
      });
    } catch {
      // 回传失败时服务端按拒绝处理
    }
  };

  return (
    <div className="mc-sidechat">
      <div className="mc-sidechat__head">
        <span className="mc-sidechat__state mc-truncate">
          {failure ??
            (streaming
              ? t("sidechat.generating")
              : sideId
                ? t("sidechat.standalone")
                : t("sidechat.initializing"))}
        </span>
        <button type="button" className="mc-sidechat__newbtn" disabled={busy} onClick={() => void newSession()}>
          <LuPlus size={13} />
          {t("sidechat.newSession")}
        </button>
      </div>

      <ContextWarningBanner
        usage={contextUsage}
        streaming={streaming}
        compacting={compacting}
        dismissed={contextWarningDismissed}
        onCompact={manualCompact}
        onDismiss={() => setContextWarningDismissed(true)}
      />
      <MessageList
        items={timeline}
        canUse={Boolean(sideId)}
        waiting={waiting}
        reconnect={reconnectView}
        onOpenFile={onOpenFile}
      />
      <Composer
        value={queuedEdit ? queuedEdit.text : input}
        onChange={(next) => {
          if (queuedEditRef.current) {
            updateQueuedEdit({ ...queuedEditRef.current, text: next });
            return;
          }
          setInput(next);
        }}
        polishTarget="side"
        onSend={(images, overrideText) => void send(overrideText, undefined, images)}
        onError={pushError}
        onStop={stop}
        disabled={!sideId || sideProviderUnavailable}
        streaming={streaming}
        queuedPrompts={queuedPrompts}
        steeringQueuedId={steeringQueueId}
        onSteerQueued={(id) => void steerQueuedPrompt(id)}

        onRemoveQueued={(id) => void removeQueuedPrompt(id)}
        onReorderQueued={(id, beforeId) => void reorderQueuedPrompt(id, beforeId)}
        editingQueuedId={queuedEdit?.id ?? null}
        onEditQueued={beginQueuedEdit}
        onCancelQueuedEdit={cancelQueuedEdit}
        recoveredPrompts={recoveredPrompts}
        onSendRecovered={(item) => void send(item.text, item.id)}
        onDiscardRecovered={(id) => {
          setRecoveredPrompts((items) => items.filter((item) => item.id !== id));
          void api("/side/session/recovered/discard", {
            method: "POST",
            body: JSON.stringify({ id }),
          }).catch((error) =>
            pushError(error instanceof Error ? error.message : String(error)),
          );
        }}
        canUse={Boolean(sideId)}
        workspace={cwd}
        providers={providers}
        activeProviderId={providerId}
        onChangeActiveProvider={(id) => void changeActiveProvider(id)}
        onManageModels={onManageModels}
        model={
          sideProviderUnavailable
            ? t("sidechat.noModel")
            : sideProvider?.displayName || sideProvider?.model || t("sidechat.noModel")
        }
        effort={sideEffort}
        onChangeEffort={(value) => void changeEffort(value)}
        permissionMode={permissionMode}
        onChangePermissionMode={(mode) => void changePermissionMode(mode)}
        chatMode={chatMode}
        onChangeChatMode={(mode) => void changeChatMode(mode)}
        planDocPath={planDocPath}
        onConfirmPlan={() => void confirmPlan()}
        onDismissPlan={() => setPlanDocPath(null)}
        contextUsage={contextUsage}
        showContext={hasSentMessage}
        compacting={compacting}
        onManualCompact={manualCompact}
        projects={[]}
        projectNames={{}}
        onSwitchProject={() => undefined}
        onNewProject={() => undefined}
        plan={plan}
      />

      <ApprovalDialog
        open={Boolean(approval)}
        tool={approval?.tool}
        input={approval?.input}
        diff={approval?.diff}
        risk={approval?.risk}
        onApprove={() => void respondApproval(true)}
        onDeny={() => void respondApproval(false)}
      />
    </div>
  );
}
