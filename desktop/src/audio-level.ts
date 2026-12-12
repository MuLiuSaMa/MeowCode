/**
 * 系统声音律动：Windows 回环采集 + Web Audio 频谱分析的共享单例。
 *
 * 主进程为渲染层的 getDisplayMedia 注册了 loopback 音频自动放行（仅 Windows），
 * 这里拿到回环流后用 AnalyserNode 读频谱，按 24 个对数频段算出各自的电平，
 * rAF 逐帧回调给订阅者；跳转条把每根刻度映射到一个频段，像迷你均衡器一样
 * 一根一根变长变短跳动。多处实例共享同一路采集，开关关闭或没有订阅者时
 * 不启动任何采集，全部退订即停。
 */

/** 频段数：每根刻度按序取一个频段 */
export const BAND_COUNT = 24;

/** 对数分布的频段 bin 边界 [lo, hi)：低频段窄、高频段宽（能量集中低频，对数分布每段才均匀跳动） */
export function bandEdges(binCount: number, bands: number): Array<[number, number]> {
  const maxBin = Math.max(bands, Math.floor(binCount * 0.8));
  const edges: Array<[number, number]> = [];
  let prev = 1;
  for (let i = 0; i < bands; i++) {
    // 低频段理想边界会塌缩到同一个 bin：强制 +1 去重，保证每段至少占一个 bin
    const hi = Math.max(prev + 1, Math.min(maxBin, Math.floor(Math.pow(maxBin, (i + 1) / bands))));
    edges.push([prev, hi]);
    prev = hi;
  }
  return edges;
}

/**
 * 频段原始电平：段内平均归一化 + 轻度高频补偿（高频能量天然偏低），
 * 结果钳到 0..1 写入 out。只保真不放大：动态范围交给下面的滚动峰值 AGC 处理。
 */
export function bandLevels(
  data: Uint8Array,
  edges: Array<[number, number]>,
  out: Float32Array,
): void {
  const last = out.length - 1;
  for (let i = 0; i < out.length; i++) {
    const [lo, hi] = edges[i] ?? [0, 0];
    let sum = 0;
    for (let bin = lo; bin < hi; bin++) sum += data[bin] ?? 0;
    const avg = sum / Math.max(1, hi - lo);
    const tilt = 1 + (last > 0 ? 1.2 * (i / last) : 0);
    out[i] = Math.min(1, (avg / 255) * tilt);
  }
}

/** AGC 峰值地板：静音时不去放大底噪 */
const PEAK_FLOOR = 0.15;

/**
 * 滚动峰值 AGC：各频段除以滚动峰值再过幂曲线（顶部留余量，只有真峰值才顶满），
 * 音量大小不再决定跳动幅度——安静的歌照样跳满全程，吵的歌不会钉死在最长。
 * 峰值上行立即跟随、下行每帧 ×0.995（60fps 下约 2 秒半衰），返回新峰值。
 */
export function normalizeBands(
  raw: Float32Array,
  prevPeak: number,
  out: Float32Array,
  floor = PEAK_FLOOR,
): number {
  let frameMax = 0;
  for (const value of raw) frameMax = Math.max(frameMax, value);
  const peak = frameMax > prevPeak ? frameMax : Math.max(floor, prevPeak * 0.995);
  for (let i = 0; i < out.length; i++) {
    out[i] = Math.pow(Math.min(1, raw[i] / peak), 1.3);
  }
  return peak;
}

/** 单频段平滑：起音快（跳动干脆）、收音稍慢（不闪烁），60fps 下的经验值 */
export function smoothBand(prev: number, next: number): number {
  return prev + (next - prev) * (next > prev ? 0.6 : 0.18);
}

type BandsListener = (bands: Float32Array) => void;
type ActiveListener = (active: boolean) => void;

