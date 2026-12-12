<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode —— 可自由修改架構的 Agent</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <strong>繁體中文</strong> ·
  <a href="./README.en.md">English</a> ·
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

一個**架構可以隨你改**的本機程式設計 Agent 桌面應用程式。

Electron + React 負責介面；Agent 核心是獨立的 Rust 服務端（`meowcode-rs/` 的 `meow-agent-server`），UI 只透過 HTTP/SSE 與它通訊，Node 端只保留一個輕量外掛宿主負責執行外掛 JavaScript。核心因此可以單獨執行、單獨替換、單獨重寫，不會牽動介面。

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode 介面" width="100%">
</p>

## 亮點

-   **核心與介面徹底解耦**：`meow-agent-server` 是獨立程序，設定 `MEOWCODE_SERVER_TOKEN` 與 `MEOWCODE_SESSIONS_DIR` 後可直接執行，任何 HTTP 用戶端都能接入。
-   **不是黑盒**：工具呼叫、審批、壓縮、快取策略都在 `meowcode-rs/` 的普通 Rust crate 裡（`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` 等），`cargo build --release` 後即可生效，沒有打包魔法。
-   **認真對待 Token**：服務端原生壓縮 + 本機摘要 + 工具輸出三層治理 + 輸出預算預檢，長會話不容易崩。
-   **桌面不是空殼**：終端機、瀏覽器、檔案預覽、Git、Diff 審閱都在同一個視窗，不用在編輯器與終端機之間來回切換。
-   **本機優先**：會話、金鑰、日誌都留在本機；金鑰只在服務端程序記憶體中使用，不落盤。

## 功能特性

**模型接入**

-   支援 Anthropic Messages、OpenAI Chat Completions、OpenAI Responses 三種協定。
-   內建常用服務商目錄（DeepSeek、Kimi、通義、智譜、OpenRouter 等），也可完全自訂。
-   模型能力畫像：思考預算檔位、提示快取 TTL / 斷點、PDF 與圖片輸入門檻。
-   服務商故障自動切換（timeout / 限流 / 5xx），異常退出不中斷回合。

**工具與審批**

-   檔案與搜尋：`list_dir` / `read_file` / `glob` / `grep`（內建 ripgrep）/ `write_file` / `edit_file` / `multi_edit`。
-   命令執行：`run_command` 執行 PowerShell（5.1 與 7 的行為對齊）；退出碼如實上報，失敗不再被當成成功；沒有 stdin 通道，互動式命令直接失敗而不是空等逾時；彩色碼與進度雜訊在擷取層清掉，超長輸出保留頭 + 尾，報錯不會隨尾部一起被截掉；高風險命令給出風險提示。`timeout_ms` 預設 120 秒、上限 10 分鐘：到點仍在跑的命令**不殺**，直接轉成背景任務並回 job id，模型用 `job wait` 接著等。
-   背景任務：`run_command background=true` 起 dev server / watcher，`job` 工具負責 `list` / `output` / `wait` / `input` / `kill`。`job wait` 預設阻塞到程序退出或逾時（預設 60 秒、上限 5 分鐘），一次拿回這段時間的全部輸出與退出碼，`until:"output"` 才是「有新輸出就返回」；桌面端的 PTY 走 `/job/wait` 長輪詢，有資料或退出立刻返回，不再由 agent 每 500ms 輪詢。任務結束而模型已經收工的話，結果寫成上下文註記，下一輪自動帶上。
-   瀏覽器：`browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`；agent 用一個懶建立的隱藏視窗（固定 1280x900 視口）當瀏覽器，不佔右側面板、不受面板大小影響，快照只收可見可互動元素（最多 200 個）。`browser_preview` 給原始碼或工作區裡的 HTML 路徑都能渲染：頁面樣式的 HTML 直接寫進系統暫存目錄（啟動 / 退出各清一次，不落倉庫），路徑模式則連帶載入旁邊的相對 css/js/圖片；頁面只在隱藏視窗裡渲染、介面上不彈瀏覽器，要給你看就靠 `browser_screenshot`，不必再截桌面視窗。
-   網路與文件：`web_search` / `web_fetch`；PDF 直接解析（pdfjs-dist）；影片走 ffprobe + 9 幀 storyboard（約 1.5k token），長影片不硬塞上下文。
-   電腦控制（內建外掛，Windows）：`computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`；截圖走 desktopCapturer，輸入走 PowerShell SendInput。
-   審批四檔：`read-only` / `ask` / `auto` / `full`；寫檔案與命令預設彈出 diff 審批，審批期間檔案被外部改動會自動刷新 diff。批准過的操作可以沉澱成專案級規則（`.meowcode/approvals.json`），檔案一改規則自動失效。
-   寫後驗證：寫類工具成功後自動跑 `.meowcode/verify.json` 宣告的 typecheck / lint / test，失敗結果壓縮後附在工具回執裡，模型同一回合內修復。
-   子 Agent（`task`）：每回合最多 3 個並行，可背景執行，子 Agent 的寫操作審批記在父會話上。

