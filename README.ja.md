<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode —— アーキテクチャを自由に変更できる Agent</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <strong>日本語</strong> ·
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

**アーキテクチャを自分好みに変更できる**ローカル動作のコーディング Agent デスクトップアプリです。

UI は Electron + React で構築されています。Agent コアは独立した Rust サーバー（`meowcode-rs/` の `meow-agent-server`）で、UI とは HTTP/SSE だけで通信します。Node 側にはプラグイン JavaScript を実行する薄いプラグインホストだけが残ります。そのためコアは単独で実行・差し替え・書き直しができ、UI に影響しません。

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode の UI" width="100%">
</p>

## ハイライト

-   **コアと UI を完全に分離**：`meow-agent-server` は独立プロセスです。`MEOWCODE_SERVER_TOKEN` と `MEOWCODE_SESSIONS_DIR` を設定すれば直接起動でき、任意の HTTP クライアントから接続できます。
-   **ブラックボックスではない**：ツール呼び出し、承認、圧縮、キャッシュ戦略は `meowcode-rs/` の普通の Rust crate（`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` など）にあります。`cargo build --release` だけで反映され、パッケージングの魔法はありません。
-   **Token を真面目に扱う**：サーバー側ネイティブ圧縮 + ローカル要約 + ツール出力の三層ガバナンス + 出力予算の事前チェックで、長いセッションでも崩れにくい設計です。
-   **デスクトップは飾りではない**：ターミナル、ブラウザ、ファイルプレビュー、Git、Diff レビューが同じウィンドウに揃い、エディタとターミナルを行き来する必要がありません。
-   **ローカルファースト**：セッション、認証情報、ログはすべてローカルに残ります。認証情報はサーバープロセスのメモリ内だけで使われ、平文でディスクに書かれません。

## 機能

**モデル接続**

-   Anthropic Messages、OpenAI Chat Completions、OpenAI Responses の 3 プロトコルに対応。
-   主要プロバイダーのカタログを内蔵（DeepSeek、Kimi、Qwen、Zhipu、OpenRouter など）。完全なカスタム設定も可能。
-   モデル能力プロファイル：思考予算のレベル、プロンプトキャッシュの TTL / ブレークポイント、PDF・画像入力のゲート。
-   プロバイダー障害時の自動切り替え（timeout / レート制限 / 5xx）。異常終了してもターンは中断されません。

**ツールと承認**

-   ファイルと検索：`list_dir` / `read_file` / `glob` / `grep`（ripgrep 内蔵）/ `write_file` / `edit_file` / `multi_edit`。
-   コマンド実行：`run_command` は PowerShell を実行（5.1 と 7 の挙動を揃えています）。終了コードは正確に報告され、失敗が成功扱いになることはありません。stdin チャネルがないため、対話型コマンドはタイムアウトまで待たず即座に失敗します。ANSI カラーと進捗ノイズは取得時に除去し、長い出力は先頭 + 末尾を保持、エラー文が末尾と一緒に切られることもありません。危険なコマンドにはリスク警告を出します。`timeout_ms` は既定 120 秒、上限 10 分です。期限に達しても実行中のコマンドは**強制終了せず**、バックグラウンドジョブに切り替えて job id を返し、モデルは `job wait` で待ち続けられます。
-   バックグラウンドジョブ：`run_command background=true` で dev server / watcher を起動し、`job` ツールが `list` / `output` / `wait` / `input` / `kill` を提供します。`job wait` は既定でプロセス終了またはタイムアウトまでブロックし（既定 60 秒、上限 5 分）、その間の全出力と終了コードを一度に返します。`until:"output"` を指定した場合だけ「新しい出力があれば返す」動作になります。デスクトップの PTY は `/job/wait` のロングポーリングで、データまたは終了時に即座に返るため、agent が 500ms ごとにポーリングすることはありません。モデルが既に作業を終えていた場合、ジョブ結果は次のターンにコンテキスト注記として自動的に載ります。
-   ブラウザ：`browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`。agent は遅延生成の非表示ウィンドウ（固定 1280x900 ビューポート）をブラウザとして使い、右パネルを占有せず、パネルサイズにも影響されません。スナップショットは表示中かつ操作可能な要素だけ（最大 200 件）を収集します。`browser_preview` はソース HTML でもワークスペース内の HTML パスでもレンダリングできます。スタイル付き HTML はシステムの一時ディレクトリに書き出し（起動 / 終了時にクリア、リポジトリには残しません）、パス指定の場合は隣接する相対 CSS/JS/画像も読み込みます。ページは非表示ウィンドウ内だけで描画され、UI にブラウザは出ません。確認したいときは `browser_screenshot` を使えばよく、デスクトップウィンドウを撮る必要はありません。
-   Web とドキュメント：`web_search` / `web_fetch`。PDF は直接解析（pdfjs-dist）、動画は ffprobe + 9 フレームの storyboard（約 1.5k token）で扱い、長い動画をコンテキストに詰め込みません。
-   コンピューター操作（内蔵プラグイン、Windows）：`computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`。スクリーンショットは desktopCapturer、入力は PowerShell SendInput を使用します。
-   承認は 4 段階：`read-only` / `ask` / `auto` / `full`。ファイル書き込みとコマンドは既定で diff 承認が表示され、承認中にファイルが外部変更されると diff を自動更新します。承認済み操作はプロジェクトレベルのルール（`.meowcode/approvals.json`）として保存でき、ファイルが変わると自動的に無効になります。
-   書き込み後検証：書き込み系ツールが成功すると、`.meowcode/verify.json` に宣言された typecheck / lint / test を自動実行し、失敗結果を圧縮してツール結果に添付。モデルは同じターン内で修正できます。
-   サブエージェント（`task`）：1 ターンあたり最大 3 並列、バックグラウンド実行可能。サブエージェントの書き込み承認は親セッションに記録されます。

