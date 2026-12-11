//! 斜杠命令展开的磁盘行为：`<workspace>/.meowcode/commands/*.md` 的发现、frontmatter、
//! 同名优先级，以及插件命令的回退（↔ `src/plugins/commands.ts` 的 `loadCommandIndex`）。
//!
//! 不起 HTTP：直接调 [`meow_server::slash_commands::resolve`] / `expand_prompt`。
//! 每个用例一个临时目录，`Drop` 时清掉。

use std::fs;
use std::path::{Path, PathBuf};

use meow_server::slash_commands::{
    NoPluginCommands, PLUGIN_COMMAND_PREFIX, expand_prompt, resolve, split_plugin_command_prompt,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("meow-slash-commands-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("workspace")).expect("workspace");
        fs::create_dir_all(root.join("home")).expect("home");
        Self { root }
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn project(&self, file: &str, raw: &str) {
        write_command(&self.workspace(), file, raw);
    }

    fn user(&self, file: &str, raw: &str) {
        write_command(&self.home(), file, raw);
    }

    fn resolve(&self, line: &str) -> Result<Option<String>, String> {
        resolve(line, &self.workspace(), &self.home(), &NoPluginCommands)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_command(root: &Path, file: &str, raw: &str) {
    let dir = root.join(".meowcode").join("commands");
    fs::create_dir_all(&dir).expect("commands dir");
    fs::write(dir.join(file), raw).expect("write command file");
}

#[test]
fn resolves_project_and_user_commands() {
    let fixture = Fixture::new("both-roots");
    fixture.project("deploy.md", "Deploy the project");
    fixture.user("review.md", "Review the diff");

    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("Deploy the project")
    );
    assert_eq!(
        fixture.resolve("/review").unwrap().as_deref(),
        Some("Review the diff")
    );
}

#[test]
fn project_command_wins_over_user_command_with_the_same_name() {
    let fixture = Fixture::new("same-name");
    fixture.project("deploy.md", "project body");
    fixture.user("deploy.md", "user body");

    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("project body")
    );
}

#[test]
fn missing_command_directories_are_ignored() {
    let fixture = Fixture::new("empty");
    assert_eq!(fixture.resolve("/deploy"), Ok(None));
    assert_eq!(fixture.resolve("plain text"), Ok(None));
}

#[test]
fn frontmatter_is_stripped_from_the_body() {
    let fixture = Fixture::new("frontmatter");
    fixture.project(
        "deploy.md",
        "---\ndescription: Deploy the app\nauthor: someone\n---\nDeploy it now.\n",
    );
    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("Deploy it now.")
    );
}

#[test]
fn frontmatter_variants_parse_like_the_node_parser() {
    let fixture = Fixture::new("frontmatter-variants");
    // 引号包起来的 description 与大小写不同的键：解析器都要能吃下，正文照常
    fixture.project(
        "quoted.md",
        "---\nDescription: \"Deploy the app\"\n---\nQuoted body",
    );
    // CRLF：先归一成 \n，正文的多行原样保留
    fixture.project(
        "crlf.md",
        "---\r\ndescription: x\r\n---\r\nLine one\r\nLine two\r\n",
    );
    // 没有闭合的 `---`：整份文件当正文（trim 后）
    fixture.project("unclosed.md", "---\ndescription: x\nStill body");
    // 闭合符后面紧跟正文（没有换行）：`\n---` 之后的部分从 `\n` 开始剥
    fixture.project("tight.md", "---\ndescription: x\n---Body");

    assert_eq!(
        fixture.resolve("/quoted").unwrap().as_deref(),
        Some("Quoted body")
    );
    assert_eq!(
        fixture.resolve("/crlf").unwrap().as_deref(),
        Some("Line one\nLine two")
    );
    assert_eq!(
        fixture.resolve("/unclosed").unwrap().as_deref(),
        Some("---\ndescription: x\nStill body")
    );
    assert_eq!(fixture.resolve("/tight").unwrap().as_deref(), Some("Body"));
}

