<p align="center">
  <img src="docs/hero-bg.png" alt="MeowCode — A programming agent whose architecture you can tweak freely" width="100%">
</p>

<h1 align="center">MeowCode — एक प्रोग्रामिंग एजेंट जिसकी आर्किटेक्चर आप बदल सकते हैं</h1>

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
  <a href="./README.pt.md">Português</a> ·
  <strong>हिन्दी</strong>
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

एक लोकल डेस्कटॉप ऐप, जिसमें आप प्रोग्रामिंग एजेंट की **आर्किटेक्चर अपनी इच्छा से बदल सकते हैं**।

UI, Electron + React पर बना है। एजेंट का कोर एक स्वतंत्र Rust सर्वर (`meowcode-rs/` में `meow-agent-server`) है, और UI उससे केवल HTTP/SSE पर बात करता है। Node की तरफ सिर्फ़ एक पतला plugin host बचा है जो plugin JavaScript चलाता है। इसलिए कोर को अलग से चलाया, बदला या फिर से लिखा जा सकता है, UI पर असर डाले बिना।

<p align="center">
  <img src="./assets/meowcode-ui.png" alt="MeowCode का UI" width="100%">
</p>

## मुख्य बातें

-   **UI और कोर पूरी तरह अलग**: `meow-agent-server` एक स्वतंत्र प्रोसेस है। `MEOWCODE_SERVER_TOKEN` और `MEOWCODE_SESSIONS_DIR` सेट करके इसे सीधे चलाया जा सकता है; कोई भी HTTP क्लाइंट जुड़ सकता है।
-   **ब्लैक बॉक्स नहीं**: टूल कॉल, अनुमोदन, कम्प्रेशन और कैश नीतियाँ `meowcode-rs/` के सामान्य Rust crates में हैं (`meow-core` / `meow-loop` / `meow-approval` / `meow-cache` आदि)। `cargo build --release` काफ़ी है — कोई पैकेजिंग जादू नहीं।
-   **टोकन को गंभीरता से लेना**: सर्वर-साइड नेटिव कम्प्रेशन + लोकल सारांश + टूल आउटपुट की तीन-स्तरीय गवर्नेंस + हर अनुरोध से पहले आउटपुट बजट जाँच; लंबे सेशन स्थिर रहते हैं।
-   **डेस्कटॉप सिर्फ खोल नहीं है**: टर्मिनल, ब्राउज़र, फ़ाइल प्रीव्यू, Git और diff समीक्षा एक ही विंडो में — एडिटर और टर्मिनल के बीच आना-जाना नहीं।
-   **लोकल पहले**: सेशन, क्रेडेंशियल और लॉग आपकी मशीन पर ही रहते हैं। क्रेडेंशियल सिर्फ सर्वर प्रोसेस की मेमोरी में उपयोग होते हैं और प्लेन टेक्स्ट में डिस्क पर नहीं लिखे जाते।

## विशेषताएँ

**मॉडल कनेक्शन**

-   Anthropic Messages, OpenAI Chat Completions और OpenAI Responses तीनों प्रोटोकॉल समर्थित।
-   लोकप्रिय प्रोवाइडर कैटलॉग बिल्ट-इन (DeepSeek, Kimi, Qwen, Zhipu, OpenRouter आदि), पूरी तरह कस्टमाइज़ भी कर सकते हैं।
-   मॉडल क्षमता प्रोफ़ाइल: thinking बजट स्तर, prompt cache TTL / ब्रेकपॉइंट, PDF और इमेज इनपुट गेट।
-   प्रोवाइडर विफलता पर ऑटो स्विच (timeout / rate limit / 5xx); असामान्य बंद होना टर्न नहीं रोकता।

**टूल और अनुमोदन**

