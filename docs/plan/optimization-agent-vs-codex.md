# MeowCode × codex：Agent 优化清单（子 Agent / 命令策略 / MCP Resources / 交互进程）

> **状态（2026-12-04）：四项与 §5 小项已全部落地**；本文保留作设计与验收记录，不要当待办读。
>
> | 项 | 落地位置 |
> |---|---|
> | P0 子 Agent 生命周期 | `src/agent/tools.ts` 的 task schema；`src/agent/runtime.ts` 的 `runSubagentTask` + `listSubagents` / `interruptSubagent` / `stopSubagent`；`types.ts` / `session-store.ts` 的 `stoppedAt` |
> | P1 命令策略层 | `src/agent/command-policy.ts`；`runtime.ts` 的 `executeToolCall` 与 `runCodeHostTool` 审批链 |
> | P2 MCP resources | `src/plugins/mcp.ts` 的 `listResources` / `readResource` / `registerResourceTools` |
> | P3 交互进程 | `src/agent/jobs.ts` 的 `resize`；`job-tools.ts` 的 resize action；`promoted-jobs.ts` 的 write 明确报错 |
> | 小项 `context_status` compact | `runtime.ts` 的 `contextStatusOutputFor` + `prepareNextTurn`；`tool-contract.ts` 改非并行 |
>
> 验收：`npx vitest run` 2646 通过；`tsc -p tsconfig.json --noEmit` 与 `tsc -p desktop/tsconfig.json --noEmit` 均无错误。
>
> 来源：与 `codex-main`（只读参考仓库，Rust 实现）的 Agent 能力对照。只借鉴设计，不移植代码。
> 关联文档：`docs/plan/optimization.md`（四项已全部落地的历史清单，新问题不追加）、`docs/plan/gap-analysis-meowcode-vs-cchaha.md`（与 cc-haha 的对照报告）。
>
> 原则：每项可独立验收、落到函数级、不碰无关主循环。本文只描述改法，不含任何代码变更。

## 怎么读

- **§0 是一页决策表**，只想看结论看它。
- **P0 可以直接开工**：子 Agent 生命周期只动 `task` 工具与 runtime 的子 Agent 分支，不碰模型请求链路。
- **P1 与 P2 无依赖**，可并行；P3 最小，依赖桌面 job-host 已有能力。
- **§5 是小项取舍**，§7 是明确不做的事，避免后来人重复讨论。

优先级判据三条，不按 codex 的原始模块划分：

1. 收益是否直接可感知（能不能止损 / 会不会漏审批 / 覆盖面）
2. 改动面是否够小（文件数 × 是否触碰 `runtime.ts` 这个热点）
3. 是否有明确验收口径（能写成断言或可观察现象）

**已对齐、不进本清单**（与 codex 对照后确认无需补）：回合中插话与输入队列、自动压缩（0→3 档降级 + 预热摘要）、四档权限 + Windows 沙箱、输出上限恢复、流断线自动重连、循环重复提醒、AGENTS.md / skills、`run_code`（等价 Code Mode）、hooks（含 PreCompact / SessionEnd 桥接）、rewind / 内容寻址快照、MCP OAuth、`tool_search` 懒加载。

---

## §0 一页决策表

