# meow-plugin

MeowCode 插件系统的**只读层**（Rust）。对应 Node 的 `src/plugins/` 里与发现、manifest、
启用状态、贡献归并相关的部分；不执行插件代码、不写盘。

## 对应关系

| Node | 行号 | Rust |
| --- | --- | --- |
| `src/plugins/loader.ts` `builtinPluginsDir` | 30 | `discover::builtin_plugins_dir` |
| `src/plugins/loader.ts` `readPluginManifest` | 85 | `manifest::read_plugin_manifest` |
| `src/plugins/loader.ts` `hasAiPluginMarker` | 175 | `load` 内部（`aiAuthored`） |
| `src/plugins/loader.ts` `readPluginHeaderMeta` | 208 | `text::header_meta_pick` + `load` |
| `src/plugins/loader.ts` `resolveDirectoryEntry` | 261 | `discover::resolve_directory_entry` |
| `src/plugins/loader.ts` `discoverPlugins` | 299 | `discover::discover_plugins` |
| `src/plugins/loader.ts` `loadPlugins` | 356 | `load::load_plugins_readonly` |
| `src/plugins/registry.ts` `legacyManifest` | 27 | `manifest::legacy_manifest` |
| `src/plugins/registry.ts` `PluginRegistry` 全部读操作 | 41–290 | `contrib::ContributionRegistry` |
| `src/plugins/commands.ts` `discoverMarkdownCommands` | 19 | `commands::discover_markdown_commands` |
| `src/plugins/commands.ts` `expandCommandTemplate` | 57 | `commands::expand_command_template` |
| `src/plugins/commands.ts` `loadCommandIndex` 的 `commands()` | 74 | `commands::merge_commands` |
| `src/plugins/skills.ts` `loadSkillIndexDetail` 的根顺序 | 142 | `skills::skill_roots` |
| `src/server/server.ts` `readPluginsConfigFromEnv` | 386 | `load::PluginsConfig::parse` |
| `src/server/server.ts` `POST /plugins/disabled` 的过滤 | 4050 | `load::PluginsConfig::parse` |

hook 的**合并语义**（transform 链、block 短路、permission 折叠）在 `meow-hooks`
（↔ `src/plugins/hooks.ts` 的 `runHook`，契约 `fixtures/hooks/` 92 条），本 crate 只维护
注册顺序、事件桶与归属。

## 插件根与发现

- 内置：`MEOWCODE_BUILTIN_PLUGINS_DIR`（空串按未设置）或 loader 同级 `builtin/`；
- 项目：`<workspace>/.meowcode/plugins`；
- 用户：`<home>/.meowcode/plugins`。

`loadPlugins` 的扫描顺序是 **builtin → project → user**，同 id 时按 `SOURCE_RANK`
（project 3 > user 2 > builtin 1）决定谁进 `shadowed`。注意 Node 的实现只在新条目
优先级**更低**时才记录遮蔽；先扫到的内置插件会静默吃掉同 id 的项目/用户插件
（契约 `discover.multi-root-builtin-first`、`load.user-shadowed` 钉住这个真实行为）。

单文件插件接受 `.ts` / `.mts` / `.js` / `.mjs` / `.cjs`（大小写不敏感），跳过
`*.d.ts` / `*.test.ts(x)` / `*.spec.ts(x)`。目录型入口：`plugin.json` 的 `main`（必须
在目录内且文件存在）→ `index.{ts,mts,js,mjs,cjs}` → `package.json` 的 `main`
（**不检查**是否在目录内）。

## manifest

文件：`<插件目录>/plugin.json`。字段与顺序：

```
id, name?, version, apiVersion: 2, main?, client?, permissions, engines?
```

校验顺序与文案（设置页直接展示）：

1. JSON 解析失败 → `plugin.json is not valid JSON: <V8 消息>`；非对象 → `plugin.json must be a JSON object`；
2. `apiVersion !== 2` → `plugin.json apiVersion must be 2`；
3. `id` 不等于目录名 → `plugin.json id must match the plugin directory name "<id>"`；
4. `version` 非字符串或 trim 后为空 → `plugin.json version must be a non-empty string`；
5. `name` 非字符串 → `plugin.json name must be a string`；
6. `permissions` 非数组 / 未知权限 → `plugin.json permissions must be an array` /
   `plugin.json has an unknown permission: <String(value)>`（去重、保持声明顺序）；
7. `main` 空 / 越界 → `plugin.json main must be a non-empty string` /
   `plugin.json main must stay inside the plugin directory`；
8. `client` 必须是 `ui/` 下的 `.js` / `.mjs` 且不含 `../` → `plugin.json client must be a
   .js/.mjs file under ui/`；文件不存在 → `plugin.json client file not found: <原值>`；
   没有 `client` 但存在 `ui/client.js` 时自动补 `ui/client.js`；