-   फ़ाइल और खोज: `list_dir` / `read_file` / `glob` / `grep` (ripgrep बिल्ट-इन) / `write_file` / `edit_file` / `multi_edit`.
-   कमांड निष्पादन: `run_command` PowerShell चलाता है (5.1 और 7 का व्यवहार समान)। एग्ज़िट कोड ईमानदारी से रिपोर्ट होते हैं, विफलता को सफलता नहीं माना जाता। stdin चैनल नहीं है, इसलिए इंटरैक्टिव कमांड टाइमआउट तक इंतज़ार करने के बजाय तुरंत विफल होते हैं। ANSI रंग और प्रोग्रेस शोर कैप्चर पर हटाए जाते हैं, लंबे आउटपुट का सिरा और अंत दोनों रखे जाते हैं, और त्रुटि पाठ अंत के साथ नहीं कटता। जोखिम भरे कमांड पर चेतावनी मिलती है। `timeout_ms` डिफ़ॉल्ट 120 सेकंड, अधिकतम 10 मिनट: समय सीमा पर चल रहा कमांड **मारा नहीं जाता**, बल्कि बैकग्राउंड job बनकर job id लौटाता है, और मॉडल `job wait` से आगे प्रतीक्षा करता है।
-   बैकग्राउंड जॉब: `run_command background=true` से dev server / watcher शुरू होते हैं; `job` टूल `list` / `output` / `wait` / `input` / `kill` देता है। `job wait` डिफ़ॉल्ट रूप से प्रोसेस खत्म होने या टाइमआउट तक ब्लॉक करता है (डिफ़ॉल्ट 60 सेकंड, अधिकतम 5 मिनट) और उस अवधि का पूरा आउटपुट व एग्ज़िट कोड लौटाता है; `until:"output"` पर नया आउटपुट आते ही लौटता है। डेस्कटॉप का PTY `/job/wait` लॉन्ग पोलिंग करता है और डेटा या समाप्ति पर तुरंत लौटता है, agent हर 500ms पोल नहीं करता। अगर मॉडल पहले ही काम खत्म कर चुका है, तो परिणाम अगले टर्न में कॉन्टेक्स्ट नोट के रूप में जुड़ता है।
-   ब्राउज़र: `browser_navigate` / `browser_click` / `browser_type` / `browser_screenshot` / `browser_snapshot` / `browser_back` / `browser_reload` / `browser_preview`। agent आलसी रूप से बनने वाली छिपी विंडो (फिक्स्ड 1280x900 व्यूपोर्ट) को ब्राउज़र की तरह उपयोग करता है; वह दायाँ पैनल नहीं घेरती और पैनल के आकार पर निर्भर नहीं; snapshot में केवल दिखने वाले इंटरैक्टिव तत्व (अधिकतम 200) आते हैं। `browser_preview` सोर्स HTML या वर्कस्पेस का HTML पाथ रेंडर करता है: स्टाइल वाला HTML सिस्टम टेम्प डायरेक्टरी में लिखा जाता है (स्टार्ट / एग्ज़िट पर साफ़, रिपो में नहीं), पाथ मोड आसपास के relative CSS/JS/इमेज भी लोड करता है। पेज केवल छिपी विंडो में रेंडर होते हैं, UI में ब्राउज़र नहीं खुलता; दिखाने के लिए `browser_screenshot` उपयोग करें, डेस्कटॉप विंडो कैप्चर करने की ज़रूरत नहीं।
-   वेब और दस्तावेज़: `web_search` / `web_fetch`; PDF सीधे पार्स (pdfjs-dist); वीडियो ffprobe + 9-फ्रेम storyboard (करीब 1.5k टोकन) से, लंबे वीडियो कॉन्टेक्स्ट को नहीं भरते।
-   कंप्यूटर नियंत्रण (बिल्ट-इन plugin, Windows): `computer_screenshot` / `click` / `drag` / `scroll` / `key` / `type` / `wait` / `window_list` / `window_activate` / `clipboard`; स्क्रीनशॉट desktopCapturer से, इनपुट PowerShell SendInput से।
-   चार अनुमोदन स्तर: `read-only` / `ask` / `auto` / `full`। फ़ाइल लिखना और कमांड डिफ़ॉल्ट रूप से diff अनुमोदन दिखाते हैं; अनुमोदन के दौरान फ़ाइल बाहर से बदले तो diff अपने आप रीफ़्रेश होता है। अनुमोदित क्रियाएँ प्रोजेक्ट-स्तरीय नियम (`.meowcode/approvals.json`) बन सकती हैं, फ़ाइल बदलने पर वे अपने आप अमान्य हो जाती हैं।
-   लिखने के बाद सत्यापन: लेखन टूल सफल होने पर `.meowcode/verify.json` में घोषित typecheck / lint / test अपने आप चलते हैं; विफलता को कम्प्रेस कर टूल परिणाम में जोड़ा जाता है ताकि मॉडल उसी टर्न में ठीक करे।
-   सबएजेंट (`task`): प्रति टर्न अधिकतम 3 समानांतर, बैकग्राउंड में चल सकते हैं; उनके लेखन अनुमोदन पैरेंट सेशन में दर्ज होते हैं।