**マルチ Agent オーケストレーション**

-   13 種の内蔵ロール：`general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`。探索・レビュー・裁定系のロールは強制的に読み取り専用です。
-   階層オーケストレーション：T0 / T1 / T2 の 3 層。lane は並列に進み、それぞれ担当パスと検証コマンドを宣言します。ゲートは順番に閉じ、閉じたロールは再利用されず、失敗時は `onFail` に従って指定ゲートへ戻ります。
-   オーケストレーション = 設定：ロール、階層、ゲート、ツール許可リスト、システムプロンプトはすべて編集可能なアーキテクチャグラフ（`.meowcode/harness.json`）にあります。保存すれば即反映され、再コンパイルは不要です。

**セッションとワークスペース**

-   3 モード：`default` は通常チャット、`plan` は読み取り専用の調査と計画ドキュメントを作成し承認後に実施、`goal` は `update_plan` で目標に向けて自律的に進めます。
-   ローカル永続化、チェックポイント復元、コンテキスト圧縮、セッションタイトル自動生成、ブランチ巻き戻し、チェックポイント、ターン全体の取り消し。
-   セッション全文検索：シャドウインデックス + size/mtime 差分、モデル呼び出しゼロ、セッション横断ヒットへ直接ジャンプ。
-   Git ワークスペース：セッション単位の worktree（独立チェックアウト + 独立ブランチ + `refs/meowcode-backup/` バックアップ ref、`node_modules` は元ディレクトリへリンク）。ブランチ切り替え、コミット、履歴、ファイル単位の Diff はすべてサイドバーで完結します。
-   エクスポート：セッションを HTML または Markdown に書き出せます。
-   プロジェクト指示：ワークスペースルートと `.meowcode/AGENTS.md` をプロジェクトレベルの指針として自動読み込みします。

**Token 効率**

-   サーバー側ネイティブ圧縮（Anthropic `compact_20260112` / OpenAI `/responses/compact`）。
-   ローカル要約の 2 経路。プレフィックスキャッシュを再利用します。
-   ツール出力の三層ガバナンス：淘汰 / 先頭末尾の抽出 / モデル要約。
-   リクエストごとの出力予算事前チェック。実使用量のアンカーに合わせて `max_tokens` を絞ります。
-   PTC `run_code`：書き込みとコマンドは引き続きホスト承認を通ります。
-   MCP schema のスリム化と 8k 予算（名前は保持し、説明は段階的に削減）。
-   読み取り範囲の和集合によるショートサーキットとターン横断の結果重複排除。読み取り範囲はターンとともに保存され、再起動後も「読済みかつ未変更」の再読み取りをショートサーキットできます。
-   圧縮後に「変更したファイル」と純増減行数を書き戻し、圧縮後の再探索を減らします。
-   要約失敗時のゼロモデルフォールバックと連続失敗サーキットブレーカー。
-   リアルタイム使用量：入力 / 出力 / キャッシュ読み / キャッシュ書き / ヒット率を個別集計。同一ラウンドの複数報告は加算せず `roundId` で置換します。