| 编号 | 优化项 | 解决的问题 | 语义结论 | 改动面 | 量级 | 风险 | 依赖 | 验收口径 |
|---|---|---|---|---|---|---|---|---|
| **P0** | 子 Agent 生命周期 | 只能生不能管：无法枚举、无法中止跑偏的子 Agent | `task` 增 `list / interrupt / stop` | `tools.ts` task schema；`runtime.ts` 子 Agent 分支 + 新方法 | M（1~2 天） | 中 | 无 · 碰 runtime 子 Agent 路径 | `list` 可见运行中子 Agent；`interrupt` 后可 `resume`；`stop` 后 `resume` 被拒 |
| **P1** | 命令策略层 | 只有「批过一次记一条」的前缀，没有可手写的 allow/ask/deny | `.meowcode/policy.json` + `command-policy.ts` | `runtime.ts` 审批门禁 + `run_code` 桥 | M（1~2 天） | 中 | 无 · 碰 runtime 审批主路径 | deny 带理由拒绝；high-risk 即使 allow 仍审批；坏文件沿用旧快照 |
| **P2** | MCP resources | 只接了 tools，带资源的 MCP server 用不上 | 每 server 两个 deferred 入口工具 | `mcp.ts` 封装 + 注册 | S~M（1 天） | 低 | SDK 1.32.1 已具备 · 不碰 runtime | fixture 可列/读；二进制落盘；不支持时静默降级 |
| **P3** | 交互进程 / PTY | 前台命令无 stdin；提升后的 job 不能输入 | resize 透传 + 引导文案 + 提升任务明确报错 | `jobs.ts` / `server.ts` / `promoted-jobs.ts`（job-host 已具备） | S（半天） | 低 | 桌面 job-host · 不碰 runtime | 桌面 background 可交互；resize 生效；前台超时文案指向 background |
| 小项 | `context_status` 加 compact | 模型不能主动压缩上下文 | 请求式压缩（安全点执行） | `tools.ts` / `runtime.ts` / `agent-loop.ts` / `tool-contract.ts` | S（半天） | 低 | 无 · 碰 runtime 压缩路径 | 调用后下一轮请求前生成 compaction 条目 |

**为什么 P0 排第一**：子 Agent 已经是日常能力，派生后模型只能 `wait`，跑偏时既不能枚举也不能止损，这是可控性问题；P1 解决 auto 模式的信任边界；P2 是覆盖面；P3 是体验补齐。

---

## §1 P0：子 Agent 生命周期

### 1.1 现状

- `task` 工具定义在 `src/agent/tools.ts:577-636`，`mode` 枚举只有 `spawn / resume / fork / wait`（`:597`），参数 `agent_id`（`:601`）、`timeout_ms`（`:605`）、`background`（`:620`）。没有「列出 / 打断 / 终止」。
- 分发在 `src/agent/runtime.ts:6889` `runSubagentTask`：`wait` → `:6904`，`resume` → `:6905-6955`，`spawn / fork` 走 `beginSubagent`（`:6259`）。
- 运行态在内存 `liveSubagents`（`runtime.ts:1238`，`LiveSubagent` 带 completion Promise）；`liveSubagentIds`（`:2384`）。子会话落盘 `sessionsDir/subagents/<父id>/<agentId>.jsonl`（`:6176`、`:6294`、`:6864`）；父会话摘要 getter 在 `session-store.ts:1230`，条目追加 `session-store.ts:1118`。
- 已有取消能力：`abortSubagent(agentId)`（`runtime.ts:7027-7032`，只停 live）、`steerSubagent`（`:7035-7041`，入队插话不中止）、HTTP `POST /session/subagents/:id/abort`（`server.ts:2807-2821`）。
- 状态枚举 `types.ts:9`：`running | completed | failed | aborted | interrupted`；摘要 `types.ts:1457-1470`。事件 `subagent_started`（`runtime.ts:6389-6400`）、`subagent_completed`（`:6597-6612`），payload 见 `types.ts:334-346`、`362-377`。
- **问题**：模型派生后只能 `wait`；无法枚举「我现在挂了哪些子 Agent」，也无法中止跑偏的，只能等它跑完或用户手动处理。

### 1.2 语义定义（与 codex multi_agents_v2 对照）

| mode | 语义 | codex 对应 | 现状 |
|---|---|---|---|
| `spawn / resume / fork / wait` | 现有 | spawn / followup / — | 已实现 |
| `list` | 合并 live 与父会话摘要，返回 `agentId / 描述 / 类型 / 后台 / 状态 / 耗时 / 可否 resume` | list | 缺失 |
| `interrupt` | 中止当前回合，保留子会话与历史，可再 `resume` | interrupt | 缺失 |
| `stop` | 中止 + 留墓碑，之后 `resume / fork` 一律拒绝，幂等 | stop | 缺失 |

三条设计决定：

