<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — a coding agent whose architecture you can change</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <strong>English</strong> ·
  <a href="./README.ja.md">日本語</a> ·
  <a href="./README.ko.md">한국어</a> ·
  <a href="./README.ru.md">Русский</a> ·
  <a href="./README.de.md">Deutsch</a> ·
  <a href="./README.fr.md">Français</a> ·
  <a href="./README.es.md">Español</a> ·
  <a href="./README.pt.md">Português</a> ·
  <a href="./README.hi.md">हिन्दी</a>
</p>

<p align="center">
  <img alt="Rust 2024" src="https://img.shields.io/badge/Rust-2024-000000?style=flat-square&amp;logo=rust&amp;logoColor=white">
  <img alt="TypeScript 5.9" src="https://img.shields.io/badge/TypeScript-5.9-3178C6?style=flat-square&amp;logo=typescript&amp;logoColor=white">
  <img alt="Node.js 20+" src="https://img.shields.io/badge/Node.js-20%2B-339933?style=flat-square&amp;logo=node.js&amp;logoColor=white">
  <img alt="Electron 44" src="https://img.shields.io/badge/Electron-44-47848F?style=flat-square&amp;logo=electron&amp;logoColor=white">
  <img alt="React 19" src="https://img.shields.io/badge/React-19-20232A?style=flat-square&amp;logo=react&amp;logoColor=61DAFB">
  <img alt="Vite 8" src="https://img.shields.io/badge/Vite-8-646CFF?style=flat-square&amp;logo=vite&amp;logoColor=white">
</p>

<p align="center">
  <a href="https://meowcode.cn"><img alt="Website" src="https://img.shields.io/badge/Website-meowcode.cn-1f6feb?style=flat-square"></a>
  <a href="https://github.com/MuLiuSaMa/MeowCode"><img alt="GitHub" src="https://img.shields.io/badge/GitHub-Repo-181717?style=flat-square&amp;logo=github&amp;logoColor=white"></a>
  <a href="https://gitee.com/muliuawa/MeowCode"><img alt="Gitee" src="https://img.shields.io/badge/Gitee-Repo-C71D23?style=flat-square&amp;logo=gitee&amp;logoColor=white"></a>
  <a href="https://gitcode.com/MuLiuSaMa/MeowCode"><img alt="GitCode" src="https://img.shields.io/badge/GitCode-Repo-1677FF?style=flat-square&amp;logo=gitcode&amp;logoColor=white"></a>
  <img alt="Stars" src="https://img.shields.io/github/stars/MuLiuSaMa/MeowCode?style=flat-square&amp;logo=github&amp;color=e3b341">
  <a href="https://gitcode.com/MuLiuSaMa/MeowCode"><img alt="GitCode Stars" src="https://gitcode.com/MuLiuSaMa/MeowCode/star/badge.svg"></a>
  <img alt="Downloads" src="https://img.shields.io/github/downloads/MuLiuSaMa/MeowCode/total?style=flat-square&amp;logo=github&amp;label=Downloads&amp;color=2ea043">
  <img alt="QQ Group 1128483595" src="https://img.shields.io/badge/QQ%20Group-1128483595-12B7F5?style=flat-square&amp;logo=tencentqq&amp;logoColor=white">
</p>

<p align="center">
  <a href="https://atomgit.com/MuLiuSaMa/MeowCode">
    <img src="https://atomgit.com/MuLiuSaMa/MeowCode/star/new_badge.svg" alt="AtomGit Stars">
  </a>
</p>

A local coding agent desktop app whose **architecture you can change**.

Electron + React power the UI. The agent core is an independent Rust server (`meow-agent-server` in `meowcode-rs/`), and the UI talks to it only over HTTP/SSE. Node is reduced to a thin plugin host that executes plugin JavaScript. The core can therefore run, be replaced, or be rewritten on its own without touching the UI.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode UI" width="100%">
</p>

## Highlights