**デスクトップ統合**

-   内蔵ターミナル（node-pty）、ブラウザパネル、ファイルプレビュー、プラグイン UI パネル、計画パネル、サブエージェントパネルを右サイドバーで必要に応じて切り替え。
-   マルチプロジェクトのワークスペース切り替え。設定画面はモデルとプロバイダー、承認、サンドボックス、Hooks、プロジェクトルール、メモリ、自己学習、Worktree、外観、ショートカット、データ位置、アーカイブをカバーします。
-   タイトルバーのお知らせ：更新情報がロゴ右側に表示され、クリックで全文展開。閉じた状態はお知らせ id ごとに記録され、新しいお知らせのときだけ再表示されます。
-   外観：6 配色（クラシック / ラバオレンジ / ビーイエロー / ミントグリーン / パーチメント / ハーモニーブルー）× ライト / ダーク / システム連動。UI 言語は 11 種類。
-   カスタム背景：画像または動画をパネル下に敷き、透明度 / 明るさ / ぼかし / パネル不透明度を調整可能。動画はミュートループし、メディアは `meow-media://` プロトコルで Range ストリーミングします。
-   トレイのセッション、システム通知、自動アップデート確認とダウンロード。
-   サイドチャット `Ctrl+Alt+S`、クイックファイルオープン `Ctrl+P`、ターミナル `` Ctrl+` ``。
-   画像入力：ユーザー添付とスクリーンショットの返送。設定したモデルの入力モダリティに依存します。

**プラグインとスキル**

-   プロセス内 TypeScript プラグイン、MCP クライアント、Markdown コマンド、`SKILL.md` スキル。ディレクトリ規約は `<workspace>/.meowcode/` とグローバル `~/.meowcode/` で、プロジェクトレベルがユーザーレベルを上書きします。
-   内蔵マーケット 186 件（マーケット更新に追随）：168 スキル / 8 プラグイン / 10 MCP。公式内蔵に加え Trae、ZCode、Codex、DSH、Metis などのソースを集約。
-   サードパーティソース ClawHub と SkillHub：ページング、アイコン、ダウンロード数。単一ソースの障害は「一時利用不可」と表示するだけで一覧を壊しません。コミュニティ投稿とローカル手動インポートにも対応。
-   ワンクリック接続：GitHub / Gitee / GitCode OAuth。コミュニティ投稿と Git プラットフォーム認証情報に使え、自前アプリの作成も Client ID の手入力も不要です。
-   3 つの内蔵プラグイン：`computer-control`（コンピューター操作）、`claude-code-hooks`（Claude Code の hooks 設定を MeowCode hook に変換し、CC エコシステムのスクリプトをできるだけ無改修で利用）、`extension-authoring`（`create_skill` / `create_plugin` で、Agent が新しい能力をインストール済みスキルやプラグインとして直接作成。プラグイン書き込み前に承認）。

**データインポート**

-   Qoder（中国 / 国際）、WorkBuddy（中国 / 国際）、ZCode、opencode、DSH、Codex から MCP コネクター、メモリ、スキル、セッション履歴をインポート。
-   インポート元アプリのデータは読み取り専用。同名 / 同 ID が存在する場合はスキップ。`plan → apply` の 2 段階で、デスクトップに項目ごとの進捗を表示します。

**自己学習（実験的）**

自己学習はモデルのファインチューニングではありません。各ターンで検証された経験をローカルでレビュー可能な成果物として書き出し、後のセッションで必要に応じて呼び戻す仕組みです。成果物はすべて Markdown/JSON で、いつでも確認・編集・削除できます。

-   **既定ではオフ**。「設定 → 自己学習」で有効にするか、起動時に `MEOWCODE_SELF_LEARNING=1` を設定します。有効にすると各ターン終了時に振り返り、再利用価値のある経験を蓄積します。
-   **まず観察し、それから学習するか決める**：ユーザーの訂正、明示的な記憶要求、同一コマンドの繰り返し失敗、失敗からの回復、ツール呼び出しが密なターンだけが学習をトリガーします。通常のターンは学習モデルすら呼ばず、コストを抑えます。
-   **4 種類の成果物**：ユーザープロファイル（コミュニケーションスタイル / 厳格さ / 自律性 / コーディングスタイル / ツールチェーン / 領域）、トリガー付きのプロジェクト経験、再利用可能な `SKILL.md` スキル、記録だけして実行しないワークフロー提案。
-   **試用期間**：新しい項目は `tentative` として登録され、呼び戻されて 3 回役に立ち、害がなければ `active` に昇格。2 回害を及ぼすと `retired` に引退します（ファイルは残り、呼び戻されません）。15% のターンは対照群として扱い、ノイズを経験と誤認しないようにします。
-   **オンデマンド呼び戻し**：ユーザープロファイルはセッションごとに system へ注入。プロジェクト経験はコマンド、エラー、キーワード、ファイルパターンに一致したときだけターン末尾へ追加。スキル索引は常駐し、モデルが必要と判断したときに全文を読みます。これにより毎ターンのプロンプト書き換えやプレフィックスキャッシュ破壊を避けます。
-   **安全境界**：学習成果物は Markdown と独自 JSON のみ。実行可能なツール、hook、設定ファイルは決して生成しません。パス逸脱、コントロールプレーンツール、検証回避、設定ファイル、認証情報などはガードにより拒否またはマスクされます。
-   **監査とロールバック**：すべての学習は `helped/hurt` 台帳と `journal.jsonl` に記録され、上書き前に履歴スナップショットを保存します。設定画面からスキル単体のロールバック、試用期間への戻し、削除、類似経験の「今すぐ整理」ができます。
-   **コストとサーキットブレーカー**：学習リクエストは単一実行、1 日最大 40 回のモデル呼び出し、学習スキルは最大 20 件。どの段階で失敗しても静かに降格し、現在の会話には影響しません。
-   **保存場所**：プロジェクト横断の成果物は `~/.meowcode/learning/`、プロジェクト単位は `<workspace>/.meowcode/learning/` に保存され、プロジェクトレベルが優先されます。`profile.json`、`guidelines.json`、`skills/`、`ledger.json` などを直接確認・バックアップできます。

## アーキテクチャ

### オーケストレーションの可視化

![](./assets/agent-architecture.webp)

Agent アーキテクチャエディター

メイン Agent とサブエージェントの関係、階層（T0 / T1 / T2）、ゲート条件、利用可能なツール、システムプロンプトはすべて編集可能なノードです。保存すれば即反映され、コード変更も再コンパイルも不要です。

### 実行時のプロセス

```
┌─────────────────────── Electron デスクトップ (desktop/) ─────────────────┐
│  React レンダラー (Vite)  ◀──── IPC ────▶  メインプロセス (main.cjs)     │
│  セッション · 承認 diff · ターミナル · ブラウザ · Git · マーケット · 設定 │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE（メインプロセスが中継）
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server（Rust、meowcode-rs/、127.0.0.1:ランダムポート）       │
│  ターンループ · ツール · 承認 · コンテキスト圧縮 · キャッシュ · セッション · Git · LSP · マーケット │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ 3 つの通信プロトコル                       │ stdin peer + ループバック HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host（Node）
  OpenAI Chat Completions                     プラグイン rpc · 動的ツールブリッジ · プラグインのメモリ状態
  OpenAI Responses                            （src/plugin-host、メインプロセスが起動）