1. **不新增状态枚举**。`stop` 复用 `aborted` 状态 + `stoppedAt` 墓碑字段；避免 11 语 UI 与全链路状态机改动。`interrupt` 就是现有的 abort（无墓碑），`resume` 仍可续聊（现有 resume 入口 `runtime.ts:7110` 只拒 live）。
2. **幂等**。已结束且已有墓碑 → 返回「已停止」；已结束无墓碑 → 补墓碑；不 live 且无记录 → 明确报错。
3. **跨父校验**。`agent_id` 必须属于当前会话（沿用 `parentSessionId` 校验），不允许操作别的会话的子 Agent。

### 1.3 方案

- `tools.ts:577-636`：`mode` 枚举加 `list / interrupt / stop`；描述补「`list` 发现后台子 Agent；`interrupt` 打断后可续聊；`stop` 终止后不可续聊」。`agent_id` 对 `list` 可选，对 `interrupt / stop` 必填。
- `runtime.ts:6896` 的 mode 归一化必须显式加三个分支——**现在未知 mode 会落到 `spawn`**，漏加会静默变成派生新 Agent。
- 在 `abortSubagent`（`:7027`）旁新增：
  - `listSubagents(session)`：`liveSubagents` + `session.subagents` 合并去重，输出精简文本（不带完整 prompt）。
  - `interruptSubagent(agentId)`：复用 `abortSubagent`，等待最多 3 秒让 run 落定，返回最终 status。
  - `stopSubagent(agentId)`：先写墓碑再 abort；返回 `stopped`。
- 墓碑：`SubagentSummary` 与父会话 subagent 条目加 `stoppedAt?: string`；`session-store.ts:1118` 的 `appendSubagent` 输入与 `:1230` 的投影 getter 透传；`resume / fork` 入口（`:7110`）检查墓碑并返回「该子 Agent 已被 stop，请用 spawn 新建」。
- 并发槽位随 `liveSubagents` 删除释放；**回合预算不返还**（与现有 abort 语义一致），文档与工具描述都写明。
- UI（可选，不阻塞）：`SubagentsTab` 对带 `stoppedAt` 的条目显示「已停止」，11 语。

### 1.4 改动清单

| 文件 | 改什么 |
|---|---|
| `src/agent/tools.ts` | task schema `:577-636`：mode 枚举、描述、参数说明 |
| `src/agent/runtime.ts` | `runSubagentTask` `:6889/:6896` 三个分支；`:7026` 附近新增 list / interrupt / stop；`:7110` 墓碑校验；事件 payload 可选加 `stopped` |
| `src/agent/types.ts` | `SubagentSummary` `:1457-1470` 加 `stoppedAt` |
| `src/agent/session-store.ts` | `appendSubagent` `:1118` 与 `subagents` getter `:1230` 透传 `stoppedAt` |
| `desktop/src/components/panel/SubagentsTab.tsx` | 可选：已停止文案（11 语） |
| 测试 | `runtime.subagent.test.ts` 扩 list / interrupt / stop；工具目录快照同步 |

### 1.5 可复用

`abortSubagent`（`:7027`）、`steerSubagent`（`:7035`）、`liveSubagentIds`（`:2384`）、`session.subagents`、`appendSubagent`、`live.completion` 的等待机制、现有 abort 端点。

### 1.6 验收

```bash
cd D:/MeowCode && npx vitest run src/agent/runtime.subagent.test.ts
```

手工链路：`background=true` spawn → `list` 看到 `running` → `interrupt` → status 为 `aborted` 且 `resume` 成功 → `stop` → `resume` 返回明确拒绝。回归：普通 `spawn / wait / resume / fork` 行为不变，并发上限不受影响。

### 1.7 风险与回退

- **abort 与 complete 双结算竞态**：stop 先写墓碑再 abort；`completeSubagent` 以墓碑为准，不覆盖 `stoppedAt`。
- **幂等**：已停止再 stop 不报错；不存在的 id 返回明确错误。
- **预算**：stop 不返还 `subagentBudget`，与 abort 一致；若后续要返还，需单独评估并发上限语义。
- **回退**：revert 提交即可；`stoppedAt` 是可选字段，老会话无感。

### 1.8 不做

- 不新增 `stopped` 状态枚举（避免 11 语与 UI 全链路改动）。
- 不做跨父会话的子 Agent 枚举（只限当前会话）。
- 不做 codex 的 agent-graph / message-board（见 §7）。