-   **UI and core are fully decoupled**: `meow-agent-server` is a standalone process. Set `MEOWCODE_SERVER_TOKEN` and `MEOWCODE_SESSIONS_DIR` and run it directly — any HTTP client can connect.
-   **No black box**: tool calls, approvals, compaction, and cache policies live in ordinary Rust crates under `meowcode-rs/` (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache`, etc.). `cargo build --release` is all it takes — no packaging magic.
-   **Serious about tokens**: native server-side compaction + local summaries + three-layer tool-output governance + per-request output-budget preflight keep long sessions stable.
-   **The desktop is more than a shell**: terminal, browser, file preview, Git, and diff review live in one window — no jumping between editor and terminal.
-   **Local-first**: sessions, credentials, and logs stay on your machine; credentials are used only in the server process memory and never written to disk in plaintext.

## Features

**Model access**

-   Supports Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses.
-   Built-in provider catalog (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter, etc.), fully customizable.
-   Model capability profiles: thinking-budget levels, prompt-cache TTL / breakpoints, PDF and image input gates.
-   Automatic provider failover on timeout / rate limit / 5xx; crashes do not interrupt the turn.

**Tools and approvals**

-   Files and search: `list_dir` / `read_file` / `glob` / `grep` (bundled ripgrep) / `write_file` / `edit_file` / `multi_edit`.
-   Command execution: `run_command` runs PowerShell (5.1 and 7 behavior aligned); exit codes are reported faithfully, so failures are no longer treated as success; there is no stdin channel, so interactive commands fail instead of hanging until timeout; ANSI colors and progress noise are stripped at capture time, long output keeps both head and tail, and error text is not lost with the tail; risky commands get a risk warning. `timeout_ms` defaults to 120 seconds and caps at 10 minutes: a command still running at the deadline is **not killed** — it becomes a background job and returns a job id, and the model continues with `job wait`.
-   Background jobs: `run_command background=true` starts dev servers / watchers; the `job` tool provides `list` / `output` / `wait` / `input` / `kill`. `job wait` blocks until exit or timeout by default (60 seconds default, 5 minutes max) and returns all output plus the exit code from that window; `until:"output"` returns as soon as new output arrives. The desktop PTY uses `/job/wait` long polling and returns immediately on data or exit, so the agent no longer polls every 500 ms. If the model has already finished when a job ends, the result becomes a context note for the next turn.
-   Browser: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. The agent uses a lazily created hidden window (fixed 1280x900 viewport) as its browser; it does not occupy the right panel or depend on panel size, and snapshots only include visible, interactive elements (up to 200). `browser_preview` renders either source HTML or a workspace HTML path: styled HTML is written to the system temp directory (cleaned at startup / exit, never in the repo), while path mode also loads adjacent relative CSS/JS/images. Pages render only in the hidden window and never pop up in the UI; use `browser_screenshot` to show them, with no need to capture the desktop window.
-   Web and documents: `web_search` / `web_fetch`; PDFs are parsed directly (pdfjs-dist); videos go through ffprobe + a 9-frame storyboard (about 1.5k tokens) so long videos do not flood the context.
-   Computer control (built-in plugin, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`; screenshots use desktopCapturer, input uses PowerShell SendInput.
-   Four approval modes: `read-only` / `ask` / `auto` / `full`. File writes and commands show a diff approval by default, and the diff refreshes automatically if the file changes externally during approval. Approved actions can become project-level rules (`.meowcode/approvals.json`), which are invalidated automatically when the file changes.
-   Post-write verification: after a write tool succeeds, the typecheck / lint / test declared in `.meowcode/verify.json` run automatically; failures are compressed into the tool receipt so the model can fix them in the same turn.
-   Subagents (`task`): up to 3 concurrent per turn, can run in the background, and their write approvals are recorded on the parent session.

**Multi-agent orchestration**

-   13 built-in roles: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`; exploration, review, and judging roles are forced read-only.
-   Layered orchestration: T0 / T1 / T2 with parallel lanes, each declaring owned paths and verification commands; gates close in order, closing roles are never reused, and failures follow `onFail` back to the specified gate.
-   Orchestration as configuration: roles, layers, gates, tool allowlists, and system prompts are all editable nodes in the architecture graph (`.meowcode/harness.json`); saving applies immediately, with no recompilation.

**Sessions and workspace**

-   Three modes: `default` for regular chat; `plan` for read-only research and a plan document, implemented only after confirmation; `goal` for autonomous progress toward a goal via `update_plan`.
-   Local persistence, checkpoint resume, context compaction, automatic session titles, branch rewind, checkpoints, and whole-turn undo.
-   Full-text session search: shadow index + size/mtime incrementality, zero model calls, and direct jumps across sessions.
-   Git workspace: session-level worktrees (independent checkout + branch + `refs/meowcode-backup/` backup ref, with `node_modules` linked back to the original directory); branch switching, commits, history, and per-file diffs all happen in the sidebar.
-   Export: sessions can be exported to HTML or Markdown.
-   Project instructions: automatically reads the workspace root and `.meowcode/AGENTS.md` as project-level guidance.

**Token efficiency**

-   Native server-side compaction (Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   Dual-path local summarization that reuses prefix-cached prompts.
-   Three-layer tool-output governance: eviction / head-tail trimming / model summaries.
-   Per-request output-budget preflight that tightens `max_tokens` against real usage anchors.
-   PTC `run_code`: writes and commands still go through host approval.
-   MCP schema slimming with an 8k budget (keep names, trim descriptions by tier).
-   Read-range union short-circuiting and cross-turn result deduplication; read ranges are persisted with the turn, so unchanged re-reads are short-circuited even after a restart.
-   After compaction, backfills which files changed plus net added/removed lines to reduce post-compaction re-exploration.
-   Zero-model fallback on summarization failure and a circuit breaker for repeated failures.
-   Live usage: input / output / cache read / cache write / hit rate tracked separately, with multiple reports in the same round replaced by `roundId` instead of accumulated.

**Desktop integration**

-   Built-in terminal (node-pty), browser panel, file preview, plugin UI panel, plan panel, and subagent panel switch on demand in the right sidebar.
-   Multi-project workspace switching; Settings covers models and providers, approvals, sandbox, hooks, project rules, memory, self-learning, worktrees, appearance, shortcuts, data location, and archives.
-   Title-bar announcements: update news appears to the right of the logo and expands on click; dismissals are recorded by announcement id, and only a new announcement prompts again.
-   Appearance: 6 color schemes (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × light / dark / system; 11 UI languages.
-   Custom backgrounds: images or videos behind the panels, with adjustable opacity / brightness / blur and panel opacity; videos loop muted, and media streams over the `meow-media://` protocol with Range support.
-   Tray sessions, system notifications, automatic update checks and downloads.
-   Side chat `Ctrl+Alt+S`, quick file open `Ctrl+P`, terminal `` Ctrl+` ``.
-   Image input: user attachments and screenshots, depending on the configured model's input modalities.

**Plugins and skills**

-   In-process TypeScript plugins, MCP client, Markdown commands, and `SKILL.md` skills; directories follow `<workspace>/.meowcode/` and global `~/.meowcode/`, with project level overriding user level.
-   Built-in marketplace with 186 entries (updated with the marketplace): 168 skills / 8 plugins / 10 MCP servers, aggregating official built-ins and sources such as Trae, ZCode, Codex, DSH, and Metis.
-   Third-party sources ClawHub and SkillHub: pagination, icons, download counts; a single failing source is only marked unavailable and does not break the list; community submissions and local manual import are also supported.
-   One-click connections: GitHub / Gitee / GitCode OAuth for community submissions and Git platform credentials — no self-hosted app, no manual Client ID.
-   Three built-in plugins: `computer-control` (computer control), `claude-code-hooks` (translates Claude Code hook configs into MeowCode hooks so CC ecosystem scripts work with minimal changes), and `extension-authoring` (`create_skill` / `create_plugin`, letting the agent turn new capabilities into installed skills or plugins, with approval before writing a plugin).

**Data import**

-   Import MCP connectors, memory, skills, and session history from Qoder (CN / global), WorkBuddy (CN / global), ZCode, opencode, DSH, and Codex.
-   Source application data is read-only; existing names / ids are skipped; a two-phase `plan → apply` flow with per-item progress in the desktop UI.

**Self-learning (experimental)**

Self-learning does not fine-tune a model. It turns verified lessons from each turn into local, reviewable artifacts and recalls them on demand in later sessions. Everything is Markdown/JSON and can be viewed, edited, or deleted at any time.

-   **Off by default.** Enable it in Settings → Self-learning, or set `MEOWCODE_SELF_LEARNING=1` at startup. When enabled, each turn is reviewed at the end and reusable lessons are distilled.
-   **Observe before learning**: only turns with user corrections, explicit remember requests, repeated command failures, recovery after failure, or dense tool use trigger learning; ordinary turns do not even call the learning model, keeping costs controlled.
-   **Four artifact types**: user profile (communication style / rigor / autonomy / coding style / toolchain / domain), project guidelines with triggers, reusable `SKILL.md` skills, and workflow proposals that are recorded but never executed.
-   **Trial period**: new items are marked `tentative`; they become `active` only after helping 3 times without hurting, and retire to `retired` after 2 negative results (file kept, no longer recalled). 15% of turns serve as a control group to avoid mistaking noise for experience.
-   **On-demand recall**: the user profile is injected into the system prompt per session; project guidelines are appended to the turn tail only when a command, error, keyword, or file pattern matches; the skill index stays resident and the model reads the full text when needed. This avoids rewriting the prompt every turn and breaking prefix cache.
-   **Safety boundary**: learning artifacts may only be Markdown and its own JSON; it never produces executable tools, hooks, or config files. Path escapes, control-plane tools, verification bypasses, config files, and secrets are rejected or redacted.
-   **Auditable and reversible**: every learning event goes into the `helped/hurt` ledger and `journal.jsonl`, with a history snapshot before overwrites; Settings can roll back a skill, put it back on trial, delete it, or consolidate near-duplicates with one click.
-   **Cost and circuit breaking**: learning requests run single-flight, at most 40 model calls per day, and at most 20 learned skills; any failure degrades silently without affecting the current conversation.
-   **Storage**: cross-project artifacts live in `~/.meowcode/learning/`, project artifacts in `<workspace>/.meowcode/learning/`, with project level taking precedence; files include `profile.json`, `guidelines.json`, `skills/`, `ledger.json`, etc., all directly viewable and backup-friendly.

## Architecture

### Orchestration visualization

![](./assets/agent-architecture.webp)

Agent architecture editor

The relationships between the main agent and subagents, layers (T0 / T1 / T2), gate conditions, available tools, and system prompts are all editable nodes. Save to apply — no code changes and no recompilation.

### Runtime processes

```
┌─────────────────────── Electron desktop (desktop/) ──────────────────────┐
│  React renderer (Vite)  ◀──── IPC ────▶  main process (main.cjs)         │
│  sessions · approval diff · terminal · browser · Git · marketplace · settings │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (proxied by the main process)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:random port)           │
│  turn loop · tools · approvals · context compaction · cache · sessions · Git · LSP · marketplace │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ three wire protocols                      │ stdin peer + loopback HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     plugin rpc · dynamic tool bridge · plugin in-memory state
  OpenAI Responses                            (src/plugin-host, started by the main process)