```

## ベンチマーク

同じ「フロントエンド + バックエンドの総合バグ修正」タスクを、6 つの Agent が同一モデル（DeepSeek-V4.1-Flash-1017、思考強度 Max、1M コンテキスト）で実行した比較です：

![グラフ](assets/benchmark-token-cache.webp)

-   **総 Token**：5,123,379。DeepSeek Harness と比べて最大 61.36% 削減。
    
-   **キャッシュヒット率**：98.67%。少ない Token 使用量を保ちながら 2 位。
    
    \*非公式ベンチマークであり、参考値です。

## クイックスタート

Windows 10/11 x64、Node.js 20+、pnpm、Rust 1.85+（edition 2024）が必要です。

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` は Vite と Electron を起動するだけで、Rust サーバーはビルドしません。Rust を変更したら上記の `cargo` コマンドを再実行し、デスクトップアプリを完全に再起動してください。

初回起動後、設定画面でプロバイダーの API Key とモデル一覧を入力します。キーはローカル設定に暗号化して保存され、Agent サーバーはメモリ内でのみ使用します。

## よく使うスクリプト

| コマンド | 説明 |
| --- | --- |
| `pnpm dev:desktop` | デスクトップ開発環境を起動（Vite + Electron。プラグインホストと Rust サーバーのビルドが先に必要） |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Agent サーバーをビルド → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | プラグインホストをコンパイル（TSC）→ `dist/plugin-host/` |
| `pnpm build` | プラグインホストをコンパイルし、デスクトップのレンダラーをビルド（Rust は含まない） |
| `pnpm test` | vitest の単体テストを実行（Node 側） |
| `cargo test -p meow-server -p meow-core` | Rust サーバーとターンコアのテストを実行（crate ごとに分割可能） |
| `pnpm lint` | `src` と `desktop/src` を oxlint で検査 |
| `pnpm package` | ビルド（Rust サーバーと音声ヘルパーを含む）して Windows x64 NSIS インストーラーをパッケージ（予備。正式版は Inno Setup、「パッケージング」参照） |
| `pnpm package:msix` | Microsoft Store 用 MSIX をビルド・生成（未署名、出力は `desktop/release`） |
| `pnpm test:release` | パッケージ後のリリーススモーク：Rust サーバー + 薄いプラグインホストだけを起動し、業務ルートを検証 |
| `pnpm test:msix` | 最新 MSIX にローカル署名してサイドロード（署名 + 証明書信頼 + インストール + 起動） |
| `pnpm make:msix-assets` | `resources/icon.png` からストアのタイル画像を再生成 |

