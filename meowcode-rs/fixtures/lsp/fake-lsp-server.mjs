// 契约用的本地假 LSP 服务器：标准 Content-Length 分帧的 JSON-RPC。
//
// Node 与 Rust 两端各自拉起它，把收发报文按顺序写进 <cwd>/transcript.jsonl，再由两侧的测试
// 逐条比对——这样 initialize 结果、请求/响应、诊断推送、超时、断连、进程清理都能录下来，且
// 完全不依赖本机是否装了真实的语言服务器。
//
// 行为由 <cwd>/fixture-behavior.json 控制（缺省即「正常」）：
//   { "mode": "normal" | "no-publish" | "exit-after",
//     "exitAfter": 2,
//     "hangMethods": ["hang"],
//     "serverRequests": ["workspace/configuration"] }
//
// 归一化：rootUri / rootPath / 文件 URI 换成占位符，processId 换成 <PID>——两端的进程号与
// 临时目录本来就不一样。
import { appendFileSync, readFileSync, existsSync } from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = process.cwd();
const rootUri = pathToFileURL(root).href;
const rootForward = root.replace(/\\/g, "/");
const logPath = path.join(root, "transcript.jsonl");

function normalize(text) {
  // 写进 transcript 的是 JSON 文本：反斜杠已经被转义成 `\\`，两种形态都要替换。
  const variants = [
    [rootUri, "<ROOT_URI>"],
    [rootForward, "<ROOT_FWD>"],
    [root, "<ROOT>"],
  ];
  let out = text;
  for (const [needle, replacement] of variants) {
    out = out.replaceAll(needle, replacement);
    out = out.replaceAll(JSON.stringify(needle).slice(1, -1), replacement);
  }
  return out.replace(/"processId":-?\d+/g, '"processId":"<PID>"');
}

function log(entry) {
  appendFileSync(logPath, `${normalize(JSON.stringify(entry))}\n`, "utf8");
}

let behavior = {};
const behaviorPath = path.join(root, "fixture-behavior.json");
if (existsSync(behaviorPath)) {
  behavior = JSON.parse(readFileSync(behaviorPath, "utf8"));
}
const mode = behavior.mode ?? "normal";
const exitAfter = behavior.exitAfter ?? 0;
const hangMethods = new Set(behavior.hangMethods ?? []);
const serverRequests = behavior.serverRequests ?? [];

log({ event: "started", pid: process.pid, mode });
process.on("exit", (code) => {
  try {
    log({ event: "exited", code });
  } catch {
    // 进程已经在收尾，写不进去就算了
  }
});

let buffer = Buffer.alloc(0);
let received = 0;

function send(message) {
  const body = Buffer.from(JSON.stringify(message), "utf8");
  log({ dir: "out", message });
  process.stdout.write(`Content-Length: ${body.length}\r\n\r\n`);
  process.stdout.write(body);
}

function publish(uri, text, version) {
  if (mode === "no-publish") return;
  const diagnostics = text.includes("BAD")
    ? [
        {
          range: {
            start: { line: 0, character: 0 },
            end: { line: 0, character: 3 },
          },
          severity: 1,
          code: "FAKE1",
          source: "fake",
          message: "fake semantic error",
        },
      ]
    : [];
  send({
    jsonrpc: "2.0",
    method: "textDocument/publishDiagnostics",
    params: { uri, version, diagnostics },
  });
}

function handle(message) {
  if (!message || typeof message !== "object") return;
  // 客户端对服务端请求的应答（没有 method）不该再被当成请求处理。
  if (typeof message.method !== "string") return;
  const method = message.method;
  if (method === "initialize") {
    if (hangMethods.has("initialize")) return;
    send({
      jsonrpc: "2.0",
      id: message.id,
      result: { capabilities: { textDocumentSync: 1 } },
    });
    return;
  }
  if (method === "initialized") {
    // 服务端主动请求客户端：验证 answerServerRequest 的报文形状。
    for (const request of serverRequests) {
      const params =
        request === "workspace/configuration"
          ? { items: [{ section: "fake" }, { section: "other" }] }
          : { message: "hello" };
      send({ jsonrpc: "2.0", id: 900 + serverRequests.indexOf(request), method: request, params });
    }
    return;
  }
  if (method === "shutdown") {
    send({ jsonrpc: "2.0", id: message.id, result: null });
    return;
  }
  if (method === "exit") {
    process.exit(0);
  }
  if (method === "textDocument/didOpen" || method === "textDocument/didChange") {
    const doc = message.params.textDocument;
    const text =
      method === "textDocument/didOpen"
        ? doc.text
        : (message.params.contentChanges?.[0]?.text ?? "");
    publish(doc.uri, text, doc.version);
    return;
  }
  if (message.id !== undefined) {
    if (hangMethods.has(method)) return;
    send({ jsonrpc: "2.0", id: message.id, result: { echo: method } });
  }
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const headerEnd = buffer.indexOf("\r\n\r\n");
    if (headerEnd < 0) return;
    const header = buffer.subarray(0, headerEnd).toString("ascii");
    const match = /Content-Length:\s*(\d+)/i.exec(header);
    if (!match) {
      buffer = buffer.subarray(headerEnd + 4);
      continue;
    }
    const length = Number(match[1]);
    const bodyStart = headerEnd + 4;
    if (buffer.length < bodyStart + length) return;
    const body = buffer.subarray(bodyStart, bodyStart + length).toString("utf8");
    buffer = buffer.subarray(bodyStart + length);
    let parsed;
    try {
      parsed = JSON.parse(body);
    } catch {
      continue;
    }
    log({ dir: "in", message: parsed });
    received += 1;
    if (mode === "exit-after" && received >= exitAfter) {
      // 立刻退出：模拟语言服务器中途断连。
      process.exit(0);
    }
    try {
      handle(parsed);
    } catch {
      // 假服务器不该因为一条坏报文而崩
    }
  }
});

process.stdin.on("end", () => {
  process.exit(0);
});

// 兜底：父进程被杀掉时不要留孤儿（taskkill /T 已经覆盖，这里只是防御）。
process.on("SIGTERM", () => process.exit(0));
void path;