**मल्टी-एजेंट ऑर्केस्ट्रेशन**

-   13 बिल्ट-इन भूमिकाएँ: `general` / `explore` / `planner` / `scoper` / `depth-prober` / `implementer` / `reviewer` / `verifier` / `fresh-verifier` / `juror` / `sweeper` / `goal-checker` / `custom`; खोज, समीक्षा और निर्णय भूमिकाएँ अनिवार्य रूप से read-only हैं।
-   स्तरित ऑर्केस्ट्रेशन: T0 / T1 / T2, lane समानांतर आगे बढ़ती हैं और अपने पाथ व सत्यापन कमांड घोषित करती हैं; गेट क्रम से बंद होते हैं, बंद करने वाली भूमिकाएँ दोबारा उपयोग नहीं होतीं, विफलता `onFail` से निर्दिष्ट गेट पर लौटती है।
-   ऑर्केस्ट्रेशन = कॉन्फ़िगरेशन: भूमिकाएँ, स्तर, गेट, टूल allowlist और सिस्टम प्रॉम्प्ट सभी संपादन योग्य आर्किटेक्चर ग्राफ (`.meowcode/harness.json`) में हैं; सेव करते ही लागू, दोबारा कम्पाइल नहीं।

**सेशन और वर्कस्पेस**

-   तीन मोड: `default` सामान्य चैट; `plan` read-only शोध और प्लान दस्तावेज़, पुष्टि के बाद क्रियान्वयन; `goal` `update_plan` से लक्ष्य की ओर स्वायत्त प्रगति।
-   लोकल स्थायित्व, checkpoint से फिर शुरू, कॉन्टेक्स्ट कम्प्रेशन, स्वचालित सेशन शीर्षक, ब्रांच रीवाइंड, checkpoint और पूरे टर्न का undo।
-   सेशन पूर्ण-पाठ खोज: shadow index + size/mtime इन्क्रीमेंट, शून्य मॉडल कॉल, सेशन के पार सीधे जंप।
-   Git वर्कस्पेस: प्रति सेशन worktree (स्वतंत्र checkout + ब्रांच + `refs/meowcode-backup/` बैकअप ref, `node_modules` मूल डायरेक्टरी से लिंक); ब्रांच बदलना, commit, इतिहास और प्रति-फ़ाइल diff साइडबार में।
-   एक्सपोर्ट: सेशन HTML या Markdown में एक्सपोर्ट।
-   प्रोजेक्ट निर्देश: वर्कस्पेस रूट और `.meowcode/AGENTS.md` अपने आप प्रोजेक्ट-स्तरीय मार्गदर्शन के रूप में पढ़े जाते हैं।

**टोकन दक्षता**

-   सर्वर-साइड नेटिव कम्प्रेशन (Anthropic `compact_20260112` / OpenAI `/responses/compact`)।
-   लोकल सारांश के दो रास्ते, prefix cache का पुन: उपयोग।
-   टूल आउटपुट की तीन-स्तरीय गवर्नेंस: निकालना / सिरा-अंत काटना / मॉडल सारांश।
-   प्रति अनुरोध आउटपुट बजट पूर्व-जाँच, वास्तविक उपयोग एंकर के अनुसार `max_tokens` कसना।
-   PTC `run_code`: लेखन और कमांड अभी भी host अनुमोदन से गुज़रते हैं।
-   MCP schema हल्का करना और 8k बजट (नाम रखें, स्तर अनुसार विवरण काटें)।
-   पढ़े गए रेंज का यूनियन शॉर्ट-सर्किट और टर्न के पार परिणाम डीडुप्लिकेशन; पढ़े गए रेंज टर्न के साथ सेव होते हैं, रीस्टार्ट के बाद भी "पढ़ा और नहीं बदला" दोबारा पढ़ना शॉर्ट-सर्किट होता है।
-   कम्प्रेशन के बाद "कौन सी फ़ाइलें बदलीं" और शुद्ध जोड़/हटाई पंक्तियाँ भरना, ताकि कम्प्रेशन के बाद दोबारा खोज कम हो।
-   सारांश विफलता पर शून्य-मॉडल fallback और लगातार विफलता पर सर्किट ब्रेकर।
-   लाइव उपयोग: इनपुट / आउटपुट / cache पढ़ना / cache लिखना / हिट दर अलग-अलग; एक ही राउंड की कई रिपोर्ट जोड़ने के बजाय `roundId` से बदली जाती हैं।

**डेस्कटॉप एकीकरण**

