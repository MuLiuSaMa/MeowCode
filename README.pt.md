<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — um agente de programação cuja arquitetura você pode mudar</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <a href="./README.ja.md">日本語</a> ·
  <a href="./README.ko.md">한국어</a> ·
  <a href="./README.ru.md">Русский</a> ·
  <a href="./README.de.md">Deutsch</a> ·
  <a href="./README.fr.md">Français</a> ·
  <a href="./README.es.md">Español</a> ·
  <strong>Português</strong> ·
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

Um aplicativo de desktop local para um agente de programação **cuja arquitetura você pode mudar**.

A interface usa Electron + React. O núcleo do agente é um servidor Rust independente (`meow-agent-server` em `meowcode-rs/`), e a UI se comunica com ele apenas por HTTP/SSE. No Node resta apenas um host de plugins leve que executa o JavaScript dos plugins. Por isso o núcleo pode ser executado, substituído ou reescrito separadamente, sem tocar na interface.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="Interface do MeowCode" width="100%">
</p>

## Destaques

-   **UI e núcleo totalmente desacoplados**: `meow-agent-server` é um processo independente. Defina `MEOWCODE_SERVER_TOKEN` e `MEOWCODE_SESSIONS_DIR` e execute-o diretamente; qualquer cliente HTTP pode se conectar.
-   **Não é uma caixa-preta**: chamadas de ferramentas, aprovações, compactação e políticas de cache ficam em crates Rust comuns em `meowcode-rs/` (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` etc.). Basta `cargo build --release` — sem mágica de empacotamento.
-   **Tokens são levados a sério**: compactação nativa no servidor + resumos locais + governança em três camadas da saída de ferramentas + verificação prévia do orçamento de saída por requisição; sessões longas se mantêm estáveis.
-   **O desktop não é uma casca**: terminal, navegador, visualização de arquivos, Git e revisão de diffs em uma única janela — sem alternar entre editor e terminal.
-   **Local primeiro**: sessões, credenciais e logs ficam na sua máquina. As credenciais são usadas apenas na memória do processo servidor e nunca gravadas em texto puro no disco.

## Recursos

**Acesso a modelos**

-   Suporta Anthropic Messages, OpenAI Chat Completions e OpenAI Responses.
-   Catálogo de provedores embutido (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter etc.), totalmente personalizável.
-   Perfis de capacidade do modelo: níveis de orçamento de raciocínio, TTL / pontos de quebra do cache de prompt, limites de entrada de PDF e imagens.
-   Troca automática em falhas do provedor (timeout / rate limit / 5xx); uma saída anormal não interrompe o turno.

**Ferramentas e aprovações**

-   Arquivos e busca: `list_dir` / `read_file` / `glob` / `grep` (ripgrep embutido) / `write_file` / `edit_file` / `multi_edit`.
-   Execução de comandos: `run_command` executa PowerShell (comportamento de 5.1 e 7 alinhado). Códigos de saída são reportados fielmente, então falhas não são mais tratadas como sucesso. Não há canal stdin, então comandos interativos falham imediatamente em vez de esperar o timeout. Cores ANSI e ruído de progresso são removidos na captura, saídas longas mantêm início e fim, e o texto de erro não se perde com o final. Comandos de risco exibem um aviso. `timeout_ms` é 120 segundos por padrão e no máximo 10 minutos: um comando ainda em execução no prazo **não é morto**, vira uma tarefa em segundo plano com job id, e o modelo continua esperando com `job wait`.
-   Tarefas em segundo plano: `run_command background=true` inicia dev servers / watchers; a ferramenta `job` oferece `list` / `output` / `wait` / `input` / `kill`. `job wait` bloqueia por padrão até a saída do processo ou timeout (60 segundos padrão, 5 minutos máximo) e devolve toda a saída e o código de saída desse período; `until:"output"` retorna assim que há saída nova. O PTY do desktop usa long polling `/job/wait` e retorna imediatamente com dados ou saída, sem o agente consultar a cada 500 ms. Se o modelo já terminou, o resultado é anexado como nota de contexto no próximo turno.
-   Navegador: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. O agente usa uma janela oculta criada sob demanda (viewport fixo 1280x900) como navegador; ela não ocupa o painel direito nem depende do tamanho do painel, e o snapshot inclui apenas elementos visíveis e interativos (até 200). `browser_preview` renderiza HTML de origem ou um caminho HTML do espaço de trabalho: HTML com estilo é gravado no diretório temporário do sistema (limpo na inicialização / saída, nunca no repositório), e o modo caminho também carrega CSS/JS/imagens relativos próximos. As páginas são renderizadas apenas na janela oculta e não aparecem na UI; para mostrar, use `browser_screenshot`, sem capturar a janela do desktop.
-   Web e documentos: `web_search` / `web_fetch`; PDFs são analisados diretamente (pdfjs-dist); vídeos passam por ffprobe + storyboard de 9 quadros (cerca de 1.5k tokens) para não inundar o contexto.
-   Controle do computador (plugin embutido, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`; capturas via desktopCapturer, entrada via PowerShell SendInput.
-   Quatro modos de aprovação: `read-only` / `ask` / `auto` / `full`. Escritas de arquivos e comandos mostram aprovação de diff por padrão; se o arquivo mudar externamente durante a aprovação, o diff é atualizado automaticamente. Ações aprovadas podem virar regras de projeto (`.meowcode/approvals.json`), invalidadas automaticamente quando o arquivo muda.
-   Verificação pós-escrita: após uma ferramenta de escrita ter sucesso, typecheck / lint / test declarados em `.meowcode/verify.json` rodam automaticamente; falhas são compactadas e anexadas ao resultado da ferramenta para o modelo corrigir no mesmo turno.
-   Subagentes (`task`): até 3 em paralelo por turno, executáveis em segundo plano; suas aprovações de escrita são registradas na sessão pai.

**Orquestração multiagente**

-   13 papéis embutidos: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`; papéis de exploração, revisão e julgamento são forçados a somente leitura.
-   Orquestração em camadas: T0 / T1 / T2, lanes avançam em paralelo e declaram seus caminhos e comandos de verificação; gates fecham em ordem, papéis de fechamento nunca são reutilizados, e falhas voltam ao gate indicado via `onFail`.
-   Orquestração como configuração: papéis, camadas, gates, listas de ferramentas permitidas e prompts de sistema são nós editáveis no grafo de arquitetura (`.meowcode/harness.json`); salvar aplica na hora, sem recompilar.

**Sessões e espaço de trabalho**

-   Três modos: `default` para chat normal; `plan` para pesquisa somente leitura com documento de plano, implementado após confirmação; `goal` para avanço autônomo com `update_plan`.
-   Persistência local, retomada de checkpoint, compactação de contexto, títulos automáticos de sessão, retrocesso de branch, checkpoints e desfazer um turno inteiro.
-   Busca de texto completo nas sessões: índice sombra + incremento por size/mtime, zero chamadas ao modelo, salto direto para correspondências entre sessões.
-   Espaço de trabalho Git: worktrees por sessão (checkout independente + branch + ref de backup `refs/meowcode-backup/`, `node_modules` vinculado ao diretório original); troca de branch, commits, histórico e diffs por arquivo na barra lateral.
-   Exportação: sessões podem ser exportadas para HTML ou Markdown.
-   Instruções de projeto: lê automaticamente a raiz do espaço de trabalho e `.meowcode/AGENTS.md` como diretrizes de projeto.

**Eficiência de tokens**

-   Compactação nativa no servidor (Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   Dupla rota de resumo local reutilizando o cache de prefixo.
-   Governança em três camadas da saída de ferramentas: remoção / corte de início e fim / resumo pelo modelo.
-   Verificação prévia do orçamento de saída por requisição, ajustando `max_tokens` conforme âncoras de uso reais.
-   PTC `run_code`: escritas e comandos continuam passando pela aprovação do host.
-   Enxugamento do schema MCP com orçamento de 8k (nomes mantidos, descrições cortadas por nível).
-   União de intervalos de leitura e deduplicação de resultados entre turnos; os intervalos lidos são persistidos com o turno, então releituras inalteradas são curto-circuitadas mesmo após reiniciar.
-   Após a compactação, preenche arquivos alterados e o delta líquido de linhas para reduzir a reexploração.
-   Fallback sem modelo em falha de resumo e disjuntor em falhas repetidas.
-   Uso em tempo real: entrada / saída / leitura de cache / escrita de cache / taxa de acerto separados; vários relatórios no mesmo turno são substituídos por `roundId` em vez de somados.

**Integração com o desktop**

-   Terminal embutido (node-pty), painel de navegador, visualização de arquivos, painel de UI de plugins, painel de plano e painel de subagentes, alternáveis na barra lateral direita.
-   Troca entre projetos; as configurações cobrem modelos e provedores, aprovações, sandbox, hooks, regras de projeto, memória, autoaprendizado, worktrees, aparência, atalhos, local dos dados e arquivos.
-   Anúncios na barra de título: novidades aparecem à direita do logo e expandem ao clicar; o fechamento é registrado por id de anúncio, e só um novo anúncio volta a aparecer.
-   Aparência: 6 esquemas de cores (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × claro / escuro / sistema; 11 idiomas de interface.
-   Fundo personalizado: imagem ou vídeo atrás dos painéis, com opacidade / brilho / desfoque e opacidade dos painéis ajustáveis; vídeos repetem em silêncio e a mídia usa o protocolo `meow-media://` com streaming Range.
-   Sessões na bandeja, notificações do sistema, verificação e download automáticos de atualizações.
-   Chat lateral `Ctrl+Alt+S`, abertura rápida de arquivos `Ctrl+P`, terminal `` Ctrl+` ``.
-   Entrada de imagens: anexos e capturas do usuário, conforme as modalidades de entrada do modelo configurado.

**Plugins e habilidades**

-   Plugins TypeScript no processo, cliente MCP, comandos Markdown e habilidades `SKILL.md`; diretórios `<workspace>/.meowcode/` e global `~/.meowcode/`, com o nível de projeto sobrepondo o de usuário.
-   Mercado embutido com 186 entradas (atualizado junto com o mercado): 168 habilidades / 8 plugins / 10 MCP, agregando integrações oficiais e fontes como Trae, ZCode, Codex, DSH e Metis.
-   Fontes de terceiros ClawHub e SkillHub: paginação, ícones, downloads; uma fonte com falha é apenas marcada como indisponível e não quebra a lista; também há envios da comunidade e importação manual local.
-   Conexões em um clique: OAuth GitHub / Gitee / GitCode para envios comunitários e credenciais de Git, sem app próprio nem Client ID manual.
-   Três plugins embutidos: `computer-control` (controle do computador), `claude-code-hooks` (traduz a configuração de hooks do Claude Code para hooks do MeowCode, para scripts do ecossistema CC funcionarem com mudanças mínimas) e `extension-authoring` (`create_skill` / `create_plugin`: o agente transforma novas capacidades em habilidades ou plugins instalados, com aprovação antes de escrever um plugin).

**Importação de dados**

-   Importa conectores MCP, memória, habilidades e histórico de sessões do Qoder (China / global), WorkBuddy (China / global), ZCode, opencode, DSH e Codex.
-   Os dados de origem são somente leitura; nomes / IDs existentes são ignorados; fluxo em duas fases `plan → apply` com progresso por item na UI.

**Autoaprendizado (experimental)**

O autoaprendizado não é fine-tuning. Ele transforma lições verificadas de cada turno em artefatos locais e auditáveis, recuperados sob demanda em sessões posteriores. Tudo é Markdown/JSON e pode ser visto, editado ou apagado a qualquer momento.

-   **Desligado por padrão.** Ative em «Configurações → Autoaprendizado» ou com `MEOWCODE_SELF_LEARNING=1` na inicialização. Quando ativo, cada turno é revisado no final e lições reutilizáveis são guardadas.
-   **Observar antes de aprender**: só turnos com correções do usuário, pedidos explícitos de memorizar, falhas repetidas do mesmo comando, recuperação após falha ou uso intenso de ferramentas disparam o aprendizado; turnos normais nem chamam o modelo de aprendizado, controlando o custo.
-   **Quatro tipos de artefatos**: perfil do usuário (estilo de comunicação / rigor / autonomia / estilo de código / cadeia de ferramentas / domínio), regras de projeto com gatilhos, habilidades `SKILL.md` reutilizáveis e propostas de fluxo de trabalho apenas registradas, nunca executadas.
-   **Período de teste**: itens novos são `tentative`; viram `active` após 3 recuperações úteis sem prejuízo e passam a `retired` após 2 resultados negativos (arquivo mantido, não recuperado). 15% dos turnos servem de grupo de controle para não confundir ruído com experiência.
-   **Recuperação sob demanda**: o perfil é injetado no system a cada sessão; regras de projeto são anexadas ao fim do turno só quando comando, erro, palavra-chave ou padrão de arquivo corresponde; o índice de habilidades fica residente e o modelo lê o texto completo quando precisa. Assim o prompt não é reescrito a cada turno nem quebra o cache de prefixo.
-   **Limite de segurança**: artefatos de aprendizado só podem ser Markdown e JSON próprio; nunca gera ferramentas executáveis, hooks ou arquivos de configuração. Saídas de caminho, ferramentas de plano de controle, burlas de verificação, configurações e segredos são rejeitados ou mascarados.
-   **Auditável e reversível**: cada aprendizado entra no livro `helped/hurt` e `journal.jsonl`, com snapshot do histórico antes de sobrescrever; as configurações permitem reverter uma habilidade, voltar ao teste, apagar ou consolidar duplicatas com um clique.
-   **Custo e disjuntor**: pedidos de aprendizado são single-flight, no máximo 40 chamadas ao modelo por dia e 20 habilidades aprendidas; qualquer falha degrada silenciosamente sem afetar a conversa atual.
-   **Localização**: artefatos entre projetos em `~/.meowcode/learning/`, de projeto em `<workspace>/.meowcode/learning/`, com prioridade do projeto; inclui `profile.json`, `guidelines.json`, `skills/`, `ledger.json` etc., visíveis e copiáveis.

## Arquitetura

### Visualização da orquestração

![](./assets/agent-architecture.webp)

Editor de arquitetura do agente

Relações entre o agente principal e os subagentes, camadas (T0 / T1 / T2), condições de gate, ferramentas disponíveis e prompts de sistema são nós editáveis. Salvar aplica na hora, sem mudar código nem recompilar.

### Processos em execução

```
┌─────────────────────── Desktop Electron (desktop/) ──────────────────────┐
│  Renderer React (Vite)  ◀──── IPC ────▶  processo principal (main.cjs)   │
│  sessões · diff de aprovação · terminal · navegador · Git · mercado · configurações │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (retransmitido pelo processo principal)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:porta aleatória)       │
│  loop de turno · ferramentas · aprovações · compactação de contexto · cache · sessões · Git · LSP · mercado │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ três protocolos de rede                   │ stdin peer + HTTP loopback
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     plugin rpc · ponte de ferramentas dinâmicas · estado em memória dos plugins
  OpenAI Responses                            (src/plugin-host, iniciado pelo processo principal)