---

## §2 P1：命令策略层

### 2.1 现状

- 规则只来自「审批后记住」：`rememberApproval`（`runtime.ts:1643-1681`）按 path / command-prefix / command-exact / tool 落规则；结构 `approval-rules.ts:13-24`，上限 200（`:27`），前缀提取 `commandPrefix`（`:116-130`），匹配 `matchApprovalRule`（`:158-194`）。
- 高危识别 `command-risk.ts` 的 `assessCommandRisk`（`:99-187`），类别档位 `:4-16`（high：disk_system / recursive_delete / credential_access / remote_exec / inline_exec / destructive_git）。
- 门禁顺序 `executeToolCall`（`runtime.ts:8845-8969`）：read-only 拒绝 `:8849` → 工作区外拒绝 `:8875` → 强制确认（删除 `:8889`、后台 `:8897`、高危 git `:8902`）→ 记住的规则 `:8904-8912` → full `:8931` / auto `:8935` / remembered `:8942` → 审批 `:8959`。
- `run_code` 宿主桥同构：风险 `:8281`、记住规则 `:8320`。
- **问题**：不能预先声明「某命令永远问 / 永远禁」；没有 deny 语义；策略只能事后学，粒度是单条前缀。

### 2.2 目标与语义

手写 `.meowcode/policy.json`：

```json
{
  "version": 1,
  "rules": [
    { "id": "no-force-push", "action": "deny", "match": { "kind": "command-prefix", "value": "git push --force" }, "reason": "禁止强推" },
    { "id": "ask-publish", "action": "ask", "match": { "kind": "command-prefix", "value": "npm publish" }, "reason": "发布需确认" }
  ]
}
```

- `action`：`allow | ask | deny`；`kind`：`command-exact | command-prefix`（本期生效）；`path | tool` 只校验结构、不生效（留扩展）。
- 优先级：`deny > ask > allow`；同级 `exact` > 最长 `prefix`。
- **边界**（写死，避免策略变成绕过入口）：
  - `deny` → 直接拒绝，文案带 `reason` 与规则 id。
  - `ask` → 强制审批；**full 模式不豁免**（项目策略是红线，不是权限模式）。
  - `allow` → 仅对常规命令生效；`command-risk` high、删除确认、后台确认、高危 git 仍审批；read-only 仍拒绝；工作区外仍拒绝。
- 与 `approvals.json` 的关系：`deny / ask` 覆盖已记住的 allow；`allow` 不回写 approvals；两者同时命中取更严。
- 热加载：按 mtime 缓存现读；解析失败沿用上次快照 + log warn，**不 fail-open**；首次解析失败且无快照 → 视为空策略。
- 本期无 UI，手写 JSON。

### 2.3 方案

- 新建 `src/agent/command-policy.ts`：`loadCommandPolicy(workspace)`、`matchCommandPolicy(policy, tool, command)`。匹配语义复用 approval-rules 的 `SHELL_META`（`:29`）与前缀边界（`:116-130`），含元字符的命令不匹配前缀（只允许 exact），防止 `git push; rm -rf` 拼接绕过。
- 接入点：`executeToolCall` 在 `:8904` 记住规则之前求值：
  1. read-only / 越界 / 强制确认先判（不变）
  2. policy `deny` → 拒绝
  3. `commandRisk.level === "high"` → policy `allow` 不生效
  4. policy `ask` → 跳过 auto / remembered / full 的自动批准，进入 `:8959` 审批
  5. policy `allow` → `approved = true`，审批记录写 `reason: "policy"`
  6. 其余走现有链路
- `run_code` 桥在 `:8281` / `:8320` 同构复用同一函数。
- 测试 `src/agent/command-policy.test.ts`。

### 2.4 改动清单

| 文件 | 改什么 |
|---|---|
| `src/agent/command-policy.ts` | **新建**：类型、mtime 缓存、解析、匹配 |
| `src/agent/command-policy.test.ts` | **新建** |
| `src/agent/runtime.ts` | `executeToolCall` `:8904` 前接入；`run_code` 桥 `:8281` / `:8320` |
| 文档 | `.meowcode/policy.json` 的格式说明（本文即为准） |

