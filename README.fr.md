<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — un agent de programmation dont vous pouvez modifier l'architecture</h1>

<p align="center">
  <a href="./README.md">简体中文</a> ·
  <a href="./README.zh-TW.md">繁體中文</a> ·
  <a href="./README.en.md">English</a> ·
  <a href="./README.ja.md">日本語</a> ·
  <a href="./README.ko.md">한국어</a> ·
  <a href="./README.ru.md">Русский</a> ·
  <a href="./README.de.md">Deutsch</a> ·
  <strong>Français</strong> ·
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

Une application de bureau locale pour un agent de programmation **dont vous pouvez modifier l'architecture**.

L'interface repose sur Electron + React. Le cœur de l'agent est un serveur Rust indépendant (`meow-agent-server` dans `meowcode-rs/`), avec lequel l'UI communique uniquement en HTTP/SSE. Côté Node, il ne reste qu'un hôte de plugins léger qui exécute le JavaScript des plugins. Le cœur peut donc être lancé, remplacé ou réécrit séparément, sans toucher à l'interface.

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="Interface de MeowCode" width="100%">
</p>

## Points forts

-   **UI et cœur totalement découplés** : `meow-agent-server` est un processus autonome. Définissez `MEOWCODE_SERVER_TOKEN` et `MEOWCODE_SESSIONS_DIR` pour le lancer directement ; n'importe quel client HTTP peut s'y connecter.
-   **Pas de boîte noire** : appels d'outils, approbations, compression et politiques de cache vivent dans des crates Rust ordinaires sous `meowcode-rs/` (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache`, etc.). Un `cargo build --release` suffit — pas de magie d'empaquetage.
-   **Les tokens sont pris au sérieux** : compression native côté serveur + résumés locaux + gouvernance en trois couches des sorties d'outils + pré-vérification du budget de sortie par requête ; les longues sessions restent stables.
-   **Le bureau n'est pas une coquille** : terminal, navigateur, aperçu de fichiers, Git et revue de diff dans une seule fenêtre — plus besoin d'alterner entre l'éditeur et le terminal.
-   **Local d'abord** : sessions, identifiants et journaux restent sur votre machine. Les identifiants ne sont utilisés qu'en mémoire du processus serveur et ne sont jamais écrits en clair sur le disque.

## Fonctionnalités

**Accès aux modèles**

-   Prise en charge d'Anthropic Messages, OpenAI Chat Completions et OpenAI Responses.
-   Catalogue de fournisseurs intégré (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter, etc.), entièrement personnalisable.
-   Profils de capacités des modèles : niveaux de budget de réflexion, TTL / points de rupture du cache de prompt, seuils d'entrée PDF et images.
-   Bascule automatique en cas de panne du fournisseur (timeout / débit / 5xx) ; un arrêt anormal n'interrompt pas le tour.

**Outils et approbations**

