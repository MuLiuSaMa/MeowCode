<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — un agente de programación cuya arquitectura puedes cambiar</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <a href="./README.ja.md">日本語</a> ·
  <a href="./README.ko.md">한국어</a> ·
  <a href="./README.ru.md">Русский</a> ·
  <a href="./README.de.md">Deutsch</a> ·
  <a href="./README.fr.md">Français</a> ·
  <strong>Español</strong> ·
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

Una aplicación de escritorio local para un agente de programación **cuya arquitectura puedes cambiar**.

La interfaz usa Electron + React. El núcleo del agente es un servidor Rust independiente (`meow-agent-server` en `meowcode-rs/`), y la UI solo se comunica con él por HTTP/SSE. En Node solo queda un host de plugins ligero que ejecuta el JavaScript de los plugins. Por eso el núcleo se puede ejecutar, reemplazar o reescribir por separado sin tocar la interfaz.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="Interfaz de MeowCode" width="100%">
</p>

## Aspectos destacados

-   **UI y núcleo totalmente desacoplados**: `meow-agent-server` es un proceso independiente. Define `MEOWCODE_SERVER_TOKEN` y `MEOWCODE_SESSIONS_DIR` y ejecútalo directamente; cualquier cliente HTTP puede conectarse.
-   **No es una caja negra**: las llamadas a herramientas, las aprobaciones, la compresión y las políticas de caché están en crates Rust normales bajo `meowcode-rs/` (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache`, etc.). Basta con `cargo build --release`: sin magia de empaquetado.
-   **Los tokens se toman en serio**: compresión nativa en el servidor + resúmenes locales + gobernanza en tres capas de la salida de herramientas + verificación previa del presupuesto de salida por petición; las sesiones largas se mantienen estables.
-   **El escritorio no es una cáscara**: terminal, navegador, vista previa de archivos, Git y revisión de diffs en una sola ventana; sin saltar entre editor y terminal.
-   **Local primero**: sesiones, credenciales y logs se quedan en tu máquina. Las credenciales solo se usan en la memoria del proceso servidor y nunca se escriben en claro en disco.

## Funciones

**Acceso a modelos**

-   Compatible con Anthropic Messages, OpenAI Chat Completions y OpenAI Responses.
-   Catálogo de proveedores integrado (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter, etc.), totalmente personalizable.
-   Perfiles de capacidades del modelo: niveles de presupuesto de razonamiento, TTL / puntos de ruptura de caché de prompt, límites de entrada de PDF e imágenes.
-   Conmutación automática ante fallos del proveedor (timeout / límite de tasa / 5xx); una salida anómala no interrumpe el turno.

**Herramientas y aprobaciones**

-   Archivos y búsqueda: `list_dir` / `read_file` / `glob` / `grep` (ripgrep integrado) / `write_file` / `edit_file` / `multi_edit`.
-   Ejecución de comandos: `run_command` ejecuta PowerShell (comportamiento de 5.1 y 7 alineado). Los códigos de salida se informan con fidelidad, así que un fallo deja de tratarse como éxito. No hay canal stdin, por lo que los comandos interactivos fallan de inmediato en lugar de esperar al timeout. Los colores ANSI y el ruido de progreso se eliminan al capturar, las salidas largas conservan cabeza y cola, y el texto de error no se pierde con la cola. Los comandos peligrosos muestran una advertencia. `timeout_ms` es de 120 segundos por defecto y 10 minutos como máximo: un comando que sigue en ejecución al llegar el plazo **no se mata**, se convierte en tarea en segundo plano con un job id, y el modelo sigue esperando con `job wait`.
-   Tareas en segundo plano: `run_command background=true` inicia dev servers / watchers; la herramienta `job` ofrece `list` / `output` / `wait` / `input` / `kill`. `job wait` bloquea por defecto hasta la salida del proceso o el timeout (60 segundos por defecto, 5 minutos máximo) y devuelve toda la salida y el código de salida de ese periodo; `until:"output"` vuelve en cuanto hay salida nueva. El PTY del escritorio usa long polling `/job/wait` y vuelve al instante con datos o salida, sin que el agente sondee cada 500 ms. Si el modelo ya terminó, el resultado se añade como nota de contexto para el siguiente turno.
-   Navegador: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. El agente usa una ventana oculta creada de forma perezosa (viewport fijo 1280x900) como navegador; no ocupa el panel derecho ni depende de su tamaño, y el snapshot solo incluye elementos visibles e interactivos (máximo 200). `browser_preview` renderiza HTML fuente o una ruta HTML del espacio de trabajo: el HTML con estilos se escribe en el directorio temporal del sistema (se limpia al inicio / salida, nunca va al repositorio), y el modo ruta carga también CSS/JS/imágenes relativos cercanos. Las páginas solo se renderizan en la ventana oculta y no aparecen en la UI; para mostrarlas usa `browser_screenshot`, sin capturar la ventana del escritorio.
-   Web y documentos: `web_search` / `web_fetch`; los PDF se analizan directamente (pdfjs-dist); los vídeos pasan por ffprobe + storyboard de 9 fotogramas (unos 1.5k tokens) para no inundar el contexto.
-   Control del equipo (plugin integrado, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`; capturas con desktopCapturer, entrada con PowerShell SendInput.
-   Cuatro modos de aprobación: `read-only` / `ask` / `auto` / `full`. Las escrituras de archivos y los comandos muestran una aprobación de diff por defecto; si el archivo cambia externamente durante la aprobación, el diff se actualiza solo. Las acciones aprobadas pueden guardarse como reglas de proyecto (`.meowcode/approvals.json`), que se invalidan automáticamente al cambiar el archivo.
-   Verificación tras escribir: cuando una herramienta de escritura tiene éxito, se ejecutan automáticamente los typecheck / lint / test declarados en `.meowcode/verify.json`; los fallos se comprimen y se adjuntan al resultado de la herramienta para que el modelo los corrija en el mismo turno.
-   Subagentes (`task`): hasta 3 en paralelo por turno, ejecutables en segundo plano; sus aprobaciones de escritura se registran en la sesión padre.

**Orquestación multiagente**

-   13 roles integrados: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`; los roles de exploración, revisión y jurado son de solo lectura obligatoria.
-   Orquestación por capas: T0 / T1 / T2, los carriles avanzan en paralelo y declaran sus rutas y comandos de verificación; las puertas se cierran en orden, los roles de cierre nunca se reutilizan y los fallos vuelven a la puerta indicada mediante `onFail`.
-   Orquestación como configuración: roles, capas, puertas, listas blancas de herramientas y prompts del sistema son nodos editables del grafo de arquitectura (`.meowcode/harness.json`); guardar se aplica al instante, sin recompilar.

**Sesiones y espacio de trabajo**

-   Tres modos: `default` para chat normal; `plan` para investigación de solo lectura con un documento de plan, implementado tras confirmar; `goal` para avanzar de forma autónoma con `update_plan`.
-   Persistencia local, reanudación desde checkpoints, compresión de contexto, títulos automáticos de sesión, retroceso de ramas, checkpoints y deshacer un turno completo.
-   Búsqueda de texto completo en sesiones: índice sombra + incremento por size/mtime, cero llamadas al modelo, salto directo a coincidencias entre sesiones.
-   Espacio de trabajo Git: worktrees por sesión (checkout independiente + rama + ref de respaldo `refs/meowcode-backup/`, `node_modules` enlazado al directorio original); cambio de rama, commits, historial y diffs por archivo en la barra lateral.
-   Exportación: las sesiones se pueden exportar a HTML o Markdown.
-   Instrucciones de proyecto: se leen automáticamente la raíz del espacio de trabajo y `.meowcode/AGENTS.md` como guías de proyecto.

**Eficiencia de tokens**

-   Compresión nativa en el servidor (Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   Doble ruta de resumen local que reutiliza la caché de prefijo.
-   Gobernanza en tres capas de la salida de herramientas: expulsión / recorte de cabeza y cola / resumen por el modelo.
-   Verificación previa del presupuesto de salida por petición, ajustando `max_tokens` según anclas de uso reales.
-   PTC `run_code`: las escrituras y los comandos siguen pasando por la aprobación del host.
-   Adelgazamiento del esquema MCP con presupuesto de 8k (se conservan nombres, se recortan descripciones por nivel).
-   Unión de rangos de lectura y deduplicación de resultados entre turnos; los rangos leídos se guardan con el turno, así que las relecturas sin cambios se cortocircuitan incluso tras reiniciar.
-   Tras la compresión se rellenan los archivos modificados y el delta neto de líneas para reducir la reexploración.
-   Respaldo sin modelo si falla el resumen y cortacircuitos ante fallos repetidos.
-   Uso en vivo: entrada / salida / lectura de caché / escritura de caché / tasa de aciertos por separado; varios informes del mismo turno se reemplazan por `roundId` en vez de sumarse.

**Integración con el escritorio**

-   Terminal integrada (node-pty), panel de navegador, vista previa de archivos, panel de UI de plugins, panel de plan y panel de subagentes, conmutables en la barra lateral derecha.
-   Cambio entre proyectos; los ajustes cubren modelos y proveedores, aprobaciones, sandbox, hooks, reglas de proyecto, memoria, autoaprendizaje, worktrees, apariencia, atajos, ubicación de datos y archivos.
-   Anuncios en la barra de título: las novedades aparecen a la derecha del logo y se despliegan al hacer clic; el cierre se registra por id de anuncio y solo un anuncio nuevo vuelve a mostrarse.
-   Apariencia: 6 esquemas de color (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × claro / oscuro / sistema; 11 idiomas de interfaz.
-   Fondo personalizado: imagen o vídeo bajo los paneles, con opacidad / brillo / desenfoque y opacidad de panel ajustables; los vídeos se repiten en silencio y los medios usan el protocolo `meow-media://` con streaming Range.
-   Sesiones en la bandeja, notificaciones del sistema, comprobación y descarga automática de actualizaciones.
-   Chat lateral `Ctrl+Alt+S`, apertura rápida de archivos `Ctrl+P`, terminal `` Ctrl+` ``.
-   Entrada de imágenes: adjuntos y capturas del usuario, según las modalidades de entrada del modelo configurado.

**Plugins y habilidades**

-   Plugins TypeScript en proceso, cliente MCP, comandos Markdown y habilidades `SKILL.md`; directorios `<workspace>/.meowcode/` y global `~/.meowcode/`, con el nivel de proyecto por encima del de usuario.
-   Mercado integrado con 186 entradas (se actualiza con el mercado): 168 habilidades / 8 plugins / 10 MCP, agregando integraciones oficiales y fuentes como Trae, ZCode, Codex, DSH y Metis.
-   Fuentes de terceros ClawHub y SkillHub: paginación, iconos, descargas; una fuente caída solo se marca como no disponible y no rompe la lista; también hay envíos de la comunidad e importación manual local.
-   Conexiones en un clic: OAuth de GitHub / Gitee / GitCode para envíos comunitarios y credenciales de Git, sin app propia ni Client ID manual.
-   Tres plugins integrados: `computer-control` (control del equipo), `claude-code-hooks` (traduce la configuración de hooks de Claude Code a hooks de MeowCode para que los scripts del ecosistema CC funcionen con cambios mínimos) y `extension-authoring` (`create_skill` / `create_plugin`: el agente convierte nuevas capacidades en habilidades o plugins instalados, con aprobación antes de escribir un plugin).

**Importación de datos**

-   Importa conectores MCP, memoria, habilidades e historial de sesiones desde Qoder (China / internacional), WorkBuddy (China / internacional), ZCode, opencode, DSH y Codex.
-   Los datos de origen son de solo lectura; los nombres / IDs existentes se omiten; flujo en dos fases `plan → apply` con progreso por elemento en la UI.

**Autoaprendizaje (experimental)**

El autoaprendizaje no es un fine-tuning. Convierte las lecciones verificadas de cada turno en artefactos locales y auditables, y los recupera a demanda en sesiones posteriores. Todo es Markdown/JSON y se puede ver, editar o borrar en cualquier momento.

-   **Desactivado por defecto.** Actívalo en «Ajustes → Autoaprendizaje» o con `MEOWCODE_SELF_LEARNING=1` al iniciar. Cuando está activo, cada turno se revisa al final y se conservan las lecciones reutilizables.
-   **Observar antes de aprender**: solo los turnos con correcciones del usuario, peticiones explícitas de recordar, fallos repetidos del mismo comando, recuperación tras un fallo o uso intensivo de herramientas activan el aprendizaje; los turnos normales ni siquiera llaman al modelo de aprendizaje, lo que controla el coste.
-   **Cuatro tipos de artefactos**: perfil de usuario (estilo de comunicación / rigor / autonomía / estilo de código / cadena de herramientas / dominio), reglas de proyecto con disparadores, habilidades `SKILL.md` reutilizables y propuestas de flujo de trabajo que solo se registran y nunca se ejecutan.
-   **Periodo de prueba**: los elementos nuevos son `tentative`; pasan a `active` tras 3 recuperaciones útiles sin perjuicio y a `retired` tras 2 resultados negativos (el archivo se conserva pero ya no se recupera). El 15% de los turnos sirve de grupo de control para no confundir ruido con experiencia.
-   **Recuperación a demanda**: el perfil se inyecta en el system de cada sesión; las reglas de proyecto solo se añaden al final del turno cuando coinciden comando, error, palabra clave o patrón de archivo; el índice de habilidades permanece y el modelo lee el texto completo cuando lo necesita. Así no se reescribe el prompt cada turno ni se rompe la caché de prefijo.
-   **Límite de seguridad**: los artefactos solo pueden ser Markdown y JSON propio; nunca se generan herramientas ejecutables, hooks ni archivos de configuración. Las rutas fuera del espacio, herramientas de plano de control, evasión de verificación, configuración y secretos se rechazan o se enmascaran.
-   **Auditable y reversible**: cada aprendizaje se registra en el libro `helped/hurt` y `journal.jsonl`, con una instantánea del historial antes de sobrescribir; los ajustes permiten revertir una habilidad, devolverla a prueba, borrarla o consolidar duplicados con un clic.
-   **Coste y cortacircuitos**: las peticiones de aprendizaje son single-flight, con un máximo de 40 llamadas al modelo al día y 20 habilidades aprendidas; cualquier fallo degrada en silencio sin afectar a la conversación actual.
-   **Ubicación**: artefactos entre proyectos en `~/.meowcode/learning/`, de proyecto en `<workspace>/.meowcode/learning/`, con prioridad del proyecto; incluye `profile.json`, `guidelines.json`, `skills/`, `ledger.json`, etc., visibles y respaldables.

## Arquitectura

### Visualización de la orquestación

![](./assets/agent-architecture.webp)

Editor de arquitectura del agente

Las relaciones entre el agente principal y los subagentes, las capas (T0 / T1 / T2), las condiciones de puerta, las herramientas disponibles y los prompts del sistema son nodos editables. Guardar se aplica al instante, sin cambiar código ni recompilar.

### Procesos en ejecución

```
┌─────────────────────── Escritorio Electron (desktop/) ───────────────────┐
│  Renderer React (Vite)  ◀──── IPC ────▶  proceso principal (main.cjs)    │
│  sesiones · diff de aprobación · terminal · navegador · Git · mercado · ajustes │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (retransmitido por el proceso principal)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:puerto aleatorio)      │
│  bucle de turno · herramientas · aprobaciones · compresión de contexto · caché · sesiones · Git · LSP · mercado │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ tres protocolos de red                    │ stdin peer + HTTP loopback
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     plugin rpc · puente de herramientas dinámicas · estado en memoria de plugins
  OpenAI Responses                            (src/plugin-host, lo inicia el proceso principal)
