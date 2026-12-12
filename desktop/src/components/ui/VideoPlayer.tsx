import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { useTranslation } from "react-i18next";
import { BsPauseFill, BsPlayFill } from "react-icons/bs";
import { LuMaximize2, LuMinimize2, LuVolume1, LuVolume2, LuVolumeX } from "react-icons/lu";
import { IconButton } from "./IconButton";
import { Spinner } from "./Spinner";
import "./Slider.css";
import "./VideoPlayer.css";

/** 光标停在播放器上静止多久后收起控制条（全屏与非全屏一致） */
const IDLE_HIDE_MS = 2500;

function formatTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "0:00";
  const total = Math.floor(seconds);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const rest = total % 60;
  const pad = (value: number) => String(value).padStart(2, "0");
  return hours > 0 ? `${hours}:${pad(minutes)}:${pad(rest)}` : `${minutes}:${pad(rest)}`;
}

/**
 * 自绘视频播放器：<video> 只负责解码，控制条全部自己画。
 * 播放/暂停、进度拖动（带缓冲条）、时间、静音与音量、全屏。
 */
export function VideoPlayer({
  src,
  name,
  className,
  onError,
}: {
  src: string;
  name: string;
  className?: string;
  onError?: () => void;
}) {
  const { t } = useTranslation("chat");
  const containerRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const seekRef = useRef<HTMLDivElement>(null);
  const [playing, setPlaying] = useState(false);
  const [waiting, setWaiting] = useState(false);
  const [current, setCurrent] = useState(0);
  const [duration, setDuration] = useState(0);
  const [buffered, setBuffered] = useState(0);
  const [volume, setVolume] = useState(1);
  const [muted, setMuted] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [volumeOpen, setVolumeOpen] = useState(false);
  // 光标静止就收起控制条：全屏时 :hover 恒成立，非全屏时也按同一节奏收
  const [idle, setIdle] = useState(false);
  const idleTimer = useRef<number | null>(null);

  // 换片时把读数归零，否则会残留上一条的时长与进度
  useEffect(() => {
    setPlaying(false);
    setWaiting(false);
    setCurrent(0);
    setDuration(0);
    setBuffered(0);
  }, [src]);

  useEffect(() => {
    const sync = () => setFullscreen(document.fullscreenElement === containerRef.current);
    document.addEventListener("fullscreenchange", sync);
    return () => document.removeEventListener("fullscreenchange", sync);
  }, []);

  const syncBuffered = useCallback((video: HTMLVideoElement) => {
    if (!video.duration || video.buffered.length === 0) {
      setBuffered(0);
      return;
    }
    setBuffered(video.buffered.end(video.buffered.length - 1) / video.duration);
  }, []);

  const togglePlay = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    if (video.paused) void video.play().catch(() => undefined);
    else video.pause();
  }, []);

  const seekTo = useCallback((clientX: number) => {
    const video = videoRef.current;
    const track = seekRef.current;
    if (!video || !track || !video.duration) return;
    const rect = track.getBoundingClientRect();
    if (rect.width <= 0) return;
    const ratio = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
    video.currentTime = ratio * video.duration;
    setCurrent(video.currentTime);
  }, []);

  const step = useCallback((delta: number) => {
    const video = videoRef.current;
    if (!video || !video.duration) return;
    video.currentTime = Math.min(video.duration, Math.max(0, video.currentTime + delta));
    setCurrent(video.currentTime);
  }, []);

  const toggleMute = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    const next = !muted;
    video.muted = next;
    setMuted(next);
    // 取消静音时不能停在 0 音量上，否则点了没声音
    if (!next && video.volume === 0) {
      video.volume = 0.6;
      setVolume(0.6);
    }
  }, [muted]);

  const changeVolume = useCallback((value: number) => {
    const video = videoRef.current;
    if (!video) return;
    video.volume = value;
    video.muted = value === 0;
    setVolume(value);
    setMuted(value === 0);
  }, []);

  const toggleFullscreen = useCallback(() => {
    const container = containerRef.current;
    if (!container) return;
    if (document.fullscreenElement) void document.exitFullscreen();
    else void container.requestFullscreen?.().catch(() => undefined);
  }, []);

  const markActive = useCallback(() => {
    setIdle(false);
    if (idleTimer.current !== null) window.clearTimeout(idleTimer.current);
    idleTimer.current = window.setTimeout(() => setIdle(true), IDLE_HIDE_MS);
  }, []);

  useEffect(() => {
    markActive();
    return () => {
      if (idleTimer.current !== null) {
        window.clearTimeout(idleTimer.current);
        idleTimer.current = null;
      }
    };
  }, [markActive]);

  const onSeekPointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    setDragging(true);
    seekTo(event.clientX);
  };
  const onSeekPointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (dragging) seekTo(event.clientX);
  };
  const onSeekPointerEnd = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging) return;
    seekTo(event.clientX);
    setDragging(false);
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  };

  const progress = duration > 0 ? Math.min(1, current / duration) : 0;
  const silent = muted || volume === 0;
  const VolumeIcon = silent ? LuVolumeX : volume < 0.5 ? LuVolume1 : LuVolume2;

  return (
    <div
      ref={containerRef}
      className={className ? `mc-vplayer ${className}` : "mc-vplayer"}
      role="group"
      aria-label={t("tool.videoAria", { name })}
      data-idle={idle}
      onMouseMove={markActive}
    >
      <div className="mc-vplayer__stage">
        <video
          ref={videoRef}
          className="mc-vplayer__video"
          src={src}
          preload="metadata"
          playsInline
          onLoadedMetadata={(event) => setDuration(event.currentTarget.duration || 0)}
          onTimeUpdate={(event) => {
            setCurrent(event.currentTarget.currentTime);
            syncBuffered(event.currentTarget);
          }}
          onProgress={(event) => syncBuffered(event.currentTarget)}
          onPlay={() => setPlaying(true)}
          onPause={() => setPlaying(false)}
          onWaiting={() => setWaiting(true)}
          onPlaying={() => setWaiting(false)}
          onVolumeChange={(event) => {
            setVolume(event.currentTarget.volume);
            setMuted(event.currentTarget.muted);
          }}
          onError={() => onError?.()}
        />
        <button
          type="button"
          className="mc-vplayer__surface"
          aria-label={playing ? t("tool.videoPause") : t("tool.videoPlay")}
          onClick={togglePlay}
        />
        {waiting ? (
          <span className="mc-vplayer__loading">
            <Spinner size={26} />
          </span>
        ) : null}

        <div className="mc-vplayer__bar">
          <button
            type="button"
            className="mc-vplayer__play"
            aria-label={playing ? t("tool.videoPause") : t("tool.videoPlay")}
            onClick={togglePlay}
          >
            {playing ? <BsPauseFill size={19} /> : <BsPlayFill size={19} />}
          </button>

          <div
            ref={seekRef}
            className="mc-vplayer__seek"
            role="slider"
            tabIndex={0}
            aria-label={t("tool.videoSeek")}
            aria-valuemin={0}
            aria-valuemax={Math.round(duration)}
            aria-valuenow={Math.round(current)}
            aria-valuetext={`${formatTime(current)} / ${formatTime(duration)}`}
            data-dragging={dragging}
            onPointerDown={onSeekPointerDown}
            onPointerMove={onSeekPointerMove}
            onPointerUp={onSeekPointerEnd}
            onPointerCancel={onSeekPointerEnd}
            onKeyDown={(event) => {
              if (event.key === "ArrowLeft") {
                event.preventDefault();
                step(-5);
              } else if (event.key === "ArrowRight") {
                event.preventDefault();
                step(5);
              } else if (event.key === "Home") {
                event.preventDefault();
                step(-duration);
              } else if (event.key === "End") {
                event.preventDefault();
                step(duration);
              }
            }}
          >
            <span className="mc-vplayer__track">
              <span className="mc-vplayer__buffer" style={{ width: `${buffered * 100}%` }} />
            <span className="mc-vplayer__fill" style={{ width: `${progress * 100}%` }} />
          </span>
          <span className="mc-vplayer__thumb" style={{ left: `${progress * 100}%` }} />
        </div>

        <span className="mc-vplayer__time">
          {formatTime(current)} / {formatTime(duration)}
        </span>

        <div
          className="mc-vplayer__volume"
          data-open={volumeOpen}
          onMouseEnter={() => setVolumeOpen(true)}
          onMouseLeave={() => setVolumeOpen(false)}
        >
          <IconButton
            size="sm"
            className="mc-vplayer__iconbtn"
            label={silent ? t("tool.videoUnmute") : t("tool.videoMute")}
            aria-expanded={volumeOpen}
            onClick={toggleMute}
            onFocus={() => setVolumeOpen(true)}
          >
            <VolumeIcon size={17} />
          </IconButton>
          <div className="mc-vplayer__volume-pop">
            <input
              className="mc-vplayer__volume-input"
              type="range"
              min={0}
              max={1}
              step={0.05}
              value={silent ? 0 : volume}
              aria-label={t("tool.videoVolume")}
              style={{ "--volume-fill": `${(silent ? 0 : volume) * 100}%` } as CSSProperties}
              onChange={(event) => changeVolume(Number(event.target.value))}
            />
          </div>
        </div>

        <IconButton
          size="sm"
          className="mc-vplayer__iconbtn"
          label={fullscreen ? t("tool.videoExitFullscreen") : t("tool.videoFullscreen")}
          onClick={toggleFullscreen}
        >
          {fullscreen ? <LuMinimize2 size={17} /> : <LuMaximize2 size={17} />}
        </IconButton>
        </div>
      </div>
    </div>
  );
}
