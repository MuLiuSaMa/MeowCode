<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — ein Coding-Agent, dessen Architektur Sie frei ändern können</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <a href="./README.ja.md">日本語</a> ·
  <a href="./README.ko.md">한국어</a> ·
  <a href="./README.ru.md">Русский</a> ·
  <strong>Deutsch</strong> ·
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

Eine lokale Desktop-App für einen Coding-Agent, **deren Architektur Sie frei ändern können**.

Die Oberfläche basiert auf Electron + React. Der Agent-Kern ist ein eigenständiger Rust-Server (`meow-agent-server` in `meowcode-rs/`), mit dem die UI ausschließlich über HTTP/SSE kommuniziert. Auf Node-Seite bleibt nur ein schlanker Plugin-Host, der Plugin-JavaScript ausführt. Der Kern lässt sich daher unabhängig betreiben, austauschen oder neu schreiben, ohne die Oberfläche zu berühren.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode-Oberfläche" width="100%">
</p>

## Highlights

-   **UI und Kern vollständig entkoppelt**: `meow-agent-server` ist ein eigener Prozess. Mit `MEOWCODE_SERVER_TOKEN` und `MEOWCODE_SESSIONS_DIR` lässt er sich direkt starten; jeder HTTP-Client kann sich verbinden.
-   **Keine Blackbox**: Tool-Aufrufe, Genehmigungen, Komprimierung und Cache-Richtlinien liegen in gewöhnlichen Rust-Crates unter `meowcode-rs/` (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` usw.). Ein `cargo build --release` genügt — keine Packaging-Magie.
-   **Token werden ernst genommen**: native Komprimierung auf dem Server + lokale Zusammenfassungen + dreistufige Tool-Ausgabeverwaltung + Ausgabebudget-Prüfung vor jeder Anfrage halten lange Sitzungen stabil.
-   **Der Desktop ist mehr als eine Hülle**: Terminal, Browser, Dateivorschau, Git und Diff-Review liegen in einem Fenster — kein Wechseln zwischen Editor und Terminal.
-   **Lokal zuerst**: Sitzungen, Zugangsdaten und Logs bleiben auf Ihrem Rechner. Zugangsdaten werden nur im Speicher des Serverprozesses verwendet und nicht im Klartext auf die Festplatte geschrieben.

## Funktionen

**Modellzugriff**

-   Unterstützt Anthropic Messages, OpenAI Chat Completions und OpenAI Responses.
-   Eingebauter Anbieterkatalog (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter usw.), vollständig anpassbar.
-   Modellfähigkeitsprofile: Denkbudget-Stufen, Prompt-Cache-TTL / Breakpoints, Eingabegrenzen für PDF und Bilder.
-   Automatischer Anbieter-Failover bei Timeout / Rate Limit / 5xx; Abstürze unterbrechen den Turn nicht.

**Tools und Genehmigungen**

-   Dateien und Suche: `list_dir` / `read_file` / `glob` / `grep` (mitgeliefertes ripgrep) / `write_file` / `edit_file` / `multi_edit`.
-   Befehlsausführung: `run_command` startet PowerShell (Verhalten von 5.1 und 7 angeglichen). Exit-Codes werden korrekt gemeldet, Fehler gelten nicht mehr als Erfolg. Es gibt keinen stdin-Kanal, daher scheitern interaktive Befehle sofort statt bis zum Timeout zu warten. ANSI-Farben und Fortschrittsrauschen werden bei der Erfassung entfernt, lange Ausgaben behalten Anfang und Ende, und Fehlertext geht nicht mit dem Ende verloren. Riskante Befehle erhalten eine Warnung. `timeout_ms` beträgt standardmäßig 120 Sekunden und maximal 10 Minuten: Ein bei Ablauf noch laufender Befehl wird **nicht beendet**, sondern in einen Hintergrundjob mit job id umgewandelt; das Modell wartet mit `job wait` weiter.
-   Hintergrundjobs: `run_command background=true` startet Dev-Server / Watcher; das `job`-Tool bietet `list` / `output` / `wait` / `input` / `kill`. `job wait` blockiert standardmäßig bis zum Prozessende oder Timeout (60 Sekunden Standard, maximal 5 Minuten) und liefert die gesamte Ausgabe plus Exit-Code dieses Zeitraums; `until:"output"` kehrt beim ersten neuen Output zurück. Das Desktop-PTY nutzt Long-Polling über `/job/wait` und kehrt bei Daten oder Ende sofort zurück, sodass der Agent nicht mehr alle 500 ms pollt. Ist das Modell bereits fertig, wird das Ergebnis als Kontextnotiz für den nächsten Turn angehängt.
-   Browser: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. Der Agent nutzt ein lazily erzeugtes verborgenes Fenster (fester 1280x900-Viewport) als Browser; es belegt kein rechtes Panel und hängt nicht von dessen Größe ab. Snapshots enthalten nur sichtbare, interaktive Elemente (maximal 200). `browser_preview` rendert sowohl Quell-HTML als auch einen HTML-Pfad im Arbeitsbereich: gestyltes HTML wird in das System-Temp-Verzeichnis geschrieben (beim Start / Ende bereinigt, nie im Repo), der Pfadmodus lädt zusätzlich benachbarte relative CSS/JS/Bilder. Seiten werden nur im verborgenen Fenster gerendert und erscheinen nicht in der UI; zur Anzeige dient `browser_screenshot`, ein Desktop-Screenshot ist nicht nötig.
-   Web und Dokumente: `web_search` / `web_fetch`; PDFs werden direkt geparst (pdfjs-dist); Videos laufen über ffprobe + 9-Frame-Storyboard (ca. 1.5k Token), damit lange Videos den Kontext nicht fluten.
-   Computersteuerung (eingebautes Plugin, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`; Screenshots über desktopCapturer, Eingaben über PowerShell SendInput.
-   Vier Genehmigungsmodi: `read-only` / `ask` / `auto` / `full`. Dateischreiben und Befehle zeigen standardmäßig eine Diff-Genehmigung; ändert sich die Datei währenddessen extern, wird der Diff automatisch aktualisiert. Genehmigte Aktionen können als Projektregeln (`.meowcode/approvals.json`) gespeichert werden und verlieren bei Dateiänderungen automatisch ihre Gültigkeit.
-   Verifikation nach dem Schreiben: Nach erfolgreichen Schreib-Tools laufen typecheck / lint / test aus `.meowcode/verify.json` automatisch; Fehler werden komprimiert an das Tool-Ergebnis angehängt, damit das Modell sie im selben Turn behebt.
-   Subagenten (`task`): bis zu 3 parallel pro Turn, im Hintergrund lauffähig; Schreibgenehmigungen von Subagenten werden in der Eltern-Sitzung erfasst.

**Multi-Agent-Orchestrierung**

-   13 eingebaute Rollen: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`; Erkundungs-, Review- und Jury-Rollen sind zwingend schreibgeschützt.
-   Geschichtete Orchestrierung: T0 / T1 / T2, Lanes laufen parallel und deklarieren eigene Pfade und Verifikationsbefehle; Gates schließen der Reihe nach, schließende Rollen werden nicht wiederverwendet, und Fehler springen per `onFail` zum angegebenen Gate zurück.
-   Orchestrierung als Konfiguration: Rollen, Ebenen, Gates, Tool-Allowlists und System-Prompts sind editierbare Knoten im Architekturgraphen (`.meowcode/harness.json`); Speichern wirkt sofort, ohne Neukompilierung.

**Sitzungen und Arbeitsbereich**

-   Drei Modi: `default` für normalen Chat; `plan` für schreibgeschützte Recherche mit Plandokument und Umsetzung erst nach Bestätigung; `goal` für autonomes Vorankommen über `update_plan`.
-   Lokale Persistenz, Wiederaufnahme ab Checkpoints, Kontextkomprimierung, automatische Sitzungstitel, Branch-Rewind, Checkpoints und Undo eines ganzen Turns.
-   Volltextsuche über Sitzungen: Shadow-Index + size/mtime-Inkrement, keine Modellaufrufe, direkter Sprung zu Treffern über Sitzungen hinweg.
-   Git-Arbeitsbereich: Worktrees pro Sitzung (eigener Checkout + eigener Branch + Backup-Ref `refs/meowcode-backup/`, `node_modules` zurückverlinkt). Branchwechsel, Commits, Historie und Datei-Diffs erfolgen in der Seitenleiste.
-   Export: Sitzungen lassen sich als HTML oder Markdown exportieren.
-   Projektanweisungen: Arbeitsbereichs-Root und `.meowcode/AGENTS.md` werden automatisch als Projektrichtlinien gelesen.

**Token-Effizienz**

-   Native serverseitige Komprimierung (Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   Zwei Wege lokaler Zusammenfassung mit Wiederverwendung des Prefix-Caches.
-   Dreistufige Tool-Ausgabeverwaltung: Eviction / Kopf-Ende-Kürzung / Modell-Zusammenfassung.
-   Ausgabebudget-Prüfung pro Anfrage mit Anpassung von `max_tokens` an reale Nutzungsanker.
-   PTC `run_code`: Schreibvorgänge und Befehle laufen weiterhin über die Host-Genehmigung.
-   MCP-Schema-Verschlankung mit 8k-Budget (Namen bleiben, Beschreibungen werden stufenweise gekürzt).
-   Union der Lesereiche und Deduplizierung von Ergebnissen über Turns; Lesereiche werden mit dem Turn gespeichert, sodass unveränderte Wiederholungslesungen auch nach einem Neustart abgekürzt werden.
-   Nach der Komprimierung werden geänderte Dateien plus Netto-Zeilenänderungen nachgetragen, um erneutes Erkunden zu reduzieren.
-   Zero-Model-Fallback bei fehlgeschlagener Zusammenfassung und Schutzschalter bei wiederholten Fehlern.
-   Live-Nutzung: Input / Output / Cache-Lesen / Cache-Schreiben / Trefferquote getrennt; mehrere Meldungen derselben Runde werden per `roundId` ersetzt statt addiert.

**Desktop-Integration**

-   Eingebautes Terminal (node-pty), Browser-Panel, Dateivorschau, Plugin-UI-Panel, Plan-Panel und Subagenten-Panel lassen sich in der rechten Seitenleiste je nach Bedarf umschalten.
-   Wechsel zwischen mehreren Projekten; die Einstellungen umfassen Modelle und Anbieter, Genehmigungen, Sandbox, Hooks, Projektregeln, Memory, Selbstlernen, Worktrees, Darstellung, Tastenkürzel, Datenort und Archive.
-   Ankündigungen in der Titelleiste: Update-News rechts vom Logo, per Klick aufklappbar; Schließungen werden pro Ankündigungs-ID gespeichert, nur neue Ankündigungen erscheinen erneut.
-   Darstellung: 6 Farbschemata (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × hell / dunkel / System; 11 UI-Sprachen.
-   Eigene Hintergründe: Bild oder Video hinter den Panels, mit Reglern für Deckkraft / Helligkeit / Unschärfe und Panel-Deckkraft; Videos laufen stumm in Schleife, Medien laufen über das Protokoll `meow-media://` mit Range-Streaming.
-   Sitzungen im Tray, Systembenachrichtigungen, automatische Update-Prüfung und -Downloads.
-   Seitenchat `Ctrl+Alt+S`, schnelles Öffnen `Ctrl+P`, Terminal `` Ctrl+` ``.
-   Bildeingabe: Benutzeranhänge und Screenshots, abhängig von den Eingabemodalitäten des konfigurierten Modells.

**Plugins und Skills**

-   TypeScript-Plugins im Prozess, MCP-Client, Markdown-Befehle und `SKILL.md`-Skills; Verzeichnisse `<workspace>/.meowcode/` und global `~/.meowcode/`, Projektebene überschreibt Benutzerebene.
-   Eingebauter Marktplatz mit 186 Einträgen (wird mit dem Marktplatz aktualisiert): 168 Skills / 8 Plugins / 10 MCP; aggregiert offizielle Built-ins und Quellen wie Trae, ZCode, Codex, DSH und Metis.
-   Drittanbieterquellen ClawHub und SkillHub: Pagination, Icons, Downloadzahlen; ein fehlgeschlagener Quell wird nur als vorübergehend nicht verfügbar markiert und bricht die Liste nicht. Community-Einreichungen und lokaler manueller Import sind ebenfalls möglich.
-   Ein-Klick-Verbindungen: GitHub / Gitee / GitCode OAuth für Community-Einreichungen und Git-Plattform-Zugangsdaten — keine eigene App, keine manuelle Client-ID.
-   Drei eingebaute Plugins: `computer-control` (Computersteuerung), `claude-code-hooks` (übersetzt Claude-Code-Hook-Konfiguration in MeowCode-Hooks, damit CC-Ökosystem-Skripte mit minimalen Änderungen laufen) und `extension-authoring` (`create_skill` / `create_plugin`: der Agent macht neue Fähigkeiten direkt zu installierten Skills oder Plugins; vor dem Schreiben eines Plugins ist eine Genehmigung nötig).

**Datenimport**

-   Import von MCP-Connectors, Memory, Skills und Sitzungsverläufen aus Qoder (China / global), WorkBuddy (China / global), ZCode, opencode, DSH und Codex.
-   Quelldaten werden nur gelesen; vorhandene Namen / IDs werden übersprungen; zweiphasiger `plan → apply`-Ablauf mit Fortschritt pro Eintrag in der Desktop-UI.

**Selbstlernen (experimentell)**

Selbstlernen ist kein Fine-Tuning. Es verwandelt verifizierte Erkenntnisse jedes Turns in lokale, prüfbare Artefakte und ruft sie in späteren Sitzungen bei Bedarf ab. Alles ist Markdown/JSON und jederzeit einsehbar, editierbar und löschbar.

-   **Standardmäßig aus.** Aktivieren unter „Einstellungen → Selbstlernen“ oder mit `MEOWCODE_SELF_LEARNING=1` beim Start. Danach wird jeder Turn am Ende ausgewertet und wiederverwendbare Erkenntnisse werden gespeichert.
-   **Erst beobachten, dann lernen**: Nur Turns mit Nutzerkorrekturen, ausdrücklichen Merkaufforderungen, wiederholten Befehlsfehlern, Erholung nach Fehlern oder dichter Tool-Nutzung lösen Lernen aus; normale Turns rufen nicht einmal das Lernmodell auf.
-   **Vier Artefakttypen**: Nutzerprofil (Kommunikationsstil / Genauigkeit / Autonomie / Codestil / Toolchain / Domäne), Projektregeln mit Triggern, wiederverwendbare `SKILL.md`-Skills und Workflow-Vorschläge, die nur aufgezeichnet und nie ausgeführt werden.
-   **Probephase**: Neue Einträge sind `tentative`; sie werden erst nach 3 hilfreichen Abrufen ohne Schaden `active` und nach 2 negativen Ergebnissen `retired` (Datei bleibt, wird nicht mehr abgerufen). 15% der Turns dienen als Kontrollgruppe, damit Rauschen nicht als Erfahrung gilt.
-   **Abruf bei Bedarf**: Das Nutzerprofil wird pro Sitzung in den System-Prompt injiziert; Projektregeln werden nur bei Treffern von Befehl, Fehler, Schlüsselwort oder Dateimuster ans Turn-Ende gehängt; der Skill-Index bleibt präsent, und das Modell liest den Volltext bei Bedarf. So wird der Prompt nicht jeden Turn neu geschrieben und der Prefix-Cache bleibt intakt.
-   **Sicherheitsgrenze**: Lernartefakte dürfen nur Markdown und eigenes JSON sein; ausführbare Tools, Hooks oder Konfigurationsdateien werden nie erzeugt. Pfadausbrüche, Control-Plane-Tools, Umgehung der Verifikation, Konfigurationsdateien und Secrets werden abgelehnt oder maskiert.
-   **Prüfbar und umkehrbar**: Jedes Lernen wird im `helped/hurt`-Ledger und `journal.jsonl` erfasst, vor Überschreiben wird ein Verlaufs-Snapshot gespeichert. In den Einstellungen lassen sich einzelne Skills zurückrollen, erneut auf Probe setzen, löschen oder mit einem Klick „sofort aufräumen“ und ähnliche Einträge zusammenführen.
-   **Kosten und Schutzschalter**: Lernanfragen laufen single-flight, maximal 40 Modellaufrufe pro Tag und maximal 20 gelernte Skills; jeder Fehler degradiert still und beeinflusst den aktuellen Dialog nicht.
-   **Speicherort**: Projektübergreifende Artefakte unter `~/.meowcode/learning/`, projektspezifische unter `<workspace>/.meowcode/learning/`, Projektebene hat Vorrang; Dateien wie `profile.json`, `guidelines.json`, `skills/`, `ledger.json` sind direkt einsehbar und sicherbar.

## Architektur

### Orchestrierungs-Visualisierung

![](./assets/agent-architecture.webp)

Agent-Architektur-Editor

Beziehungen zwischen Haupt-Agent und Subagenten, Ebenen (T0 / T1 / T2), Gate-Bedingungen, verfügbare Tools und System-Prompts sind editierbare Knoten. Speichern wirkt sofort, ohne Codeänderung und ohne Neukompilierung.

### Laufzeitprozesse

```
┌─────────────────────── Electron-Desktop (desktop/) ─────────────────────┐
│  React-Renderer (Vite)  ◀──── IPC ────▶  Hauptprozess (main.cjs)         │
│  Sitzungen · Genehmigungs-Diff · Terminal · Browser · Git · Marktplatz · Einstellungen │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (vom Hauptprozess weitergeleitet)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:zufälliger Port)       │
│  Turn-Schleife · Tools · Genehmigungen · Kontextkomprimierung · Cache · Sitzungen · Git · LSP · Marktplatz │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ drei Netzwerkprotokolle                    │ stdin peer + Loopback-HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     Plugin-rpc · Dynamic-Tool-Bridge · Plugin-Speicherzustand
  OpenAI Responses                            (src/plugin-host, vom Hauptprozess gestartet)
