//! 每工具契约（对齐 `src/agent/tool-contract.ts`）。
//!
//! 契约是「声明」：并行判定以本表为准（只有 `readOnly && parallelSafe` 才进并发批），
//! 入参门禁由 `args` 声明。**未知工具 / 动态工具缺省一律串行**，也不做字段校验——
//! 新工具没写进这张表就等于「任何参数都能过」，这一点靠 code review 与覆盖清单兜住。

use serde::Serialize;

/// 副作用范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolSideEffects {
    None,
    Workspace,
    Network,
    System,
}

/// 必填字段：`required` 要求是字符串，`nonEmpty` 在这之上再要求非空白。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolArgsSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
    #[serde(rename = "nonEmpty", skip_serializing_if = "Option::is_none")]
    pub non_empty: Option<Vec<String>>,
}

/// `ToolContract`。字段顺序即 `JSON.stringify` 的输出顺序。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolContract {
    #[serde(rename = "readOnly")]
    pub read_only: bool,
    #[serde(rename = "parallelSafe")]
    pub parallel_safe: bool,
    #[serde(rename = "sideEffects")]
    pub side_effects: ToolSideEffects,
    #[serde(rename = "timeoutMs", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<ToolArgsSpec>,
}

/// `read_many` 单次最多几个文件；执行层与门禁层共用。
pub const READ_MANY_MAX_PATHS: usize = 12;

const READ_ONLY: ToolContract = ToolContract {
    read_only: true,
    parallel_safe: true,
    side_effects: ToolSideEffects::None,
    timeout_ms: None,
    args: None,
};

const READ_ONLY_NETWORK: ToolContract = ToolContract {
    read_only: true,
    parallel_safe: true,
    side_effects: ToolSideEffects::Network,
    timeout_ms: None,
    args: None,
};

const MUTATING_WORKSPACE: ToolContract = ToolContract {
    read_only: false,
    parallel_safe: false,
    side_effects: ToolSideEffects::Workspace,
    timeout_ms: None,
    args: None,
};

const MUTATING_SYSTEM: ToolContract = ToolContract {
    read_only: false,
    parallel_safe: false,
    side_effects: ToolSideEffects::System,
    timeout_ms: None,
    args: None,
};

/// 只影响会话状态 / 等待用户，不触碰文件与网络。
const SESSION_ONLY: ToolContract = ToolContract {
    read_only: false,
    parallel_safe: false,
    side_effects: ToolSideEffects::None,
    timeout_ms: None,
    args: None,
};

fn with_args(base: &ToolContract, required: &[&str], non_empty: &[&str]) -> ToolContract {
    ToolContract {
        args: Some(ToolArgsSpec {
            required: (!required.is_empty())
                .then(|| required.iter().map(|name| (*name).to_owned()).collect()),
            non_empty: (!non_empty.is_empty())
                .then(|| non_empty.iter().map(|name| (*name).to_owned()).collect()),
        }),
        ..base.clone()
    }
}

