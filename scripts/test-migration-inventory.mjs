#!/usr/bin/env node
/**
 * 测试迁移盘点：把 Node 侧 vitest 文件按「Rust 已有等价 / 无等价 / Electron 或插件宿主」分类，
 * 并把每条结论指到具体的 Rust 测试或 crate。
 *
 * 用法：
 *   node scripts/test-migration-inventory.mjs --counts
 *   node scripts/test-migration-inventory.mjs --markdown
 *   node scripts/test-migration-inventory.mjs --json
 *
 * vitest 用例明细由 `vitest list --json` 生成（本脚本不负责跑测试）。
 *   ./node_modules/.bin/vitest list --json > ~/.capy/work/node-tests.json
 */
import { readFileSync, readdirSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2);
const has = (flag) => args.includes(flag);

const vitestJsonArg = (() => {
  const i = args.indexOf("--vitest-json");
  return i >= 0 ? args[i + 1] : join(homedir(), ".capy", "work", "node-tests.json");
})();

const toPosix = (p) => p.replaceAll("\\", "/");
const rel = (p) => toPosix(relative(ROOT, p));

function walk(dir, predicate, out = []) {
  let entries;
  try {
    entries = readdirSync(dir);
  } catch {
    return out;
  }
  for (const name of entries) {
    const full = join(dir, name);
    let st;
    try {
      st = statSync(full);
    } catch {
      continue;
    }
    if (st.isDirectory()) {
      if (name === "node_modules" || name === "target" || name === ".git" || name === "release") continue;
      walk(full, predicate, out);
    } else if (predicate(full)) {
      out.push(full);
    }
  }
  return out;
}

// ---------- Node 侧 ----------