```

## Benchmark

The same full-stack bug-fixing task, comparing six agents on the same model (DeepSeek-V4.1-Flash-1017, thinking effort Max, 1M context):

![chart](assets/benchmark-token-cache.webp)

-   **Total tokens**: 5,123,379 — up to 61.36% fewer than DeepSeek Harness.
    
-   **Cache hit rate**: 98.67% — second place while using fewer tokens.
    
    \*Non-authoritative benchmark, for reference only.

## Quick start

Requires Windows 10/11 x64, Node.js 20+, pnpm, and Rust 1.85+ (edition 2024).

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` only starts Vite and Electron; it does not compile the Rust server for you. After changing Rust code, rerun the `cargo` command above and fully restart the desktop app.

On first launch, enter your provider API key and model list in Settings. Keys are stored encrypted in local settings; the agent server uses them only in memory.

## Common scripts

| Command | Description |
| --- | --- |
| `pnpm dev:desktop` | Start the desktop dev environment (Vite + Electron; build the plugin host and Rust server first) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Build the agent server → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | Compile the plugin host (TSC) → `dist/plugin-host/` |
| `pnpm build` | Compile the plugin host and build the desktop renderer (no Rust) |
| `pnpm test` | Run vitest unit tests (Node side) |
| `cargo test -p meow-server -p meow-core` | Run tests for the Rust server and turn core (batch by crate) |
| `pnpm lint` | oxlint over `src` and `desktop/src` |
| `pnpm package` | Build (including the Rust server and audio helper) and package a Windows x64 NSIS installer (fallback; official builds use Inno Setup — see "Packaging") |
| `pnpm package:msix` | Build and produce an unsigned Microsoft Store MSIX (output in `desktop/release`) |
| `pnpm test:release` | Post-package release smoke: start only the Rust server + thin plugin host and verify business routes |
| `pnpm test:msix` | Sign and sideload the latest MSIX locally (sign + trust certificate + install + launch) |
| `pnpm make:msix-assets` | Regenerate Store tile assets from `resources/icon.png` |