let enabled = false;
/** 采集已启动并逐帧回调 */
let running = false;
/** 启停中（getDisplayMedia 是异步放行，避免重复发起） */
let starting = false;
/** 采集不可用（非 Windows / 无设备 / 被拒）：静默降级，重开开关才重试 */
let unavailable = false;
let ctx: AudioContext | null = null;
let stream: MediaStream | null = null;
/** MediaStreamAudioSourceNode 必须持有引用：内联创建、无人引用时可能被 GC，分析器从此收不到声音 */
let sourceNode: MediaStreamAudioSourceNode | null = null;
let rafId = 0;
/** 最近一次采集失败的时间：用户手势重试时做冷却，避免连续弹采集 */
let lastFailureAt = 0;
/** 用户手势/窗口焦点重试只绑一次 */
let retryBound = false;
/** 同一次启用里只提示一次「采集不可用」，设备切换后自动重试不再刷提示 */
let failureNotified = false;
/** 走原生 WASAPI 助手：Windows 上优先，绕开 Chromium loopback 的耳机驱动问题 */
let nativeMode = false;
/** 采集启动令牌：StrictMode 退订/重订或窗口关闭时让旧 start 的结果失效 */
let startToken = 0;
/** StrictMode/HMR 会瞬间退订又重订：退订后晚一拍再真正停，别掐掉刚开始的采集 */
let stopTimer: number | null = null;
let nativeOff: (() => void) | null = null;
/** 原生频段的量级比 Web byte-frequency 小两个数量级：独立峰值 + 更低地板 */
let nativePeak = 0.02;

function nativeAvailable(): boolean {
  return window.meow?.audioPulseSupported === true;
}

function ingestNativeBands(bands: number[]): void {
  for (let index = 0; index < BAND_COUNT; index += 1) {
    const value = Number(bands[index]);
    // 原生频段是线性幅度，量级比 Chromium 的 byte-frequency 小；抬一档再交给
    // 共同的滚动峰值 AGC，安静的音乐也能看到刻度行程。
    raw[index] = Number.isFinite(value) ? Math.min(1, Math.max(0, value * 20)) : 0;
  }
  nativePeak = normalizeBands(raw, nativePeak, agc, 0.02);
  for (let index = 0; index < BAND_COUNT; index += 1) {
    smooth[index] = smoothBand(smooth[index], agc[index]);
  }
  for (const listener of bandsListeners) listener(smooth);
}

const edges = bandEdges(512, BAND_COUNT); // fftSize 1024 → 512 个 bin
const raw = new Float32Array(BAND_COUNT);
const agc = new Float32Array(BAND_COUNT);
const smooth = new Float32Array(BAND_COUNT);
let peak = PEAK_FLOOR;

const bandsListeners = new Set<BandsListener>();
const activeListeners = new Set<ActiveListener>();

function notifyActive(active: boolean): void {
  for (const listener of activeListeners) listener(active);
}

function tick(node: AnalyserNode, buffer: Uint8Array<ArrayBuffer>): void {
  node.getByteFrequencyData(buffer);
  bandLevels(buffer, edges, raw);
  peak = normalizeBands(raw, peak, agc);
  for (let i = 0; i < BAND_COUNT; i++) smooth[i] = smoothBand(smooth[i], agc[i]);
  for (const listener of bandsListeners) listener(smooth);
  rafId = requestAnimationFrame(() => tick(node, buffer));
}

