#!/usr/bin/env node
/**
 * 插件系统只读层的契约 fixtures（`meowcode-rs/fixtures/plugin/`）。
 *
 *   node scripts/rust-plugin-contract.mjs write     生成用例表 `cases.json`
 *   node scripts/rust-plugin-contract.mjs record    用 Node 真实实现逐条跑，把结果录到
 *                                                   `node/<name>.json`（先 `pnpm build:agent`）
 *   node scripts/rust-plugin-contract.mjs record load   只录名字匹配的用例（调试用）
 *   node scripts/rust-plugin-contract.mjs check     重跑一遍并与录制比对（改了 Node 语义时用）
 *
 * 录制的都是**只读路径**上的真实函数，不重写实现：
 * - `discoverPlugins` / `readPluginManifest` / `loadPlugins`（`dist/plugins/loader.js`）
 * - `PluginRegistry`（`dist/plugins/registry.js`）
 * - `discoverMarkdownCommands` / `expandCommandTemplate` / `loadCommandIndex`
 *   （`dist/plugins/commands.js`）
 * - `discoverSkills`（`dist/plugins/skills.js`）
 *
 * `loadPlugins` 会真的 import 插件；fixture 的插件工厂一律是空函数，所以描述符里不会
 * 出现运行期字段（`toolNames` / `commandNames` / `hookEvents`），只读层才能逐字节复现。
 * 唯一的例外是 `off`：它注册工具但被 disabled，用来证明禁用插件不会执行。
 *
 * 归一化只有临时目录：路径统一换成 `<root>` 占位符并转成正斜杠（Windows 录、Linux 跑
 * 都能比）。其余字节（含 JSON 键序与错误文案）原样比对。
 */
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "plugin");
const nodeDir = path.join(fixturesDir, "node");
const ROOT_PLACEHOLDER = "<root>";

const INERT_TS = "export default () => {};\n";
const INERT_JS = "export default () => {};\n";

/** 写一个 `<prefix>/<dir>/index.ts` + `<prefix>/<dir>/plugin.json` 的目录型插件。 */
const dirPluginAt = (prefix, dir, manifest, extra = {}) => ({
  [`${prefix}/${dir}/index.ts`]: INERT_TS,
  [`${prefix}/${dir}/plugin.json`]: JSON.stringify(manifest),
  ...extra,
});
const dirPlugin = (dir, manifest, extra = {}) =>
  dirPluginAt("plugins", dir, manifest, extra);

const ALL_PERMISSIONS = ["tools", "hooks", "commands", "storage", "rpc", "ui", "prompt"];

const manifest = (id, extra = {}) => ({
  id,
  version: "1.0.0",
  apiVersion: 2,
  permissions: [],
  ...extra,
});

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