```

## Benchmark

La misma tarea de «corrección de bug full-stack», seis agentes con el mismo modelo (DeepSeek-V4.1-Flash-1017, intensidad de razonamiento Max, contexto 1M):

![gráfico](assets/benchmark-token-cache.webp)

-   **Tokens totales**: 5.123.379 — hasta un 61,36% menos que DeepSeek Harness.
    
-   **Tasa de aciertos de caché**: 98,67% — segundo puesto usando menos tokens.
    
    \*Benchmark no oficial, solo orientativo.

## Inicio rápido

Requiere Windows 10/11 x64, Node.js 20+, pnpm y Rust 1.85+ (edition 2024).

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` solo inicia Vite y Electron y no compila el servidor Rust. Tras cambiar Rust, vuelve a ejecutar el comando `cargo` anterior y reinicia completamente la app.

En el primer inicio, introduce la API key del proveedor y la lista de modelos en los ajustes. Las claves se guardan cifradas en los ajustes locales; el servidor del agente solo las usa en memoria.

## Scripts habituales

| Comando | Descripción |
| --- | --- |
| `pnpm dev:desktop` | Iniciar el entorno de desarrollo de escritorio (Vite + Electron; compila antes el host de plugins y el servidor Rust) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Compilar el servidor del agente → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | Compilar el host de plugins (TSC) → `dist/plugin-host/` |
| `pnpm build` | Compilar el host de plugins y construir el renderer de escritorio (sin Rust) |
| `pnpm test` | Ejecutar tests unitarios de vitest (lado Node) |
| `cargo test -p meow-server -p meow-core` | Ejecutar tests del servidor Rust y del núcleo de turno (por crate) |
| `pnpm lint` | oxlint sobre `src` y `desktop/src` |
| `pnpm package` | Compilar (servidor Rust y asistente de audio incluidos) y empaquetar un instalador Windows x64 NSIS (reserva; la versión oficial usa Inno Setup, ver «Empaquetado») |
| `pnpm package:msix` | Compilar y producir un MSIX de Microsoft Store (sin firmar, salida en `desktop/release`) |
| `pnpm test:release` | Smoke de release tras empaquetar: solo servidor Rust + host de plugins ligero, verificando rutas de negocio |
| `pnpm test:msix` | Firmar y sideload local del último MSIX (firma + confianza de certificado + instalación + inicio) |
| `pnpm make:msix-assets` | Regenerar los mosaicos de Store desde `resources/icon.png` |