-   बिल्ट-इन टर्मिनल (node-pty), ब्राउज़र पैनल, फ़ाइल प्रीव्यू, plugin UI पैनल, प्लान पैनल, सबएजेंट पैनल, दाएँ साइडबार में ज़रूरत अनुसार बदलें।
-   मल्टी-प्रोजेक्ट वर्कस्पेस स्विचिंग; सेटिंग्स में मॉडल व प्रोवाइडर, अनुमोदन, सैंडबॉक्स, Hooks, प्रोजेक्ट नियम, मेमोरी, self-learning, Worktree, appearance, शॉर्टकट, डेटा लोकेशन और आर्काइव।
-   टाइटलबार घोषणाएँ: अपडेट समाचार लोगो के दाईं ओर, क्लिक पर पूरा; बंद करने की स्थिति announcement id से दर्ज, नई घोषणा पर ही फिर दिखेगी।
-   रूप: 6 रंग योजनाएँ (Classic / Lava Orange / Bee Yellow / Mint Green / Parchment / Harmony Blue) × light / dark / system; 11 UI भाषाएँ।
-   कस्टम बैकग्राउंड: पैनलों के नीचे इमेज या वीडियो, opacity / brightness / blur और पैनल opacity समायोज्य; वीडियो म्यूट लूप, मीडिया `meow-media://` प्रोटोकॉल से Range स्ट्रीमिंग।
-   ट्रे सेशन, सिस्टम सूचनाएँ, स्वचालित अपडेट जाँच और डाउनलोड।
-   साइड चैट `Ctrl+Alt+S`, फ़ाइल क्विक ओपन `Ctrl+P`, टर्मिनल `` Ctrl+` ``।
-   इमेज इनपुट: उपयोगकर्ता अटैचमेंट और स्क्रीनशॉट, कॉन्फ़िगर किए गए मॉडल की इनपुट मोडैलिटी पर निर्भर।

**प्लगइन और स्किल**

-   प्रोसेस के अंदर TypeScript plugin, MCP क्लाइंट, Markdown कमांड और `SKILL.md` स्किल; डायरेक्टरी `<workspace>/.meowcode/` और ग्लोबल `~/.meowcode/`, प्रोजेक्ट स्तर उपयोगकर्ता स्तर को ओवरराइड करता है।
-   बिल्ट-इन मार्केटप्लेस 186 प्रविष्टियाँ (मार्केटप्लेस अपडेट के साथ): 168 स्किल / 8 plugin / 10 MCP, आधिकारिक बिल्ट-इन और Trae, ZCode, Codex, DSH, Metis जैसे स्रोतों को जोड़ता है।
-   तृतीय-पक्ष स्रोत ClawHub और SkillHub: पेजिनेशन, आइकन, डाउनलोड संख्या; एक स्रोत की विफलता केवल "अस्थायी रूप से अनुपलब्ध" दिखाती है, सूची नहीं टूटती; सामुदायिक सबमिशन और लोकल मैनुअल इम्पोर्ट भी।
-   वन-क्लिक कनेक्शन: GitHub / Gitee / GitCode OAuth, सामुदायिक सबमिशन और Git प्लेटफ़ॉर्म क्रेडेंशियल के लिए; खुद का ऐप बनाने या Client ID भरने की ज़रूरत नहीं।
-   तीन बिल्ट-इन plugin: `computer-control` (कंप्यूटर नियंत्रण), `claude-code-hooks` (Claude Code hooks कॉन्फ़िग को MeowCode hook में बदलता है ताकि CC इकोसिस्टम स्क्रिप्ट कम से कम बदलाव में चलें) और `extension-authoring` (`create_skill` / `create_plugin`, agent नई क्षमता को सीधे इंस्टॉल स्किल या plugin बनाता है; plugin लिखने से पहले अनुमोदन)।

**डेटा इम्पोर्ट**

-   Qoder (चीन / अंतरराष्ट्रीय), WorkBuddy (चीन / अंतरराष्ट्रीय), ZCode, opencode, DSH, Codex से MCP कनेक्टर, मेमोरी, स्किल और सेशन इतिहास इम्पोर्ट।
-   स्रोत ऐप डेटा read-only; समान नाम / ID पहले से हों तो छोड़ दिए जाते हैं; `plan → apply` दो-चरणीय, डेस्कटॉप पर प्रति आइटम प्रगति।

**self-learning (प्रयोगात्मक)**

self-learning मॉडल का फाइन-ट्यूनिंग नहीं है। यह हर टर्न के सत्यापित अनुभव को लोकल, समीक्षा योग्य आर्टिफ़ैक्ट में बदलता है और आगे के सेशन में ज़रूरत पर याद करता है। सब कुछ Markdown/JSON है, कभी भी देखा, बदला या हटाया जा सकता है।

-   **डिफ़ॉल्ट बंद।** "सेटिंग्स → self-learning" में चालू करें, या स्टार्ट पर `MEOWCODE_SELF_LEARNING=1` सेट करें। चालू होने पर हर टर्न के अंत में समीक्षा होती है और दोबारा उपयोगी अनुभव जमा होते हैं।
-   **पहले निरीक्षण, फिर सीखना**: केवल उपयोगकर्ता सुधार, स्पष्ट रूप से याद रखने का अनुरोध, एक ही कमांड की बार-बार विफलता, विफलता के बाद रिकवरी, या घने टूल उपयोग वाले टर्न सीखना शुरू करते हैं; सामान्य टर्न सीखने वाले मॉडल को भी नहीं बुलाते, लागत नियंत्रित रहती है।
-   **चार प्रकार के आर्टिफ़ैक्ट**: उपयोगकर्ता प्रोफ़ाइल (संवाद शैली / कठोरता / स्वायत्तता / कोडिंग शैली / टूलचेन / क्षेत्र), ट्रिगर वाले प्रोजेक्ट अनुभव, दोबारा उपयोगी `SKILL.md` स्किल, और केवल दर्ज होने वाले कभी न चलने वाले workflow सुझाव।
-   **परीक्षण अवधि**: नई प्रविष्टियाँ `tentative`; 3 बार मदद करके बिना नुकसान के `active` बनती हैं, 2 बार नुकसान पर `retired` हो जाती हैं (फ़ाइल रहती है, याद नहीं की जाती)। 15% टर्न नियंत्रण समूह हैं ताकि शोर को अनुभव न समझा जाए।
-   **ज़रूरत पर याद करना**: उपयोगकर्ता प्रोफ़ाइल हर सेशन में system में जाता है; प्रोजेक्ट अनुभव केवल कमांड, त्रुटि, कीवर्ड या फ़ाइल पैटर्न मिलने पर टर्न के अंत में जुड़ते हैं; स्किल इंडेक्स स्थायी रहता है और मॉडल ज़रूरत पर पूरा पाठ पढ़ता है। इससे हर टर्न प्रॉम्प्ट दोबारा नहीं लिखा जाता और prefix cache नहीं टूटता।
-   **सुरक्षा सीमा**: आर्टिफ़ैक्ट केवल Markdown और अपना JSON हो सकते हैं; चलने योग्य टूल, hook या कॉन्फ़िगरेशन कभी नहीं बनते। पाथ आउट-ऑफ़-बाउंड, कंट्रोल-प्लेन टूल, सत्यापन बायपास, कॉन्फ़िग फ़ाइलें और सीक्रेट गार्ड द्वारा अस्वीकार या मास्क होते हैं।
-   **ऑडिट और रोलबैक**: हर सीख `helped/hurt` लेजर और `journal.jsonl` में दर्ज होती है, ओवरराइट से पहले इतिहास snapshot सेव होता है; सेटिंग्स से स्किल रोलबैक, परीक्षण अवधि में वापस, हटाना या "अभी समेटें" से नज़दीकी अनुभव मिलाना संभव।
-   **लागत और सर्किट ब्रेकर**: सीखने के अनुरोध single-flight, प्रतिदिन अधिकतम 40 मॉडल कॉल, सीखी स्किल अधिकतम 20; किसी भी चरण की विफलता चुपचाप degrade होती है, मौजूदा बातचीत पर असर नहीं।
-   **स्थान**: क्रॉस-प्रोजेक्ट आर्टिफ़ैक्ट `~/.meowcode/learning/`, प्रोजेक्ट आर्टिफ़ैक्ट `<workspace>/.meowcode/learning/`, प्रोजेक्ट स्तर प्राथमिक; `profile.json`, `guidelines.json`, `skills/`, `ledger.json` आदि सीधे देख व बैकअप कर सकते हैं।

## आर्किटेक्चर

### ऑर्केस्ट्रेशन विज़ुअलाइज़ेशन

![](./assets/agent-architecture.webp)

Agent आर्किटेक्चर एडिटर

मुख्य agent और सबएजेंट के संबंध, स्तर (T0 / T1 / T2), गेट शर्तें, उपलब्ध टूल और सिस्टम प्रॉम्प्ट सभी संपादन योग्य नोड हैं। सेव करते ही लागू, कोड बदलने या दोबारा कम्पाइल करने की ज़रूरत नहीं।

### रनटाइम प्रोसेस

```
┌─────────────────────── Electron डेस्कटॉप (desktop/) ────────────────────┐
│  React रेंडरर (Vite)  ◀──── IPC ────▶  मुख्य प्रोसेस (main.cjs)         │
│  सेशन · अनुमोदन diff · टर्मिनल · ब्राउज़र · Git · मार्केटप्लेस · सेटिंग्स │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ HTTP + SSE (मुख्य प्रोसेस रिले करता है)
┌──────────────────────────────────▼───────────────────────────────────────┐
│  meow-agent-server (Rust, meowcode-rs/, 127.0.0.1:रैंडम पोर्ट)           │
│  टर्न लूप · टूल · अनुमोदन · कॉन्टेक्स्ट कम्प्रेशन · कैश · सेशन · Git · LSP · मार्केटप्लेस │
└──────────┬───────────────────────────────────────────┬───────────────────┘
           │ तीन नेटवर्क प्रोटोकॉल                      │ stdin peer + लूपबैक HTTP
           ▼                                           ▼
  Anthropic Messages                          plugin-host (Node)
  OpenAI Chat Completions                     plugin rpc · डायनामिक टूल ब्रिज · plugin की मेमोरी स्थिति
  OpenAI Responses                            (src/plugin-host, मुख्य प्रोसेस द्वारा शुरू)