async function start(): Promise<void> {
  const token = ++startToken;
  try {
    if (nativeAvailable()) {
      const bridge = window.meow;
      nativeMode = true;
      nativeOff = bridge.onAudioPulse((payload) => {
        if (payload.type === "bands" && Array.isArray(payload.bands)) {
          ingestNativeBands(payload.bands);
          return;
        }
        if (payload.type === "error") {
          console.warn("[audio-level] native helper failed:", payload.message);
          unavailable = true;
          lastFailureAt = Date.now();
          if (!failureNotified && enabled && bandsListeners.size > 0) {
            failureNotified = true;
            window.dispatchEvent(new CustomEvent("meow:audio-pulse-failed"));
          }
          stopCapture();
        }
      });
      const result = await bridge.audioPulseStart();
      if (token !== startToken) return;
      if (!result?.ok) {
        nativeOff?.();
        nativeOff = null;
        nativeMode = false;
        throw new Error(result?.error ?? "audio pulse helper failed");
      }
      running = true;
      failureNotified = false;
      notifyActive(true);
      return;
    }
    const media = await navigator.mediaDevices.getDisplayMedia({ video: true, audio: true });
    // 视频轨是 getDisplayMedia 的强制要求，拿到就停掉，只留回环音频
    for (const track of media.getVideoTracks()) track.stop();
    const audioTrack = media.getAudioTracks()[0];
    if (!audioTrack) {
      for (const track of media.getTracks()) track.stop();
      throw new Error("no loopback audio track");
    }
    if (!enabled || bandsListeners.size === 0) {
      // 等待采集放行期间开关/订阅者已撤：直接丢弃，不算「不可用」
      audioTrack.stop();
      return;
    }
    stream = new MediaStream([audioTrack]);
    // 音频设备切换 / 回环被系统结束时自动重建采集（暂停状态由手势恢复）
    audioTrack.addEventListener("ended", () => {
      if (!enabled || bandsListeners.size === 0 || !running) return;
      stopCapture();
      unavailable = false;
      sync();
    });
    const audioCtx = new AudioContext();
    ctx = audioCtx;
    if (audioCtx.state === "suspended") {
      // 冷启动自动开启时可能还没有用户手势：监听首次交互补一次恢复
      const resume = () => void audioCtx.resume().catch(() => {});
      window.addEventListener("pointerdown", resume, { once: true });
      window.addEventListener("keydown", resume, { once: true });
      void audioCtx.resume().catch(() => {});
    }
    const node = audioCtx.createAnalyser();
    node.fftSize = 1024;
    sourceNode = audioCtx.createMediaStreamSource(stream);
    sourceNode.connect(node);
    // 回环音频绝不连 destination：分析后再播回去会双重出声
    tick(node, new Uint8Array(node.frequencyBinCount));
    running = true;
    failureNotified = false;
    notifyActive(true);
  } catch (error) {
    // 启动早期（还没有用户手势）或系统音频设备切换时 getDisplayMedia 可能被拒；
    // 不能把「不可用」永久钉死，等下一次点击/窗口聚焦再试。
    unavailable = true;
    lastFailureAt = Date.now();
    console.warn("[audio-level] loopback capture failed:", error);
    if (!failureNotified && enabled && bandsListeners.size > 0) {
      failureNotified = true;
      window.dispatchEvent(new CustomEvent("meow:audio-pulse-failed"));
    }
    stopCapture();
  } finally {
    starting = false;
  }
}

function stopCapture(): void {
  startToken += 1;
  if (stopTimer !== null) {
    window.clearTimeout(stopTimer);
    stopTimer = null;
  }
  if (nativeMode || nativeOff) {
    nativeMode = false;
    nativeOff?.();
    nativeOff = null;
    void window.meow.audioPulseStop().catch(() => undefined);
  }
  if (rafId) {
    cancelAnimationFrame(rafId);
    rafId = 0;
  }
  if (running) {
    running = false;
    notifyActive(false);
  }
  if (sourceNode) {
    sourceNode.disconnect();
    sourceNode = null;
  }
  if (stream) {
    for (const track of stream.getTracks()) track.stop();
    stream = null;
  }
  if (ctx) {
    void ctx.close().catch(() => {});
    ctx = null;
  }
  smooth.fill(0);
  peak = PEAK_FLOOR;
  nativePeak = 0.02;
}

/** Chromium 的 getDisplayMedia 需要用户激活；Electron 自动放行采集也绕不开这一层。 */
function hasUserActivation(): boolean {
  const activation = (
    navigator as Navigator & { userActivation?: { hasBeenActive: boolean } }
  ).userActivation;
  return !activation || activation.hasBeenActive;
}