### 2.5 可复用

`approval-rules.ts` 的 `SHELL_META` 与前缀边界、exact → prefix 的匹配顺序、`command-risk` 的 level 判断、`approvals.json` 的原子写惯例。

### 2.6 验收

```bash
cd D:/MeowCode && npx vitest run src/agent/command-policy.test.ts src/agent/approval-rules.test.ts src/agent/command-risk.test.ts
```

手测：写 deny `git push --force` → `run_command` 被拒且输出 reason；写 ask `npm publish` → auto 模式仍弹审批；写 allow + 高危命令 → 仍审批；改坏 JSON → 沿用上次快照；删掉 `policy.json` → 行为与现在完全一致。

### 2.7 风险与回退

- **前缀拼接绕过**：复用 `SHELL_META`，含元字符只走 exact。
- **热加载竞态**：mtime 缓存 + 失败保留旧快照。
- **误配封死常用命令**：拒绝文案带规则 id 与 reason，删规则即恢复。
- **回退**：删除 `policy.json` 即恢复旧行为；代码路径无迁移。

### 2.8 不做

- 不做 UI（本期手写 JSON）。
- 不做 Starlark 或其他策略语言。
- 不做 `path / tool` 规则生效（只留 schema）。
- 不做 per-agent 策略继承。

---

## §3 P2：MCP resources

### 3.1 现状

- `McpClientLike`（`src/plugins/mcp.ts:323-333`）只有 `listTools / callTool / close`；超时 list 10s / call 60s（`:335-336`）；`connectServer`（`:611-683`）；`listTools`（`:634`）；命名 `mcp__<server>__<tool>`（`:637`）；注册 `registerDynamicTool`（`:656-662`）；契约 `:650-655`。
- 配置 `readMcpConfig`（`:91`）：`~/.meowcode/mcp.json` + 工作区 `.meowcode/mcp.json`。
- 动态工具默认 deferred（`tools.ts:1186`），`tool_search` 发现（`tools.ts:843`）。
- SDK `@modelcontextprotocol/sdk` 1.32.1（`package.json:31`）已带 `getServerCapabilities`（client/index.d.ts:159）、`listResources`（`:322`）、`listResourceTemplates`（`:355`）、`readResource`（`:387`）。
- **问题**：只接 tools，MCP resources 用不上；带文档 / 数据资源的 server 只能靠工具曲线救国。

### 3.2 目标

- server 声明 `capabilities.resources` 时，自动注册两个 deferred 动态工具：`mcp__<server>__list_resources`、`mcp__<server>__read_resource`。
- 不把每个 resource 单独做成工具（避免 schema 爆炸）；资源模板只作提示，不自动展开。
- 二进制 / 超大资源落盘，返回路径 + mime + size；文本超限截断并留可续读指针。
- 不支持 resources 的 server 静默降级，不报错。

### 3.3 方案

- `McpClientLike` 扩可选 `getServerCapabilities?`、`listResources?`、`readResource?`（最小类型，测试可注入）。
- `connectServer` 在 `listTools` 后检查 capabilities；命中则注册两个工具：
  - `list_resources`：入参 `{ cursor? }`，返回 `{ resources: [{ uri, name, mimeType? }], nextCursor? }` 的精简文本。
  - `read_resource`：入参 `{ uri }`，返回文本或落盘路径。
- `McpManager` 加 `listResources(name, params)` / `readResource(name, uri)`，复用 server `timeoutMs`（默认 60s）。
- 契约：`readOnly: true`、`parallelSafe: true`、`sideEffects: "network"`；`requiresApproval` 跟 `entry.config.trust === false`。
- 落盘：文本 > 64KB 或 blob → `persistToolOutput` → `.meowcode/tool-output/`；返回工作区相对路径。
- 命名冲突沿用现有「已注册跳过」（`:638-640`）。

### 3.4 改动清单

| 文件 | 改什么 |
|---|---|
| `src/plugins/mcp.ts` | `McpClientLike` `:323-333` 扩可选方法；`connectServer` `:611-683` 加 capability 检查与两个工具注册；`McpManager` 加 listResources / readResource |
| `src/plugins/mcp.test.ts` | fixture 带 resources 的 server；断言注册 / 调用 / 降级 |
| 契约 | 动态工具注册时给契约，`tool-contract.ts` 不用改 |