/// `BUILTIN_TOOL_CONTRACTS`：顺序与 Node 的对象字面量一致（契约按序列化串比对）。
pub fn builtin_tool_contracts() -> Vec<(&'static str, ToolContract)> {
    vec![
        ("list_dir", READ_ONLY),
        ("read_file", with_args(&READ_ONLY, &["path"], &["path"])),
        ("read_many", READ_ONLY),
        ("read_video", READ_ONLY),
        ("show_video", with_args(&READ_ONLY, &["path"], &["path"])),
        ("glob", with_args(&READ_ONLY, &["pattern"], &["pattern"])),
        ("grep", with_args(&READ_ONLY, &["pattern"], &["pattern"])),
        ("tool_search", READ_ONLY),
        (
            "context_status",
            ToolContract {
                parallel_safe: false,
                ..READ_ONLY
            },
        ),
        ("diagnostics", READ_ONLY),
        ("memory_read", READ_ONLY),
        ("session_search", READ_ONLY),
        (
            "web_search",
            with_args(&READ_ONLY_NETWORK, &["query"], &["query"]),
        ),
        (
            "web_fetch",
            with_args(&READ_ONLY_NETWORK, &["url"], &["url"]),
        ),
        // run_code 不是只读：vm 里的 meow 桥可以 write/edit/multiEdit/run
        (
            "run_code",
            with_args(&MUTATING_WORKSPACE, &["code"], &["code"]),
        ),
        (
            "write_file",
            with_args(&MUTATING_WORKSPACE, &["path", "content"], &["path"]),
        ),
        (
            "edit_file",
            with_args(
                &MUTATING_WORKSPACE,
                &["path", "oldString", "newString"],
                &["path", "oldString"],
            ),
        ),
        // multi_edit / read_many / task 的入参形态不是「一层字符串字段」，由 tool-input 单独校验
        ("multi_edit", MUTATING_WORKSPACE),
        (
            "delete_file",
            with_args(&MUTATING_WORKSPACE, &["path"], &["path"]),
        ),
        (
            "move_file",
            with_args(&MUTATING_WORKSPACE, &["from", "to"], &["from", "to"]),
        ),
        (
            "apply_patch",
            with_args(&MUTATING_WORKSPACE, &["patch"], &["patch"]),
        ),
        ("task", MUTATING_WORKSPACE),
        (
            "run_command",
            with_args(&MUTATING_SYSTEM, &["command"], &["command"]),
        ),
        ("job", with_args(&MUTATING_SYSTEM, &["action"], &["action"])),
        (
            "git",
            with_args(&MUTATING_WORKSPACE, &["action"], &["action"]),
        ),
        ("memory_write", MUTATING_SYSTEM),
        ("memory_delete", MUTATING_SYSTEM),
        ("update_plan", SESSION_ONLY),
        ("ask_user", SESSION_ONLY),
        (
            "admit",
            with_args(
                &SESSION_ONLY,
                &["tier", "task_shape"],
                &["tier", "task_shape"],
            ),
        ),
        // 浏览器工具操作的是同一个页面状态，必须串行
        (
            "browser_navigate",
            with_args(&MUTATING_SYSTEM, &["url"], &["url"]),
        ),
        ("browser_snapshot", MUTATING_SYSTEM),
        (
            "browser_click",
            with_args(&MUTATING_SYSTEM, &["ref"], &["ref"]),
        ),
        (
            "browser_type",
            with_args(&MUTATING_SYSTEM, &["text"], &["text"]),
        ),
        ("browser_screenshot", MUTATING_SYSTEM),
        ("browser_back", MUTATING_SYSTEM),
        ("browser_reload", MUTATING_SYSTEM),
        ("browser_preview", MUTATING_SYSTEM),
    ]
}

/// `builtinToolContract`
pub fn builtin_tool_contract(name: &str) -> Option<ToolContract> {
    builtin_tool_contracts()
        .into_iter()
        .find(|(key, _)| *key == name)
        .map(|(_, contract)| contract)
}

/// `builtinToolArgs`
pub fn builtin_tool_args(name: &str) -> Option<ToolArgsSpec> {
    builtin_tool_contract(name).and_then(|contract| contract.args)
}

/// `isParallelSafeContract`：必须同时声明只读与并发安全，缺一不可。
pub fn is_parallel_safe_contract(contract: Option<&ToolContract>) -> bool {
    contract.is_some_and(|contract| contract.read_only && contract.parallel_safe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_safety_needs_both_flags() {
        assert!(is_parallel_safe_contract(
            builtin_tool_contract("read_file").as_ref()
        ));
        assert!(!is_parallel_safe_contract(
            builtin_tool_contract("write_file").as_ref()
        ));
        // context_status 只读但显式不可并发
        assert!(!is_parallel_safe_contract(
            builtin_tool_contract("context_status").as_ref()
        ));
        // 未知工具缺省串行
        assert!(!is_parallel_safe_contract(
            builtin_tool_contract("nope").as_ref()
        ));
        assert!(!is_parallel_safe_contract(None));
    }

    #[test]
    fn args_specs_match_the_declared_fields() {
        let args = builtin_tool_args("edit_file").unwrap();
        assert_eq!(
            args.required.as_deref(),
            Some(
                [
                    "path".to_owned(),
                    "oldString".to_owned(),
                    "newString".to_owned()
                ]
                .as_slice()
            )
        );
        assert_eq!(
            args.non_empty.as_deref(),
            Some(["path".to_owned(), "oldString".to_owned()].as_slice())
        );
        assert!(builtin_tool_args("multi_edit").is_none());
    }

    #[test]
    fn read_many_limit_is_shared() {
        assert_eq!(READ_MANY_MAX_PATHS, 12);
    }
}