function buildCases() {
  const cases = [];
  const add = (testCase) => cases.push(testCase);

  // ---- 发现 ----
  add({
    name: "discover.empty-roots",
    kind: "discover",
    roots: [
      { dir: `${ROOT_PLACEHOLDER}/missing-project`, source: "project" },
      { dir: `${ROOT_PLACEHOLDER}/missing-user`, source: "user" },
    ],
  });

  add({
    name: "discover.file-kinds",
    kind: "discover",
    roots: [{ dir: `${ROOT_PLACEHOLDER}/plugins`, source: "project" }],
    dirs: ["plugins/nested"],
    tree: {
      "plugins/alpha.mts": INERT_TS,
      "plugins/beta.js": INERT_TS,
      "plugins/gamma.mjs": INERT_TS,
      "plugins/delta.cjs": INERT_TS,
      "plugins/single.ts": INERT_TS,
      "plugins/upper.TS": INERT_TS,
      "plugins/weird.test.mts": INERT_TS,
      "plugins/types.d.ts": "export {};\n",
      "plugins/foo.test.ts": INERT_TS,
      "plugins/foo.test.tsx": "export default () => {};\n",
      "plugins/foo.spec.ts": INERT_TS,
      "plugins/bar.spec.tsx": "export default () => {};\n",
      "plugins/notes.md": "# not a plugin\n",
      "plugins/extensionless": "x\n",
      "plugins/nested/inner.ts": INERT_TS,
    },
  });

  add({
    name: "discover.directory-entries",
    kind: "discover",
    roots: [{ dir: `${ROOT_PLACEHOLDER}/plugins`, source: "project" }],
    dirs: ["plugins/empty-dir"],
    tree: {
      "plugins/index-ts/index.ts": INERT_TS,
      "plugins/index-js/index.js": INERT_JS,
      "plugins/index-mjs/index.mjs": INERT_JS,
      "plugins/index-cjs/index.cjs": "module.exports = () => {};\n",
      "plugins/pkg-main/package.json": JSON.stringify({ main: "./lib/entry.js" }),
      "plugins/pkg-main/lib/entry.js": "module.exports = () => {};\n",
      "plugins/pkg-main-missing/package.json": JSON.stringify({ main: "./lib/gone.js" }),
      "plugins/manifest-main/index.ts": INERT_TS,
      "plugins/manifest-main/plugin.json": JSON.stringify({ main: "src/entry.js" }),
      "plugins/manifest-main/src/entry.js": "module.exports = () => {};\n",
      "plugins/manifest-main-missing/index.ts": INERT_TS,
      "plugins/manifest-main-missing/plugin.json": JSON.stringify({ main: "src/gone.js" }),
      "plugins/manifest-outside/index.ts": INERT_TS,
      "plugins/manifest-outside/plugin.json": JSON.stringify({ main: "../evil.js" }),
      "plugins/evil.js": "module.exports = () => {};\n",
      "plugins/manifest-broken/index.ts": INERT_TS,
      "plugins/manifest-broken/plugin.json": "{ not json",
      "plugins/manifest-main-empty/index.ts": INERT_TS,
      "plugins/manifest-main-empty/plugin.json": JSON.stringify({ main: "" }),
      "plugins/pkg-dir-main/package.json": JSON.stringify({ main: "." }),
    },
  });

  add({
    name: "discover.multi-root",
    kind: "discover",
    roots: [
      { dir: `${ROOT_PLACEHOLDER}/project`, source: "project" },
      { dir: `${ROOT_PLACEHOLDER}/user`, source: "user" },
      { dir: `${ROOT_PLACEHOLDER}/builtin`, source: "builtin" },
    ],
    tree: {
      "project/dup.ts": INERT_TS,
      "project/project-only.ts": INERT_TS,
      "project/project-wins.ts": INERT_TS,
      "user/dup.ts": INERT_TS,
      "user/project-wins.ts": INERT_TS,
      "user/user-only.ts": INERT_TS,
      "builtin/dup.ts": INERT_TS,
      "builtin/builtin-only.ts": INERT_TS,
    },
  });

  add({
    name: "discover.multi-root-builtin-first",
    kind: "discover",
    roots: [
      { dir: `${ROOT_PLACEHOLDER}/builtin`, source: "builtin" },
      { dir: `${ROOT_PLACEHOLDER}/project`, source: "project" },
      { dir: `${ROOT_PLACEHOLDER}/user`, source: "user" },
    ],
    tree: {
      "builtin/dup.ts": INERT_TS,
      "project/dup.ts": INERT_TS,
      "user/dup.ts": INERT_TS,
      "project/p.ts": INERT_TS,
      "user/p.ts": INERT_TS,
      "user/u.ts": INERT_TS,
    },
  });

  // ---- manifest ----
  add({
    name: "manifest.missing",
    kind: "manifest",
    entries: [{ entry: `${ROOT_PLACEHOLDER}/plugins/none/index.ts`, id: "none" }],
  });

  add({
    name: "manifest.valid",
    kind: "manifest",
    tree: {
      ...dirPlugin(
        "hello",
        {
          id: "hello",
          name: "Hello",
          version: "1.0.0",
          apiVersion: 2,
          main: "src/main.ts",
          client: "ui/client.js",
          permissions: ["storage", "ui", "ui"],
          engines: { meowcode: ">=1.0.0" },
        },
        { "plugins/hello/ui/client.js": "return { apply() {} };\n" },
      ),
      ...dirPlugin("minimal", {
        id: "minimal",
        version: "0.1",
        apiVersion: 2,
        permissions: [],
      }),
      ...dirPlugin(
        "fallback-client",
        { id: "fallback-client", version: "1", apiVersion: 2, permissions: ["ui"] },
        { "plugins/fallback-client/ui/client.js": "return {};\n" },
      ),
      ...dirPlugin("engines-empty", {
        id: "engines-empty",
        version: "1",
        apiVersion: 2,
        permissions: [],
        engines: { meowcode: "" },
      }),
      ...dirPlugin("name-absent", {
        id: "name-absent",
        version: "1",
        apiVersion: 2,
        permissions: [],
      }),
      ...dirPlugin("main-dotdot-inside", {
        id: "main-dotdot-inside",
        version: "1",
        apiVersion: 2,
        permissions: [],
        main: "src/../index.ts",
      }),
      ...dirPlugin("unknown-fields", {
        id: "unknown-fields",
        version: "1",
        apiVersion: 2,
        permissions: [],
        extra: { nested: true },
      }),
      ...dirPlugin("dup-permissions", {
        id: "dup-permissions",
        version: "1",
        apiVersion: 2,
        permissions: ["ui", "tools", "ui"],
      }),
      ...dirPlugin("engines-number", {
        id: "engines-number",
        version: "1",
        apiVersion: 2,
        permissions: [],
        engines: 5,
      }),
      ...dirPlugin("engines-array", {
        id: "engines-array",
        version: "1",
        apiVersion: 2,
        permissions: [],
        engines: [],
      }),
      ...dirPlugin("engines-null", {
        id: "engines-null",
        version: "1",
        apiVersion: 2,
        permissions: [],
        engines: null,
      }),
    },
    entries: [
      "hello",
      "minimal",
      "fallback-client",
      "engines-empty",
      "name-absent",
      "main-dotdot-inside",
      "unknown-fields",
      "dup-permissions",
      "engines-number",
      "engines-array",
      "engines-null",
    ].map((id) => ({ entry: `${ROOT_PLACEHOLDER}/plugins/${id}/index.ts`, id })),
  });

  const invalidManifests = {
    "bad-json-property": "{ not json",
    "bad-json-empty": "",
    "bad-json-comma": '{"a":1,}',
    "bad-json-token": "[1,]",
    "bad-json-after": '{"a":1} x',
    "bad-json-number": "01",
    "bad-json-string": '{"a":"b',
    "bad-json-control": '{"a":"b\nc"}',
    "non-object-null": "null",
    "non-object-number": "42",
    "non-object-string": '"x"',
    "non-object-array": "[1]",
    "api-missing": '{"id":"api-missing","version":"1","permissions":[]}',
    "api-string": '{"id":"api-string","version":"1","apiVersion":"2","permissions":[]}',
    "api-float": '{"id":"api-float","version":"1","apiVersion":2.5,"permissions":[]}',
    "id-missing": '{"version":"1","apiVersion":2,"permissions":[]}',
    "id-mismatch": '{"id":"other","version":"1","apiVersion":2,"permissions":[]}',
    "id-number": '{"id":5,"version":"1","apiVersion":2,"permissions":[]}',
    "version-missing": '{"id":"version-missing","apiVersion":2,"permissions":[]}',
    "version-empty": '{"id":"version-empty","version":"","apiVersion":2,"permissions":[]}',
    "version-space": '{"id":"version-space","version":"   ","apiVersion":2,"permissions":[]}',
    "version-number": '{"id":"version-number","version":1,"apiVersion":2,"permissions":[]}',
    "name-number": '{"id":"name-number","name":5,"version":"1","apiVersion":2,"permissions":[]}',
    "name-null": '{"id":"name-null","name":null,"version":"1","apiVersion":2,"permissions":[]}',
    "permissions-missing": '{"id":"permissions-missing","version":"1","apiVersion":2}',
    "permissions-object": '{"id":"permissions-object","version":"1","apiVersion":2,"permissions":{}}',
    "permission-unknown": '{"id":"permission-unknown","version":"1","apiVersion":2,"permissions":["tools","root"]}',
    "permission-number": '{"id":"permission-number","version":"1","apiVersion":2,"permissions":["tools",5]}',
    "permission-null": '{"id":"permission-null","version":"1","apiVersion":2,"permissions":[null]}',
    "permission-array": '{"id":"permission-array","version":"1","apiVersion":2,"permissions":[["tools"]]}',
    "main-empty": '{"id":"main-empty","version":"1","apiVersion":2,"permissions":[],"main":""}',
    "main-space": '{"id":"main-space","version":"1","apiVersion":2,"permissions":[],"main":"  "}',
    "main-number": '{"id":"main-number","version":"1","apiVersion":2,"permissions":[],"main":5}',
    "main-outside": '{"id":"main-outside","version":"1","apiVersion":2,"permissions":[],"main":"../evil.ts"}',
    "client-not-ui": '{"id":"client-not-ui","version":"1","apiVersion":2,"permissions":["ui"],"client":"client.js"}',
    "client-wrong-ext": '{"id":"client-wrong-ext","version":"1","apiVersion":2,"permissions":["ui"],"client":"ui/client.ts"}',
    "client-dotdot": '{"id":"client-dotdot","version":"1","apiVersion":2,"permissions":["ui"],"client":"ui/../client.js"}',
    "client-missing": '{"id":"client-missing","version":"1","apiVersion":2,"permissions":["ui"],"client":"ui/client.js"}',
    "client-no-ui-perm": '{"id":"client-no-ui-perm","version":"1","apiVersion":2,"permissions":["storage"],"client":"ui/client.js"}',
    "client-fallback-no-ui": '{"id":"client-fallback-no-ui","version":"1","apiVersion":2,"permissions":["storage"]}',
    "engines-meowcode-number": '{"id":"engines-meowcode-number","version":"1","apiVersion":2,"permissions":[],"engines":{"meowcode":5}}',
  };

  add({
    name: "manifest.errors",
    kind: "manifest",
    tree: {
      ...Object.fromEntries(
        Object.entries(invalidManifests).map(([dir, content]) => [
          `plugins/${dir}/plugin.json`,
          content,
        ]),
      ),
      "plugins/client-no-ui-perm/ui/client.js": "return {};\n",
      "plugins/client-fallback-no-ui/ui/client.js": "return {};\n",
    },
    entries: Object.keys(invalidManifests).map((id) => ({
      entry: `${ROOT_PLACEHOLDER}/plugins/${id}/index.ts`,
      id,
    })),
  });

  // ---- 只读加载 ----
  add({
    name: "load.empty",
    kind: "load",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    builtin: `${ROOT_PLACEHOLDER}/builtin`,
  });

  add({
    name: "load.descriptors",
    kind: "load",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    builtin: `${ROOT_PLACEHOLDER}/builtin`,
    disabled: ["off"],
    tree: {
      "workspace/.meowcode/plugins/flat.ts": INERT_TS,
      "workspace/.meowcode/plugins/header/index.ts":
        "// @meowcode name: 头名\n// @meowcode description: 头介绍\nexport default () => {};\n",
      ...dirPluginAt("workspace/.meowcode/plugins", "manifest-named", {
        id: "manifest-named",
        name: "显示名",
        version: "1.0.0",
        apiVersion: 2,
        permissions: ["tools"],
      }),
      ...dirPluginAt("workspace/.meowcode/plugins", "manifest-unnamed", {
        id: "manifest-unnamed",
        version: "2.0.0",
        apiVersion: 2,
        permissions: [],
      }),
      "workspace/.meowcode/plugins/off/index.ts":
        "export default (api) => { api.registerTool({ name: 'off_tool', description: 'x', parameters: { type: 'object', properties: {} }, execute: async () => ({ ok: true, output: 'x' }) }); };\n",
      "workspace/.meowcode/plugins/shadow-me.ts": INERT_TS,
      "home/.meowcode/plugins/ai-made.ts": INERT_TS,
      "home/.meowcode/plugins/user-one/index.ts": INERT_TS,
      "home/.meowcode/plugins/shadow-me.ts": INERT_TS,
      "home/.meowcode/.marketplace/ai-plugin-ai-made.json": "{}\n",
      "builtin/builtin-one/index.js": INERT_JS,
    },
  });

  add({
    name: "load.manifest-errors",
    kind: "load",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    builtin: `${ROOT_PLACEHOLDER}/builtin`,
    tree: {
      "workspace/.meowcode/plugins/bad-json/index.ts": INERT_TS,
      "workspace/.meowcode/plugins/bad-json/plugin.json": "{",
      "workspace/.meowcode/plugins/bad-version/index.ts": INERT_TS,
      "workspace/.meowcode/plugins/bad-version/plugin.json":
        '{"id":"bad-version","version":"1","apiVersion":3,"permissions":[]}',
      "workspace/.meowcode/plugins/ok/index.ts": INERT_TS,
    },
  });

  add({
    name: "load.user-shadowed",
    kind: "load",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    builtin: `${ROOT_PLACEHOLDER}/builtin`,
    tree: {
      "workspace/.meowcode/plugins/dup.ts": INERT_TS,
      "home/.meowcode/plugins/dup.ts": INERT_TS,
      "home/.meowcode/plugins/only-user.ts": INERT_TS,
      "builtin/dup.ts": INERT_TS,
    },
  });

  // ---- 贡献归并 ----
  const perm = (id, permissions) => manifest(id, { permissions });
  const pluginOp = (id, permissions, source = "user") => ({
    op: "addPlugin",
    id,
    source,
    path: `${ROOT_PLACEHOLDER}/plugins/${id}.ts`,
    manifest: permissions === undefined ? null : perm(id, permissions),
  });

  add({
    name: "contrib.tools",
    kind: "registry",
    ops: [
      pluginOp("p1", ["tools"]),
      pluginOp("p2", []),
      pluginOp("p3", undefined),
      { op: "addTool", pluginId: "p1", name: "ok_tool" },
      { op: "addTool", pluginId: "p1", name: "read_file" },
      { op: "addTool", pluginId: "p1", name: "browser_open" },
      { op: "addTool", pluginId: "p1", name: "task" },
      { op: "addTool", pluginId: "p2", name: "denied_tool" },
      { op: "addTool", pluginId: "p3", name: "legacy_tool" },
      { op: "addTool", pluginId: "p1", name: "ok_tool" },
      { op: "addTool", pluginId: "p3", name: "ok_tool" },
      { op: "toolNamesOf", pluginId: "p1" },
      { op: "toolNamesOf", pluginId: "p2" },
      { op: "toolNamesOf", pluginId: "p3" },
      { op: "listDescriptors" },
    ],
  });

  add({
    name: "contrib.commands",
    kind: "registry",
    ops: [
      pluginOp("p1", ["commands"]),
      pluginOp("p2", []),
      pluginOp("p3", undefined),
      { op: "addCommand", pluginId: "p1", name: "deploy", description: "Deploy" },
      { op: "addCommand", pluginId: "p2", name: "deploy", description: "Nope" },
      { op: "addCommand", pluginId: "p3", name: "deploy" },
      { op: "addCommand", pluginId: "p3", name: "rollback", description: "" },
      { op: "permits", pluginId: "p2", permission: "commands" },
      { op: "permits", pluginId: "p3", permission: "commands" },
      { op: "listCommands" },
      { op: "listDescriptors" },
    ],
  });

  add({
    name: "contrib.hooks",
    kind: "registry",
    ops: [
      pluginOp("p1", ["hooks"]),
      pluginOp("p2", []),
      pluginOp("p3", undefined),
      { op: "addHook", pluginId: "p1", event: "tool_call" },
      { op: "addHook", pluginId: "p2", event: "tool_call" },
      { op: "addHook", pluginId: "p3", event: "turn_end" },
      { op: "addHook", pluginId: "p1", event: "session_start" },
      { op: "addHook", pluginId: "p3", event: "tool_call" },
      { op: "hookEventsOf", pluginId: "p1" },
      { op: "hookEventsOf", pluginId: "p2" },
      { op: "hookEventsOf", pluginId: "p3" },
      { op: "hookHandlers", event: "tool_call" },
      { op: "hookHandlers", event: "turn_end" },
      { op: "hookHandlers", event: "prompt_submit" },
      { op: "listDescriptors" },
    ],
  });

  add({
    name: "contrib.rpc",
    kind: "registry",
    ops: [
      pluginOp("p1", ["rpc"]),
      pluginOp("p3", undefined),
      { op: "addRpc", pluginId: "p1", method: "ping" },
      { op: "addRpc", pluginId: "p1", method: "ping" },
      { op: "addRpc", pluginId: "p1", method: "pong" },
      { op: "addRpc", pluginId: "p3", method: "ping" },
      { op: "addRpc", pluginId: "p1", method: "nope" },
      { op: "rpcMethodsOf", pluginId: "p1" },
      { op: "rpcMethodsOf", pluginId: "p3" },
      { op: "listDescriptors" },
    ],
  });

  add({
    name: "contrib.rollback",
    kind: "registry",
    ops: [
      pluginOp("p1", ["tools", "hooks", "commands", "rpc"]),
      pluginOp("p2", ["tools", "hooks", "commands", "rpc"]),
      { op: "addTool", pluginId: "p1", name: "a_tool" },
      { op: "addTool", pluginId: "p2", name: "b_tool" },
      { op: "addHook", pluginId: "p1", event: "tool_call" },
      { op: "addHook", pluginId: "p2", event: "tool_call" },
      { op: "addCommand", pluginId: "p1", name: "cmd_a" },
      { op: "addCommand", pluginId: "p2", name: "cmd_b" },
      { op: "addRpc", pluginId: "p1", method: "m" },
      { op: "rpcMethodsOf", pluginId: "p1" },
      { op: "rollback", pluginId: "p1" },
      { op: "toolNamesOf", pluginId: "p1" },
      { op: "toolNamesOf", pluginId: "p2" },
      { op: "hookHandlers", event: "tool_call" },
      { op: "listCommands" },
      { op: "rpcMethodsOf", pluginId: "p1" },
      { op: "listDescriptors" },
      { op: "unregisterAll" },
      { op: "listDescriptors" },
    ],
  });

  // ---- markdown 命令 ----
  add({
    name: "commands.markdown",
    kind: "commands",
    roots: [
      { dir: `${ROOT_PLACEHOLDER}/workspace/.meowcode/commands`, source: "project" },
      { dir: `${ROOT_PLACEHOLDER}/home/.meowcode/commands`, source: "user" },
    ],
    expand: [
      { name: "deploy", args: "  one two  " },
      { name: "deploy", args: "" },
      { name: "beta", args: "x" },
      { name: "beta", args: "   " },
      { name: "gamma", args: " y " },
    ],
    tree: {
      "workspace/.meowcode/commands/deploy.md":
        "---\ndescription: Deploy the app\n---\nrun $ARGUMENTS and $ARGUMENTS\n",
      "workspace/.meowcode/commands/beta.md": "plain body\n",
      "workspace/.meowcode/commands/empty.md": "---\ndescription: Empty\n---\n\n",
      "workspace/.meowcode/commands/notes.txt": "not a command\n",
      "home/.meowcode/commands/deploy.md": "---\ndescription: user deploy\n---\nuser body\n",
      "home/.meowcode/commands/gamma.md": "---\ndescription: Gamma\n---\ngamma body\n",
    },
  });

  add({
    name: "commands.index",
    kind: "command-index",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    tree: {
      "workspace/.meowcode/commands/beta.md": "---\ndescription: Beta\n---\nbeta body\n",
      "home/.meowcode/commands/alpha.md": "alpha body\n",
    },
    ops: [
      pluginOp("p1", ["commands"]),
      { op: "addCommand", pluginId: "p1", name: "beta", description: "Plugin beta" },
      { op: "addCommand", pluginId: "p1", name: "plugin-cmd", description: "Plugin cmd" },
    ],
  });

  // ---- 技能根顺序 ----
  add({
    name: "skills.roots",
    kind: "skills",
    workspace: `${ROOT_PLACEHOLDER}/workspace`,
    home: `${ROOT_PLACEHOLDER}/home`,
    builtin: `${ROOT_PLACEHOLDER}/builtin`,
    tree: {
      "workspace/.meowcode/skills/project-skill/SKILL.md":
        "---\nname: project-skill\ndescription: Project skill\n---\nproject body\n",
      "workspace/.meowcode/skills/shared/SKILL.md":
        "---\nname: shared\ndescription: Project shared\n---\nproject shared\n",
      "workspace/.meowcode/learning/skills/learned-project/SKILL.md":
        "---\nname: learned-project\ndescription: Learned project\nalways: true\norigin: learned\n---\nlearned project\n",
      "workspace/.meowcode/learning/skills/retired/SKILL.md":
        "---\nname: retired\ndescription: Retired\nstatus: retired\n---\nretired\n",
      "home/.meowcode/skills/user-skill/SKILL.md":
        "---\nname: user-skill\ndescription: User skill\n---\nuser body\n",
      "home/.meowcode/skills/shared/SKILL.md":
        "---\nname: shared\ndescription: User shared\n---\nuser shared\n",
      "home/.meowcode/learning/skills/learned-user/SKILL.md":
        "---\nname: learned-user\ndescription: Learned user\n---\nlearned user\n",
      "builtin/builtin-skill/SKILL.md":
        "---\nname: builtin-skill\ndescription: Builtin skill\n---\nbuiltin body\n",
      "builtin/shared/SKILL.md": "---\nname: shared\ndescription: Builtin shared\n---\nbuiltin shared\n",
    },
  });

  return cases;
}