function nodeCounts() {
  let list;
  try {
    list = JSON.parse(readFileSync(vitestJsonArg, "utf8"));
  } catch (err) {
    throw new Error(`读不到 vitest list 结果：${vitestJsonArg}\n先跑：./node_modules/.bin/vitest list --json > ${vitestJsonArg}\n${err.message}`);
  }
  const counts = new Map();
  for (const test of list) {
    const file = toPosix(test.file).replace(/^[A-Za-z]:\/MeowCode\//, "");
    counts.set(file, (counts.get(file) ?? 0) + 1);
  }
  return counts;
}

// ---------- Rust 侧 ----------

const RUST_ROOT = join(ROOT, "meowcode-rs");

function parseRustTests() {
  const files = walk(RUST_ROOT, (f) => f.endsWith(".rs") && !f.includes("/target/"));
  const tests = [];
  for (const file of files) {
    const crate = rel(file).split("/")[1];
    const lines = readFileSync(file, "utf8").split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const attr = lines[i].trim();
      if (!/^#\[(tokio::)?test\b/.test(attr)) continue;
      let j = i + 1;
      while (j < lines.length && (lines[j].trim().startsWith("#[") || lines[j].trim() === "")) j++;
      const fn = lines[j]?.match(/\bfn\s+([a-zA-Z0-9_]+)\s*\(/);
      tests.push({
        crate,
        file: rel(file),
        name: fn ? fn[1] : `<line ${i + 1}>`,
        kind: attr.includes("tokio") ? "tokio" : "sync",
      });
    }
  }
  return tests;
}

// ---------- 分类 ----------
// 键是 Node 测试文件（相对仓库根）。每条：
//   group: rust | none | host
//   evidence: Rust 测试名 / crate / 说明
//   note: 可选，抽样结论或迁移注意
// group 语义：
//   rust = Rust 侧已有同行为契约或单测，模块删除时可随模块删
//   none = 当前没有 Rust 等价（要么先移植断言，要么只删无契约）
//   host = Electron / 渲染层 / JS 插件宿主，必须保留
const RULES = [
  // ===== src/agent：Rust 纯函数 / 存储 / 工具层 =====
  [/^src\/agent\/agent-definition\.test\.ts$/, "rust", "meow-agents::roles（fixtures/agents、fixtures/agent-definitions）", "抽查 1"],
  [/^src\/agent\/agent-profiles\.test\.ts$/, "rust", "meow-agents::profiles", ""],
  [/^src\/agent\/approval-rules\.test\.ts$/, "rust", "meow-approval::rules（fixtures/approval）", ""],
  [/^src\/agent\/command-policy\.test\.ts$/, "rust", "meow-approval::policy", ""],
  [/^src\/agent\/command-risk\.test\.ts$/, "rust", "meow-approval::risk（fixtures/approval）", ""],
  [/^src\/agent\/ask-questions\.test\.ts$/, "rust", "meow-tools::ask（fixtures/ask，432 条）", ""],
  [/^src\/agent\/context\.test\.ts$/, "rust", "meow-context::{estimate,breakdown}（fixtures/context）", ""],
  [/^src\/agent\/output-budget\.test\.ts$/, "rust", "meow-context::trim（fixtures/context）", ""],
  [/^src\/agent\/tool-budget\.test\.ts$/, "rust", "meow-context::trim / meow-tool-shared", ""],
  [/^src\/agent\/compaction\.test\.ts$/, "rust", "meow-context::compaction（纯函数部分）", "createCompactionSummary 仍走模型"],
  [/^src\/agent\/diff\.test\.ts$/, "rust", "meow-edit::diff（fixtures/edit）", ""],
  [/^src\/agent\/edit-content\.test\.ts$/, "rust", "meow-patch::text（fixtures/patch）", ""],
  [/^src\/agent\/patch\.test\.ts$/, "rust", "meow-patch::{patch,text}", ""],
  [/^src\/agent\/read-slice\.test\.ts$/, "rust", "meow-edit::read_slice", ""],
  [/^src\/agent\/multi-edit\.test\.ts$/, "rust", "meow-patch / meow-tool-write", ""],
  [/^src\/agent\/file-mentions\.test\.ts$/, "rust", "meow-mentions（fixtures/mentions，79 条纯解析）", "buildFileMentionContext 注入未迁"],
  [/^src\/agent\/harness-document\.test\.ts$/, "rust", "meow-store::harness_document（fixtures/harness）", ""],
  [/^src\/agent\/memory\.test\.ts$/, "rust", "meow-store::memory（fixtures/disk）", ""],
  [/^src\/agent\/prompt-segments\.test\.ts$/, "rust", "meow-prompt（fixtures/prompt，410 条）", ""],
  [/^src\/agent\/rules\.test\.ts$/, "rust", "meow-store::rules（fixtures/rules-write）", ""],
  [/^src\/agent\/session-store\.test\.ts$/, "rust", "meow-store / meow-session（fixtures/session、session-state）", "索引/快照刻意未迁"],
  [/^src\/agent\/session-search\.test\.ts$/, "rust", "meow-store::search（fixtures/disk）", ""],
  [/^src\/agent\/session-recovery\.test\.ts$/, "rust", "meow-core::resume（fixtures/resume）", ""],
  [/^src\/agent\/snapshot-store\.test\.ts$/, "rust", "meow-snapshot（fixtures/snapshot、rewind-routes）", "blob/GC 非逐字节"],
  [/^src\/agent\/learning\/.*\.test\.ts$/, "rust", "meow-learning（fixtures/learning）", ""],
  [/^src\/agent\/sandbox\/(denial|policy|runner-args)\.test\.ts$/, "rust", "meow-sandbox（fixtures/sandbox）", ""],
  [/^src\/agent\/exec\/(ansi|capture|posix-shell)\.test\.ts$/, "rust", "meow-sandbox / meow-tool-exec（部分单测）", ""],
  [/^src\/lsp\/(config|framing|manager)\.test\.ts$/, "rust", "meow-lsp（fixtures/lsp）", ""],
  [/^src\/git\/git\.test\.ts$/, "rust", "meow-git（fixtures/git，64 条）", "若要保留 Node git 回退则保留"],
  [/^src\/agent\/code-mode.*\.test\.ts$/, "rust", "meow-tool-exec::code_mode（fixtures/tool-exec）", ""],
  [/^src\/agent\/jobs?\.test\.ts$/, "rust", "meow-tool-exec::job（fixtures/tool-exec）", ""],
  [/^src\/agent\/job-tools\.test\.ts$/, "rust", "meow-tool-misc / meow-tool-exec", ""],
  [/^src\/agent\/job-watch\.test\.ts$/, "rust", "meow-tool-exec::job", ""],
  [/^src\/agent\/pdf\.test\.ts$/, "rust", "meow-tool-media", ""],
  [/^src\/agent\/video\.test\.ts$/, "rust", "meow-tool-media", ""],
  [/^src\/agent\/(web-fetch|web-search)\.test\.ts$/, "rust", "meow-tool-misc::web（fixtures/tool-misc）", ""],
  [/^src\/agent\/http\.test\.ts$/, "rust", "meow-providers::net（fixtures/net）", ""],
  [/^src\/agent\/sse\.test\.ts$/, "rust", "meow-providers（fixtures/net、providers）", ""],
  [/^src\/agent\/provider\.test\.ts$/, "rust", "meow-providers（fixtures/providers、cache）", ""],
  [/^src\/agent\/anthropic\.test\.ts$/, "rust", "meow-providers::anthropic_*（fixtures/net、providers）", ""],
  [/^src\/agent\/responses\.test\.ts$/, "rust", "meow-providers::responses（fixtures/providers）", ""],
  [/^src\/agent\/workflow-runtime\.test\.ts$/, "rust", "meow-workflow（fixtures/workflow）", ""],
  [/^src\/agent\/tool-catalog\.test\.ts$/, "rust", "meow-tools（29 个定义逐字节）", ""],
  [/^src\/agent\/tool-feedback\.test\.ts$/, "rust", "meow-tool-*（输出整形）", "先确认覆盖的是哪层"],
  [/^src\/agent\/tool-contract\.test\.ts$/, "rust", "meow-tool-core（契约表逐字节）", ""],
  [/^src\/agent\/tools\.test\.ts$/, "none", "meow-tools 只有定义；动态注册/执行分派仍在 Node", "T2：等工具执行器接线"],
  [/^src\/agent\/sandbox\/e2e\.test\.ts$/, "host", "Windows 真实进程；meow-sandbox 有 17 场景但不替代本机 FFI 冒烟", "保留到 Rust 执行器接管"],
  [/^src\/agent\/browser-.*\.test\.ts$/, "host", "Electron main 回环控制面，无 Rust 等价", ""],
  // runtime 系：meow-core 只有最小回合
  [/^src\/agent\/runtime.*\.test\.ts$/, "none", "meow-core 仅 text/read-tool/approval 三回合；21 个 runtime 测试是未覆盖行为清单", "T2：先移植"],
  [/^src\/agent\/agent-loop\.test\.ts$/, "none", "meow-core::stream/turn 是薄循环；重连/stop block/hooks/中断未覆盖", "T2"],
  [/^src\/agent\/verify.*\.test\.ts$/, "none", "无 Rust 等价（写后验证启发式）", "T2"],
  [/^src\/agent\/native-compaction\.test\.ts$/, "none", "meow-context 只有纯函数；原生压缩路径未迁", "T2"],
  [/^src\/agent\/(loop-guard|plan-freshness).*\.test\.ts$/, "none", "无 Rust 等价（循环检测/清单治理）", "T2"],
  [/^src\/agent\/instructions\.test\.ts$/, "none", "指令优先级/签名未迁", "T2"],
  [/^src\/agent\/provider-(fallback|error).*\.test\.ts$/, "none", "failover / 错误分类未迁", "T2"],
  [/^src\/agent\/turn-budget\.test\.ts$/, "none", "轮次预算未迁", "T2"],
  [/^src\/agent\/(prompt-budget|prompt-cache-prefix)\.test\.ts$/, "none", "上下文预算/前缀未接进回合", "T2"],
  [/^src\/agent\/(commit-message|memory-extraction|title-generator|prompt-polish|prompt-suggestion|prompt-optimize|prompt-trajectory|speech-style|logging|trace|redact|workspace-watcher|request-projection|request-snapshot)\.test\.ts$/, "none", "无 Rust 实现（产品文案/诊断/导出类）", "T3：删除即接受能力消失"],
  [/^src\/agent\/session-export.*\.test\.ts$/, "none", "无 Rust 实现", "T3"],
  [/^src\/agent\/(models-list|stage|reasoning-catalog)\.test\.ts$/, "none", "无 Rust 等价；stage/reasoning-catalog 先搬 desktop", "stage 搬走后删"],
  // ===== src/server =====
  [/^src\/server\/data-import\.test\.ts$/, "rust", "meow-import（fixtures/import*）", ""],
  [/^src\/server\/marketplace.*\.test\.ts$/, "rust", "meow-marketplace（fixtures/marketplace*）", ""],
  [/^src\/server\/.*rewind.*\.test\.ts$/, "rust", "meow-snapshot / meow-server::routes_rewind（fixtures/rewind-routes）", ""],
  [/^src\/server\/(plugins|restart|concurrency|sandbox-routes|extensions|perf-probe|magpie-providers).*\.test\.ts$/, "host", "插件/进程/并发/沙箱路由，迁到 plugin-host 后仍需", ""],
  [/^src\/server\/.*\.test\.ts$/, "none", "路由仍由 Node runtime 内存态服务；Rust 只接管 63/159 路径", "T2：随路由分支删"],
  // ===== src/plugins：JS 宿主 =====
  [/^src\/plugins\/.*\.test\.ts$/, "host", "jiti 加载、hook 执行、MCP 生命周期、OAuth、UI 槽位——插件宿主回归防线", ""],
  // ===== desktop：Electron / 渲染层 =====
  [/^desktop\/.*\.test\.ts$/, "host", "Electron 主进程 / 渲染层，明确不迁", ""],
];

function classify(file) {
  for (const [re, group, evidence, note] of RULES) {
    if (re.test(file)) return { group, evidence, note };
  }
  return { group: "unmapped", evidence: "", note: "" };
}

// ---------- 输出 ----------

const node = nodeCounts();
const rustTests = parseRustTests();
const rustByCrate = new Map();
for (const t of rustTests) {
  if (!rustByCrate.has(t.crate)) rustByCrate.set(t.crate, []);
  rustByCrate.get(t.crate).push(t);
}

const rows = [...node.entries()]
  .filter(([f]) => f.startsWith("src/") || f.startsWith("desktop/"))
  .map(([file, count]) => ({ file, count, ...classify(file) }))
  .sort((a, b) => a.file.localeCompare(b.file));

const stats = { rust: 0, none: 0, host: 0, unmapped: 0 };
const caseStats = { rust: 0, none: 0, host: 0, unmapped: 0 };
for (const row of rows) {
  stats[row.group]++;
  caseStats[row.group] += row.count;
}

if (has("--rust")) {
  for (const t of rustTests) console.log(`${t.crate}\t${t.file}\t${t.name}`);
} else if (has("--details")) {
  const disk = walk(join(ROOT, "src"), (f) => f.endsWith(".test.ts"))
    .concat(walk(join(ROOT, "desktop"), (f) => f.endsWith(".test.ts")))
    .map(rel)
    .filter((f) => !f.startsWith("desktop/release/"))
    .sort();
  for (const file of disk) {
    const source = readFileSync(join(ROOT, file), "utf8");
    const imports = [...source.matchAll(/^import\s+(?:type\s+)?(?:[^"']+from\s+)?["']([^"']+)["']/gm)]
      .map((m) => m[1])
      .filter((s) => s.startsWith("."));
    const describes = [...source.matchAll(/^\s*describe\(\s*["'`]([^"'`]+)/gm)].map((m) => m[1]).slice(0, 3);
    const cases = [...source.matchAll(/^\s*(?:it|test)(?:\.\w+)*\(\s*["'`]([^"'`]+)/gm)].map((m) => m[1]).slice(0, 3);
    console.log(`${file}\t${node.get(file) ?? 0}\t${[...new Set(imports)].slice(0, 5).join(" ")}\t${describes.join(" | ")}\t${cases.join(" | ")}`);
  }
} else if (has("--counts")) {
  for (const row of rows) console.log(`${row.count}\t${row.group}\t${row.file}`);
  console.log(`\n# files=${rows.length} cases=${rows.reduce((n, r) => n + r.count, 0)}`);
  console.log(`# ${JSON.stringify({ files: stats, cases: caseStats })}`);
} else if (has("--json")) {
  console.log(JSON.stringify({ files: stats, cases: caseStats, rows, rust: Object.fromEntries(rustByCrate) }, null, 2));
} else {
  console.log("| 文件 | 用例 | 结论 | 依据（Rust 测试 / crate） | 备注 |");
  console.log("|---|---:|---|---|---|");
  const label = { rust: "已有 Rust 等价", none: "无 Rust 等价", host: "Electron / 插件宿主", unmapped: "待定" };
  for (const row of rows) console.log(`| \`${row.file}\` | ${row.count} | ${label[row.group]} | ${row.evidence} | ${row.note} |`);
  console.log(`\n文件：${stats.rust} rust / ${stats.none} none / ${stats.host} host / ${stats.unmapped} unmapped`);
  console.log(`用例：${caseStats.rust} rust / ${caseStats.none} none / ${caseStats.host} host / ${caseStats.unmapped} unmapped`);
  console.log(`Rust 测试：${rustTests.length} 条，${rustByCrate.size} 个 crate`);
}