## Empaquetado

Ambas vías de release parten de una build release; los comandos se ejecutan en la raíz del repositorio:

```powershell
pnpm build
```

El hook `beforePack` de electron-builder ejecuta primero `cargo build --release` y coloca el servidor Rust (incluido el asistente de audio) en el instalador; la máquina de compilación necesita Rust 1.85+.

### Build estándar (Inno Setup)

```powershell
# 1. Generar el directorio sin empaquetar (despliega el host de plugins, compila Rust y ejecuta el smoke de empaquetado)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Compilar el instalador con Inno Setup (ISCC se detecta automáticamente; ISCC.exe installer.iss si está en PATH)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   Entrada: `desktop\release\win-unpacked\`
-   Salida: `installer-output\MeowCode-<version>-setup.exe`
-   La versión se lee de `win-unpacked\MeowCode.exe` y la define `version` en `desktop/package.json`
-   Imágenes del asistente: `resources\installer-wizard-<dpi>.png` (varios niveles de DPI, más una imagen pequeña `-small-` arriba a la derecha); tras cambiar el icono, ejecuta `node scripts/make-installer-assets.mjs`.

### Build para Microsoft Store (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   Salida: `desktop\release\MeowCode-<version>-x64.msix`, se sube **sin firmar** a Partner Center; la Store lo vuelve a firmar al ingresarlo
-   La identidad de Store está en `desktop/electron-builder.msix.config.cjs`; para otro producto, sobrescribe con `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER` y `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME`
-   Prueba local de sideload: `pnpm test:msix`; tras cambiar el logo, ejecuta antes `pnpm make:msix-assets`
-   La Store exige revisión 0 (la versión se rellena a `x.y.z.0`); para una nueva versión cambia `version` en `desktop/package.json`

## Estructura de directorios

```
meowcode-rs     Servidor del agente: 37 crates Rust (turnos, herramientas, almacenamiento, proveedores, Git, LSP, sandbox, mercado)
src/plugin-host Host de plugins Node ligero: plugin rpc, puente de herramientas dinámicas, estado en memoria de plugins
src/plugins     Carga de plugins, cliente MCP, comandos y habilidades, plugins integrados
src/server      Implementación de extensiones y almacenamiento del mercado compartida por el host de plugins
desktop         App Electron: renderer React, proceso principal, terminal, hosts de navegador/control del equipo
resources/marketplace  Recursos integrados del mercado: habilidades, plugins, manifiestos MCP, iconos
scripts         Build, generación de iconos, comprobaciones de mercado y E2E
docs            Arquitectura, notas de migración y documentos de referencia
assets          Capturas e imágenes del README
```

## Variables de entorno del servidor del agente

| Variable | Descripción |
| --- | --- |
| `MEOWCODE_PROVIDERS` | JSON de configuración de proveedores (lo inyecta el escritorio; Rust lo mantiene en memoria, nunca en disco) |
| `MEOWCODE_SERVER_TOKEN` | Token de autenticación del servidor local (obligatorio; el escritorio genera uno aleatorio en cada inicio) |
| `MEOWCODE_SESSIONS_DIR` | Directorio de almacenamiento de sesiones (obligatorio; por defecto en el escritorio `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | Directorio de espacio de trabajo por defecto |
| `MEOWCODE_HOME_DIR` | Raíz de datos de la aplicación (por defecto el home del usuario); memoria / habilidades / plugins se guardan aquí |
| `MEOWCODE_SERVER_PORT` | Puerto de escucha del servidor; aleatorio por defecto |
| `MEOWCODE_SELF_LEARNING` | Interruptor de autoaprendizaje; `1` / `true` / `on` lo activa, desactivado por defecto |
| `MEOWCODE_CC_HOOKS_SCOPE` | Ámbito de los hooks de Claude Code: solo nivel user por defecto (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | Modo de ejecución de hooks: `auto` directo / `ask` preguntar cada vez |

## Seguridad

-   Las API keys se guardan cifradas en el escritorio (`safeStorage`) y se inyectan en el servidor del agente solo mediante variables de entorno; el servidor las mantiene en memoria y no las escribe en disco. `run_command` filtra por defecto las variables sensibles para que el modelo no pueda releer las claves mediante un subproceso.
-   La escritura de archivos y la ejecución de comandos requieren aprobación por defecto; solo el modo `full` permite leer y escribir fuera del espacio de trabajo.
-   El host del navegador, el de control del equipo y el de tareas en segundo plano solo escuchan en `127.0.0.1` y validan las peticiones con un token aleatorio.
-   Activar el control del equipo equivale a autorizar; las acciones no se aprueban una a una. Desactiva el plugin cuando no lo necesites.
-   Las habilidades y plugins de mercados de terceros son código arbitrario; revisa la fuente antes de instalar.
-   Los datos de sesión y credenciales se guardan solo en local.

## Contribuir

Issues y PR son bienvenidos. El flujo completo, el mapa del código y las convenciones de commit están en [CONTRIBUTING.md](./CONTRIBUTING.md). Preguntas y soporte: [SUPPORT.md](./SUPPORT.md); seguridad: [SECURITY.md](./SECURITY.md); normas de la comunidad: [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Antes de enviar, asegúrate de que pasan estas comprobaciones:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## Licencia

Publicado bajo **GNU General Public License v3.0 or later**; el texto completo está en [LICENSE](./LICENSE).

Puedes usar, modificar y distribuir el software libremente (incluido uso comercial), pero **las versiones modificadas deben ser también de código abierto bajo GPL-3.0**, conservando los avisos de copyright y licencia. El software se ofrece «tal cual», sin garantía de ningún tipo.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
