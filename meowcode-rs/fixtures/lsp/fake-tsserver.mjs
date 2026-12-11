// 契约用的本地假 tsserver：换行分隔输入、Content-Length 分帧输出（与 VS Code 一致）。
//
// 收发报文写进 <cwd>/transcript.jsonl，行为由 <cwd>/fixture-behavior.json 控制
// （`hangCommands` 里的命令不回包，用于超时用例）。
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { createInterface } from "node:readline";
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
const hangCommands = new Set(behavior.hangCommands ?? []);

log({ event: "started", pid: process.pid });
process.on("exit", (code) => {
  try {
    log({ event: "exited", code });
  } catch {
    // 收尾阶段写不进去就算了
  }
});

const open = new Map();

function send(message) {
  const body = Buffer.from(JSON.stringify(message), "utf8");
  log({ dir: "out", message });
  process.stdout.write(`Content-Length: ${body.length}\r\n\r\n`);
  process.stdout.write(body);
}

function respond(seq, body) {
  send({ seq: 0, type: "response", request_seq: seq, success: true, body });
}

function readContent(file) {
  try {
    return readFileSync(file, "utf8");
  } catch {
    return open.get(file) ?? "";
  }
}

function diagnosticsFor(file) {
  const content = readContent(file);
  if (!content.includes("BAD")) return [];
  return [
    {
      start: { line: 2, offset: 3 },
      end: { line: 2, offset: 6 },
      text: "Type 'string' is not assignable to type 'number'.",
      code: 2322,
      category: "error",
      source: "typescript",
      fileName: file,
    },
  ];
}

function handle(message) {
  if (!message || typeof message !== "object") return;
  if (message.type !== "request") return;
  const args = message.arguments ?? {};
  if (hangCommands.has(message.command)) return;
  switch (message.command) {
    case "open":
      open.set(args.file, args.fileContent ?? "");
      respond(message.seq, {});
      return;
    case "reload":
      open.set(args.file, readContent(args.file));
      respond(message.seq, {});
      return;
    case "semanticDiagnosticsSync":
      respond(message.seq, diagnosticsFor(args.file));
      return;
    case "syntacticDiagnosticsSync":
      respond(message.seq, []);
      return;
    case "exit":
      process.exit(0);
      return;
    default:
      respond(message.seq, {});
  }
}

const rl = createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  let parsed;
  try {
    parsed = JSON.parse(line);
  } catch {
    return;
  }
  log({ dir: "in", message: parsed });
  try {
    handle(parsed);
  } catch {
    // 假服务器不该因为一条坏报文而崩
  }
});

void path;