```

## बेंचमार्क

वही "फ्रंटएंड + बैकएंड समग्र बग फ़िक्स" कार्य, छह agents एक ही मॉडल (DeepSeek-V4.1-Flash-1017, thinking intensity Max, 1M कॉन्टेक्स्ट) पर:

![चार्ट](assets/benchmark-token-cache.webp)

-   **कुल टोकन**: 5,123,379 — DeepSeek Harness से अधिकतम 61.36% कम।
    
-   **कैश हिट दर**: 98.67% — कम टोकन उपयोग के साथ दूसरा स्थान।
    
    \*गैर-आधिकारिक बेंचमार्क, केवल संदर्भ के लिए।

## त्वरित शुरुआत

Windows 10/11 x64, Node.js 20+, pnpm और Rust 1.85+ (edition 2024) चाहिए।

```powershell
pnpm install
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
```

`dev:desktop` केवल Vite और Electron शुरू करता है, Rust सर्वर नहीं बनाता। Rust बदलने के बाद ऊपर का `cargo` कमांड फिर चलाएँ और डेस्कटॉप ऐप पूरी तरह रीस्टार्ट करें।

पहली बार शुरू करने पर सेटिंग्स में प्रोवाइडर API Key और मॉडल सूची भरें। कुंजियाँ लोकल सेटिंग्स में एन्क्रिप्ट होकर रहती हैं; agent सर्वर उन्हें केवल मेमोरी में उपयोग करता है।

## सामान्य स्क्रिप्ट

| कमांड | विवरण |
| --- | --- |
| `pnpm dev:desktop` | डेस्कटॉप डेवलपमेंट वातावरण शुरू (Vite + Electron; पहले plugin host और Rust सर्वर बनाएँ) |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | Agent सर्वर बनाएँ → `meowcode-rs/target/release/meow-agent-server(.exe)` |
| `pnpm build:agent` | plugin host कम्पाइल (TSC) → `dist/plugin-host/` |
| `pnpm build` | plugin host कम्पाइल और डेस्कटॉप रेंडरर बनाएँ (Rust नहीं) |
| `pnpm test` | vitest यूनिट टेस्ट (Node तरफ़) |
| `cargo test -p meow-server -p meow-core` | Rust सर्वर और टर्न कोर टेस्ट (crate अनुसार बाँट सकते हैं) |
| `pnpm lint` | `src` और `desktop/src` पर oxlint |
| `pnpm package` | बिल्ड (Rust सर्वर और ऑडियो हेल्पर सहित) और Windows x64 NSIS इंस्टॉलर पैकेज (वैकल्पिक; आधिकारिक Inno Setup, "पैकेजिंग" देखें) |
| `pnpm package:msix` | Microsoft Store MSIX बनाएँ (अनसाइन्ड, आउटपुट `desktop/release`) |
| `pnpm test:release` | पैकेजिंग के बाद रिलीज़ स्मोक: केवल Rust सर्वर + पतला plugin host, बिज़नेस रूट जाँच |
| `pnpm test:msix` | नवीनतम MSIX को लोकल साइन और साइडलोड (साइन + सर्टिफ़िकेट ट्रस्ट + इंस्टॉल + लॉन्च) |
| `pnpm make:msix-assets` | `resources/icon.png` से Store टाइल इमेज दोबारा बनाएँ |

## पैकेजिंग

दोनों रिलीज़ मार्ग release बिल्ड से शुरू होते हैं; कमांड रिपॉज़िटरी रूट पर चलाएँ:

```powershell
pnpm build
```

electron-builder का `beforePack` पहले `cargo build --release` चलाकर Rust सर्वर (ऑडियो हेल्पर सहित) इंस्टॉलर में रखता है; बिल्ड मशीन पर Rust 1.85+ चाहिए।

### सामान्य बिल्ड (Inno Setup)

```powershell
# 1. अनपैकेज्ड डायरेक्टरी बनाएँ (अंदर plugin host deploy, Rust बिल्ड और पैकेजिंग स्मोक)
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --dir