**多 Agent 編排**

-   13 種內建角色：`general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`；探索、評審、裁決類角色強制唯讀。
-   分層編排：T0 / T1 / T2 三層，lane 可並行推進、各自宣告負責的路徑與驗證命令；門禁按序關帳，關帳角色互不重複使用，失敗按 `onFail` 回跳到指定門禁。
-   編排即設定：角色、層級、門禁、工具白名單與系統提示詞都寫在可編輯架構圖裡（`.meowcode/harness.json`），改完儲存即生效，不用重新編譯。

**會話與工作區**

-   三種模式：`default` 常規對話；`plan` 唯讀研究並輸出計畫文件，確認後才實施；`goal` 圍繞目標用 `update_plan` 自主推進。
-   本機持久化、斷點恢復、上下文壓縮、自動會話標題、分支回溯、檢查點與整輪復原。
-   會話全文檢索：影子索引 + size/mtime 增量，零模型呼叫，跨會話命中直接跳轉。
-   Git 工作區：會話級 Worktree（獨立檢出 + 獨立分支 + `refs/meowcode-backup/` 備份 ref，`node_modules` 回鏈原目錄）；分支切換、提交、歷史、逐檔案 Diff 都在側欄完成。
-   匯出：會話可匯出為 HTML 或 Markdown。
-   專案指令：自動讀取工作區根目錄與 `.meowcode/AGENTS.md` 作為專案級指引。

**Token 效率**

-   服務端原生壓縮（Anthropic `compact_20260112` / OpenAI `/responses/compact`）。
-   本機摘要雙路徑，重用前綴命中提示快取。
-   工具輸出三層治理：淘汰 / 抽頭尾 / 模型紀要。
-   逐請求輸出預算預檢，按真實用量錨點收緊 `max_tokens`。
-   PTC `run_code`：寫操作與命令仍走宿主審批。
-   MCP schema 瘦身與 8k 預算（保名字、按檔砍描述）。
-   讀取區間聯集短路與跨回合結果去重；已讀區間隨回合落盤，重啟後仍能短路「已讀過且未變更」的重讀。
-   壓縮後回填「改過哪些檔案」並帶淨增刪行數，減少壓縮之後的重新探索。
-   摘要失敗時的零模型兜底與連續失敗熔斷。
-   即時用量：輸入 / 輸出 / 快取讀 / 快取寫 / 命中率分開統計，同一輪多次上報按 roundId 替換而不是累加。

**桌面整合**

