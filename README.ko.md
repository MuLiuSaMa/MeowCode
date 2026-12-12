<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode —— 아키텍처를 자유롭게 바꿀 수 있는 Agent</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <a href="./README.ja.md">日本語</a> ·
  <strong>한국어</strong> ·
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

**아키텍처를 원하는 대로 바꿀 수 있는** 로컬 코딩 Agent 데스크톱 앱입니다.

UI는 Electron + React로 만들고, Agent 코어는 독립적인 Rust 서버(`meowcode-rs/`의 `meow-agent-server`)로 실행됩니다. UI는 HTTP/SSE로만 코어와 통신하며, Node 쪽에는 플러그인 JavaScript를 실행하는 얇은 플러그인 호스트만 남아 있습니다. 그래서 코어를 따로 실행하거나, 교체하거나, 처음부터 다시 작성해도 UI에는 영향이 없습니다.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode UI" width="100%">
</p>

## 하이라이트

-   **코어와 UI의 완전한 분리**: `meow-agent-server`는 독립 프로세스입니다. `MEOWCODE_SERVER_TOKEN`과 `MEOWCODE_SESSIONS_DIR`을 설정하면 바로 실행할 수 있고, 어떤 HTTP 클라이언트든 접속할 수 있습니다.
-   **블랙박스가 아님**: 도구 호출, 승인, 압축, 캐시 전략은 모두 `meowcode-rs/`의 평범한 Rust crate(`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` 등)에 있습니다. `cargo build --release`만 하면 적용되고, 패키징 마법은 없습니다.
-   **Token을 진지하게 다룸**: 서버 측 네이티브 압축 + 로컬 요약 + 도구 출력 3단계 관리 + 출력 예산 사전 점검으로 긴 세션도 쉽게 무너지지 않습니다.
-   **데스크톱은 껍데기가 아님**: 터미널, 브라우저, 파일 미리보기, Git, Diff 리뷰가 한 창에 있어 에디터와 터미널을 오갈 필요가 없습니다.
-   **로컬 우선**: 세션, 자격 증명, 로그는 모두 로컬에 남습니다. 자격 증명은 서버 프로세스 메모리에서만 사용되며 평문으로 디스크에 기록되지 않습니다.

## 기능

**모델 연결**

-   Anthropic Messages, OpenAI Chat Completions, OpenAI Responses 세 가지 프로토콜을 지원합니다.
-   주요 공급자 카탈로그를 내장(DeepSeek, Kimi, Qwen, Zhipu, OpenRouter 등)했고 완전히 사용자 정의할 수도 있습니다.
-   모델 능력 프로필: 사고 예산 단계, 프롬프트 캐시 TTL / 브레이크포인트, PDF 및 이미지 입력 게이트.
-   공급자 장애 시 자동 전환(timeout / rate limit / 5xx), 비정상 종료가 턴을 중단시키지 않습니다.

**도구와 승인**