#[test]
fn empty_body_files_are_skipped() {
    let fixture = Fixture::new("empty-body");
    fixture.project("frontmatter-only.md", "---\ndescription: nothing\n---\n");
    fixture.project("blank.md", "\n\n   \n");
    fixture.project("real.md", "Real body");

    assert_eq!(fixture.resolve("/frontmatter-only"), Ok(None));
    assert_eq!(fixture.resolve("/blank"), Ok(None));
    assert_eq!(
        fixture.resolve("/real").unwrap().as_deref(),
        Some("Real body")
    );
}

#[test]
fn non_markdown_files_and_directories_are_skipped() {
    let fixture = Fixture::new("skip-non-md");
    fixture.project("notes.txt", "not a command");
    fixture.project("deploy.md", "Deploy body");
    let dir = fixture
        .workspace()
        .join(".meowcode")
        .join("commands")
        .join("folder.md");
    fs::create_dir_all(&dir).expect("directory named like a command");

    assert_eq!(fixture.resolve("/notes"), Ok(None));
    assert_eq!(fixture.resolve("/folder"), Ok(None));
    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("Deploy body")
    );
}

#[test]
fn uppercase_extension_is_discovered_and_the_name_keeps_its_case() {
    let fixture = Fixture::new("uppercase-ext");
    fixture.project("Deploy.MD", "Upper extension");

    assert_eq!(
        fixture.resolve("/Deploy").unwrap().as_deref(),
        Some("Upper extension")
    );
    assert_eq!(fixture.resolve("/deploy"), Ok(None));
}

#[test]
fn unicode_command_names_resolve() {
    let fixture = Fixture::new("unicode-name");
    fixture.project("部署.md", "部署到 $ARGUMENTS");

    assert_eq!(
        fixture.resolve("/部署 prod").unwrap().as_deref(),
        Some("部署到 prod")
    );
}

#[test]
fn command_names_are_case_sensitive() {
    let fixture = Fixture::new("case");
    // Windows 的文件系统大小写不敏感：同时放 `Deploy.md` / `deploy.md` 会互相覆盖。
    fixture.project("Deploy.md", "cased body");

    assert_eq!(
        fixture.resolve("/Deploy").unwrap().as_deref(),
        Some("cased body")
    );
    assert_eq!(fixture.resolve("/deploy"), Ok(None));
    assert_eq!(fixture.resolve("/DEPLOY"), Ok(None));
}

#[test]
fn arguments_follow_the_node_template_rules() {
    let fixture = Fixture::new("arguments");
    fixture.project("deploy.md", "Deploy $ARGUMENTS twice: $ARGUMENTS");
    fixture.project("plain.md", "Plain body");

    assert_eq!(
        fixture.resolve("/deploy  prod  ").unwrap().as_deref(),
        Some("Deploy prod twice: prod")
    );
    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("Deploy  twice: ")
    );
    assert_eq!(
        fixture.resolve("/plain").unwrap().as_deref(),
        Some("Plain body")
    );
    assert_eq!(
        fixture.resolve("/plain  extra  ").unwrap().as_deref(),
        Some("Plain body\n\nArguments: extra")
    );
}

#[test]
fn multiline_bodies_and_arguments_survive() {
    let fixture = Fixture::new("multiline");
    fixture.project("review.md", "First line\n\nSecond line\nThird line");

    assert_eq!(
        fixture.resolve("/review").unwrap().as_deref(),
        Some("First line\n\nSecond line\nThird line")
    );
    assert_eq!(
        fixture.resolve("/review a\nb").unwrap().as_deref(),
        Some("First line\n\nSecond line\nThird line\n\nArguments: a\nb")
    );
}

#[test]
fn whitespace_only_slash_commands_do_not_match() {
    let fixture = Fixture::new("blank-name");
    fixture.project("deploy.md", "body");

    assert_eq!(fixture.resolve("/"), Ok(None));
    assert_eq!(fixture.resolve("/   "), Ok(None));
    assert_eq!(fixture.resolve("  /  deploy"), Ok(None));
}