-   內建終端機（node-pty）、瀏覽器面板、檔案預覽、外掛頁面板、計畫面板、子 Agent 面板，右側欄按需切換。
-   多專案工作區切換；設定頁涵蓋模型與服務商、審批、沙箱、Hooks、專案規則、記憶、自我學習、Worktree、外觀、快速鍵、資料位置與封存。
-   標題列公告：更新動態顯示在 Logo 右側，點開看全文；關閉狀態按公告 id 記錄，換新公告才會再提示。
-   外觀：6 套配色（經典色 / 熔岩橘 / 蜜蜂黃 / 薄荷綠 / 羊皮紙 / 和諧藍）× 明暗 / 跟隨系統；11 種介面語言。
-   自訂背景：圖片或影片鋪在面板下層，可調透明度 / 亮度 / 模糊與面板不透明度；影片靜音循環，媒體走 `meow-media://` 協定按 Range 串流讀取。
-   系統匣會話、系統通知、自動更新檢查與下載。
-   側邊聊天 `Ctrl+Alt+S`、檔案快開 `Ctrl+P`、終端機 `` Ctrl+` ``。
-   圖片輸入：使用者附圖與截圖回傳，取決於所配模型的輸入模態。

**外掛與技能**

-   程序內 TypeScript 外掛、MCP 用戶端、markdown 命令與 `SKILL.md` 技能；目錄約定 `<工作區>/.meowcode/` 與全域 `~/.meowcode/`，專案級覆蓋使用者級。
-   內建市場 186 條（隨市場更新）：168 個技能 / 8 個外掛 / 10 個 MCP，聚合官方內建與 Trae、ZCode、Codex、DSH、Metis 等來源。
-   第三方源接 ClawHub 與 SkillHub：分頁、圖示、下載量，單源故障只標記「暫不可用」，不拖垮列表；另有社群投稿與本機手動匯入。
-   一鍵連接：GitHub / Gitee / GitCode OAuth，用於社群投稿與 Git 平台憑證，不用自建應用、不用手填 Client ID。
-   三個內建外掛：`computer-control`（電腦控制）、`claude-code-hooks`（把 Claude Code 的 hooks 設定翻譯成 MeowCode hook，CC 生態腳本盡量零改動可用）、`extension-authoring`（`create_skill` / `create_plugin`，讓 Agent 把新能力直接做成已安裝的技能或外掛，寫外掛前走審批）。

**資料匯入**

-   從 Qoder（國內 / 國際）、WorkBuddy（國內 / 國際）、ZCode、opencode、DSH、Codex 匯入 MCP 連接器、記憶、技能與會話記錄。
-   唯讀來源應用程式資料，同名 / 同 ID 已存在一律跳過；`plan → apply` 兩段式，桌面端逐條顯示進度。

**自我學習（實驗性）**

自我學習不是微調模型，而是把每回合驗證過的經驗寫成本機可審閱的製品，在後續會話裡按需召回；所有產物都是 Markdown/JSON，隨時可以檢視、修改或刪除。

-   **預設關閉**，在「設定 → 自我學習」開啟，或啟動時設定 `MEOWCODE_SELF_LEARNING=1`。開啟後每回合結束自動復盤，把值得重用的經驗沉澱下來。
-   **先觀察，再決定學不學**：只有使用者糾正、明確要求記住、同一命令反覆失敗、失敗後恢復、工具呼叫密集這幾類回合才會觸發學習；普通回合連學習模型都不呼叫，成本可控。
-   **四類產物**：使用者畫像（溝通風格 / 嚴謹程度 / 自主權 / 編碼風格 / 工具鏈 / 領域）、帶觸發條件的專案經驗、可重用的 `SKILL.md` 技能，以及只記錄、不執行的工作流建議。
-   **試用期機制**：新條目先標記為 `tentative`；被召回後幫上忙達到 3 次且沒有幫倒忙才轉正為 `active`，幫倒忙 2 次自動退役為 `retired`（檔案保留，不再召回）。另有 15% 的回合作為對照組，避免把雜訊當成經驗。
-   **按需召回**：使用者畫像每會話注入 system；專案經驗只在命令、報錯、關鍵詞或檔案模式命中時追加到回合尾部；技能索引常駐，模型看到需要時自己讀取全文。這樣不會每回合重寫提示詞、破壞前綴快取。
-   **安全邊界**：學習產物只允許 Markdown 與自有 JSON，絕不產出可執行工具、hook 或設定檔；路徑越界、控制面工具、繞過驗證、設定檔、金鑰等內容會被守衛拒絕或脫敏。
-   **可稽核、可回滾**：每次學習都記入 `helped/hurt` 帳本與 `journal.jsonl`，覆蓋前儲存歷史快照；設定頁可以回滾單條技能、重新放回試用期或刪除，也能一鍵「立即整理」合併近義經驗。
-   **成本與熔斷**：學習請求單飛執行，每日最多 40 次模型呼叫，學到的技能上限 20 個；任何一步失敗都靜默降級，不會影響目前對話。
-   **存放位置**：跨專案產物在 `~/.meowcode/learning/`，專案級產物在 `<工作區>/.meowcode/learning/`，專案級優先；包含 `profile.json`、`guidelines.json`、`skills/`、`ledger.json` 等檔案，可直接檢視與備份。

## 架構

### 編排視覺化

![](./assets/agent-architecture.webp)

Agent 架構編輯器

主 Agent 與子 Agent 的關係、層級（T0 / T1 / T2）、門禁條件、可用工具與系統提示詞都是可編輯的節點。改完儲存即生效，不用改程式碼，也不用重新編譯。

### 執行時程序

```
┌─────────────────────── Electron 桌面端 (desktop/) ───────────────────────┐
│  React 渲染層 (Vite)  ◀──── IPC ────▶  主程序 (main.cjs)                  │
│  會話 · 審批 diff · 終端機 · 瀏覽器 · Git · 市場 · 設定                   │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE（主程序代發、代收）
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server（Rust，meowcode-rs/，127.0.0.1:隨機連接埠）            │
│  回合迴圈 · 工具 · 審批 · 上下文壓縮 · 快取 · 會話 · Git · LSP · 市場     │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ 三種線上協定                               │ stdin peer + 回環 HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host（Node）
  OpenAI Chat Completions                     外掛 rpc · 動態工具橋 · 外掛記憶體狀態
  OpenAI Responses                            （src/plugin-host，隨主程序拉起）
