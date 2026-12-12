/**
 * 原生系统声音频谱助手（meow-audio-pulse.exe）的生命周期与协议解析。
 *
 * Chromium 的 `getDisplayMedia` loopback 在部分 USB 耳机驱动上会直接报
 * `NotReadableError`；这个助手走 WASAPI loopback（Discord/Teams 同一条路），
 * 输出 24 个原始频段电平，主进程只负责转发给渲染层。
 */
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const START_TIMEOUT_MS = 5_000;

function createAudioPulseHost({
  exePath,
  send,
  platform = process.platform,
  log = console,
} = {}) {
  let child = null;
  let ready = false;
  let intentionalStop = false;
  let startWaiters = [];

  const resolveExe = () => (typeof exePath === "function" ? exePath() : exePath);

  function settleStart(result) {
    const waiters = startWaiters;
    startWaiters = [];
    for (const waiter of waiters) waiter(result);
  }

  function handleLine(line) {
    let payload;
    try {
      payload = JSON.parse(line);
    } catch {
      return;
    }
    if (payload?.type === "ready") {
      ready = true;
      settleStart({ ok: true });
      return;
    }
    if (payload?.type === "bands" || payload?.type === "error") {
      try {
        send?.(payload);
      } catch {
        /* 渲染层已销毁：忽略 */
      }
      if (payload.type === "error") {
        settleStart({ ok: false, error: payload.message ?? "audio pulse helper failed" });
      }
    }
  }

  function cleanupProcess() {
    const current = child;
    child = null;
    ready = false;
    if (!current) return;
    current.stdout?.removeAllListeners();
    current.stderr?.removeAllListeners();
    current.removeAllListeners();
  }

  function start() {
    if (platform !== "win32") {
      return Promise.resolve({ ok: false, error: "Audio pulse helper is Windows-only." });
    }
    if (child && ready) return Promise.resolve({ ok: true });
    if (child) {
      return new Promise((resolve) => {
        startWaiters.push(resolve);
      });
    }
    const exe = resolveExe();
    if (!exe || !fs.existsSync(exe)) {
      return Promise.resolve({ ok: false, error: "Audio pulse helper is not built." });
    }
    intentionalStop = false;
    const proc = spawn(exe, [], {
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    child = proc;
    let buffer = "";
    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (chunk) => {
      buffer += chunk;
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) break;
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (line) handleLine(line);
      }
    });
    proc.stderr.setEncoding("utf8");
    proc.stderr.on("data", (chunk) => {
      const text = String(chunk).trim();
      if (text) log.warn?.("[audio-pulse]", text);
    });
    proc.once("error", (error) => {
      const message = `Audio pulse helper failed to start: ${error.message}`;
      settleStart({ ok: false, error: message });
      cleanupProcess();
      if (!intentionalStop) send?.({ type: "error", message });
    });
    proc.once("exit", (code, signal) => {
      const wasReady = ready;
      cleanupProcess();
      if (intentionalStop) return;
      const message = `Audio pulse helper exited (${code ?? signal ?? "unknown"}).`;
      settleStart({ ok: false, error: message });
      if (wasReady) send?.({ type: "error", message });
    });

    return new Promise((resolve) => {
      startWaiters.push(resolve);
      const timer = setTimeout(() => {
        if (ready) return;
        settleStart({ ok: false, error: "Audio pulse helper did not become ready." });
      }, START_TIMEOUT_MS);
      timer.unref?.();
    });
  }

  function stop() {
    intentionalStop = true;
    settleStart({ ok: false, error: "Audio pulse helper stopped." });
    const current = child;
    cleanupProcess();
    if (!current) return;
    try {
      current.stdin?.write("stop\n");
      current.stdin?.end();
    } catch {
      /* ignore */
    }
    const timer = setTimeout(() => {
      try {
        current.kill();
      } catch {
        /* ignore */
      }
    }, 300);
    timer.unref?.();
  }

  return {
    start,
    stop,
    get running() {
      return Boolean(child);
    },
  };
}

module.exports = { createAudioPulseHost };