```

## Benchmark

A mesma tarefa de «correção de bug full-stack», seis agentes no mesmo modelo (DeepSeek-V4.1-Flash-1017, intensidade de raciocínio Max, contexto 1M):

![gráfico](assets/benchmark-token-cache.webp)

-   **Tokens totais**: 5.123.379 — até 61,36% menos que o DeepSeek Harness.
    
-   **Taxa de acerto de cache**: 98,67% — segundo lugar usando menos tokens.
    
    \*Benchmark não oficial, apenas referência.

## Início rápido

Requer Windows 10/11 x64, Node.js 20+, pnpm e Rust 1.85+ (edition 2024).

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` inicia apenas Vite e Electron e não compila o servidor Rust. Depois de mudar Rust, execute novamente o comando `cargo` acima e reinicie completamente o app.

Na primeira execução, informe a API key do provedor e a lista de modelos nas configurações. As chaves ficam criptografadas nas configurações locais; o servidor do agente as usa apenas em memória.

## Scripts comuns

| Comando | Descrição |
| --- | --- |
| `pnpm dev:desktop` | Iniciar o ambiente de desenvolvimento desktop (Vite + Electron; compile antes o host de plugins e o servidor Rust) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Compilar o servidor do agente → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | Compilar o host de plugins (TSC) → `dist/plugin-host/` |
| `pnpm build` | Compilar o host de plugins e construir o renderer desktop (sem Rust) |
| `pnpm test` | Rodar testes unitários do vitest (lado Node) |
| `cargo test -p meow-server -p meow-core` | Rodar testes do servidor Rust e do núcleo de turno (por crate) |
| `pnpm lint` | oxlint em `src` e `desktop/src` |
| `pnpm package` | Compilar (servidor Rust e assistente de áudio incluídos) e empacotar instalador Windows x64 NSIS (reserva; a versão oficial usa Inno Setup, ver «Empacotamento») |
| `pnpm package:msix` | Compilar e produzir MSIX da Microsoft Store (não assinado, saída em `desktop/release`) |
| `pnpm test:release` | Smoke de release após empacotar: apenas servidor Rust + host de plugins leve, verificando rotas de negócio |
| `pnpm test:msix` | Assinar e fazer sideload local do MSIX mais recente (assinatura + confiança do certificado + instalação + inicialização) |
| `pnpm make:msix-assets` | Regerar os blocos da Store a partir de `resources/icon.png` |