-   파일과 검색: `list_dir` / `read_file` / `glob` / `grep`(ripgrep 내장) / `write_file` / `edit_file` / `multi_edit`.
-   명령 실행: `run_command`는 PowerShell을 실행합니다(5.1과 7 동작 정렬). 종료 코드는 그대로 보고되어 실패가 성공으로 처리되지 않습니다. stdin 채널이 없어 대화형 명령은 타임아웃까지 기다리지 않고 즉시 실패합니다. ANSI 색상과 진행 노이즈는 수집 단계에서 제거하고, 긴 출력은 머리 + 꼬리를 함께 보존하며 오류 문구가 꼬리와 함께 잘리지 않습니다. 위험 명령에는 위험 경고를 표시합니다. `timeout_ms`는 기본 120초, 최대 10분입니다. 마감 시점에 아직 실행 중인 명령은 **강제 종료하지 않고** 백그라운드 작업으로 전환해 job id를 반환하며, 모델은 `job wait`로 계속 기다립니다.
-   백그라운드 작업: `run_command background=true`로 dev server / watcher를 시작하고, `job` 도구가 `list` / `output` / `wait` / `input` / `kill`을 제공합니다. `job wait`는 기본적으로 프로세스 종료 또는 타임아웃까지 블록(기본 60초, 최대 5분)하며 그동안의 모든 출력과 종료 코드를 한 번에 반환합니다. `until:"output"`일 때만 새 출력이 생기면 반환합니다. 데스크톱 PTY는 `/job/wait` 롱 폴링을 사용해 데이터나 종료 시 즉시 반환하며, agent가 500ms마다 폴링하지 않습니다. 모델이 이미 작업을 마쳤다면 작업 결과는 다음 턴의 컨텍스트 노트로 자동 첨부됩니다.
-   브라우저: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. agent는 지연 생성되는 숨겨진 창(고정 1280x900 뷰포트)을 브라우저로 사용하며 오른쪽 패널을 차지하지 않고 패널 크기에도 영향받지 않습니다. 스냅샷은 보이고 상호작용 가능한 요소만 최대 200개 수집합니다. `browser_preview`는 소스 HTML이나 워크스페이스의 HTML 경로를 렌더링합니다. 스타일이 있는 HTML은 시스템 임시 디렉터리에 기록하고(시작/종료 시 정리, 저장소에는 남기지 않음), 경로 모드는 인접한 상대 CSS/JS/이미지도 함께 로드합니다. 페이지는 숨겨진 창에서만 렌더링되고 UI에는 브라우저가 뜨지 않습니다. 확인하려면 `browser_screenshot`을 쓰면 되고 데스크톱 창을 캡처할 필요가 없습니다.
-   웹과 문서: `web_search` / `web_fetch`. PDF는 직접 파싱(pdfjs-dist), 동영상은 ffprobe + 9프레임 storyboard(약 1.5k token)로 처리해 긴 동영상을 컨텍스트에 억지로 넣지 않습니다.
-   컴퓨터 제어(내장 플러그인, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`. 스크린샷은 desktopCapturer, 입력은 PowerShell SendInput을 사용합니다.
-   승인 4단계: `read-only` / `ask` / `auto` / `full`. 파일 쓰기와 명령은 기본적으로 diff 승인을 표시하고, 승인 중 파일이 외부에서 바뀌면 diff가 자동 갱신됩니다. 승인된 작업은 프로젝트 수준 규칙(`.meowcode/approvals.json`)으로 저장할 수 있으며 파일이 바뀌면 자동 무효화됩니다.
-   쓰기 후 검증: 쓰기 도구가 성공하면 `.meowcode/verify.json`에 선언된 typecheck / lint / test를 자동 실행하고, 실패 결과를 압축해 도구 결과에 첨부합니다. 모델은 같은 턴에서 수정할 수 있습니다.
-   서브 에이전트(`task`): 턴당 최대 3개 병렬, 백그라운드 실행 가능. 서브 에이전트의 쓰기 승인은 부모 세션에 기록됩니다.

**멀티 Agent 오케스트레이션**

-   13가지 내장 역할: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`. 탐색, 리뷰, 판정 역할은 강제로 읽기 전용입니다.
-   계층 오케스트레이션: T0 / T1 / T2 3개 계층. lane은 병렬로 진행하며 각자 담당 경로와 검증 명령을 선언합니다. 게이트는 순서대로 닫히고, 닫은 역할은 재사용되지 않으며, 실패 시 `onFail`에 따라 지정 게이트로 돌아갑니다.
-   오케스트레이션 = 설정: 역할, 계층, 게이트, 도구 허용 목록, 시스템 프롬프트는 모두 편집 가능한 아키텍처 그래프(`.meowcode/harness.json`)에 있습니다. 저장하면 즉시 적용되고 재컴파일이 필요 없습니다.

**세션과 워크스페이스**

-   3가지 모드: `default` 일반 대화, `plan` 읽기 전용 조사 후 계획 문서를 만들고 확인 후 실행, `goal`은 `update_plan`으로 목표를 향해 자율적으로 진행합니다.
-   로컬 영속화, 체크포인트 복원, 컨텍스트 압축, 세션 제목 자동 생성, 브랜치 되감기, 체크포인트, 턴 전체 실행 취소.
-   세션 전체 검색: 섀도 인덱스 + size/mtime 증분, 모델 호출 없음, 세션 간 히트로 바로 이동.
-   Git 워크스페이스: 세션 단위 worktree(독립 체크아웃 + 독립 브랜치 + `refs/meowcode-backup/` 백업 ref, `node_modules`는 원래 디렉터리로 링크). 브랜치 전환, 커밋, 기록, 파일별 Diff는 모두 사이드바에서 처리합니다.
-   내보내기: 세션을 HTML 또는 Markdown으로 내보낼 수 있습니다.
-   프로젝트 지침: 워크스페이스 루트와 `.meowcode/AGENTS.md`를 프로젝트 수준 지침으로 자동 읽습니다.

**Token 효율**

-   서버 측 네이티브 압축(Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   로컬 요약 2경로, 프리픽스 캐시를 재사용합니다.
-   도구 출력 3단계 관리: 제거 / 머리·꼬리 추출 / 모델 요약.
-   요청별 출력 예산 사전 점검, 실제 사용량 앵커에 맞춰 `max_tokens`를 조입니다.
-   PTC `run_code`: 쓰기와 명령은 여전히 호스트 승인을 거칩니다.
-   MCP schema 슬림화와 8k 예산(이름 유지, 단계별 설명 축소).
-   읽기 범위 합집합 단락과 턴 간 결과 중복 제거. 읽은 범위는 턴과 함께 저장되어 재시작 후에도 "이미 읽었고 변경되지 않은" 재읽기를 단락합니다.
-   압축 후 "변경한 파일"과 순증감 줄 수를 채워 넣어 압축 이후 재탐색을 줄입니다.
-   요약 실패 시 제로 모델 폴백과 연속 실패 회로 차단.
-   실시간 사용량: 입력 / 출력 / 캐시 읽기 / 캐시 쓰기 / 히트율을 분리 집계하고, 같은 라운드의 여러 보고는 누적하지 않고 `roundId`로 교체합니다.

**데스크톱 통합**

-   내장 터미널(node-pty), 브라우저 패널, 파일 미리보기, 플러그인 UI 패널, 계획 패널, 서브 에이전트 패널을 오른쪽 사이드바에서 필요에 따라 전환.
-   멀티 프로젝트 워크스페이스 전환. 설정 페이지는 모델과 공급자, 승인, 샌드박스, Hooks, 프로젝트 규칙, 메모리, 자기 학습, Worktree, 외관, 단축키, 데이터 위치, 아카이브를 다룹니다.
-   제목 표시줄 공지: 업데이트 소식이 로고 오른쪽에 표시되고 클릭하면 전체 내용이 열립니다. 닫힘 상태는 공지 id별로 기록되며 새 공지일 때만 다시 표시됩니다.
-   외관: 6가지 색상(클래식 / 라바 오렌지 / 비 옐로 / 민트 그린 / 파치먼트 / 하모니 블루) × 라이트 / 다크 / 시스템. UI 언어 11종.
-   사용자 배경: 이미지나 동영상을 패널 아래에 깔고 투명도 / 밝기 / 흐림 / 패널 불투명도를 조절합니다. 동영상은 음소거 루프이며 미디어는 `meow-media://` 프로토콜로 Range 스트리밍합니다.
-   트레이 세션, 시스템 알림, 자동 업데이트 확인과 다운로드.
-   사이드 채팅 `Ctrl+Alt+S`, 빠른 파일 열기 `Ctrl+P`, 터미널 `` Ctrl+` ``.
-   이미지 입력: 사용자 첨부와 스크린샷 반환, 설정된 모델의 입력 모달리티에 따릅니다.

**플러그인과 스킬**

-   프로세스 내 TypeScript 플러그인, MCP 클라이언트, Markdown 명령, `SKILL.md` 스킬. 디렉터리 규약은 `<workspace>/.meowcode/`와 전역 `~/.meowcode/`이며 프로젝트 수준이 사용자 수준을 덮어씁니다.
-   내장 마켓 186개(마켓 업데이트에 따라 갱신): 168 스킬 / 8 플러그인 / 10 MCP. 공식 내장과 Trae, ZCode, Codex, DSH, Metis 등의 소스를 집계합니다.
-   서드파티 소스 ClawHub와 SkillHub: 페이지네이션, 아이콘, 다운로드 수. 단일 소스 장애는 "일시 사용 불가"로 표시할 뿐 목록을 무너뜨리지 않습니다. 커뮤니티 제출과 로컬 수동 가져오기도 지원합니다.
-   원클릭 연결: GitHub / Gitee / GitCode OAuth. 커뮤니티 제출과 Git 플랫폼 자격 증명에 사용하며, 자체 앱을 만들거나 Client ID를 직접 입력할 필요가 없습니다.
-   3가지 내장 플러그인: `computer-control`(컴퓨터 제어), `claude-code-hooks`(Claude Code hooks 설정을 MeowCode hook으로 변환해 CC 생태계 스크립트를 최대한 무수정으로 사용), `extension-authoring`(`create_skill` / `create_plugin`으로 Agent가 새 능력을 설치된 스킬이나 플러그인으로 직접 제작, 플러그인 작성 전 승인).

**데이터 가져오기**

-   Qoder(중국 / 글로벌), WorkBuddy(중국 / 글로벌), ZCode, opencode, DSH, Codex에서 MCP 커넥터, 메모리, 스킬, 세션 기록을 가져옵니다.
-   원본 앱 데이터는 읽기 전용이며 같은 이름 / ID가 있으면 건너뜁니다. `plan → apply` 2단계로 데스크톱에 항목별 진행 상황을 표시합니다.

**자기 학습(실험적)**

자기 학습은 모델 파인튜닝이 아닙니다. 각 턴에서 검증된 경험을 로컬에서 검토 가능한 산출물로 만들고, 이후 세션에서 필요할 때 불러오는 방식입니다. 모든 산출물은 Markdown/JSON이며 언제든 확인, 수정, 삭제할 수 있습니다.

-   **기본 꺼짐**. "설정 → 자기 학습"에서 켜거나 시작 시 `MEOWCODE_SELF_LEARNING=1`을 설정합니다. 켜면 각 턴 종료 시 되돌아보고 재사용할 만한 경험을 축적합니다.
-   **먼저 관찰하고 학습 여부 결정**: 사용자 교정, 명시적 기억 요청, 같은 명령의 반복 실패, 실패 후 복구, 도구 호출이 많은 턴만 학습을 트리거합니다. 일반 턴은 학습 모델조차 호출하지 않아 비용이 통제됩니다.
-   **4가지 산출물**: 사용자 프로필(소통 스타일 / 엄격함 / 자율성 / 코딩 스타일 / 도구 체인 / 도메인), 트리거가 있는 프로젝트 경험, 재사용 가능한 `SKILL.md` 스킬, 기록만 하고 실행하지 않는 워크플로 제안.
-   **시험 기간**: 새 항목은 `tentative`로 표시되고, 불려와 3번 도움이 되고 해가 없으면 `active`로 승격됩니다. 2번 해가 되면 `retired`로 은퇴합니다(파일은 남고 더 이상 불려오지 않음). 15%의 턴은 대조군으로 사용해 노이즈를 경험으로 오인하지 않습니다.
-   **필요할 때 불러오기**: 사용자 프로필은 세션마다 system에 주입하고, 프로젝트 경험은 명령, 오류, 키워드, 파일 패턴이 일치할 때만 턴 끝에 추가합니다. 스킬 인덱스는 상주하며 모델이 필요하다고 판단할 때 전문을 읽습니다. 이렇게 해서 매 턴 프롬프트를 다시 쓰거나 프리픽스 캐시를 깨지 않습니다.
-   **안전 경계**: 학습 산출물은 Markdown과 자체 JSON만 허용하며 실행 가능한 도구, hook, 설정 파일은 절대 만들지 않습니다. 경로 이탈, 컨트롤 플레인 도구, 검증 우회, 설정 파일, 자격 증명 등은 가드가 거부하거나 마스킹합니다.
-   **감사와 롤백**: 모든 학습은 `helped/hurt` 원장과 `journal.jsonl`에 기록되고 덮어쓰기 전에 기록 스냅샷을 저장합니다. 설정 페이지에서 스킬 하나를 롤백하거나 시험 기간으로 되돌리거나 삭제할 수 있고, "지금 정리"로 유사 경험을 병합할 수 있습니다.
-   **비용과 회로 차단**: 학습 요청은 단일 실행, 하루 최대 40회 모델 호출, 학습 스킬 최대 20개. 어느 단계에서 실패해도 조용히 강등되며 현재 대화에 영향을 주지 않습니다.
-   **저장 위치**: 프로젝트 간 산출물은 `~/.meowcode/learning/`, 프로젝트 산출물은 `<workspace>/.meowcode/learning/`에 저장되며 프로젝트 수준이 우선합니다. `profile.json`, `guidelines.json`, `skills/`, `ledger.json` 등이 포함되어 직접 확인하고 백업할 수 있습니다.

## 아키텍처

### 오케스트레이션 시각화

![](./assets/agent-architecture.webp)

Agent 아키텍처 편집기

메인 Agent와 서브 에이전트의 관계, 계층(T0 / T1 / T2), 게이트 조건, 사용 가능한 도구, 시스템 프롬프트는 모두 편집 가능한 노드입니다. 저장하면 즉시 적용되며 코드 변경이나 재컴파일이 필요 없습니다.

### 런타임 프로세스

```
┌─────────────────────── Electron 데스크톱 (desktop/) ────────────────────┐
│  React 렌더러 (Vite)  ◀──── IPC ────▶  메인 프로세스 (main.cjs)         │
│  세션 · 승인 diff · 터미널 · 브라우저 · Git · 마켓 · 설정                 │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (메인 프로세스가 중계)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:임의 포트)             │
│  턴 루프 · 도구 · 승인 · 컨텍스트 압축 · 캐시 · 세션 · Git · LSP · 마켓  │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ 3가지 통신 프로토콜                        │ stdin peer + 루프백 HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     플러그인 rpc · 동적 도구 브리지 · 플러그인 메모리 상태
  OpenAI Responses                            (src/plugin-host, 메인 프로세스가 시작)
```

## 벤치마크

동일한 "프론트엔드 + 백엔드 종합 버그 수정" 작업을 6개 Agent가 같은 모델(DeepSeek-V4.1-Flash-1017, 사고 강도 Max, 1M 컨텍스트)로 수행한 비교입니다:

![차트](assets/benchmark-token-cache.webp)

-   **총 Token**: 5,123,379. DeepSeek Harness 대비 최대 61.36% 감소.
    
-   **캐시 히트율**: 98.67%. 적은 Token 사용량을 유지하면서 2위.
    
    \*비공식 벤치마크이며 참고용입니다.

## 빠른 시작

Windows 10/11 x64, Node.js 20+, pnpm, Rust 1.85+(edition 2024)가 필요합니다.

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop`은 Vite와 Electron만 시작하며 Rust 서버를 빌드하지 않습니다. Rust를 수정한 뒤에는 위의 `cargo` 명령을 다시 실행하고 데스크톱 앱을 완전히 재시작하세요.

처음 실행한 뒤 설정에서 공급자 API Key와 모델 목록을 입력합니다. 키는 로컬 설정에 암호화되어 저장되고, Agent 서버는 메모리에서만 사용합니다.

## 자주 쓰는 스크립트

| 명령 | 설명 |
| --- | --- |
| `pnpm dev:desktop` | 데스크톱 개발 환경 시작(Vite + Electron; 플러그인 호스트와 Rust 서버를 먼저 빌드해야 함) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Agent 서버 빌드 → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | 플러그인 호스트 컴파일(TSC) → `dist/plugin-host/` |
| `pnpm build` | 플러그인 호스트를 컴파일하고 데스크톱 렌더러 빌드(Rust 제외) |
| `pnpm test` | vitest 단위 테스트 실행(Node 측) |
| `cargo test -p meow-server -p meow-core` | Rust 서버와 턴 코어 테스트 실행(crate별 분할 가능) |
| `pnpm lint` | `src`와 `desktop/src`에 oxlint 실행 |
| `pnpm package` | 빌드(Rust 서버와 오디오 도우미 포함) 후 Windows x64 NSIS 설치 프로그램 패키징(예비용; 정식은 Inno Setup, "패키징" 참고) |
| `pnpm package:msix` | Microsoft Store용 MSIX 빌드 및 생성(미서명, 출력은 `desktop/release`) |
| `pnpm test:release` | 패키징 후 릴리스 스모크: Rust 서버 + 얇은 플러그인 호스트만 시작해 비즈니스 라우트 검증 |
| `pnpm test:msix` | 최신 MSIX에 로컬 서명 후 사이드로드(서명 + 인증서 신뢰 + 설치 + 실행) |
| `pnpm make:msix-assets` | `resources/icon.png`에서 스토어 타일 이미지 재생성 |

## 패키징

두 릴리스 경로 모두 release 빌드에서 시작하며, 명령은 저장소 루트에서 실행합니다:

```powershell
pnpm build
```

electron-builder의 `beforePack`이 먼저 `cargo build --release`를 실행해 Rust 서버(오디오 도우미 포함)를 설치 프로그램에 스테이징합니다. 빌드 머신에는 Rust 1.85+가 필요합니다.

### 일반 빌드(Inno Setup)

```powershell
# 1. 패키징되지 않은 디렉터리 생성(내부에서 플러그인 호스트 deploy, Rust 빌드, 패키징 스모크 실행)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Inno Setup으로 설치 프로그램 컴파일(ISCC 자동 탐색; PATH에 있으면 ISCC.exe installer.iss도 가능)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   입력: `desktop\release\win-unpacked\`
-   출력: `installer-output\MeowCode-<version>-setup.exe`
-   버전은 `win-unpacked\MeowCode.exe`에서 자동으로 읽으며 `desktop/package.json`의 `version`이 결정합니다
-   마법사 이미지: `resources\installer-wizard-<dpi>.png`(DPI 단계별 여러 장, 오른쪽 위용 `-small-` 포함). 아이콘 변경 후 `node scripts/make-installer-assets.mjs`로 재생성합니다.

### Microsoft Store 빌드(MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   출력: `desktop\release\MeowCode-<version>-x64.msix`. **미서명 상태로** Partner Center에 업로드하며 스토어 등록 시 재서명됩니다
-   스토어 ID는 `desktop/electron-builder.msix.config.cjs`에 있으며, 다른 제품은 `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER`, `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME`으로 덮어쓸 수 있습니다
-   로컬 사이드로드 테스트: `pnpm test:msix`; 로고 변경 후 먼저 `pnpm make:msix-assets` 실행
-   스토어는 리비전 0을 요구합니다(버전은 `x.y.z.0`으로 자동 보정). 새 버전은 `desktop/package.json`의 `version`을 변경합니다

## 디렉터리 구조

```
meowcode-rs     Agent 서버: 37개 Rust crate(턴, 도구, 저장소, provider, Git, LSP, 샌드박스, 마켓)
src/plugin-host 얇은 Node 플러그인 호스트: 플러그인 rpc, 동적 도구 브리지, 플러그인 메모리 상태
src/plugins     플러그인 로딩, MCP 클라이언트, 명령과 스킬, 내장 플러그인
src/server      플러그인 호스트가 공유하는 확장과 마켓 저장소 구현
desktop         Electron 데스크톱 앱: React 렌더러, 메인 프로세스, 터미널, 브라우저/컴퓨터 제어 호스트
resources/marketplace  내장 마켓 자산: 스킬, 플러그인, MCP 매니페스트, 아이콘
scripts         빌드, 아이콘 생성, 마켓 및 E2E 검사
docs            아키텍처, 마이그레이션 기록, 참고 문서
assets          README 스크린샷과 이미지
```

## Agent Server 환경 변수

| 변수 | 설명 |
| --- | --- |
| `MEOWCODE_PROVIDERS` | 공급자 설정 JSON(데스크톱이 주입; Rust는 프로세스 메모리에 보관하고 디스크에 쓰지 않음) |
| `MEOWCODE_SERVER_TOKEN` | 로컬 서버 인증 token(필수; 데스크톱이 시작마다 무작위 생성) |
| `MEOWCODE_SESSIONS_DIR` | 세션 저장 디렉터리(필수; 데스크톱 기본값 `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | 기본 워크스페이스 디렉터리 |
| `MEOWCODE_HOME_DIR` | 애플리케이션 데이터 루트(기본값 사용자 홈). 메모리 / 스킬 / 플러그인 저장 위치 |
| `MEOWCODE_SERVER_PORT` | 서버 수신 포트, 기본값 무작위 |
| `MEOWCODE_SELF_LEARNING` | 자기 학습 스위치. `1` / `true` / `on`으로 켜고 기본은 꺼짐 |
| `MEOWCODE_CC_HOOKS_SCOPE` | Claude Code hooks 범위: 기본은 user 수준만(`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | hooks 실행 모드: `auto` 직접 실행 / `ask` 매번 확인 |

## 보안

-   API Key는 데스크톱이 암호화해 저장(`safeStorage`)하고 환경 변수로만 agent server에 주입합니다. 서버는 메모리에 보관하며 디스크에 쓰지 않습니다. `run_command`는 기본적으로 민감한 환경 변수를 걸러 모델이 하위 프로세스로 키를 다시 읽지 못하게 합니다.
-   파일 쓰기와 명령 실행은 기본적으로 승인이 필요합니다. 워크스페이스 밖 읽기/쓰기는 `full` 모드에서만 허용됩니다.
-   브라우저 호스트, 컴퓨터 제어 호스트, 백그라운드 작업 호스트는 모두 `127.0.0.1`에서만 수신하고 무작위 token으로 요청을 검증합니다.
-   컴퓨터 제어는 플러그인을 켜는 순간 허용으로 간주되어 매번 승인하지 않습니다. 필요 없으면 플러그인 페이지에서 끄세요.
-   서드파티 마켓의 스킬과 플러그인은 임의 코드입니다. 설치 전에 출처를 직접 검토하세요.
-   세션과 자격 증명 데이터는 로컬에만 저장됩니다.

## 기여

Issue와 PR을 환영합니다. 전체 절차, 코드 맵, 커밋 규칙은 [CONTRIBUTING.md](./CONTRIBUTING.md)를 참고하세요. 질문과 지원은 [SUPPORT.md](./SUPPORT.md), 보안은 [SECURITY.md](./SECURITY.md), 커뮤니티 규범은 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)를 참고하세요.

제출 전에 다음 검사가 모두 통과하는지 확인하세요:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## 라이선스

이 프로젝트는 **GNU General Public License v3.0 or later**로 배포됩니다. 전문은 [LICENSE](./LICENSE)를 참고하세요.

자유롭게 사용, 수정, 배포(상업적 이용 포함)할 수 있지만, **수정한 버전을 배포할 때는 동일하게 GPL-3.0으로 오픈소스화**하고 저작권과 라이선스 고지를 유지해야 합니다. 소프트웨어는 "있는 그대로" 제공되며 어떠한 보증도 따르지 않습니다.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
