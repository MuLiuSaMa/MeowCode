# fixtures/workflow

`meow-workflow` 的 Node 契约录制。生成 / 复核命令：

```
node scripts/rust-workflow-contract.mjs write    # 只重建 cases.json + constants.json
node scripts/rust-workflow-contract.mjs record   # 重放全部用例并写 node/<case>.json
node scripts/rust-workflow-contract.mjs check    # 重跑并与录制逐字节比对（不写盘）
```

先 `pnpm build:agent`：脚本从 `dist/agent/workflow-runtime.js`（以及
`dist/agent/harness-document.js` 的 `builtinHarnessSeed`）导入被测实现。

## 文件

- `cases.json`：输入用例表。每个用例 = `{ name, harness, maxRepairs?, steps[] }`。
  `harness` 有三种：`{kind:"default"}`（不传 options，走标准档种子）、
  `{kind:"builtin", profile}`（`standard` / `minimal` / `complex`）、
  `{kind:"document", document}`（内联架构图）。`steps[]` 的 `op` 是
  `admit` / `gate` / `root-mutation` / `set-harness` / `reset` / `role-override`。
- `constants.json`：`MAIN_LANE_ID`、`DEFAULT_MAX_REPAIRS`、`GOVERNANCE_GATED_TOOLS`
  （Set 展开成数组，顺序即插入序）。
- `node/<case>.json`：录制结果。每个 step 记 `input`、`expect`、`expectJson`、
  `view`、`viewJson`。

## 字节契约

- `expectJson` / `viewJson` 是 Node `JSON.stringify` 的**原样输出**（无缩进、无结尾换行），
  Rust 侧用 `serde_json::to_string` 逐字节比对；键序、数字写法、字符串转义都算契约。
- `expect` / `view` 是同一串字节 `JSON.parse` 回来的可读副本；Rust 侧再比一次结构相等，
  防止脚本把两者写歪。
- `view`（每一步之后）包含 `needsAdmission / active / stalled / shouldContinue /
  rootAgentTools / rootAgentPrompt / frontier / state / snapshot`。`state` 是 Node 的
  `WorkflowRun` 原始形状（含 `closers`，`undefined` 键按 `JSON.stringify` 省略），
  `snapshot` 是 `snapshot()` 的投影。

`record` 会删掉 `node/` 里已经不在用例表里的旧文件；`check` 遇到多文件 / 缺文件 / 文本不一致
都会失败。