9. 有 client 但没声明 `ui` 权限 → `plugin.json declares a client entry but does not request
   the "ui" permission`（自动补的 client 也受这条约束）；
10. `engines.meowcode` 非字符串 → `plugin.json engines.meowcode must be a string`。

无 `plugin.json`（或读不到）→ 旧插件路径：`legacy_manifest` 合成权限全开的清单。

`js_json` 复刻了 V8 `JSON.parse` 的错误消息：UTF-16 位置、`line`/`column`、`Unexpected
token` 的 10 码元窗口、结构性错误的检测点。孤立代理项（`"\ud800"`）按 U+FFFD 处理
（Rust `String` 的限制），合法代理对正常合并。

## 启用状态

桌面端持久化在 Electron `settings.json` 的 `plugins.disabled: string[]`；启动 server 时
作为环境变量注入：

```
MEOWCODE_PLUGINS={"disabled":["computer-control"]}
```

server 只读 env（`readPluginsConfigFromEnv`）：JSON 解析失败、`disabled` 不是数组、元素
不是字符串或 trim 后为空都按空/过滤处理，值本身**不 trim**。运行时启停走
`POST /plugins/disabled`（Node 侧热更新），本 crate 只提供同一套解析
（`PluginsConfig::parse`）。`settings.plugins` 缺失时桌面端默认注入
`["computer-control"]`；server 自身对缺失 env 视为空清单。

## 描述符

`load_plugins_readonly` 产出 `{ descriptors, errors }`。每个描述符的键序与 Node 的赋值
顺序一致（`displayName` 来自文件头时在 `enabled` 之后，来自 manifest 的 `name` 时在
`manifest` 之后）。`aiAuthored` 来自
`<home>/.meowcode/.marketplace/ai-plugin-<id>.json` 是否存在。

## 贡献归并

`ContributionRegistry` 是 `PluginRegistry` 的只读投影：

- **工具**：权限 → 保留名（内置工具名 + `task` / `update_plan` / `admit` + `browser_`
  前缀，复用 `meow-tool-shared`）→ 全局重名；
- **命令**：全局先到先得，`listCommands()` 按注册顺序、来源 `plugin:<id>`；
- **hook**：按事件分桶、桶内按注册顺序；`hookEventsOf` 的顺序是事件**首次注册**顺序；
- **RPC**：键 `(pluginId, method)`，同插件同方法重复报错；
- `rollback_plugin` 只摘该插件的注册（hook 空桶保留）；`unregister_all` 清空全部。

markdown 命令：`<workspace>/.meowcode/commands/*.md` → `<home>/.meowcode/commands/*.md`，
同名 project 先到先得，正文为空跳过，按 `localeCompare` 排序；`merge_commands` 把
markdown 条目（`{name, description?, source}`）放在插件命令之前。

技能不在插件里声明：`skill_roots` 只给出根顺序
（项目手写 → 项目学习 → 用户手写 → 用户学习 → 内置），发现本身复用
`meow-store::skills::discover_skills`。

## 契约

```
node scripts/rust-plugin-contract.mjs write
node scripts/rust-plugin-contract.mjs record
cargo test -p meow-plugin
```

`fixtures/plugin/cases.json` 20 条用例：5 条发现、3 条 manifest（53 个 manifest 样本）、
4 条只读加载、5 条 registry、1 条 markdown 命令、1 条命令索引、1 条技能根。录制里唯一
的归一化是临时目录（`<root>` + 正斜杠）；错误文案、键序、数值逐字节比对。

## 未覆盖 / 偏差

- **不执行插件**：`toolNames` / `commandNames` / `hookEvents` 与工厂异常不在只读描述符里；
  `importPluginFactory`、jiti、`rollbackPlugin` 的工厂失败路径仍由 Node 负责。
- **不写盘**：安装 / 卸载 / `POST /plugins/disabled` / AI 创作落盘都不在本 crate。
- **内置插件元数据**（`builtin-meta.ts` 的 displayName / description / iconUrl）与
  **UI 面板探测**（`ui/index.html`、`ui/client.js` 的 `rev` 指纹）未实现。
- **`listDescriptors` 的 `ui` 字段**同样未实现（依赖上一条）。
- 排序用 ICU `en` 复刻 `localeCompare`；插件 id 若含非 ASCII 且依赖进程默认 locale，
  可能与 Node 的默认 locale 有极少数差异（仓库内 id 均为小写 ASCII）。
- `path::is_inside` 要求入参是绝对路径；相对根的语义（Node 会按 cwd 解析）未实现。
- JSON 数字溢出（`2e999999`）按 `Infinity` 解析，与 V8 一致；但 `String(value)` 的
  数字格式化只覆盖常规范围（错误消息里出现超大数字属于未测试边界）。