### 3.5 可复用

`registerDynamicTool`、`toToolDefinition`、server `timeoutMs`、`tool_search` 发现机制、`persistToolOutput` / `truncateWithSpill`。

### 3.6 验收

```bash
cd D:/MeowCode && npx vitest run src/plugins/mcp.test.ts
```

fixture 带 resources → `tool_search` 可见 → `list_resources` 返回目录 → `read_resource` 文本返回内容；blob 返回 spill 路径；无 resources 的 server 不注册、不报错。

### 3.7 风险与回退

- SDK 返回结构差异（`contents` 数组、blob base64）：按 1.32.1 类型写，兼容缺失字段。
- 分页 `nextCursor`：list 支持透传。
- 超大资源：落盘 + 截断。
- 回退：去掉注册即可，无持久数据。

### 3.8 不做

- 不做 MCP prompts（codex 也未实现，需求未出现）。
- 不做 resource 订阅 / 变更通知。
- 不做 resources 自动变工具。

---

## §4 P3：交互进程 / PTY（缩范围）

### 4.1 现状

- 前台 `run_command`（`tools.ts:549-575`）→ `runShellCommand`（`exec/shell.ts:24-50`，`closeStdin: true` 在 `:47`）→ `capture.ts` spawn `stdio: ["ignore", "pipe", "pipe"]`（`:82-89`）→ 超时提升 `tools.ts:2644-2655` → `jobs.adopt` → promoted-jobs，其 `write` 是空实现（`promoted-jobs.ts:174-176`）。
- 桌面后台 job 已是真 PTY：`background=true` → `desktop/job-host.cjs` `/job/start`（`:63-78`）→ `terminals.createSession`；`/job/input`（`:116-125`）→ `writeSession`；`/job/resize`（`:126-135`）已存在。
- `src/agent/jobs.ts` 的 `JobManager` 接口（`:46-56`）没有 resize；HTTP manager（`:65-70`）没透传；本地 manager 是管道。
- node-pty 仅 desktop 依赖（`desktop/package.json:19`）；agent server 由 Electron fork，不能 require node-pty。
- **问题**：前台命令无 stdin，交互式命令只能挂到超时；提升后的 job 不能输入（静默空实现）；模型不知道该用 background。

### 4.2 目标

不做自建 PTY。把现有桌面 PTY 路径用顺：补 resize 透传、明确交互引导、提升任务给明确报错。

### 4.3 方案

1. **resize 透传**：`JobManager` 加可选 `resize?(id, cols, rows)`；HTTP manager 调 `/job/resize`；本地 manager no-op（文档声明不支持）。`job` 工具可选加 `resize` action（低优先）。
2. **前台引导**：`run_command` 描述（`tools.ts:549-555`）与超时文案（`:2595-2597`）补一句「交互式命令请用 `background=true` + `job input`」；promoted-jobs 的 `write` 从空实现改为明确报错「该任务由前台命令提升，无 stdin；请用 `background=true` 重启」。
3. **本地 manager**：保持管道；`resize` no-op；文档写明非桌面环境不支持真 PTY。

### 4.4 改动清单

| 文件 | 改什么 |
|---|---|
| `src/agent/jobs.ts` | `JobManager` `:46-56` 加 `resize?`；HTTP manager 调 `/job/resize`；本地 no-op |
| — | 无需改 `server.ts`：`JobManager` 直接调用 job-host 的 `/job/resize`，server 不做代理 |
| `src/agent/promoted-jobs.ts` | `write` `:174-176` 改明确报错 |
| `src/agent/tools.ts` | `run_command` 描述 `:549-555`、超时文案 `:2595-2597` 补 background 引导 |
| `desktop/job-host.cjs` | 无需改（`/job/resize` 已有 `:126-135`） |
| 测试 | `jobs.test.ts` 覆盖 resize 透传 / no-op；promoted-jobs `write` 报错 |

### 4.5 可复用

job-host 的 `/job/resize`、`/job/input`；`terminals.resizeSession` / `writeSession`；现有 `background=true` → 终端页签链路。