# 2. Inno Setup से इंस्टॉलर कम्पाइल करें (ISCC अपने आप खोजा जाता है; PATH में हो तो ISCC.exe installer.iss)
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
  $iscc = Get-ChildItem "$env:ProgramFiles\Inno Setup *\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup *\ISCC.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
& $iscc installer.iss
```

-   इनपुट: `desktop\release\win-unpacked\`
-   आउटपुट: `installer-output\MeowCode-<version>-setup.exe`
-   वर्ज़न `win-unpacked\MeowCode.exe` से पढ़ा जाता है, `desktop/package.json` का `version` तय करता है
-   विज़ार्ड साइड इमेज: `resources\installer-wizard-<dpi>.png` (DPI स्तर अनुसार कई, साथ में `-small-` ऊपर-दाएँ); आइकन बदलने पर `node scripts/make-installer-assets.mjs` चलाएँ

### Microsoft Store बिल्ड (MSIX)

```powershell
pnpm --filter @meowcode/desktop exec electron-builder --win --x64 --config electron-builder.msix.config.cjs
```

-   आउटपुट: `desktop\release\MeowCode-<version>-x64.msix`, **अनसाइन्ड** Partner Center पर अपलोड; Store दाखिले पर फिर साइन करता है
-   Store पहचान `desktop/electron-builder.msix.config.cjs` में; दूसरे उत्पाद के लिए `MEOWCODE_MSIX_IDENTITY_NAME`, `MEOWCODE_MSIX_PUBLISHER`, `MEOWCODE_MSIX_PUBLISHER_DISPLAY_NAME` से ओवरराइड
-   लोकल साइडलोड टेस्ट: `pnpm test:msix`; लोगो बदलने पर पहले `pnpm make:msix-assets`
-   Store revision 0 चाहता है (वर्ज़न अपने आप `x.y.z.0`); नया वर्ज़न `desktop/package.json` का `version` बदलें

## डायरेक्टरी संरचना

```
meowcode-rs     Agent सर्वर: 37 Rust crates (टर्न, टूल, स्टोरेज, provider, Git, LSP, सैंडबॉक्स, मार्केटप्लेस)
src/plugin-host पतला Node plugin host: plugin rpc, डायनामिक टूल ब्रिज, plugin की मेमोरी स्थिति
src/plugins     plugin लोडिंग, MCP क्लाइंट, कमांड और स्किल, बिल्ट-इन plugin
src/server      plugin host द्वारा साझा extension और मार्केटप्लेस स्टोरेज
desktop         Electron ऐप: React रेंडरर, मुख्य प्रोसेस, टर्मिनल, ब्राउज़र/कंप्यूटर नियंत्रण host
resources/marketplace  बिल्ट-इन मार्केटप्लेस संसाधन: स्किल, plugin, MCP मैनिफ़ेस्ट, आइकन
scripts         बिल्ड, आइकन जनरेशन, मार्केटप्लेस और E2E जाँच
docs            आर्किटेक्चर, माइग्रेशन नोट्स, संदर्भ दस्तावेज़
assets          README स्क्रीनशॉट और चित्र
```

## Agent Server एनवायरनमेंट वेरिएबल

| वेरिएबल | विवरण |
| --- | --- |
| `MEOWCODE_PROVIDERS` | प्रोवाइडर कॉन्फ़िग JSON (डेस्कटॉप इंजेक्ट करता है; Rust प्रोसेस मेमोरी में रखता है, डिस्क पर नहीं) |
| `MEOWCODE_SERVER_TOKEN` | लोकल सर्वर ऑथ टोकन (आवश्यक; डेस्कटॉप हर बार रैंडम बनाता है) |
| `MEOWCODE_SESSIONS_DIR` | सेशन स्टोरेज डायरेक्टरी (आवश्यक; डेस्कटॉप डिफ़ॉल्ट `%APPDATA%\MeowCode\agent\sessions`) |
| `MEOWCODE_WORKSPACE` | डिफ़ॉल्ट वर्कस्पेस डायरेक्टरी |
| `MEOWCODE_HOME_DIR` | ऐप डेटा रूट (डिफ़ॉल्ट उपयोगकर्ता होम); मेमोरी / स्किल / plugin यहाँ |
| `MEOWCODE_SERVER_PORT` | सर्वर लिसन पोर्ट, डिफ़ॉल्ट रैंडम |
| `MEOWCODE_SELF_LEARNING` | self-learning स्विच, `1` / `true` / `on` से चालू; डिफ़ॉल्ट बंद |
| `MEOWCODE_CC_HOOKS_SCOPE` | Claude Code hooks स्कोप: डिफ़ॉल्ट केवल user स्तर (`user=true`, `workspace=false`) |
| `MEOWCODE_HOOKS_RUN_MODE` | hooks रन मोड: `auto` सीधे / `ask` हर बार पूछें |

## सुरक्षा

-   API Key डेस्कटॉप में एन्क्रिप्ट होकर सेव (`safeStorage`), और केवल एनवायरनमेंट वेरिएबल से agent server में जाती हैं; सर्वर उन्हें मेमोरी में रखता है, डिस्क पर नहीं लिखता। `run_command` डिफ़ॉल्ट रूप से संवेदनशील एनवायरनमेंट वेरिएबल फ़िल्टर करता है ताकि मॉडल सबप्रोसेस से कुंजियाँ वापस न पढ़ सके।
-   फ़ाइल लिखना और कमांड चलाना डिफ़ॉल्ट रूप से अनुमोदन चाहता है; केवल `full` मोड वर्कस्पेस के बाहर पढ़/लिख सकता है।
-   ब्राउज़र host, कंप्यूटर नियंत्रण host और बैकग्राउंड job host सभी केवल `127.0.0.1` पर सुनते हैं और रैंडम token से अनुरोध जाँचते हैं।
-   कंप्यूटर नियंत्रण plugin चालू करना अनुमति माना जाता है; हर क्रिया पर अलग अनुमोदन नहीं। ज़रूरत न हो तो plugin पेज से बंद करें।
-   तृतीय-पक्ष मार्केटप्लेस के स्किल और plugin मनमाना कोड हैं; इंस्टॉल से पहले स्रोत जाँचें।
-   सेशन और क्रेडेंशियल डेटा केवल लोकल रहते हैं।

## योगदान

Issue और PR का स्वागत है। पूरा प्रक्रिया, कोड मैप और commit नियम [CONTRIBUTING.md](./CONTRIBUTING.md) में; प्रश्न व सहायता [SUPPORT.md](./SUPPORT.md), सुरक्षा [SECURITY.md](./SECURITY.md), सामुदायिक नियम [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)।

सबमिट से पहले ये जाँच पूरी करें:

```powershell
pnpm lint
pnpm build:agent
pnpm --filter @meowcode/desktop typecheck
pnpm test
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
cargo test -p meow-server -p meow-core -p meow-git
```

## लाइसेंस

यह प्रोजेक्ट **GNU General Public License v3.0 or later** के अंतर्गत जारी है; पूरा पाठ [LICENSE](./LICENSE) में।

आप सॉफ़्टवेयर का स्वतंत्र रूप से उपयोग, संशोधन और वितरण कर सकते हैं (व्यावसायिक सहित), लेकिन **संशोधित संस्करण भी GPL-3.0 के अंतर्गत ओपन सोर्स होने चाहिए** और कॉपीराइट व लाइसेंस सूचनाएँ बनी रहनी चाहिए। सॉफ़्टवेयर "जैसा है" प्रदान किया गया है, किसी भी प्रकार की वारंटी के बिना।

## Star History

<a href="https://www.star-history.com/?repos=muliusama%2Fmeowcode&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=muliusama/meowcode&type=date&legend=top-left" />
 </picture>
</a>