-   Fichiers et recherche : `list_dir` / `read_file` / `glob` / `grep` (ripgrep intégré) / `write_file` / `edit_file` / `multi_edit`.
-   Exécution de commandes : `run_command` lance PowerShell (comportement 5.1 et 7 aligné). Les codes de sortie sont rapportés fidèlement ; un échec n'est plus traité comme un succès. Il n'y a pas de canal stdin : les commandes interactives échouent immédiatement au lieu d'attendre le timeout. Les couleurs ANSI et le bruit de progression sont retirés à la capture, les sorties longues conservent début et fin, et le texte d'erreur n'est pas perdu avec la fin. Les commandes risquées affichent un avertissement. `timeout_ms` vaut 120 secondes par défaut et 10 minutes au maximum : une commande encore en cours à l'échéance **n'est pas tuée**, elle devient une tâche d'arrière-plan avec un job id, et le modèle continue avec `job wait`.
-   Tâches d'arrière-plan : `run_command background=true` lance des dev servers / watchers ; l'outil `job` fournit `list` / `output` / `wait` / `input` / `kill`. `job wait` bloque par défaut jusqu'à la sortie du processus ou le timeout (60 secondes par défaut, 5 minutes maximum) et renvoie toute la sortie et le code de sortie de cette période ; `until:"output"` revient dès qu'une nouvelle sortie apparaît. Le PTY du bureau utilise un long polling `/job/wait` et revient immédiatement sur données ou fin, sans polling toutes les 500 ms. Si le modèle a déjà terminé, le résultat est ajouté comme note de contexte au tour suivant.
-   Navigateur : `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`. L'agent utilise une fenêtre cachée créée à la demande (viewport fixe 1280x900) comme navigateur ; elle n'occupe pas le panneau droit et ne dépend pas de sa taille. Les snapshots ne contiennent que les éléments visibles et interactifs (200 maximum). `browser_preview` rend du HTML source ou un chemin HTML de l'espace de travail : le HTML stylé est écrit dans le répertoire temporaire système (nettoyé au démarrage / à la sortie, jamais dans le dépôt), et le mode chemin charge aussi les CSS/JS/images relatifs voisins. Les pages ne sont rendues que dans la fenêtre cachée et n'apparaissent pas dans l'UI ; utilisez `browser_screenshot` pour les montrer, sans capturer la fenêtre du bureau.
-   Web et documents : `web_search` / `web_fetch` ; les PDF sont analysés directement (pdfjs-dist) ; les vidéos passent par ffprobe + un storyboard de 9 images (environ 1.5k tokens) pour ne pas saturer le contexte.
-   Contrôle de l'ordinateur (plugin intégré, Windows) : `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard` ; captures via desktopCapturer, saisie via PowerShell SendInput.
-   Quatre modes d'approbation : `read-only` / `ask` / `auto` / `full`. Les écritures de fichiers et les commandes affichent une approbation de diff par défaut ; si le fichier change extérieurement pendant l'approbation, le diff est actualisé automatiquement. Les actions approuvées peuvent devenir des règles de projet (`.meowcode/approvals.json`), invalidées automatiquement quand le fichier change.
-   Vérification après écriture : après le succès d'un outil d'écriture, les typecheck / lint / test déclarés dans `.meowcode/verify.json` s'exécutent automatiquement ; les échecs sont compressés et joints au résultat de l'outil pour que le modèle les corrige dans le même tour.
-   Sous-agents (`task`) : jusqu'à 3 en parallèle par tour, exécutables en arrière-plan ; leurs approbations d'écriture sont enregistrées sur la session parente.

**Orchestration multi-agents**

-   13 rôles intégrés : `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom` ; les rôles d'exploration, de revue et de jury sont forcés en lecture seule.
-   Orchestration en couches : T0 / T1 / T2, les lanes avancent en parallèle et déclarent leurs chemins et commandes de vérification ; les portes se ferment dans l'ordre, les rôles de fermeture ne sont jamais réutilisés, et les échecs reviennent à la porte indiquée via `onFail`.
-   Orchestration = configuration : rôles, couches, portes, listes blanches d'outils et prompts système sont des nœuds éditables du graphe d'architecture (`.meowcode/harness.json`) ; l'enregistrement s'applique immédiatement, sans recompilation.

**Sessions et espace de travail**