```

## Benchmark

Dieselbe „Full-Stack-Bugfix“-Aufgabe, sechs Agents auf demselben Modell (DeepSeek-V4.1-Flash-1017, Denkintensität Max, 1M Kontext):

![Diagramm](assets/benchmark-token-cache.webp)

-   **Gesamt-Token**: 5,123,379 — bis zu 61,36% weniger als DeepSeek Harness.
    
-   **Cache-Trefferquote**: 98,67% — zweiter Platz bei geringerem Tokenverbrauch.
    
    \*Nicht offizieller Benchmark, nur zur Orientierung.

## Schnellstart

Voraussetzungen: Windows 10/11 x64, Node.js 20+, pnpm und Rust 1.85+ (edition 2024).

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` startet nur Vite und Electron und kompiliert den Rust-Server nicht. Nach Rust-Änderungen den `cargo`-Befehl oben erneut ausführen und die Desktop-App vollständig neu starten.

Beim ersten Start API-Key des Anbieters und Modellliste in den Einstellungen eintragen. Schlüssel werden verschlüsselt in den lokalen Einstellungen gespeichert; der Agent-Server nutzt sie nur im Speicher.

## Häufige Skripte

| Befehl | Beschreibung |
| --- | --- |
| `pnpm dev:desktop` | Desktop-Entwicklungsumgebung starten (Vite + Electron; Plugin-Host und Rust-Server vorher bauen) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Agent-Server bauen → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | Plugin-Host kompilieren (TSC) → `dist/plugin-host/` |
| `pnpm build` | Plugin-Host kompilieren und Desktop-Renderer bauen (ohne Rust) |
| `pnpm test` | vitest-Unit-Tests ausführen (Node-Seite) |
| `cargo test -p meow-server -p meow-core` | Tests für Rust-Server und Turn-Kern (nach Crate aufteilbar) |
| `pnpm lint` | oxlint über `src` und `desktop/src` |
| `pnpm package` | Bauen (inkl. Rust-Server und Audio-Helfer) und Windows-x64-NSIS-Installer packen (Reserve; offiziell über Inno Setup, siehe „Packaging“) |
| `pnpm package:msix` | MSIX für den Microsoft Store bauen und erzeugen (unsigniert, Ausgabe in `desktop/release`) |
| `pnpm test:release` | Release-Smoke nach dem Packaging: nur Rust-Server + schlanker Plugin-Host, Geschäftsrotuen prüfen |
| `pnpm test:msix` | Neuestes MSIX lokal signieren und sideloaden (Signieren + Zertifikat vertrauen + Installieren + Starten) |
| `pnpm make:msix-assets` | Store-Kacheln aus `resources/icon.png` neu erzeugen |