```

## 實測

同一道「前後端綜合程式碼 BUG 修復」任務，六款 Agent 在同一模型（DeepSeek-V4.1-Flash-1017，思考強度 Max，上下文 1M）下的對比：

![圖片](assets/benchmark-token-cache.webp)

-   **總 Token**：5,123,379，最高比 DeepSeek Harness 減少了 61.36%
    
-   **快取命中率**：98.67%，在保證使用較少 Token 的情況下快取命中率仍排名第二。
    
    \*資料為非權威評測，僅供參考。

## 快速開始

需要 Windows 10/11 x64、Node.js 20+、pnpm 與 Rust 1.85+（edition 2024）。

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` 只起 Vite 與 Electron，不會替你編譯 Rust 服務端；改完 Rust 後重新執行上面的
cargo 命令並完全重新啟動桌面端。

首次啟動後在設定裡填入服務商 API Key 與模型列表。金鑰以加密形式儲存在本機設定中，Agent 服務端只在記憶體裡使用。

## 常用指令碼

| 命令 | 說明 |
| --- | --- |
| `pnpm dev:desktop` | 啟動桌面端開發環境（Vite + Electron；需先建置外掛宿主與 Rust 服務端） |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | 建置 Agent 服務端 → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | 編譯外掛宿主（TSC）→ `dist/plugin-host/` |
| `pnpm build` | 編譯外掛宿主並建置桌面端渲染層（不含 Rust） |
| `pnpm test` | 執行 vitest 單元測試（Node 端） |
| `cargo test -p meow-server -p meow-core` | 執行 Rust 服務端與回合核心的測試（可按 crate 分批） |
| `pnpm lint` | oxlint 檢查 `src` 與 `desktop/src` |
| `pnpm package` | 建置（含 Rust 服務端與聲音助手）並打包 Windows x64 NSIS 安裝程式（備用；正式版走 Inno Setup，見「打包發佈」） |
| `pnpm package:msix` | 建置並產出微軟商店 MSIX（未簽章，輸出到 `desktop/release`） |
| `pnpm test:release` | 打包後的發佈冒煙：只起 Rust 服務端 + 輕量外掛宿主，驗證業務路由 |
| `pnpm test:msix` | 本機簽章並側載安裝最新 MSIX（簽章 + 信任憑證 + 安裝 + 啟動） |
| `pnpm make:msix-assets` | 從 `resources/icon.png` 重新產生商店磚圖 |

## 打包發佈

兩條產線都從 release 建置開始，命令均在倉庫根目錄執行：

```powershell
pnpm build
```

electron-builder 的 `beforePack` 會先 `cargo build --release` 把 Rust 服務端（含聲音助手）暫存進
安裝程式；建置機器需要 Rust 1.85+。

### 一般版（Inno Setup）

