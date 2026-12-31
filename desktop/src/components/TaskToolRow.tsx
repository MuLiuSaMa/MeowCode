import { memo, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuPanelRightOpen } from "react-icons/lu";
import { deriveStage } from "../lib/stage";
import { StageBadge } from "./stage/StageBadge";
import type { PendingApproval, SubagentRun, TimelineTool } from "../api";
import { SUBAGENT_ROLE_LABELS } from "../agentRoles";
import { formatDuration } from "../i18n/format";
import "./TaskToolRow.css";

function asRecord(input: unknown): Record<string, unknown> {
  return input && typeof input === "object" && !Array.isArray(input)
    ? (input as Record<string, unknown>)
    : {};
}

export const TaskToolRow = memo(function TaskToolRow({
  item,
  agent,
  pendingApproval,
  onReviewApproval,
  onOpen,
}: {
  item: TimelineTool;
  agent: SubagentRun;
  pendingApproval?: PendingApproval;
  onReviewApproval?: (callId: string) => void;
  onOpen: (agentId: string) => void;
}) {
  const args = asRecord(item.input);
  const { t } = useTranslation("shell");
  const description =
    agent.description ||
    (typeof args.description === "string" ? args.description : "") ||
    t("subagent.label");
  const role = agent.agentType ?? "general";
  const pending = agent.status === "running" ? pendingApproval : undefined;
  const awaitingApproval = Boolean(pending);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (agent.status !== "running") return;
    const timer = window.setInterval(() => setNow(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [agent.status]);

  const startedMs = Date.parse(agent.startedAt);
  const liveMs =
    agent.status === "running" && Number.isFinite(startedMs) ? Math.max(0, now - startedMs) : null;
  const durationMs = agent.durationMs ?? liveMs;
  const waitMs = pending ? Math.max(0, now - (pending.requestedAt ?? now)) : null;

  return (
    <div
      className="mc-taskrow"
      role="button"
      tabIndex={0}
      data-status={agent.status}
      data-awaiting-approval={awaitingApproval || undefined}
      title={t("taskRow.open", { name: description })}
      onClick={() => onOpen(agent.agentId)}
      onKeyDown={(event) => {
        if (event.target !== event.currentTarget) return;
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onOpen(agent.agentId);
        }
      }}
    >
      <span className="mc-taskrow__icon">
        <StageBadge stage={deriveStage({ kind: "subagent", status: agent.status }).stage} />
      </span>
      <span className="mc-taskrow__label">{t("subagent.label")}</span>
      <span className="mc-taskrow__type" data-type={role}>
        {SUBAGENT_ROLE_LABELS[role]}
      </span>
      {agent.background ? <span className="mc-taskrow__type">{t("taskRow.background")}</span> : null}
      <span className="mc-taskrow__desc" title={description}>
        {description}
      </span>
      <span className="mc-taskrow__meta">
        <span className="mc-taskrow__state">
          {pending ? t("taskRow.status.awaitingApproval") : t(`taskRow.status.${agent.status}`)}
        </span>
        {pending ? (
          <span className="mc-taskrow__tool" title={pending.tool}>
            {pending.tool}
          </span>
        ) : null}
        {durationMs != null || waitMs != null ? (
          <span className="mc-taskrow__time">
            {formatDuration(pending ? (waitMs ?? 0) : (durationMs ?? 0))}
          </span>
        ) : null}
      </span>
      {pending && onReviewApproval ? (
        <button
          type="button"
          className="mc-taskrow__approval"
          onClick={(event) => {
            event.stopPropagation();
            onReviewApproval(pending.callId);
          }}
        >
          {t("taskRow.reviewApproval")}
        </button>
      ) : null}
      <LuPanelRightOpen size={14} className="mc-taskrow__open" aria-hidden="true" />
    </div>
  );
});