## パッケージング

どちらのリリース経路も release ビルドから始まり、コマンドはリポジトリルートで実行します：

```powershell
pnpm build
```

electron-builder の `beforePack` が先に `cargo build --release` を実行し、Rust サーバー（音声ヘルパーを含む）をインストーラーへステージングします。ビルドマシンには Rust 1.85+ が必要です。

### 通常版（Inno Setup）

```powershell
# 1. 未パッケージのディレクトリを生成（内部でプラグインホストを deploy、Rust をビルド、パッケージスモークを実行）
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Inno Setup でインストーラーをコンパイル（ISCC を自動検出。PATH 上にあれば ISCC.exe installer.iss でも可）
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   入力：`desktop\release\win-unpacked\`
-   出力：`installer-output\MeowCode-<version>-setup.exe`
-   バージョンは `win-unpacked\MeowCode.exe` から自動取得され、`desktop/package.json` の `version` で決まります
-   ウィザード画像：`resources\installer-wizard-<dpi>.png`（DPI 段階ごとに複数、右上用の `-small-` 付き）。アイコン変更後は `node scripts/make-installer-assets.mjs` で再生成します。

### Microsoft Store 版（MSIX）

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   出力：`desktop\release\MeowCode-<version>-x64.msix`。**未署名のまま** Partner Center へアップロードし、ストア登録時に再署名されます
-   ストア ID は `desktop/electron-builder.msix.config.cjs` に記載。別製品にする場合は `MEOWCODE_MSIX_IDENTITY_NAME`、`MEOWCODE_MSIX_PUBLISHER`、`MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME` で上書きできます
-   ローカルサイドロードテスト：`pnpm test:msix`。ロゴ変更後は先に `pnpm make:msix-assets` を実行
-   ストアはリビジョン 0 を要求します（バージョンは `x.y.z.0` に自動補完）。新バージョンは `desktop/package.json` の `version` を変更します

## ディレクトリ構成

```
meowcode-rs     Agent サーバー：37 個の Rust crate（ターン、ツール、ストレージ、provider、Git、LSP、サンドボックス、マーケット）
src/plugin-host 薄い Node プラグインホスト：プラグイン rpc、動的ツールブリッジ、プラグインのメモリ状態
src/plugins     プラグイン読み込み、MCP クライアント、コマンドとスキル、内蔵プラグイン
src/server      プラグインホストが共有する拡張とマーケットストレージの実装
desktop         Electron デスクトップアプリ：React レンダラー、メインプロセス、ターミナル、ブラウザ/コンピューター操作ホスト
resources/marketplace  内蔵マーケット資産：スキル、プラグイン、MCP マニフェスト、アイコン
scripts         ビルド、アイコン生成、マーケットと E2E チェック
docs            アーキテクチャ、移行記録、リファレンス
assets          README のスクリーンショットと画像
```

## Agent Server の環境変数

| 変数 | 説明 |
| --- | --- |
| `MEOWCODE_PROVIDERS` | プロバイダー設定 JSON（デスクトップが注入。Rust はプロセスメモリ内に保持し、ディスクへ書きません） |
| `MEOWCODE_SERVER_TOKEN` | ローカルサーバー認証 token（必須。デスクトップが起動ごとにランダム生成） |
| `MEOWCODE_SESSIONS_DIR` | セッション保存ディレクトリ（必須。デスクトップの既定は `%APPDATA%\MeowCode\agent\sessions`） |
| `MEOWCODE_WORKSPACE` | 既定のワークスペースディレクトリ |
| `MEOWCODE_HOME_DIR` | アプリケーションデータルート（既定はユーザーホーム）。メモリ / スキル / プラグインの保存先 |
| `MEOWCODE_SERVER_PORT` | サーバー待ち受けポート。既定はランダム |
| `MEOWCODE_SELF_LEARNING` | 自己学習スイッチ。`1` / `true` / `on` で有効、既定はオフ |
| `MEOWCODE_CC_HOOKS_SCOPE` | Claude Code hooks のスコープ：既定は user レベルのみ（`user=true`、`workspace=false`） |
| `MEOWCODE_HOOKS_RUN_MODE` | hooks 実行モード：`auto` は直接実行 / `ask` は毎回確認 |

## セキュリティ

-   API Key はデスクトップが暗号化して保存（`safeStorage`）し、環境変数経由でのみ agent server へ注入します。サーバーはメモリ内に保持し、ディスクへ書きません。`run_command` は既定で機密環境変数を除去し、モデルがサブプロセス経由でキーを読み戻せないようにします。
-   ファイル書き込みとコマンド実行は既定で承認が必要です。ワークスペース外の読み書きが許可されるのは `full` モードだけです。
-   ブラウザホスト、コンピューター操作ホスト、バックグラウンドジョブホストはすべて `127.0.0.1` のみで待ち受け、ランダム token でリクエストを検証します。
-   コンピューター操作はプラグインを有効にした時点で許可とみなされ、毎回の承認はありません。不要なときはプラグインページで無効にしてください。
-   サードパーティマーケットのスキルとプラグインは任意のコードです。インストール前に提供元を確認してください。
-   セッションと認証情報はローカルにのみ保存されます。

## コントリビューション

Issue と PR を歓迎します。ワークフロー、コードマップ、コミット規約は [CONTRIBUTING.md](./CONTRIBUTING.md) を参照してください。質問とサポートは [SUPPORT.md](./SUPPORT.md)、セキュリティは [SECURITY.md](./SECURITY.md)、コミュニティ規範は [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md) を参照してください。

提出前に以下のチェックがすべて通ることを確認してください：

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## ライセンス

本プロジェクトは **GNU General Public License v3.0 or later** で公開されています。全文は [LICENSE](./LICENSE) を参照してください。

自由に使用・変更・配布（商用を含む）できますが、**変更版を配布する場合は同じく GPL-3.0 でオープンソース化**し、著作権とライセンス表記を保持する必要があります。ソフトウェアは「現状のまま」提供され、いかなる保証も伴いません。

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