/**
 * 用户手势 / 窗口回到前台时解除「不可用」并重试。
 * 启动瞬间 nav 可能在用户还没点过窗口时就挂载，getDisplayMedia 会被 Chromium 的
 * 用户激活要求拒绝；旧实现把 unavailable 永久置位，之后怎么点都不会再采集。
 * 这里在任意 pointerdown / keydown / focus / 回到可见时做一次带冷却的重试。
 */
function bindActivationRetry(): void {
  if (retryBound) return;
  retryBound = true;
  const retry = () => {
    if (!enabled || bandsListeners.size === 0 || running || starting) return;
    if (unavailable) {
      if (Date.now() - lastFailureAt < 5_000) return;
      unavailable = false;
    }
    sync();
  };
  window.addEventListener("pointerdown", retry, { passive: true });
  window.addEventListener("keydown", retry);
  window.addEventListener("focus", retry);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) retry();
  });
  // 换默认播放设备/插拔耳机：立刻解除不可用并重试（Chrome 的回环采集失败
  // 常见于某些耳机驱动；切到别的输出设备后无需重启应用）
  navigator.mediaDevices?.addEventListener("devicechange", () => {
    if (!enabled || bandsListeners.size === 0) return;
    if (nativeMode || nativeOff) {
      // 原生助手在默认输出切换后要重新拉起（旧的 loopback 绑定旧端点）
      stopCapture();
      unavailable = false;
      sync();
      return;
    }
    if (running || starting) return;
    unavailable = false;
    sync();
  });
}

/** 有开关且有订阅者才真正采集；否则确保已停 */
function sync(): void {
  bindActivationRetry();
  if (enabled && ctx?.state === "suspended") {
    void ctx.resume().catch(() => undefined);
  }
  const shouldRun = enabled && bandsListeners.size > 0;
  if (shouldRun) {
    if (stopTimer !== null) {
      window.clearTimeout(stopTimer);
      stopTimer = null;
    }
    // 原生可用就不允许 Web loopback 占着：早期启动/HMR 可能已经拉起了 Web 采集
    if (nativeAvailable() && running && !nativeMode) {
      stopCapture();
    }
    const canStart = nativeAvailable() || hasUserActivation();
    if (!running && !starting && !unavailable && canStart) {
      starting = true;
      void start();
    }
    return;
  }
  // 没有订阅者：晚一拍再停。React StrictMode 挂载时会 setup→cleanup→setup，
  // 立刻停会把刚开始的音频采集（含 host 的 ready 等待）一起取消。
  if ((running || starting) && stopTimer === null) {
    stopTimer = window.setTimeout(() => {
      stopTimer = null;
      if (bandsListeners.size === 0) stopCapture();
    }, 250);
  }
}

/** App 按偏好调用；开启时清除「不可用」标记（重试一次采集），随后重算启停 */
export function setAudioPulseEnabled(next: boolean): void {
  if (enabled === next) return;
  enabled = next;
  if (next) {
    unavailable = false;
    failureNotified = false;
  }
  sync();
}

/**
 * 跳转条挂载时订阅 24 个频段电平（0..1，每帧回调同一个 Float32Array，只读）；
 * 退订时调用返回的函数。onActiveChange 在采集开始/停止时触发（用于挂/摘 data-pulse），
 * 订阅时先同步一次当前态。
 */
export function subscribeAudioLevel(
  onBands: BandsListener,
  onActiveChange?: ActiveListener,
): () => void {
  bandsListeners.add(onBands);
  if (onActiveChange) {
    activeListeners.add(onActiveChange);
    onActiveChange(running);
  }
  sync();
  return () => {
    bandsListeners.delete(onBands);
    if (onActiveChange) activeListeners.delete(onActiveChange);
    sync();
  };
}


// 渲染层重载/关闭时主动停掉原生助手，避免主进程里留下一个孤儿采集进程。
// Node 单测也会导入本模块，那里没有 window。
if (typeof window !== "undefined") {
  window.addEventListener("beforeunload", () => stopCapture());
}
if (import.meta.hot) import.meta.hot.dispose(() => stopCapture());