## Empacotamento

As duas rotas de release começam com uma build release; os comandos rodam na raiz do repositório:

```powershell
pnpm build
```

O hook `beforePack` do electron-builder executa primeiro `cargo build --release` e coloca o servidor Rust (incluindo o assistente de áudio) no instalador; a máquina de build precisa de Rust 1.85+.

### Build padrão (Inno Setup)

```powershell
# 1. Gerar o diretório não empacotado (faz deploy do host de plugins, compila Rust e roda o smoke de empacotamento)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Compilar o instalador com Inno Setup (ISCC é encontrado automaticamente; ISCC.exe installer.iss se estiver no PATH)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   Entrada: `desktop\release\win-unpacked\`
-   Saída: `installer-output\MeowCode-<version>-setup.exe`
-   A versão é lida de `win-unpacked\MeowCode.exe` e definida por `version` em `desktop/package.json`
-   Imagens do assistente: `resources\installer-wizard-<dpi>.png` (vários níveis de DPI, mais uma imagem pequena `-small-` no canto superior direito); após mudar o ícone, execute `node scripts/make-installer-assets.mjs`.

### Build para Microsoft Store (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   Saída: `desktop\release\MeowCode-<version>-x64.msix`, enviado **sem assinatura** ao Partner Center; a Store assina novamente na ingestão
-   A identidade da Store fica em `desktop/electron-builder.msix.config.cjs`; para outro produto, sobrescreva com `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER` e `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME`
-   Teste local de sideload: `pnpm test:msix`; após mudar o logo, rode primeiro `pnpm make:msix-assets`
-   A Store exige revisão 0 (a versão é completada para `x.y.z.0`); para uma nova versão, altere `version` em `desktop/package.json`

## Estrutura de diretórios

```
meowcode-rs     Servidor do agente: 37 crates Rust (turnos, ferramentas, armazenamento, provedores, Git, LSP, sandbox, mercado)
src/plugin-host Host de plugins Node leve: plugin rpc, ponte de ferramentas dinâmicas, estado em memória dos plugins
src/plugins     Carregamento de plugins, cliente MCP, comandos e habilidades, plugins embutidos
src/server      Implementação de extensões e armazenamento do mercado compartilhada pelo host de plugins
desktop         App Electron: renderer React, processo principal, terminal, hosts de navegador/controle do computador
resources/marketplace  Recursos embutidos do mercado: habilidades, plugins, manifestos MCP, ícones
scripts         Build, geração de ícones, verificações de mercado e E2E
docs            Arquitetura, notas de migração e documentos de referência
assets          Capturas e imagens do README
```

## Variáveis de ambiente do servidor do agente

| Variável | Descrição |
| --- | --- |
| `MEOWCODE_PROVIDERS` | JSON de configuração de provedores (injetado pelo desktop; o Rust mantém em memória, nunca em disco) |
| `MEOWCODE_SERVER_TOKEN` | Token de autenticação do servidor local (obrigatório; o desktop gera um aleatório a cada início) |
| `MEOWCODE_SESSIONS_DIR` | Diretório de armazenamento de sessões (obrigatório; padrão no desktop `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | Diretório de espaço de trabalho padrão |
| `MEOWCODE_HOME_DIR` | Raiz de dados do aplicativo (padrão: home do usuário); memória / habilidades / plugins ficam aqui |
| `MEOWCODE_SERVER_PORT` | Porta de escuta do servidor; aleatória por padrão |
| `MEOWCODE_SELF_LEARNING` | Chave de autoaprendizado; `1` / `true` / `on` ativa, desligado por padrão |
| `MEOWCODE_CC_HOOKS_SCOPE` | Escopo dos hooks do Claude Code: somente nível user por padrão (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | Modo de execução dos hooks: `auto` direto / `ask` perguntar sempre |

## Segurança

-   API keys são armazenadas criptografadas pelo desktop (`safeStorage`) e injetadas no servidor do agente apenas via variáveis de ambiente; o servidor as mantém em memória e não grava em disco. `run_command` filtra variáveis sensíveis por padrão para o modelo não reler chaves por um subprocesso.
-   Escrita de arquivos e execução de comandos exigem aprovação por padrão; só o modo `full` permite ler e escrever fora do espaço de trabalho.
-   O host do navegador, o de controle do computador e o de tarefas em segundo plano escutam apenas em `127.0.0.1` e validam requisições com um token aleatório.
-   Ativar o controle do computador equivale a autorizar; as ações não são aprovadas uma a uma. Desative o plugin quando não precisar.
-   Habilidades e plugins de mercados de terceiros são código arbitrário; revise a origem antes de instalar.
-   Dados de sessão e credenciais ficam apenas no local.

## Contribuindo

Issues e PRs são bem-vindos. O fluxo completo, o mapa do código e as convenções de commit estão em [CONTRIBUTING.md](./CONTRIBUTING.md). Perguntas e suporte: [SUPPORT.md](./SUPPORT.md); segurança: [SECURITY.md](./SECURITY.md); regras da comunidade: [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Antes de enviar, garanta que estas verificações passam:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## Licença

Publicado sob **GNU General Public License v3.0 or later**; o texto completo está em [LICENSE](./LICENSE).

Você pode usar, modificar e distribuir o software livremente (incluindo uso comercial), mas **versões modificadas também devem ser open source sob GPL-3.0**, mantendo avisos de copyright e licença. O software é fornecido «como está», sem garantia de qualquer tipo.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
