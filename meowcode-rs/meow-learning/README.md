# meow-learning

`src/agent/learning/store.ts` + `types.ts` 的 Rust 存储层（纯磁盘读写，不接 runtime）。

## 边界

本 crate 只负责学习产物在磁盘上的读写、合并、清理与技能回滚：

| Node | Rust |
|---|---|
| `learningRootFor` / `learningRoots` | `learning_root_for` / `learning_roots` |
| `readProfile` / `writeProfile` / `mergeTraits` | 同名 snake_case |
| `readGuidelines` / `writeGuidelines` / `mergeGuidelines` / `guidelineId` | 同名 snake_case |
| `listLearnedSkills` / `readLearnedSkill` / `writeLearnedSkill` | 同名 snake_case |
| `setSkillStatus` / `rollbackSkill` / `deleteLearnedSkill` / `clearLearningRoot` | 同名 snake_case |
| `writeProposal` | `write_proposal` |
| `readLedger` / `writeLedger` / `recordEffect` / `recordApplied` / `consumeDailyBudget` / `listRetiredSkillNames` | 同名 snake_case |
| `appendJournal` / `readJournal` / `appendOutcome` / `readOutcomes` / `readState` / `writeState` | 同名 snake_case |
| `applyLearningOps` | `apply_learning_ops` |

**不在范围**：`learner.ts`（模型学习）、`recall.ts`（召回匹配）、`signals.ts`（隐式信号打分）、
`index.ts` 的会话钩子，以及 `/learning/*` HTTP 路由。它们依赖活跃 runtime / 模型调用，等回合循环迁移时再接。
`guard.ts` 只移植了存储层用到的五个函数；`redactSecrets` / `isValidTriggerRegex` 属于学习器 / 召回阶段。

## 目录布局

`project` 层是 `<workspace>/.meowcode/learning/`，`user` 层是 `<home>/.meowcode/learning/`：

```text
profile.json        结构化用户模型
guidelines.json     带 trigger 的项目经验
ledger.json         效果账本 + 每日调用配额
journal.jsonl       审计（apply / rollback / retire / reject）
outcomes.jsonl      回合经验，滚动 500 条
state.json          水位与空闲整理时间
skills/<name>/SKILL.md          学到的技能
proposals/<name>.md             工作流建议（纯文本，永不执行）
history/<kind>/<name>/<rev>.md  覆盖前的原文快照
```

## 逐字节口径

- 所有写盘走 `meow-fs` 的 `write_text_atomic`（同目录 tmp + fsync + rename）；`appendJournal`
  与 Node 一样是追加写。
- 紧凑 JSON（journal / outcomes 一行一条）复用 `meow-session::json` 的 `JSON.stringify`；
  pretty 文件用本 crate 的 `json::stringify_pretty`（`JSON.stringify(value, null, 2)`，
  无末尾换行）。键序 = 插入序，未知字段与手改顺序都保留。
- 数字：`0.7999999999999999`、`1e+21`、`-0` 都按 `Number::toString`；`JSON.stringify(NaN/Infinity)`
  写 `null`，模板字符串里的 `${revision}` 写 `NaN` / `Infinity`。
- 字符串按 UTF-16 码元。`clipText` 的 `slice(0, max)` 会劈开代理对：JSON 里写 `\udxxx`，
  Markdown / 建议正文按 Node 的 UTF-8 编码器写 U+FFFD。
- 内容守卫的 JS 正则逐条翻译：`\b` / `\w` 钉成 ASCII（`(?-u:\b)`），`\s` 展开成 JS 的
  `WhiteSpace + LineTerminator`（多 U+FEFF、少 U+0085）。
- 随机量可注入：审计 id 用 `IdSource`（`randomUUID().slice(0, 8)`），所有 `new Date()` 用
  `Clock`。生产用 `SystemClock` / `RandomIds`。

依赖复用：`meow-fs`（原子写）、`meow-session`（JS JSON / UTF-16 / 时钟与 id）、
`meow-store`（`parseMarkdownFrontmatter`、记忆命名规则、ICU en 排序口径）。

## 契约（Node 录制 → Rust 回放）

```bash
node scripts/rust-learning-contract.mjs write    # 重写 cases.json
node scripts/rust-learning-contract.mjs record   # 用 dist/agent/learning/store.js 录制
cargo test -p meow-learning
```

录制脚本在临时目录里跑 27 条用例、176 步操作（写入 / 读取 / 合并 / 清理 / 技能回滚 / 容量与
拒绝分支 / 账本与配额 / journal / outcomes / state / applyLearningOps），把每步返回值与最终文件树
（50 个文件，含非法 UTF-8 的 base64）录到 `meowcode-rs/fixtures/learning/node/`。

- `crypto.randomUUID` 换成计数器，`globalThis.Date` 换成「固定基准 + 每秒递增」的脚本时钟；
  每步消耗的 uuid / 时间戳按步录进 `uuids` / `dates`，Rust 用同一串值回放。原子写的临时文件名
  后缀也会消耗 `randomUUID`，但它 rename 完就消失、不属于契约——录制时按调用栈把它过滤掉。
- 唯一归一化是临时目录 `<root>`：入参替换成真实路径，输出与文件内容换回占位符。
- 每一步都断言随机量被**恰好**消耗完；返回值按 `JSON.stringify` 文本逐字符比；文件树逐字节比。

## 已知偏差（都不在本次契约覆盖内）

1. **整数形态的对象键**：JS 对象会把 `"0"`、`"42"` 这类键排到最前，`JsObject` 只保留插入序。
   学习产物的键都是 `scope:kind:name`，不会出现纯整数键。
2. **`perAdaptation` 是数组**：Node 接受数组形态，但往上面挂的字符串键会被 `JSON.stringify`
   忽略；本实现保留原数组。若键恰好是数组下标（`"0"`），Node 会改到元素上，本实现不会。
3. **畸形条目的控制流**：数组里放数字、trait 缺 `statement` 等会让 Node 抛 `TypeError`
   冒到 `applyLearningOps` 的 catch；本实现按「不匹配」跳过，错误文案也不会逐字相同。
4. **账本自增遇到字符串值**：JS 的 `+=` 会做字符串拼接，本实现按数字相加。
5. **输入侧的孤立代理**：Rust `&str` 装不下孤立代理，只有 `clipText` 截断代理对时才会产生；
   落盘行为已按 Node 处理（JSON 转义 / 文本 U+FFFD）。
6. **I/O 错误文案**：Node 的 `error.message` 与 Rust `io::Error` 不同；契约没有制造 I/O 失败。
7. **`assertPathInside`**：名字先过 kebab-case 校验，路径逃逸不可达，因此没有单独导出。
8. **`localeCompare("en")`**：用 ICU4X 复刻（与 `meow-store` 技能发现同一套配置）；与 V8 在
   极端并列 / 非拉丁名上的差异同源。
9. **契约在 Windows 上录制**：`LearnedSkill.path` 是反斜杠，换平台需要重新录制。