### 4.6 验收

- 桌面：`background=true` 跑 node REPL → `job input` 写 `1+1` → `output` 读到 `2`；拖动终端窗口 → TUI 程序重绘。
- 前台：跑 `Read-Host` → 超时文案指向 background 路径；提升后 `job input` 返回明确错误。
- `jobs.test.ts` 绿。

### 4.7 风险与回退

- 桌面 / 本地行为分叉：接口可选 + 文档声明。
- resize 时序：job 尚未 attach 时返回 false，不报错。
- 回退：移除 resize 透传与文案。

### 4.8 不做

- agent server 内建 PTY（依赖不可达，且会与桌面终端双份）。
- 前台命令自动升级 PTY。
- 双终端 / 终端复用重构。

---

## §5 小项取舍

### 5.1 `context_status` 加 compact（做，顺手）

- 现状：`context_status` 虚拟工具（`tools.ts:672-684`，无参数），runtime 分支 `:5717-5718` / `:8619`，输出 `contextStatusOutput`（`runtime.ts:3365`）。手动压缩已有 `compactSession`（`:3119-3138`），但它拒绝回合中调用（`:3122-3123`：`compactingSession` / `turnAbort` 都抛错）。
- **方案：请求式压缩**。`context_status` 加 `action: "status" | "compact"`；`compact` 不直接调 `compactSession`（会抛「A turn is already running」），而是设 `pendingCompaction` 标记，由 agent-loop 在工具批结束后、下一次模型调用前的安全点执行；回合已结束则直接调用 `compactSession`。返回「已安排 / 已完成」。
- **契约**：`tool-contract.ts:78` 的 `context_status` 从 `READ_ONLY` 改为非并行（`parallelSafe: false`），同步 `agent-loop.ts:73` 的 `READ_ONLY_PARALLEL_TOOLS`（移除 `context_status`）。
- 验收：回合中调用 compact → 下一轮请求前生成 compaction 条目；重复调用不炸；`agent-loop` 相关测试绿。
- 风险：压缩与流式输出竞态；压缩期间 `canAcceptPrompt` 拒绝新 prompt（`:2447-2451` 已有）。

### 5.2 混合批并行（不做）

现状 `agent-loop.ts:654-712` 只有全部 `parallelSafe` 才并行，混合批串行。改造要处理审批串行、abort、结果顺序、earlyRun 复用，收益不确定。进 §7。

---

## §6 实施顺序

```
P0 子 Agent（1~2 天，可控性）
  → P1 命令策略（1~2 天，auto 信任边界；可与 P2 并行）
  → P2 MCP resources（1 天，覆盖面）
  → P3 交互进程（半天，体验）
  → 小项 context_status compact（半天，随手）
```

每项完成后单独跑一次全量：

```bash
cd D:/MeowCode && npx vitest run && npx tsc -p tsconfig.json --noEmit
cd D:/MeowCode && npx tsc -p desktop/tsconfig.json --noEmit
```

（`cd` 必须用大写盘符，否则 vitest 会因模块双实例在 `describe` 处集体报 `Cannot read properties of undefined (reading 'config')`。）

---

## §7 不做的事

| 不做 | 理由 |
|---|---|
| codex 的 agent-graph-store / message-board 多 Agent 黑板 | MeowCode 没有「多条会话共享一条人类消息流」的场景，子 Agent 由父会话管理；等出现真实需求再引入 |
| codex granular 五类审批（sandbox / rules / skill / request_permissions / elicitations） | 四档 + 单次审批 + 新策略层已覆盖当前产品形态 |
| 服务端压缩（compact_remote_v2） | 无 OpenAI 后端 |
| seatbelt / bwrap | Windows 产品；现有 Windows 沙箱是优势 |
| ghost snapshot | codex 已降级废弃 |
| agent server 自建 PTY / Code Mode 移植 | 桌面 job-host 已是真 PTY；`run_code` 已等价 Code Mode |
| 混合批并行调度 | 收益不确定，改循环调度风险高 |
| MCP prompts | codex 也未实现；需求未出现 |

---

_与 `codex-main` 的对照仅作设计参考；本文只描述改法，不含任何代码变更。_