```powershell
# 1. 產生未封裝目錄（內部會 deploy 外掛宿主、編譯 Rust 並做打包冒煙檢查）
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. 用 Inno Setup 編譯安裝程式（自動尋找 ISCC；已加入 PATH 時可直接 ISCC.exe installer.iss）
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   輸入：`desktop\release\win-unpacked\`
-   產物：`installer-output\MeowCode-<版本>-setup.exe`
-   版本號自動讀取 `win-unpacked\MeowCode.exe`，由 `desktop/package.json` 的 `version` 決定
-   精靈側邊圖：`resources\installer-wizard-<dpi>.png`（按 DPI 檔位多張，另帶 `-small-` 右上角小圖），改圖示後執行 `node scripts/make-installer-assets.mjs` 重新產生

### 微軟商店版（MSIX）

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   產物：`desktop\release\MeowCode-<版本>-x64.msix`，**保持未簽章**上傳 Partner Center，商店入庫時會重簽
-   商店身分已寫在 `desktop/electron-builder.msix.config.cjs`；換產品時可分別用 `MEOWCODE_MSIX_IDENTITY_NAME`、`MEOWCODE_MSIX_PUBLISHER`、`MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME` 覆蓋
-   本機側載測試：`pnpm test:msix`；換 Logo 後先跑 `pnpm make:msix-assets`
-   商店要求修訂號為 0（版本自動補成 `x.y.z.0`），發新版本改 `desktop/package.json` 的 `version` 即可

## 目錄結構

```
meowcode-rs     Agent 服務端：37 個 Rust crate（回合、工具、儲存、provider、Git、LSP、沙箱、市場）
src/plugin-host 輕量 Node 外掛宿主：外掛 rpc、動態工具橋、外掛記憶體狀態
src/plugins     外掛載入、MCP 用戶端、命令與技能、內建外掛
src/server      外掛宿主共用的擴充與市場儲存實作
desktop         Electron 桌面應用程式：React 渲染層、主程序、終端機、瀏覽器/電腦控制宿主
resources/marketplace  內建市場資源：技能、外掛、MCP 清單與圖示
scripts         建置、圖示產生、市場與端到端驗證指令碼
docs            架構說明、遷移記錄與參考文件
assets          README 截圖與配圖
```

## Agent Server 環境變數

| 變數 | 說明 |
| --- | --- |
| `MEOWCODE_PROVIDERS` | 服務商設定 JSON（由桌面端注入；Rust 讀取後保留在程序記憶體，不落盤） |
| `MEOWCODE_SERVER_TOKEN` | 本機服務鑑權 token（必填；桌面端每次啟動隨機產生） |
| `MEOWCODE_SESSIONS_DIR` | 會話儲存目錄（必填；桌面端預設 `%APPDATA%\MeowCode\agent\sessions`） |
| `MEOWCODE_WORKSPACE` | 預設工作區目錄 |
| `MEOWCODE_HOME_DIR` | 應用程式資料根（預設使用者主目錄），記憶 / 技能 / 外掛落盤 |
| `MEOWCODE_SERVER_PORT` | 服務監聽連接埠，預設隨機分配 |
| `MEOWCODE_SELF_LEARNING` | 自我學習開關，`1` / `true` / `on` 開啟；預設關閉 |
| `MEOWCODE_CC_HOOKS_SCOPE` | Claude Code hooks 作用域：預設只跑 user 級（`user=true`、`workspace=false`） |
| `MEOWCODE_HOOKS_RUN_MODE` | hooks 執行模式：`auto` 直接執行 / `ask` 每次詢問 |

## 安全性說明

-   API Key 由桌面端加密儲存（safeStorage），只經環境變數注入 agent server；服務端讀取後保留在程序記憶體，不落盤；`run_command` 預設過濾敏感環境變數，避免模型透過子程序讀回金鑰。
-   寫檔案與命令執行預設需要審批；只有 `full` 模式允許讀寫工作區之外的路徑。
-   瀏覽器宿主、電腦控制宿主、背景任務宿主都只監聽 `127.0.0.1`，並用隨機 token 校驗請求。
-   電腦控制啟用外掛即視為授權，不再逐次審批；不需要時在外掛頁停用。
-   第三方市場裡的技能與外掛是任意程式碼，安裝前請自行審查來源。
-   會話與金鑰資料僅儲存在本機。

## 參與貢獻

歡迎 Issue 與 PR。完整流程、程式碼分層導覽與提交規範見 [CONTRIBUTING.md](./CONTRIBUTING.md)；提問與支援見 [SUPPORT.md](./SUPPORT.md)，安全性問題見 [SECURITY.md](./SECURITY.md)，社群規範見 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)。

提交前請確認這些檢查全綠：

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## 授權條款

本專案以 **GNU General Public License v3.0 or later** 發佈，完整授權條款文字見 [LICENSE](./LICENSE)。

這意味著你可以自由使用、修改、分發（包括商用），但**分發修改後的版本時必須同樣以 GPL-3.0 開源**，並保留著作權與授權聲明。軟體按「現狀」提供，不附帶任何擔保。

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