## Packaging

Beide Release-Wege beginnen mit einem Release-Build; die Befehle laufen im Repository-Root:

```powershell
pnpm build
```

Der `beforePack`-Hook von electron-builder führt zuerst `cargo build --release` aus und legt den Rust-Server (inkl. Audio-Helfer) im Installer ab; Build-Rechner benötigen Rust 1.85+.

### Standard-Build (Inno Setup)

```powershell
# 1. Ungepacktes Verzeichnis erzeugen (deployt den Plugin-Host, baut Rust, führt den Packaging-Smoke aus)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Installer mit Inno Setup kompilieren (ISCC wird automatisch gefunden; bei PATH-Eintrag auch ISCC.exe installer.iss)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   Eingabe: `desktop\release\win-unpacked\`
-   Ausgabe: `installer-output\MeowCode-<version>-setup.exe`
-   Die Version wird aus `win-unpacked\MeowCode.exe` gelesen und von `version` in `desktop/package.json` bestimmt
-   Wizard-Bilder: `resources\installer-wizard-<dpi>.png` (mehrere DPI-Stufen plus kleines `-small-` oben rechts); nach Icon-Änderungen `node scripts/make-installer-assets.mjs` ausführen.

### Microsoft-Store-Build (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   Ausgabe: `desktop\release\MeowCode-<version>-x64.msix`, **unsigniert** zu Partner Center hochladen; der Store signiert bei der Aufnahme neu
-   Die Store-Identität steht in `desktop/electron-builder.msix.config.cjs`; für ein anderes Produkt `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER` und `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME` überschreiben
-   Lokaler Sideload-Test: `pnpm test:msix`; nach Logo-Änderungen zuerst `pnpm make:msix-assets`
-   Der Store verlangt Revision 0 (Version wird zu `x.y.z.0` ergänzt); für ein neues Release `version` in `desktop/package.json` ändern

## Verzeichnisstruktur

```
meowcode-rs     Agent-Server: 37 Rust-Crates (Turns, Tools, Speicher, Provider, Git, LSP, Sandbox, Marktplatz)
src/plugin-host Schlanker Node-Plugin-Host: Plugin-rpc, Dynamic-Tool-Bridge, Plugin-Speicherzustand
src/plugins     Plugin-Laden, MCP-Client, Befehle und Skills, eingebaute Plugins
src/server      Vom Plugin-Host gemeinsam genutzte Erweiterungs- und Marktplatz-Speicherung
desktop         Electron-App: React-Renderer, Hauptprozess, Terminal, Browser-/Computer-Control-Hosts
resources/marketplace  Eingebaute Marktplatz-Ressourcen: Skills, Plugins, MCP-Manifeste, Icons
scripts         Build, Icon-Generierung, Marktplatz- und E2E-Prüfungen
docs            Architektur, Migrationsnotizen, Referenzdokumente
assets          README-Screenshots und -Bilder
```

## Agent-Server-Umgebungsvariablen

| Variable | Beschreibung |
| --- | --- |
| `MEOWCODE_PROVIDERS` | Provider-Konfiguration als JSON (vom Desktop injiziert; Rust hält sie im Prozessspeicher, nie auf der Platte) |
| `MEOWCODE_SERVER_TOKEN` | Auth-Token des lokalen Servers (erforderlich; der Desktop erzeugt bei jedem Start ein zufälliges) |
| `MEOWCODE_SESSIONS_DIR` | Verzeichnis für Sitzungen (erforderlich; Desktop-Standard `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | Standard-Arbeitsbereich |
| `MEOWCODE_HOME_DIR` | Datenwurzel der Anwendung (Standard: Benutzer-Home); Memory / Skills / Plugins werden hier gespeichert |
| `MEOWCODE_SERVER_PORT` | Listen-Port des Servers; standardmäßig zufällig |
| `MEOWCODE_SELF_LEARNING` | Selbstlern-Schalter; `1` / `true` / `on` aktiviert, standardmäßig aus |
| `MEOWCODE_CC_HOOKS_SCOPE` | Geltungsbereich der Claude-Code-Hooks: standardmäßig nur User-Ebene (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | Ausführungsmodus der Hooks: `auto` direkt / `ask` jedes Mal fragen |

## Sicherheit

-   API-Keys werden vom Desktop verschlüsselt gespeichert (`safeStorage`) und nur über Umgebungsvariablen in den Agent-Server injiziert; der Server hält sie im Speicher und schreibt sie nicht auf die Platte. `run_command` filtert standardmäßig sensible Umgebungsvariablen, damit das Modell Schlüssel nicht über einen Subprozess zurücklesen kann.
-   Dateischreiben und Befehlsausführung erfordern standardmäßig eine Genehmigung; nur der `full`-Modus erlaubt Lesen und Schreiben außerhalb des Arbeitsbereichs.
-   Browser-Host, Computer-Control-Host und Hintergrundjob-Host lauschen nur auf `127.0.0.1` und prüfen Anfragen mit einem zufälligen Token.
-   Das Aktivieren der Computersteuerung gilt als Autorisierung; Aktionen werden nicht einzeln genehmigt. Das Plugin bei Nichtbedarf deaktivieren.
-   Skills und Plugins aus Drittanbieter-Marktplätzen sind beliebiger Code; vor der Installation die Quelle prüfen.
-   Sitzungs- und Zugangsdaten bleiben ausschließlich lokal.

## Mitwirken

Issues und PRs sind willkommen. Workflow, Code-Map und Commit-Konventionen stehen in [CONTRIBUTING.md](./CONTRIBUTING.md). Fragen und Support: [SUPPORT.md](./SUPPORT.md), Sicherheit: [SECURITY.md](./SECURITY.md), Community-Regeln: [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Vor dem Einreichen müssen alle diese Prüfungen bestehen:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## Lizenz

Veröffentlicht unter der **GNU General Public License v3.0 or later**; der vollständige Text steht in [LICENSE](./LICENSE).

Sie dürfen die Software frei nutzen, ändern und verbreiten (auch kommerziell), aber **geänderte Versionen müssen ebenfalls unter GPL-3.0 quelloffen sein** und Urheberrechts- sowie Lizenzhinweise behalten. Die Software wird „wie besehen“ ohne jegliche Gewährleistung bereitgestellt.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