## Packaging

Both release pipelines start from a release build; run the commands from the repository root:

```powershell
pnpm build
```

electron-builder's `beforePack` first runs `cargo build --release` and stages the Rust server (including the audio helper) into the installer; build machines need Rust 1.85+.

### Standard build (Inno Setup)

```powershell
# 1. Produce an unpacked directory (deploys the plugin host, builds Rust, runs the packaging smoke test)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Compile the installer with Inno Setup (finds ISCC automatically; ISCC.exe installer.iss works if it is on PATH)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   Input: `desktop\release\win-unpacked\`
-   Output: `installer-output\MeowCode-<version>-setup.exe`
-   The version is read from `win-unpacked\MeowCode.exe`, which is set by `version` in `desktop/package.json`
-   Installer side images: `resources\installer-wizard-<dpi>.png` (multiple DPI tiers, plus a `-small-` top-right image). After changing the icon, run `node scripts/make-installer-assets.mjs` to regenerate them.

### Microsoft Store build (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   Output: `desktop\release\MeowCode-<version>-x64.msix`, uploaded to Partner Center **unsigned**; the Store re-signs it on ingestion
-   Store identity lives in `desktop/electron-builder.msix.config.cjs`; for a different product, override with `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER`, and `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME`
-   Local sideload test: `pnpm test:msix`; after changing the logo, run `pnpm make:msix-assets` first
-   The Store requires revision 0 (the version is padded to `x.y.z.0`); bump `version` in `desktop/package.json` for a new release

## Directory layout

```
meowcode-rs     Agent server: 37 Rust crates (turns, tools, storage, providers, Git, LSP, sandbox, marketplace)
src/plugin-host Thin Node plugin host: plugin rpc, dynamic tool bridge, plugin in-memory state
src/plugins     Plugin loading, MCP client, commands and skills, built-in plugins
src/server      Extension and marketplace storage shared by the plugin host
desktop         Electron desktop app: React renderer, main process, terminal, browser/computer-control hosts
resources/marketplace  Built-in marketplace assets: skills, plugins, MCP manifests, icons
scripts         Build, icon generation, marketplace and end-to-end checks
docs            Architecture, migration notes, and reference docs
assets          README screenshots and images
```

## Agent Server environment variables

| Variable | Description |
| --- | --- |
| `MEOWCODE_PROVIDERS` | Provider config JSON (injected by the desktop; Rust keeps it in process memory, never on disk) |
| `MEOWCODE_SERVER_TOKEN` | Local server auth token (required; the desktop generates a random one per launch) |
| `MEOWCODE_SESSIONS_DIR` | Session storage directory (required; the desktop defaults to `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | Default workspace directory |
| `MEOWCODE_HOME_DIR` | Application data root (defaults to the user home); memory / skills / plugins are stored here |
| `MEOWCODE_SERVER_PORT` | Server listening port; random by default |
| `MEOWCODE_SELF_LEARNING` | Self-learning switch; `1` / `true` / `on` enables it; off by default |
| `MEOWCODE_CC_HOOKS_SCOPE` | Claude Code hooks scope: user level only by default (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | Hooks run mode: `auto` runs directly / `ask` prompts every time |

## Security

-   API keys are stored encrypted by the desktop (`safeStorage`) and injected into the agent server only via environment variables; the server keeps them in process memory and never writes them to disk. `run_command` filters sensitive environment variables by default so the model cannot read keys back through a subprocess.
-   File writes and command execution require approval by default; only `full` mode allows reading and writing outside the workspace.
-   The browser host, computer-control host, and background-job host all listen only on `127.0.0.1` and validate requests with a random token.
-   Enabling computer control counts as authorization; actions are not approved one by one. Disable the plugin when you do not need it.
-   Skills and plugins from third-party marketplaces are arbitrary code; review their source before installing.
-   Session and credential data stay on your machine only.

## Contributing

Issues and PRs are welcome. See [CONTRIBUTING.md](./CONTRIBUTING.md) for the full workflow, code map, and commit conventions. For questions and support see [SUPPORT.md](./SUPPORT.md), for security see [SECURITY.md](./SECURITY.md), and for community rules see [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Before submitting, make sure these checks pass:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## License

Released under the **GNU General Public License v3.0 or later**; see [LICENSE](./LICENSE) for the full text.

You are free to use, modify, and distribute this software (including commercially), but **modified versions must also be open-sourced under GPL-3.0**, with copyright and license notices preserved. The software is provided "as is", without warranty of any kind.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
