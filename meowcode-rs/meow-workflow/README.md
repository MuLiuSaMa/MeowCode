# meow-workflow

`src/agent/workflow-runtime.ts`（717 行）的 Rust 纯逻辑移植：tier 准入、lane 依赖推进、
门禁序列 / 角色绑定、失败回跳与阻塞、修复次数上限、状态 / 快照 / 前沿报告。

纯内存、无 IO。落盘（`.meowcode/harness.json`）、事件广播，以及回合循环 / 工具执行的
接线都在上层，不属于本 crate。

## 与 Node 的对应

| Rust | Node（`src/agent/workflow-runtime.ts`） |
| --- | --- |
| `WorkflowRuntime::new` / `Default` | `constructor`（L212） |
| `set_harness` | `setHarness`（L238） |
| `role_override` / `root_agent_tools` / `root_agent_prompt` | `roleOverride`（L251）、两个 getter（L258–L265） |
| `needs_admission` / `active` / `stalled` / `should_continue` | L270–L288 |
| `reset` | L290 |
| `admit` | `admit`（L341） |
| `note_root_mutation` | `noteRootMutation`（L473） |
| `apply_child_gate` | `applyChildGate`（L488） |
| `frontier` | `frontier`（L604） |
| `snapshot` | `snapshot`（L628） |
| `state` / `WorkflowRun::to_json` | `state` getter（L267） |
| `GateVerdict` / `gate_verdict` | L675 |
| `fail_reason` / `string_list` / `clip` / `same_path` | L696–L716 |
| `WorkflowTier` / `GateOnFail` / `HarnessGateStep` | L11–L32、L81–L130 |

架构图文档的**校验**（`validateHarnessDocument`，`harness-document.ts` L127）与三档内置种子
（L627）不重复实现：直接复用 `meow_store::harness_document`，它已经用同一份 Node 导出
fixtures（`meowcode-rs/fixtures/harness/builtin/seeds.json`）做过契约对齐。本 crate 只做
「文档 → 门禁序列 / 覆盖项」的推导（`src/harness.rs`）。

## 语义速查

- **tier**：`T0` 无门禁（声明即完成）；`T1` 一条隐式 `main` lane；`T2` 显式 lanes + DAG。
  门禁序列来自架构图的 `tier-gate` 边（按 `order` 升序，并列按 `id.localeCompare(_, "en")`），
  `gate-role` 边给出关账角色。没有 `tier-gate` 边的 tier 一律「无门禁即完成」——
  这条判断在 T1/T2 的 lanes 校验**之前**，所以极简档种子下 T2 传了非法 lanes 也会成功。
- **lane**：`queued`（依赖未满足）→ `active` → `done`；返工超限或 `onFail=block` → `blocked`。
  依赖满足的 queued lane 在每次 lane 完成时前进一步（`advance`），全部 done 才置
  `completed`；空 lanes 不会被判完成。
- **门禁**：序列里第一道非 `passed` 的门禁就是当前门禁。关账角色必须匹配；同一 lane 的
  关账者必须与此前所有门禁的关账者不同（独立性）。通过后落下一次门禁，最后一关通过则
  lane 变 `done`。
- **判定**（吃宿主已校验的 `ChildResult`，fail-closed）：`invalid` 或非 `completed` 一律失败；
  `implementer` 要 `filesChanged` 非空；`reviewer` 容 `major` / `minor`、但 `critical` 失败；
  `juror` / `goal-checker` 连 `major` 也算失败（default-FAIL）；`verifier` / `fresh-verifier`
  要求至少一条命令且退出码全 0；其余角色只认 `completed + valid`。
- **失败**：`repairCount += 1`；超上限或 `onFail = "block"` → lane `blocked`、所有门禁回到
  `pending` 且清空关账者；否则按 `loop-to:<gate>`（目标必须在序列里）回跳，未配置时回跳到
  序列第一道门禁——从回跳点起的状态与关账者全部清零。失败尝试**先**落下关账者再判定，
  所以前向 `loop-to`（回跳点在失败门禁之后）会保留该门禁的关账者，这一点与 Node 一致。
- **无持久化**：Node 侧这个类不写盘；本 crate 也不写。

## 契约测试

```
node scripts/rust-workflow-contract.mjs record   # 重新录制（先 pnpm build:agent）
node scripts/rust-workflow-contract.mjs check    # 只比 Node，不写盘
cargo test -p meow-workflow
cargo fmt -p meow-workflow
cargo clippy -p meow-workflow --all-targets -- -D warnings
```

`tests/contract.rs` 重放 `meowcode-rs/fixtures/workflow/` 的 19 个用例，逐步比对
`JSON.stringify` 的原文（返回值 + state/frontier/snapshot/getter 视图），键序与文案
都是契约。fixture 的格式见 `fixtures/workflow/README.md`。

## 与 Node 的已知偏差

- **构造器不校验**（与 Node 相同），但 Node 在拿到结构非法的文档（`nodes` 不是数组、
  `data` 缺失）时会抛 `TypeError`；Rust 侧选择宽容：把缺失字段当成空集合。可达路径上
  `set_harness` 已经走 `validate_document`，只有直接构造非法文档才会碰到。
- **`maxRepairs` 收成 `i64`**：Node 允许任意 `number`（含小数 / `NaN`）。契约用例只覆盖整数。
- **lane id 校验是 ASCII 版** `/^[a-z0-9][a-z0-9_-]{0,40}$/i`：JS 的非 `u` 大小写折叠还会
  接受 `ſ`（U+017F）与开尔文符号（U+212A），这里不接受。
- **截断按 UTF-16 码元**（`clip` / `stringsOf` / `failReason`）：边界切在代理对中间时 Node
  会留下孤立高代理项，Rust 的 `String` 不允许，这里丢掉该码元。只有 astral 字符正好压在
  截断边界上才会出现差别。
- 原实现里 `GateStatus` 的 `failed` 只有类型、没有写入点；Rust 保留该变体纯粹为了形状对齐。
