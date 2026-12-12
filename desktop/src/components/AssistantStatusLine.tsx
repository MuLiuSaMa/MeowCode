import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { formatDuration } from "../i18n/format";
import { StatusLogoParticles } from "./ui/StatusLogoParticles";
import "./AssistantStatusLine.css";

export type AssistantStatus = {
  text: string;
  /** 机器正在干活才转三点；「等你回答」这类不转 */
  busy?: boolean;
};

const RANDOM_STATUS_KEYS = [
  "status.idle",
  "status.adjusting",
  "status.fixingBugs",
  "status.checking",
  "status.burningTokens",
  "status.eating",
] as const;

/**
 * 消息流末尾的品牌落款：有真实状态显示真实状态，否则 5 秒轮换一条趣味文案。
 * 回合进行中在右侧常驻本回合已运行时间（生成结束后交给每轮末尾的 TurnInfoBar 定格）。
 */
export function AssistantStatusLine({
  status,
  startedAt,
}: {
  status?: AssistantStatus | null;
  startedAt?: number | null;
}) {
  const { t } = useTranslation("chat");
  const [index, setIndex] = useState(() => Math.floor(Math.random() * RANDOM_STATUS_KEYS.length));
  const live = Boolean(status);
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (live) return;
    const timer = window.setInterval(() => {
      setIndex((current) => {
        const next = Math.floor(Math.random() * (RANDOM_STATUS_KEYS.length - 1));
        return next >= current ? next + 1 : next;
      });
    }, 5_000);
    return () => window.clearInterval(timer);
  }, [live]);

  useEffect(() => {
    if (startedAt == null) return;
    setNow(Date.now());
    // 展示精度是「秒 + 一位小数」（如 12.3 秒），必须按 100ms 刷新；
    // 原先 1s 一刷会让十分位长期停在同一个数字上（看起来像卡住，只有秒在动）。
    const timer = window.setInterval(() => setNow(Date.now()), 100);
    return () => window.clearInterval(timer);
  }, [startedAt]);

  const text = status?.text ?? t(RANDOM_STATUS_KEYS[index]);
  const elapsed = startedAt != null ? Math.max(0, now - startedAt) : null;

  return (
    <div className="mc-statusline">
      <StatusLogoParticles />
      <span className="mc-statusline__text" aria-hidden="true">
        {text}
      </span>
      {status?.busy === false ? null : (
        <span className="mc-statusline__dots" aria-hidden="true">
          <i />
          <i />
          <i />
        </span>
      )}
      {elapsed != null ? (
        <span className="mc-statusline__time" aria-hidden="true">
          {formatDuration(elapsed)}
        </span>
      ) : null}
      <span className="mc-sr-only" role="status" aria-live="polite" aria-atomic="true">
        {status?.text ?? ""}
      </span>
    </div>
  );
}