// ---------------------------------------------------------------------------
// 落盘与执行
// ---------------------------------------------------------------------------

const substitutePath = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

const joinRelative = (root, relative) =>
  relative
    .split("/")
    .filter((part) => part !== "")
    .reduce((accumulator, part) => path.join(accumulator, part), root);

async function materialize(root, testCase) {
  for (const relative of testCase.dirs ?? []) {
    await mkdir(joinRelative(root, relative), { recursive: true });
  }
  for (const [relative, content] of Object.entries(testCase.tree ?? {})) {
    const file = joinRelative(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

/** 深度归一：把临时目录换成 `<root>`，路径分隔符统一为 `/`。 */
function normalize(value, root) {
  return JSON.parse(
    JSON.stringify(value, (_key, item) =>
      typeof item === "string"
        ? item.split(root).join(ROOT_PLACEHOLDER).replaceAll("\\", "/")
        : item,
    ),
  );
}

async function runDiscover(testCase, root, api) {
  const roots = testCase.roots.map((rootSpec) => ({
    dir: substitutePath(rootSpec.dir, root),
    source: rootSpec.source,
  }));
  const { plugins, shadowed } = await api.discoverPlugins(roots);
  return { plugins, shadowed };
}

async function runManifest(testCase, root, api) {
  const results = [];
  for (const entry of testCase.entries) {
    const entryPath = substitutePath(entry.entry, root);
    try {
      const read = await api.readPluginManifest(entryPath, entry.id);
      results.push({ entry: entry.entry, id: entry.id, result: read === undefined ? null : read });
    } catch (error) {
      results.push({
        entry: entry.entry,
        id: entry.id,
        result: { error: error instanceof Error ? error.message : String(error) },
      });
    }
  }
  return { results };
}

async function runLoad(testCase, root, api) {
  const previous = process.env.MEOWCODE_BUILTIN_PLUGINS_DIR;
  process.env.MEOWCODE_BUILTIN_PLUGINS_DIR = substitutePath(testCase.builtin, root);
  const registry = new api.PluginRegistry();
  try {
    const result = await api.loadPlugins({
      workspace: substitutePath(testCase.workspace, root),
      homeDir: substitutePath(testCase.home, root),
      disabled: testCase.disabled ?? [],
      registry,
    });
    return { descriptors: result.descriptors, errors: result.errors };
  } finally {
    registry.unregisterAll();
    if (previous === undefined) delete process.env.MEOWCODE_BUILTIN_PLUGINS_DIR;
    else process.env.MEOWCODE_BUILTIN_PLUGINS_DIR = previous;
  }
}

function makeRegistry(api, root) {
  const registry = new api.PluginRegistry();
  const steps = [];
  const run = (op) => {
    try {
      const value = dispatch(op);
      steps.push({ op: op.op, ok: true, value: value === undefined ? null : value });
    } catch (error) {
      steps.push({
        op: op.op,
        ok: false,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };
  const dispatch = (op) => {
    switch (op.op) {
      case "addPlugin":
        registry.addPlugin(
          op.id,
          op.source,
          substitutePath(op.path, root),
          op.manifest === null ? undefined : op.manifest,
        );
        return null;
      case "addTool":
        return registry.addTool(op.pluginId, {
          name: op.name,
          description: `tool ${op.name}`,
          parameters: { type: "object", properties: {} },
          execute: async () => ({ ok: true, output: "ok" }),
        });
      case "addHook":
        registry.addHook(op.pluginId, op.event, () => undefined);
        return null;
      case "addCommand":
        return registry.addCommand(op.pluginId, {
          name: op.name,
          ...(op.description === undefined ? {} : { description: op.description }),
          run: () => "",
        });
      case "addRpc":
        registry.addRpc(op.pluginId, op.method, () => null);
        return null;
      case "permits":
        return registry.permits(op.pluginId, op.permission);
      case "toolNamesOf":
        return registry.toolNamesOf(op.pluginId);
      case "hookEventsOf":
        return registry.hookEventsOf(op.pluginId);
      case "hookHandlers":
        return registry.getHookHandlers(op.event).map((handler) => handler.pluginId);
      case "rpcMethodsOf":
        return registry.rpcMethodsOf(op.pluginId);
      case "listCommands":
        return registry.listCommands();
      case "listDescriptors":
        return registry.listDescriptors();
      case "rollback":
        registry.rollbackPlugin(op.pluginId);
        return null;
      case "unregisterAll":
        registry.unregisterAll();
        return null;
      default:
        throw new Error(`unknown registry op: ${op.op}`);
    }
  };
  return { registry, steps, run };
}

async function runRegistry(testCase, root, api) {
  const { registry, steps, run } = makeRegistry(api, root);
  for (const op of testCase.ops) run(op);
  return {
    steps,
    snapshot: {
      descriptors: registry.listDescriptors(),
      commands: registry.listCommands(),
    },
  };
}

async function runCommands(testCase, root, api) {
  const roots = testCase.roots.map((rootSpec) => ({
    dir: substitutePath(rootSpec.dir, root),
    source: rootSpec.source,
  }));
  const markdown = await api.discoverMarkdownCommands(roots);
  const expanded = (testCase.expand ?? []).map((item) => {
    const command = markdown.find((entry) => entry.name === item.name);
    if (!command) throw new Error(`fixture bug: no markdown command ${item.name}`);
    return { name: item.name, args: item.args, output: api.expandCommandTemplate(command, item.args) };
  });
  return { markdown, expanded };
}

async function runCommandIndex(testCase, root, api) {
  const { registry, run } = makeRegistry(api, root);
  for (const op of testCase.ops ?? []) run(op);
  const index = await api.loadCommandIndex({
    workspace: substitutePath(testCase.workspace, root),
    homeDir: substitutePath(testCase.home, root),
    registry,
  });
  return { commands: index.commands() };
}

async function runSkills(testCase, root, api) {
  const workspace = substitutePath(testCase.workspace, root);
  const home = substitutePath(testCase.home, root);
  const builtin = substitutePath(testCase.builtin, root);
  const roots = [
    { dir: path.join(workspace, ".meowcode", "skills"), source: "project" },
    { dir: path.join(workspace, ".meowcode", "learning", "skills"), source: "project", learned: true },
    { dir: path.join(home, ".meowcode", "skills"), source: "user" },
    { dir: path.join(home, ".meowcode", "learning", "skills"), source: "user", learned: true },
    { dir: builtin, source: "builtin" },
  ];
  const skills = await api.discoverSkills(roots);
  return {
    skills: skills.map((skill) => ({
      name: skill.name,
      description: skill.description,
      always: skill.always,
      source: skill.source,
      ...(skill.origin ? { origin: skill.origin } : {}),
      path: skill.path,
    })),
  };
}

async function loadApi() {
  const dist = path.join(repoRoot, "dist", "plugins");
  const [loader, registry, commands, skills] = await Promise.all([
    import(pathToFileURL(path.join(dist, "loader.js")).href),
    import(pathToFileURL(path.join(dist, "registry.js")).href),
    import(pathToFileURL(path.join(dist, "commands.js")).href),
    import(pathToFileURL(path.join(dist, "skills.js")).href),
  ]);
  return {
    discoverPlugins: loader.discoverPlugins,
    loadPlugins: loader.loadPlugins,
    readPluginManifest: loader.readPluginManifest,
    PluginRegistry: registry.PluginRegistry,
    discoverMarkdownCommands: commands.discoverMarkdownCommands,
    expandCommandTemplate: commands.expandCommandTemplate,
    loadCommandIndex: commands.loadCommandIndex,
    discoverSkills: skills.discoverSkills,
  };
}

const RUNNERS = {
  discover: runDiscover,
  manifest: runManifest,
  load: runLoad,
  registry: runRegistry,
  commands: runCommands,
  "command-index": runCommandIndex,
  skills: runSkills,
};

async function executeCase(api, testCase, root) {
  const runner = RUNNERS[testCase.kind];
  if (!runner) throw new Error(`fixture bug: unknown kind ${testCase.kind}`);
  const recording = await runner(testCase, root, api);
  return normalize(recording, root);
}

async function writeFixtures() {
  const cases = buildCases();
  await mkdir(fixturesDir, { recursive: true });
  const table = cases.map((testCase) => {
    const { name, kind, tree, dirs, roots, entries, workspace, home, builtin, disabled, ops, expand } =
      testCase;
    return {
      name,
      kind,
      ...(tree === undefined ? {} : { tree }),
      ...(dirs === undefined ? {} : { dirs }),
      ...(roots === undefined ? {} : { roots }),
      ...(entries === undefined ? {} : { entries }),
      ...(workspace === undefined ? {} : { workspace }),
      ...(home === undefined ? {} : { home }),
      ...(builtin === undefined ? {} : { builtin }),
      ...(disabled === undefined ? {} : { disabled }),
      ...(ops === undefined ? {} : { ops }),
      ...(expand === undefined ? {} : { expand }),
    };
  });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ token: "plugin-contract-token", rootPlaceholder: ROOT_PLACEHOLDER, cases: table }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} plugin cases to meowcode-rs/fixtures/plugin/cases.json`);
}

async function readCases() {
  const table = JSON.parse(await readFile(path.join(fixturesDir, "cases.json"), "utf8"));
  return table.cases;
}

async function record(api, filter) {
  const cases = await readCases();
  const selected = filter ? cases.filter((testCase) => testCase.name.includes(filter)) : cases;
  await mkdir(nodeDir, { recursive: true });
  for (const testCase of selected) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-plugin-contract-"));
    try {
      await materialize(root, testCase);
      const recording = await executeCase(api, testCase, root);
      await writeFile(
        path.join(nodeDir, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${selected.length} plugin cases from Node to meowcode-rs/fixtures/plugin/node`);
}

async function check(api, filter) {
  const cases = (await readCases()).filter(
    (testCase) => !filter || testCase.name.includes(filter),
  );
  let failed = 0;
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-plugin-check-"));
    try {
      await materialize(root, testCase);
      const actual = await executeCase(api, testCase, root);
      const stored = JSON.parse(
        await readFile(path.join(nodeDir, `${testCase.name}.json`), "utf8"),
      );
      if (JSON.stringify(actual) !== JSON.stringify(stored)) {
        failed += 1;
        console.error(`${testCase.name}: recording is stale`);
      }
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`${cases.length - failed}/${cases.length} recordings match Node`);
  if (failed > 0) process.exitCode = 1;
}

async function main() {
  const command = process.argv[2] ?? "record";
  const filter = process.argv[3];
  if (command === "write") {
    await writeFixtures();
    return;
  }
  const api = await loadApi();
  if (command === "record") {
    await record(api, filter);
    return;
  }
  if (command === "check") {
    await check(api, filter);
    return;
  }
  console.error(`unknown command: ${command}`);
  process.exitCode = 1;
}

await main();
