import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TimelineVideo } from "../../api";
import { VideoPlayer } from "./VideoPlayer";
import "./InlineVideo.css";

/**
 * 工具行 / 回合末的展示视频：每条一个自绘播放器（控制条自己画，不用浏览器原生控件）。
 * 流地址由调用方现算；起播与拖进度靠服务端的 Range 响应。
 */
export function InlineVideo({
  videos,
  className,
}: {
  videos: TimelineVideo[];
  /** 额外的定位类（工具行缩进 / 回合末对齐） */
  className?: string;
}) {
  const { t } = useTranslation("chat");
  const [failed, setFailed] = useState<Record<string, boolean>>({});
  // 历史回放是同步重建的：那时 server 基址可能还没就绪，同步算不出地址。
  // 这里等基址就绪后补算一次，避免留下一条永久的「无法播放」。
  const [lateSrc, setLateSrc] = useState<Record<string, string>>({});

  const pending = videos.filter((video) => !video.src && video.path);
  const pendingKey = pending.map((video) => `${video.path}|${video.sessionId ?? ""}`).join("\n");

  useEffect(() => {
    if (!pending.length) return;
    let cancelled = false;
    void window.meow.assetBaseReady?.().then((base) => {
      if (cancelled || !base) return;
      const next: Record<string, string> = {};
      for (const video of pending) {
        const src = window.meow.videoUrl?.(video.path, video.sessionId);
        if (src) next[`${video.path}-${video.sizeBytes}`] = src;
      }
      setLateSrc((value) => ({ ...value, ...next }));
    });
    return () => {
      cancelled = true;
    };
    // pendingKey 覆盖「哪些条目还缺地址」，videos 引用每次渲染都变
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingKey]);

  if (!videos.length) return null;
  return (
    <div className={className ? `mc-videos ${className}` : "mc-videos"}>
      {videos.map((video) => {
        const key = `${video.path}-${video.sizeBytes}`;
        const src = video.src ?? lateSrc[key];
        // 地址始终算不出来（server 没起来 / 非桌面环境）：不占位，别在历史里留一条死信息
        if (!src) return null;
        if (failed[key]) {
          return (
            <div key={key} className="mc-video-fallback">
              {t("tool.videoUnavailable")}
              <span className="mc-video-fallback__path">{video.path}</span>
            </div>
          );
        }
        return (
          <VideoPlayer
            key={key}
            src={src}
            name={video.name}
            onError={() => setFailed((value) => ({ ...value, [key]: true }))}
          />
        );
      })}
    </div>
  );
}
