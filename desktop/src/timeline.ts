import type {
  ChatMessage,
  TimelineImage,
  TimelineItem,
  TimelineVideo,
  TurnDurationGroup,
  TurnFileChangeGroup,
} from "./api";

type KeyFactory = (prefix: string) => string;

type ParsedCall = {
  id: string;
  name: string;
  input: unknown;
};

function parseArguments(raw: string): unknown {
  if (!raw.trim()) return {};
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    // 存档里的参数解析失败时保留原文，详情里仍可查看
    return raw;
  }
}

function readToolCall(raw: unknown): ParsedCall | null {
  if (!raw || typeof raw !== "object") return null;
  const fn = (raw as { function?: unknown }).function;
  if (!fn || typeof fn !== "object") return null;
  const name = (fn as { name?: unknown }).name;
  if (typeof name !== "string" || !name) return null;
  const args = (fn as { arguments?: unknown }).arguments;
  const id = (raw as { id?: unknown }).id;
  return {
    id: typeof id === "string" ? id : "",
    name,
    input: typeof args === "string" ? parseArguments(args) : (args ?? {}),
  };
}

export type HistoryCompaction = {
  /** 压缩摘要之前有多少条消息（消息数组下标） */
  messageIndex: number;
  summary?: string;
  status?: "completed" | "interrupted" | "failed";
};

export type HistoryCheckpoint = {
  id: string;
  timestamp: string;
  label?: string;
  auto: boolean;
  fileChanges: string[];
  /** 检查点之前有多少条消息（消息数组下标，与压缩点同口径） */
  messageIndex: number;
  /** 是否带文件快照（决定能否回滚代码；旧会话 false） */
  hasSnapshot?: boolean;
  fileCount?: number;
};

/**
 * 会话存档 → 时间线。存档里的工具调用只有 assistant.tool_calls（没有输出），
 * 重建为 replayed 工具行；content 为空的纯工具轮不再产生空白气泡。
 * 传入压缩记录时，把每条压缩分隔线插回它发生的原始位置。
 * 传入检查点时同理插入检查点分隔线（同一位置可有多条，按 id 去重）。
 * 传入回合改动汇总时，在该回合结束的位置插回「已编辑 N 个文件」卡片。
 * 传入回合耗时同理插回运行耗时信息条（紧跟在改动汇总之后）。
 */