#[test]
fn plugin_command_runs_only_when_no_markdown_command_matches() {
    let fixture = Fixture::new("plugin");
    fixture.project("deploy.md", "from markdown");
    let plugins = |name: &str, args: &str| -> Result<Option<String>, String> {
        Ok(Some(format!("plugin {name} args=[{args}]")))
    };

    // 模板里没有 `$ARGUMENTS` 时参数追加成第二段（`commands.ts:56-62`）
    assert_eq!(
        resolve("/deploy x", &fixture.workspace(), &fixture.home(), &plugins)
            .unwrap()
            .as_deref(),
        Some(
            "from markdown

Arguments: x"
        )
    );
    assert_eq!(
        resolve("/deploy", &fixture.workspace(), &fixture.home(), &plugins)
            .unwrap()
            .as_deref(),
        Some("from markdown")
    );
    assert_eq!(
        resolve(
            "/other  x ",
            &fixture.workspace(),
            &fixture.home(),
            &plugins
        )
        .unwrap()
        .as_deref(),
        Some("plugin other args=[ x ]")
    );
}

#[test]
fn plugin_errors_are_propagated_from_resolve() {
    let fixture = Fixture::new("plugin-error");
    let plugins = |_name: &str, _args: &str| -> Result<Option<String>, String> {
        Err("handler threw".to_owned())
    };

    assert_eq!(
        resolve("/deploy", &fixture.workspace(), &fixture.home(), &plugins),
        Err("handler threw".to_owned())
    );
    assert_eq!(
        expand_prompt(
            "/deploy now",
            &fixture.workspace(),
            &fixture.home(),
            &plugins
        ),
        "/deploy now"
    );
}

#[test]
fn plugin_chip_header_is_restored_after_expansion() {
    let fixture = Fixture::new("chip");
    fixture.project("deploy.md", "Deploy $ARGUMENTS");

    let text = format!("{PLUGIN_COMMAND_PREFIX}部署 · plugin-deploy · deploy\n\n/deploy prod");
    let chip = split_plugin_command_prompt(&text).expect("chip");
    assert_eq!(chip.header, "【插件命令】部署 · plugin-deploy · deploy");
    assert_eq!(chip.command_text, "/deploy prod");
    // Node：`${pluginCommand.header}\n\n${expanded}`
    assert_eq!(
        expand_prompt(
            &text,
            &fixture.workspace(),
            &fixture.home(),
            &NoPluginCommands
        ),
        "【插件命令】部署 · plugin-deploy · deploy\n\nDeploy prod"
    );
}

#[test]
fn chip_with_extra_lines_is_not_treated_as_a_command() {
    let fixture = Fixture::new("chip-extra");
    fixture.project("deploy.md", "Deploy body");

    // 首行之后的第一段不是以 `/` 开头（附件行）：Node 的 split 返回 null，整条消息按原文发送
    let text = "【插件命令】部署 · p · deploy\n【附件】b.log · D:/logs/b.log\n\n/deploy now";
    assert_eq!(
        expand_prompt(
            text,
            &fixture.workspace(),
            &fixture.home(),
            &NoPluginCommands
        ),
        text
    );
}

#[test]
fn plain_text_without_a_slash_is_returned_unchanged() {
    let fixture = Fixture::new("plain");
    fixture.project("deploy.md", "Deploy body");

    assert_eq!(
        expand_prompt(
            "please deploy this",
            &fixture.workspace(),
            &fixture.home(),
            &NoPluginCommands
        ),
        "please deploy this"
    );
    assert_eq!(
        expand_prompt(
            "/nope",
            &fixture.workspace(),
            &fixture.home(),
            &NoPluginCommands
        ),
        "/nope"
    );
}

#[test]
fn resolve_re_reads_the_commands_directory_on_every_call() {
    let fixture = Fixture::new("re-read");
    assert_eq!(fixture.resolve("/deploy"), Ok(None));

    fixture.project("deploy.md", "Added later");
    assert_eq!(
        fixture.resolve("/deploy").unwrap().as_deref(),
        Some("Added later")
    );
}