-   Trois modes : `default` pour le chat normal ; `plan` pour la recherche en lecture seule avec un document de plan, implémenté après confirmation ; `goal` pour avancer de façon autonome via `update_plan`.
-   Persistance locale, reprise sur checkpoint, compression du contexte, titres de session automatiques, retour arrière de branche, checkpoints et annulation d'un tour entier.
-   Recherche plein texte des sessions : index fantôme + incrément size/mtime, zéro appel modèle, saut direct vers les résultats entre sessions.
-   Espace de travail Git : worktrees par session (checkout indépendant + branche + ref de sauvegarde `refs/meowcode-backup/`, `node_modules` relié au répertoire d'origine) ; changement de branche, commits, historique et diffs par fichier dans la barre latérale.
-   Export : sessions exportables en HTML ou Markdown.
-   Instructions de projet : lecture automatique de la racine de l'espace de travail et de `.meowcode/AGENTS.md` comme directives de projet.

**Efficacité des tokens**

-   Compression native côté serveur (Anthropic `compact_20260112` / OpenAI `/responses/compact`).
-   Double chemin de résumé local réutilisant le cache de préfixe.
-   Gouvernance en trois couches des sorties d'outils : éviction / coupe début-fin / résumé par le modèle.
-   Pré-vérification du budget de sortie par requête, resserrant `max_tokens` selon les ancrages d'usage réels.
-   PTC `run_code` : écritures et commandes passent toujours par l'approbation de l'hôte.
-   Amincissement du schéma MCP avec un budget de 8k (noms conservés, descriptions réduites par palier).
-   Union des plages de lecture et déduplication des résultats entre tours ; les plages lues sont persistées avec le tour, donc les relectures inchangées sont court-circuitées même après redémarrage.
-   Après compression, remplissage des fichiers modifiés et du delta net de lignes pour réduire la ré-exploration.
-   Repli sans modèle en cas d'échec de résumé et coupe-circuit en cas d'échecs répétés.
-   Usage en temps réel : entrée / sortie / lecture de cache / écriture de cache / taux de succès comptés séparément ; plusieurs rapports d'un même tour sont remplacés par `roundId` au lieu d'être additionnés.

**Intégration au bureau**

-   Terminal intégré (node-pty), panneau navigateur, aperçu de fichiers, panneau UI des plugins, panneau de plan et panneau de sous-agents, commutables à la demande dans la barre latérale droite.
-   Changement de projet ; les paramètres couvrent modèles et fournisseurs, approbations, sandbox, hooks, règles de projet, mémoire, auto-apprentissage, worktrees, apparence, raccourcis, emplacement des données et archives.
-   Annonces dans la barre de titre : les nouveautés apparaissent à droite du logo et se déploient au clic ; les fermetures sont enregistrées par id d'annonce, seule une nouvelle annonce réapparaît.
-   Apparence : 6 thèmes de couleurs (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × clair / sombre / système ; 11 langues d'interface.
-   Fond personnalisé : image ou vidéo derrière les panneaux, avec réglages d'opacité / luminosité / flou et d'opacité des panneaux ; les vidéos bouclent en muet, les médias passent par le protocole `meow-media://` avec streaming Range.
-   Sessions dans la barre d'état, notifications système, vérification et téléchargement automatiques des mises à jour.
-   Chat latéral `Ctrl+Alt+S`, ouverture rapide de fichier `Ctrl+P`, terminal `` Ctrl+` ``.
-   Entrée d'images : pièces jointes et captures, selon les modalités d'entrée du modèle configuré.

**Plugins et compétences**

-   Plugins TypeScript en processus, client MCP, commandes Markdown et compétences `SKILL.md` ; répertoires `<workspace>/.meowcode/` et global `~/.meowcode/`, le niveau projet primant sur le niveau utilisateur.
-   Place de marché intégrée de 186 entrées (mise à jour avec la place de marché) : 168 compétences / 8 plugins / 10 MCP, agrégeant les intégrations officielles et des sources comme Trae, ZCode, Codex, DSH et Metis.
-   Sources tierces ClawHub et SkillHub : pagination, icônes, nombre de téléchargements ; une source en échec est seulement marquée indisponible et ne casse pas la liste ; soumissions communautaires et import manuel local également pris en charge.
-   Connexions en un clic : OAuth GitHub / Gitee / GitCode pour les soumissions communautaires et les identifiants Git — pas d'application à héberger, pas de Client ID à saisir.
-   Trois plugins intégrés : `computer-control` (contrôle de l'ordinateur), `claude-code-hooks` (traduit la configuration hooks de Claude Code en hooks MeowCode pour que les scripts de l'écosystème CC fonctionnent avec un minimum de modifications) et `extension-authoring` (`create_skill` / `create_plugin`, permettant à l'agent de transformer de nouvelles capacités en compétences ou plugins installés, avec approbation avant écriture).

**Import de données**

-   Import de connecteurs MCP, mémoire, compétences et historiques de sessions depuis Qoder (Chine / international), WorkBuddy (Chine / international), ZCode, opencode, DSH et Codex.
-   Les données sources sont en lecture seule ; les noms / IDs existants sont ignorés ; flux en deux phases `plan → apply` avec progression par élément dans l'UI.

**Auto-apprentissage (expérimental)**

L'auto-apprentissage n'est pas un fine-tuning. Il transforme les leçons vérifiées de chaque tour en artefacts locaux et auditables, rappelés à la demande dans les sessions suivantes. Tout est en Markdown/JSON, consultable, modifiable et supprimable.

-   **Désactivé par défaut.** Activez-le dans « Paramètres → Auto-apprentissage » ou avec `MEOWCODE_SELF_LEARNING=1` au démarrage. Une fois activé, chaque tour est analysé à la fin et les leçons réutilisables sont conservées.
-   **Observer avant d'apprendre** : seuls les tours avec corrections de l'utilisateur, demandes explicites de mémorisation, échecs répétés de la même commande, récupération après échec ou usage dense d'outils déclenchent l'apprentissage ; les tours ordinaires n'appellent même pas le modèle d'apprentissage, ce qui maîtrise les coûts.
-   **Quatre types d'artefacts** : profil utilisateur (style de communication / rigueur / autonomie / style de code / chaîne d'outils / domaine), règles de projet avec déclencheurs, compétences `SKILL.md` réutilisables et propositions de workflow enregistrées mais jamais exécutées.
-   **Période d'essai** : les nouveaux éléments sont `tentative` ; ils deviennent `active` après 3 utilisations utiles sans nuisance et passent à `retired` après 2 résultats négatifs (fichier conservé, plus rappelé). 15% des tours servent de groupe témoin pour éviter de prendre du bruit pour de l'expérience.
-   **Rappel à la demande** : le profil utilisateur est injecté dans le system à chaque session ; les règles de projet ne sont ajoutées en fin de tour que si une commande, une erreur, un mot-clé ou un motif de fichier correspond ; l'index des compétences reste présent et le modèle lit le texte complet au besoin. Le prompt n'est donc pas réécrit à chaque tour et le cache de préfixe n'est pas cassé.
-   **Frontière de sécurité** : les artefacts d'apprentissage ne peuvent être que du Markdown et le JSON interne ; aucun outil exécutable, hook ou fichier de configuration n'est produit. Les sorties de chemin, outils de plan de contrôle, contournements de vérification, fichiers de configuration et secrets sont refusés ou masqués.
-   **Auditable et réversible** : chaque apprentissage est consigné dans le registre `helped/hurt` et `journal.jsonl`, avec un instantané d'historique avant écrasement ; les paramètres permettent de restaurer une compétence, la remettre en essai, la supprimer ou fusionner les doublons avec « consolider maintenant ».
-   **Coût et coupe-circuit** : les requêtes d'apprentissage sont single-flight, au plus 40 appels modèle par jour et 20 compétences apprises ; tout échec se dégrade silencieusement sans affecter la conversation en cours.
-   **Emplacement** : artefacts inter-projets dans `~/.meowcode/learning/`, artefacts projet dans `<workspace>/.meowcode/learning/`, le niveau projet étant prioritaire ; fichiers `profile.json`, `guidelines.json`, `skills/`, `ledger.json`, etc., directement consultables et sauvegardables.

## Architecture

### Visualisation de l'orchestration

![](./assets/agent-architecture.webp)

Éditeur d'architecture d'agent

Les relations entre l'agent principal et les sous-agents, les couches (T0 / T1 / T2), les conditions de porte, les outils disponibles et les prompts système sont des nœuds éditables. L'enregistrement s'applique immédiatement, sans modification de code ni recompilation.

### Processus d'exécution

```
┌─────────────────────── Bureau Electron (desktop/) ───────────────────────┐
│  Rendu React (Vite)  ◀──── IPC ────▶  processus principal (main.cjs)     │
│  sessions · diff d'approbation · terminal · navigateur · Git · marché · paramètres │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (relayé par le processus principal)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:port aléatoire)        │
│  boucle de tour · outils · approbations · compression du contexte · cache · sessions · Git · LSP · marché │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ trois protocoles réseau                   │ stdin peer + HTTP loopback
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     plugin rpc · pont d'outils dynamiques · état mémoire des plugins
  OpenAI Responses                            (src/plugin-host, lancé par le processus principal)
```

## Benchmark

La même tâche « correction de bug full-stack », six agents sur le même modèle (DeepSeek-V4.1-Flash-1017, intensité de réflexion Max, contexte 1M) :

![graphique](assets/benchmark-token-cache.webp)

-   **Total tokens** : 5 123 379 — jusqu'à 61,36 % de moins que DeepSeek Harness.
    
-   **Taux de succès du cache** : 98,67 % — deuxième place tout en consommant moins de tokens.
    
    \*Benchmark non officiel, à titre indicatif.

## Démarrage rapide

Nécessite Windows 10/11 x64, Node.js 20+, pnpm et Rust 1.85+ (edition 2024).

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` ne lance que Vite et Electron et ne compile pas le serveur Rust. Après une modification Rust, relancez la commande `cargo` ci-dessus et redémarrez complètement l'application.

Au premier lancement, saisissez la clé API du fournisseur et la liste des modèles dans les paramètres. Les clés sont stockées chiffrées dans les paramètres locaux ; le serveur agent ne les utilise qu'en mémoire.

## Scripts courants

| Commande | Description |
| --- | --- |
| `pnpm dev:desktop` | Lancer l'environnement de développement bureau (Vite + Electron ; construire d'abord l'hôte de plugins et le serveur Rust) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Construire le serveur agent → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | Compiler l'hôte de plugins (TSC) → `dist/plugin-host/` |
| `pnpm build` | Compiler l'hôte de plugins et construire le rendu bureau (sans Rust) |
| `pnpm test` | Lancer les tests unitaires vitest (côté Node) |
| `cargo test -p meow-server -p meow-core` | Tester le serveur Rust et le cœur de tour (par crate) |
| `pnpm lint` | oxlint sur `src` et `desktop/src` |
| `pnpm package` | Construire (serveur Rust et assistant audio inclus) et empaqueter un installateur Windows x64 NSIS (secours ; la version officielle passe par Inno Setup, voir « Empaquetage ») |
| `pnpm package:msix` | Construire et produire un MSIX Microsoft Store (non signé, sortie dans `desktop/release`) |
| `pnpm test:release` | Smoke de release après empaquetage : serveur Rust + hôte de plugins léger uniquement, vérification des routes métier |
| `pnpm test:msix` | Signer et sideloader localement le dernier MSIX (signature + confiance certificat + installation + lancement) |
| `pnpm make:msix-assets` | Régénérer les tuiles Store depuis `resources/icon.png` |

## Empaquetage

Les deux chaînes de release partent d'une build release ; les commandes s'exécutent à la racine du dépôt :

```powershell
pnpm build
```

Le hook `beforePack` d'electron-builder exécute d'abord `cargo build --release` et place le serveur Rust (assistant audio inclus) dans l'installateur ; la machine de build doit avoir Rust 1.85+.

### Build standard (Inno Setup)

```powershell
# 1. Générer le répertoire non empaqueté (déploie l'hôte de plugins, compile Rust, exécute le smoke d'empaquetage)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Compiler l'installateur avec Inno Setup (ISCC détecté automatiquement ; ISCC.exe installer.iss si dans le PATH)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   Entrée : `desktop\release\win-unpacked\`
-   Sortie : `installer-output\MeowCode-<version>-setup.exe`
-   La version est lue depuis `win-unpacked\MeowCode.exe` et définie par `version` dans `desktop/package.json`
-   Images de l'assistant : `resources\installer-wizard-<dpi>.png` (plusieurs paliers DPI, plus une petite image `-small-` en haut à droite) ; après un changement d'icône, exécutez `node scripts/make-installer-assets.mjs`.

### Build Microsoft Store (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   Sortie : `desktop\release\MeowCode-<version>-x64.msix`, téléversé **non signé** vers Partner Center ; le Store le re-signe à l'ingestion
-   L'identité Store se trouve dans `desktop/electron-builder.msix.config.cjs` ; pour un autre produit, surchargez avec `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER` et `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME`
-   Test local en sideload : `pnpm test:msix` ; après un changement de logo, lancez d'abord `pnpm make:msix-assets`
-   Le Store exige la révision 0 (la version est complétée en `x.y.z.0`) ; pour une nouvelle version, modifiez `version` dans `desktop/package.json`

## Structure des répertoires

```
meowcode-rs     Serveur agent : 37 crates Rust (tours, outils, stockage, fournisseurs, Git, LSP, sandbox, marché)
src/plugin-host Hôte de plugins Node léger : plugin rpc, pont d'outils dynamiques, état mémoire des plugins
src/plugins     Chargement des plugins, client MCP, commandes et compétences, plugins intégrés
src/server      Implémentation des extensions et du stockage du marché partagée par l'hôte de plugins
desktop         Application Electron : rendu React, processus principal, terminal, hôtes navigateur/contrôle de l'ordinateur
resources/marketplace  Ressources intégrées du marché : compétences, plugins, manifestes MCP, icônes
scripts         Build, génération d'icônes, vérifications marché et E2E
docs            Architecture, notes de migration, documents de référence
assets          Captures et images du README
```

## Variables d'environnement du serveur agent

| Variable | Description |
| --- | --- |
| `MEOWCODE_PROVIDERS` | JSON de configuration des fournisseurs (injecté par le bureau ; Rust le garde en mémoire, jamais sur disque) |
| `MEOWCODE_SERVER_TOKEN` | Jeton d'authentification du serveur local (obligatoire ; le bureau en génère un aléatoire à chaque lancement) |
| `MEOWCODE_SESSIONS_DIR` | Répertoire de stockage des sessions (obligatoire ; par défaut côté bureau `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | Répertoire d'espace de travail par défaut |
| `MEOWCODE_HOME_DIR` | Racine des données de l'application (par défaut le home utilisateur) ; mémoire / compétences / plugins y sont stockés |
| `MEOWCODE_SERVER_PORT` | Port d'écoute du serveur ; aléatoire par défaut |
| `MEOWCODE_SELF_LEARNING` | Interrupteur d'auto-apprentissage ; `1` / `true` / `on` l'active, désactivé par défaut |
| `MEOWCODE_CC_HOOKS_SCOPE` | Portée des hooks Claude Code : niveau user uniquement par défaut (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | Mode d'exécution des hooks : `auto` direct / `ask` demander à chaque fois |

## Sécurité

-   Les clés API sont stockées chiffrées par le bureau (`safeStorage`) et injectées dans le serveur agent uniquement via des variables d'environnement ; le serveur les garde en mémoire et ne les écrit pas sur disque. `run_command` filtre par défaut les variables sensibles pour que le modèle ne puisse pas relire les clés via un sous-processus.
-   L'écriture de fichiers et l'exécution de commandes nécessitent une approbation par défaut ; seul le mode `full` autorise la lecture et l'écriture hors de l'espace de travail.
-   L'hôte navigateur, l'hôte de contrôle de l'ordinateur et l'hôte des tâches d'arrière-plan n'écoutent que sur `127.0.0.1` et valident les requêtes avec un jeton aléatoire.
-   Activer le contrôle de l'ordinateur vaut autorisation ; les actions ne sont pas approuvées une par une. Désactivez le plugin si vous n'en avez pas besoin.
-   Les compétences et plugins des marchés tiers sont du code arbitraire ; vérifiez la source avant installation.
-   Les données de session et les identifiants restent uniquement en local.

## Contribution

Les issues et PR sont bienvenues. Le workflow complet, la carte du code et les conventions de commit sont dans [CONTRIBUTING.md](./CONTRIBUTING.md). Questions et support : [SUPPORT.md](./SUPPORT.md) ; sécurité : [SECURITY.md](./SECURITY.md) ; règles communautaires : [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Avant de soumettre, assurez-vous que ces vérifications passent :

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## Licence

Publié sous **GNU General Public License v3.0 or later** ; texte complet dans [LICENSE](./LICENSE).

Vous pouvez utiliser, modifier et distribuer ce logiciel librement (y compris commercialement), mais **les versions modifiées doivent aussi être open source sous GPL-3.0**, avec conservation des mentions de copyright et de licence. Le logiciel est fourni « en l'état », sans aucune garantie.

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