export function timelineFromHistory(
  messages: ChatMessage[],
  nextKey: KeyFactory,
  compaction?: HistoryCompaction | HistoryCompaction[] | null,
  checkpoints?: HistoryCheckpoint[] | null,
  turnChanges?: TurnFileChangeGroup[] | null,
  turnDurations?: TurnDurationGroup[] | null,
  /** 视频流地址要按会话解析工作区；缺省时由服务端回落到前台会话 */
  sessionId?: string,
): TimelineItem[] {
  const items: TimelineItem[] = [];
  const toolOutputs = new Map<string, string>();
  /** 工具截图：实时走 dataUrl，历史回放走落盘 imageRefs 的 assetUrl */
  const toolImages = new Map<string, TimelineImage[]>();
  /** 工具视频（show_video）：只存路径，流地址现算 */
  const toolVideos = new Map<string, TimelineVideo[]>();
  for (const message of messages) {
    if (message.role !== "tool" || !message.tool_call_id) continue;
    toolOutputs.set(message.tool_call_id, message.content ?? "");
    const images: TimelineImage[] = [
      ...(message.images ?? []).map((image) => ({
        mimeType: image.mimeType,
        dataUrl: `data:${image.mimeType};base64,${image.data}`,
      })),
      ...(message.imageRefs ?? [])
        .map((ref) => ({
          mimeType: ref.mimeType,
          src: window.meow.assetUrl?.(ref.file) ?? null,
        }))
        .filter((image): image is { mimeType: string; src: string } => Boolean(image.src)),
    ];
    if (images.length) toolImages.set(message.tool_call_id, images);
    const videos: TimelineVideo[] = (message.videos ?? [])
      .filter((video) => video && typeof video.path === "string" && video.path)
      .map((video) => ({
        ...video,
        ...(sessionId ? { sessionId } : {}),
        src: window.meow.videoUrl?.(video.path, sessionId) ?? undefined,
      }));
    if (videos.length) toolVideos.set(message.tool_call_id, videos);
  }

  const compactions = Array.isArray(compaction) ? compaction : compaction ? [compaction] : [];
  const inserted = new Set<number>();
  const insertCompactions = (index: number) => {
    if (inserted.has(index)) return;
    inserted.add(index);
    for (const point of compactions) {
      if (point.messageIndex !== index) continue;
      items.push({
        kind: "compaction",
        key: nextKey("compaction"),
        summary: point.summary ?? null,
        ...(point.status === "interrupted" ? { interrupted: true } : {}),
        ...(point.status === "failed" ? { failed: true } : {}),
      });
    }
  };

  // 自动检查点（每个用户回合开始一条）不画分隔线 —— 挂到对应 user 消息气泡上做
  // 「回滚到此处」入口，时间线保持干净；手动检查点仍画分隔线。
  const checkpointList = (checkpoints ?? []).filter((point) => !point.auto);
  const autoCheckpoints = (checkpoints ?? []).filter((point) => point.auto);
  const autoCheckpointAt = (index: number) =>
    autoCheckpoints.find((point) => point.messageIndex === index) ?? null;
  const insertedCheckpoints = new Set<string>();
  const insertCheckpoints = (index: number) => {
    for (const point of checkpointList) {
      if (point.messageIndex !== index || insertedCheckpoints.has(point.id)) continue;
      insertedCheckpoints.add(point.id);
      items.push({
        kind: "checkpoint",
        key: nextKey("checkpoint"),
        id: point.id,
        ...(point.label ? { label: point.label } : {}),
        auto: point.auto,
        timestamp: point.timestamp,
        fileChanges: point.fileChanges,
        ...(point.hasSnapshot !== undefined ? { hasSnapshot: point.hasSnapshot } : {}),
        ...(point.fileCount !== undefined ? { fileCount: point.fileCount } : {}),
      });
    }
  };

  // 回合改动汇总：挂在该轮最后一条消息之后（turn_end 的位置）
  const turnChangeGroups = turnChanges ?? [];
  const insertedTurnChanges = new Set<string>();
  const insertTurnChanges = (index: number) => {
    for (const group of turnChangeGroups) {
      if (group.messageIndex !== index || insertedTurnChanges.has(group.turnId)) continue;
      if (!group.files.length) continue;
      insertedTurnChanges.add(group.turnId);
      items.push({
        kind: "turn-changes",
        key: nextKey("turn-changes"),
        turnId: group.turnId,
        ...(group.checkpointId ? { checkpointId: group.checkpointId } : {}),
        ...(group.canRewind ? { canRewind: true } : {}),
        files: group.files,
      });
    }
  };

  // 回合运行耗时：与改动汇总同 messageIndex，插在其后（调用顺序：先 turn-changes 再 turn-info）
  const turnDurationGroups = turnDurations ?? [];
  const insertedTurnDurations = new Set<string>();
  const insertTurnDurations = (index: number) => {
    for (const group of turnDurationGroups) {
      if (group.messageIndex !== index || insertedTurnDurations.has(group.turnId)) continue;
      insertedTurnDurations.add(group.turnId);
      items.push({
        kind: "turn-info",
        key: nextKey("turn-info"),
        turnId: group.turnId,
        durationMs: group.durationMs,
        ...(group.status ? { status: group.status } : {}),
        ...(group.endedAt ? { endedAt: group.endedAt } : {}),
        ...(group.usage ? { usage: group.usage } : {}),
      });
    }
  };

  for (let index = 0; index < messages.length; index += 1) {
    insertCompactions(index);
    insertCheckpoints(index);
    insertTurnChanges(index);
    insertTurnDurations(index);
    const message = messages[index];
    if (message.role === "system" || message.role === "tool") continue;

    if (message.role === "user") {
      // 附图两路来源：当轮内存里的 base64（dataUrl）与历史落盘引用（assetUrl）
      const images = [
        ...(message.images ?? []).map((image) => ({
          mimeType: image.mimeType,
          dataUrl: `data:${image.mimeType};base64,${image.data}`,
        })),
        ...(message.imageRefs ?? [])
          .map((ref) => ({
            mimeType: ref.mimeType,
            src: window.meow.assetUrl?.(ref.file) ?? null,
          }))
          .filter((image): image is { mimeType: string; src: string } => Boolean(image.src)),
      ];
      const anchor = autoCheckpointAt(index);
      items.push({
        kind: "message",
        key: nextKey("user"),
        role: "user",
        content: typeof message.content === "string" ? message.content : "",
        ...(images.length ? { images } : {}),
        messageIndex: index,
        ...(anchor
          ? {
              checkpointId: anchor.id,
              checkpointHasSnapshot: anchor.hasSnapshot ?? false,
              ...(anchor.label ? { checkpointLabel: anchor.label } : {}),
            }
          : {}),
      });
      continue;
    }

    const content = typeof message.content === "string" ? message.content : "";
    const reasoning = typeof message.reasoning === "string" && message.reasoning ? message.reasoning : undefined;
    if (content || reasoning) {
      // 输出上限续写会在存档里留下相邻的 assistant 消息：时间线上合成一个气泡
      const previous = items[items.length - 1];
      if (previous?.kind === "message" && previous.role === "assistant") {
        const thinking = reasoning ? (previous.thinking ?? "") + reasoning : previous.thinking;
        items[items.length - 1] = {
          ...previous,
          content: previous.content + content,
          ...(thinking ? { thinking } : {}),
          ...(typeof message.thinkingMs === "number" ? { thinkingMs: message.thinkingMs } : {}),
        };
      } else {
        items.push({
          kind: "message",
          key: nextKey("assistant"),
          role: "assistant",
          content,
          ...(reasoning
            ? {
                thinking: reasoning,
                ...(typeof message.thinkingMs === "number" ? { thinkingMs: message.thinkingMs } : {}),
              }
            : {}),
          messageIndex: index,
        });
      }
    }

    for (const raw of message.tool_calls ?? []) {
      const call = readToolCall(raw);
      if (!call) continue;
      const output = call.id ? toolOutputs.get(call.id) : undefined;
      const images = call.id ? toolImages.get(call.id) : undefined;
      const videos = call.id ? toolVideos.get(call.id) : undefined;
      items.push({
        kind: "tool",
        key: nextKey("tool"),
        callId: call.id,
        tool: call.name,
        input: call.input,
        replayed: true,
        ...(output !== undefined ? { output, truncated: false } : {}),
        ...(images?.length ? { images } : {}),
        ...(videos?.length ? { videos } : {}),
      });
    }
  }

  // 压缩/检查点/回合汇总发生在最后一条消息之后（正常情况）时补在末尾
  insertCompactions(messages.length);
  insertCheckpoints(messages.length);
  insertTurnChanges(messages.length);
  insertTurnDurations(messages.length);

  // 每轮工具产出的截图 / 视频收到轮末（与实时路径一致）：工具组默认折叠，留在组里就看不见了
  const withShots: TimelineItem[] = [];
  let pendingShots: TimelineImage[] = [];
  let pendingVideos: TimelineVideo[] = [];
  for (const item of items) {
    if (item.kind === "message" && item.role === "user" && (pendingShots.length || pendingVideos.length)) {
      withShots.push({
        kind: "turn-shots",
        key: nextKey("turn-shots"),
        images: pendingShots,
        ...(pendingVideos.length ? { videos: pendingVideos } : {}),
      });
      pendingShots = [];
      pendingVideos = [];
    }
    if (item.kind === "tool" && item.images?.length) pendingShots.push(...item.images);
    if (item.kind === "tool" && item.videos?.length) pendingVideos.push(...item.videos);
    withShots.push(item);
  }
  if (pendingShots.length || pendingVideos.length) {
    withShots.push({
      kind: "turn-shots",
      key: nextKey("turn-shots"),
      images: pendingShots,
      ...(pendingVideos.length ? { videos: pendingVideos } : {}),
    });
  }
  return withShots;
}

/** 开始压缩：清掉残留的运行中标记，在时间线末尾插入分隔线。 */
export function markCompactionStarted(items: TimelineItem[], key: string): TimelineItem[] {
  const next = items.filter((item) => !(item.kind === "compaction" && item.running));
  next.push({ kind: "compaction", key, running: true });
  return next;
}

/** 压缩完成：把运行中的分隔线改成完成态；没有运行中标记时补一条。 */
export function markCompactionCompleted(
  items: TimelineItem[],
  key: string,
  summary: string,
): TimelineItem[] {
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item.kind === "compaction" && item.running) {
      const next = [...items];
      next[index] = { ...item, running: false, summary };
      return next;
    }
  }
  return [...items, { kind: "compaction", key, summary }];
}

/** 压缩失败或中止：移除运行中的分隔线，已完成的历史标记保留。 */
export function clearRunningCompaction(items: TimelineItem[]): TimelineItem[] {
  return items.filter((item) => !(item.kind === "compaction" && item.running));
}
