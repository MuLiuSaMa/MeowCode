/**
 * 探测 Godot-MCP 的 Streamable HTTP 端点。
 * 401 = 服务已起来但 token 不匹配；200/400/405/406 = 端点活着（MCP 握手由客户端完成）。
 */
const http = require("node:http");

function probeOnce({ url, token, timeoutMs = 2500 }) {
  return new Promise((resolve) => {
    let target;
    try {
      target = new URL(url);
    } catch {
      resolve({ ok: false, status: 0, reason: "invalid url" });
      return;
    }
    if (!["127.0.0.1", "localhost", "::1"].includes(target.hostname)) {
      resolve({ ok: false, status: 0, reason: "non-loopback host" });
      return;
    }
    const request = http.request(
      {
        hostname: target.hostname,
        port: target.port,
        path: `${target.pathname}${target.search}`,
        method: "GET",
        timeout: timeoutMs,
        headers: {
          Accept: "text/event-stream, application/json",
          ...(token ? { Authorization: `Bearer ${token}` } : {}),
        },
      },
      (response) => {
        response.resume();
        const status = response.statusCode ?? 0;
        resolve({
          ok: status === 200 || status === 400 || status === 405 || status === 406,
          status,
          authMismatch: status === 401,
          reason: status === 401 ? "unauthorized" : "",
        });
      },
    );
    request.on("timeout", () => {
      request.destroy();
      resolve({ ok: false, status: 0, reason: "timeout" });
    });
    request.on("error", (error) => resolve({ ok: false, status: 0, reason: error.message }));
    request.end();
  });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function waitForMcp({ url, token, timeoutMs = 300_000, intervalMs = 1500, signal, onAttempt }) {
  const started = Date.now();
  let attempt = 0;
  while (Date.now() - started < timeoutMs) {
    if (signal?.aborted) return { ok: false, aborted: true };
    attempt += 1;
    const result = await probeOnce({ url, token });
    onAttempt?.(result, attempt);
    if (result.ok) return result;
    await sleep(intervalMs);
  }
  return { ok: false, status: 0, reason: "timeout" };
}

module.exports = { probeOnce, waitForMcp };
