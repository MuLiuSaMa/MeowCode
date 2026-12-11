//! 契约：`meow-agents` 的每个导出与 Node 录制**逐字节 / 逐字段**一致。
//!
//! - 录制：`node scripts/rust-agents-contract.mjs record`
//!   → `meowcode-rs/fixtures/agents/agents-contract.json`（`JSON.stringify` 原样，无结尾换行）；
//! - 只比 Node：`node scripts/rust-agents-contract.mjs check`；
//! - 本文件比 Rust 与录制：注册表、集合、提示词、标签、函数在若干输入下的返回值，以及
//!   `/agent-definitions` 载荷。
//!
//! 静态段落（注册表 / 集合 / 提示词 / 载荷）按序列化后的字节串比对；函数段落逐条用例比对，
//! 用例的输入从 fixture 读（新增用例不需要改 Rust 侧），输出由 Rust 现算。失败时报出首个差异
//! 的字节/字符位置与前后文。

use serde_json::{Map, Value, json};

use meow_agents::{
    AGENT_PROFILE_IDS, AGENT_ROLE_NAMES, AgentDefinition, AgentProfileDefinition,
    DEFAULT_AGENT_TYPES, DefinitionLookup, MAX_BACKGROUND_SUBAGENTS, MAX_SUBAGENTS_PER_TURN,
    ProfileLookup, RECORDING_PLATFORM, agent_definitions_payload, agent_profile_for,
    agent_profile_ids, agent_profiles, agent_profiles_for, agent_role_hints, agent_role_labels,
    agent_role_names, base_system_prompt, base_system_prompt_for, builtin_agents,
    complex_system_prompt, default_agent_types, definition_for, explore_tools, inherited_members,
    is_agent_profile, is_agent_role, minimal_system_prompt, minimal_system_prompt_for,
    normalize_agent_profile, normalize_subagent_limits, profile_allows_tool,
    profile_always_allowed_tools, read_subagent_limits_from_env, role_denies_tool, verifier_tools,
    write_tools,
};

const FIXTURE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/agents/agents-contract.json"
));
const META_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/agents/agents-contract.meta.json"
));

/// 录制里的全部顶层段落：Rust 侧少实现一段、或录制多录一段，都会在这里炸出来。
const EXPECTED_SECTIONS: [&str; 29] = [
    "builtinAgents",
    "exploreTools",
    "verifierTools",
    "writeTools",
    "roleNames",
    "defaultAgentTypes",
    "roleLabels",
    "roleHints",
    "definitionFor",
    "isAgentRole",
    "roleDeniesTool",
    "agentProfiles",
    "agentProfilesPosix",
    "agentProfileIds",
    "profileAlwaysAllowedTools",
    "maxSubagentsPerTurn",
    "maxBackgroundSubagents",
    "baseSystemPrompt",
    "minimalSystemPrompt",
    "complexSystemPrompt",
    "baseSystemPromptFor",
    "minimalSystemPromptFor",
    "isAgentProfile",
    "normalizeAgentProfile",
    "agentProfileFor",
    "profileAllowsTool",
    "normalizeSubagentLimits",
    "readSubagentLimitsFromEnv",
    "agentDefinitionsRoute",
];

fn fixture() -> Value {
    serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON")
}

fn section(name: &str) -> Value {
    fixture()
        .get(name)
        .unwrap_or_else(|| panic!("fixture has no `{name}` section"))
        .clone()
}

fn cases(name: &str) -> Vec<Value> {
    section(name)
        .as_array()
        .unwrap_or_else(|| panic!("fixture section `{name}` is a JSON array"))
        .clone()
}

/// 逐字节比对两个 JSON 值；失败时报路径 + 首个差异位置与前后文。
#[track_caller]
fn assert_json_eq(path: &str, expected: &Value, actual: &Value) {
    let expected_text = serde_json::to_string(expected).expect("expected value serializes");
    let actual_text = serde_json::to_string(actual).expect("actual value serializes");
    if expected_text != actual_text {
        panic!(
            "`{path}` drifted from the Node recording; port the change and re-record with \
             `node scripts/rust-agents-contract.mjs record`\n{}",
            describe_first_difference(&expected_text, &actual_text)
        );
    }
}

#[track_caller]
fn assert_section_eq(name: &str, actual: Value) {
    assert_json_eq(name, &section(name), &actual);
}

/// 首个差异的字节偏移、字符序号（1 起）与两侧前后文（±60 字节，退到 UTF-8 字符边界）。
fn describe_first_difference(expected: &str, actual: &str) -> String {
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let common = expected_bytes
        .iter()
        .zip(actual_bytes)
        .take_while(|(expected_byte, actual_byte)| expected_byte == actual_byte)
        .count();
    // 前缀可能截断在多字节字符中间：按 lossy 解码计数，字符序号在纯 ASCII 区域精确。
    let char_position = String::from_utf8_lossy(&expected_bytes[..common])
        .chars()
        .count()
        + 1;
    format!(
        "first difference at byte {common} (character {char_position}, both 1-based)\n  \
         expected: …{}…\n  actual:   …{}…",
        context(expected, common),
        context(actual, common),
    )
}

fn context(text: &str, offset: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    let mut start = offset.saturating_sub(60);
    while start > 0 && (bytes[start] & 0xc0) == 0x80 {
        start -= 1;
    }
    let mut end = (offset + 60).min(bytes.len());
    while end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
        end += 1;
    }
    text[start..end].to_string()
}

/// 把（角色名 → 值）序列化成键序与 Node 对象字面量一致的对象。
fn keyed(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_string(), value);
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// 元数据与覆盖度
// ---------------------------------------------------------------------------

#[test]
fn recording_metadata_matches() {
    let meta: Value = serde_json::from_str(META_JSON).expect("meta parses as JSON");
    assert_eq!(meta["roleCount"].as_u64(), Some(13), "fixture role count");
    assert_eq!(
        meta["profileCount"].as_u64(),
        Some(3),
        "fixture profile count"
    );
    assert_eq!(meta["toolCount"].as_u64(), Some(29), "fixture tool count");
    // 录制平台写死在 crate 里：换平台重录会先于字节比对给出原因（POSIX 变体的 shell 名来自
    // $SHELL 探测，本 crate 目前只落 win32 录制形状）。
    assert_eq!(
        meta["platform"].as_str(),
        Some(RECORDING_PLATFORM),
        "the checked-in recording must come from {RECORDING_PLATFORM}"
    );
}

#[test]
fn fixture_sections_are_complete() {
    let fixture = fixture();
    let object = fixture.as_object().expect("fixture is a JSON object");
    let actual: Vec<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(
        actual, EXPECTED_SECTIONS,
        "fixture top-level sections (order matters)"
    );
}

#[test]
fn case_counts_match_meta() {
    let meta: Value = serde_json::from_str(META_JSON).expect("meta parses as JSON");
    for (name, expected) in meta["caseCounts"].as_object().expect("meta.caseCounts") {
        let actual = section(name).as_array().map(Vec::len).unwrap_or(0);
        assert_eq!(
            Some(actual as u64),
            expected.as_u64(),
            "fixture section `{name}` case count"
        );
        assert!(actual > 0, "fixture section `{name}` must not be empty");
    }
}

// ---------------------------------------------------------------------------
// 注册表与集合
// ---------------------------------------------------------------------------

#[test]
fn builtin_agents_match() {
    let actual = keyed(builtin_agents().iter().map(|agent| {
        (
            agent.name.as_ref(),
            serde_json::to_value(agent).expect("definition serializes"),
        )
    }));
    // `agent.name` 借的是 `Cow<'static, str>`，键序 = BUILTIN_AGENTS 的字面量键序。
    assert_section_eq("builtinAgents", actual);
}

#[test]
fn tool_sets_match_in_insertion_order() {
    assert_section_eq(
        "exploreTools",
        json!(explore_tools().iter().collect::<Vec<_>>()),
    );
    assert_section_eq(
        "verifierTools",
        json!(verifier_tools().iter().collect::<Vec<_>>()),
    );
    assert_section_eq(
        "writeTools",
        json!(write_tools().iter().collect::<Vec<_>>()),
    );
    assert_section_eq(
        "profileAlwaysAllowedTools",
        json!(profile_always_allowed_tools().iter().collect::<Vec<_>>()),
    );
}

#[test]
fn role_name_orders_match() {
    assert_section_eq(
        "roleNames",
        json!(
            agent_role_names()
                .iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>()
        ),
    );
    assert_section_eq(
        "defaultAgentTypes",
        json!(
            default_agent_types()
                .iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>()
        ),
    );
    // 静态常量与 accessor 必须指向同一份顺序。
    assert_eq!(agent_role_names(), &AGENT_ROLE_NAMES);
    assert_eq!(default_agent_types(), &DEFAULT_AGENT_TYPES);
}

#[test]
fn role_labels_and_hints_match() {
    assert_section_eq(
        "roleLabels",
        keyed(
            agent_role_labels()
                .iter()
                .map(|(role, label)| (role.as_str(), json!(label))),
        ),
    );
    assert_section_eq(
        "roleHints",
        keyed(
            agent_role_hints()
                .iter()
                .map(|(role, hint)| (role.as_str(), json!(hint))),
        ),
    );
}

// ---------------------------------------------------------------------------
// definitionFor / isAgentRole / roleDeniesTool
// ---------------------------------------------------------------------------

#[test]
fn definition_for_matches() {
    for (index, case) in cases("definitionFor").iter().enumerate() {
        let input = case["input"]
            .as_str()
            .expect("definitionFor input is a string");
        let mut actual = Map::new();
        actual.insert("input".into(), case["input"].clone());
        match definition_for(input) {
            DefinitionLookup::Role {
                definition,
                matched,
            } => {
                actual.insert("kind".into(), json!("own"));
                actual.insert("matched".into(), json!(matched));
                actual.insert("name".into(), json!(definition.name.as_ref()));
            }
            DefinitionLookup::Inherited(member) => {
                actual.insert("kind".into(), json!("inherited"));
                actual.insert("typeof".into(), json!(member.value_type()));
                actual.insert("name".into(), json!(member.function_name()));
            }
        }
        assert_json_eq(
            &format!("definitionFor[{index}] ({input})"),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn is_agent_role_matches() {
    for (index, case) in cases("isAgentRole").iter().enumerate() {
        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        actual.insert("input".into(), case["input"].clone());
        actual.insert("result".into(), json!(is_agent_role(&case["input"])));
        assert_json_eq(
            &format!("isAgentRole[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn role_denies_tool_matches() {
    for (index, case) in cases("roleDeniesTool").iter().enumerate() {
        let tool = case["tool"]
            .as_str()
            .expect("roleDeniesTool tool is a string");
        let definition = if let Some(role) = case.get("role") {
            let name = role.as_str().expect("role is a string");
            builtin_agents()
                .iter()
                .find(|agent| agent.name == name)
                .unwrap_or_else(|| panic!("fixture references unknown role `{name}`"))
                .clone()
        } else {
            let raw = case.get("definition").expect("case has role or definition");
            serde_json::from_value::<AgentDefinition>(raw.clone())
                .expect("synthetic definition deserializes")
        };

        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        if let Some(role) = case.get("role") {
            actual.insert("role".into(), role.clone());
        } else {
            actual.insert("definition".into(), case["definition"].clone());
        }
        actual.insert("tool".into(), case["tool"].clone());
        actual.insert("result".into(), json!(role_denies_tool(&definition, tool)));
        assert_json_eq(
            &format!("roleDeniesTool[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

// ---------------------------------------------------------------------------
// 档位注册表与提示词
// ---------------------------------------------------------------------------

#[test]
fn agent_profiles_match() {
    let actual = keyed(agent_profiles().iter().map(|profile| {
        (
            profile.id.as_ref(),
            serde_json::to_value(profile).expect("profile serializes"),
        )
    }));
    assert_section_eq("agentProfiles", actual);
    assert_section_eq(
        "agentProfileIds",
        json!(
            agent_profile_ids()
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(agent_profile_ids(), &AGENT_PROFILE_IDS);
}

/// 极简档说明里的 shell 片段随平台变（Node 用 `process.platform === "win32"` 三元表达式，
/// 模块加载时就定死了）；录制用一次性覆盖 `process.platform` 取到 POSIX 分支。
#[test]
fn posix_profile_description_matches() {
    let minimal = agent_profiles_for("linux")
        .into_iter()
        .find(|profile| profile.id == "minimal")
        .expect("the minimal profile is always registered");
    assert_section_eq(
        "agentProfilesPosix",
        json!({ "minimalDescription": minimal.description }),
    );
}

#[test]
fn subagent_limits_match() {
    assert_section_eq("maxSubagentsPerTurn", json!(MAX_SUBAGENTS_PER_TURN));
    assert_section_eq("maxBackgroundSubagents", json!(MAX_BACKGROUND_SUBAGENTS));
}

#[test]
fn recorded_system_prompts_match() {
    assert_section_eq("baseSystemPrompt", json!(base_system_prompt()));
    assert_section_eq("minimalSystemPrompt", json!(minimal_system_prompt()));
    assert_section_eq("complexSystemPrompt", json!(complex_system_prompt()));
}

#[test]
fn platform_prompt_variants_match() {
    // 平台变体按参数比对：录制机是 win32，非 win32 的 platform 参数都落在
    // `defaultShellLabel` 的 `platform !== process.platform` 分支（darwin → zsh，其余 → sh）。
    let expected = section("baseSystemPromptFor");
    let actual = keyed(
        expected
            .as_object()
            .expect("baseSystemPromptFor is an object")
            .keys()
            .map(|platform| {
                let platform: &'static str = Box::leak(platform.clone().into_boxed_str());
                (platform, json!(base_system_prompt_for(platform)))
            }),
    );
    assert_section_eq("baseSystemPromptFor", actual);

    let expected = section("minimalSystemPromptFor");
    let actual = keyed(
        expected
            .as_object()
            .expect("minimalSystemPromptFor is an object")
            .keys()
            .map(|platform| {
                let platform: &'static str = Box::leak(platform.clone().into_boxed_str());
                (platform, json!(minimal_system_prompt_for(platform)))
            }),
    );
    assert_section_eq("minimalSystemPromptFor", actual);
}

// ---------------------------------------------------------------------------
// 档位函数
// ---------------------------------------------------------------------------

#[test]
fn is_agent_profile_matches() {
    for (index, case) in cases("isAgentProfile").iter().enumerate() {
        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        actual.insert("input".into(), case["input"].clone());
        actual.insert("result".into(), json!(is_agent_profile(&case["input"])));
        assert_json_eq(
            &format!("isAgentProfile[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn normalize_agent_profile_matches() {
    for (index, case) in cases("normalizeAgentProfile").iter().enumerate() {
        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        actual.insert("input".into(), case["input"].clone());
        actual.insert(
            "result".into(),
            json!(normalize_agent_profile(&case["input"]).as_str()),
        );
        assert_json_eq(
            &format!("normalizeAgentProfile[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn agent_profile_for_matches() {
    for (index, case) in cases("agentProfileFor").iter().enumerate() {
        let input = case["input"]
            .as_str()
            .expect("agentProfileFor input is a string");
        let mut actual = Map::new();
        actual.insert("input".into(), case["input"].clone());
        match agent_profile_for(input) {
            ProfileLookup::Profile { profile, matched } => {
                actual.insert("kind".into(), json!("own"));
                actual.insert("matched".into(), json!(matched));
                actual.insert("id".into(), json!(profile.id.as_ref()));
            }
            ProfileLookup::Inherited(member) => {
                actual.insert("kind".into(), json!("inherited"));
                actual.insert("typeof".into(), json!(member.value_type()));
                actual.insert("name".into(), json!(member.function_name()));
            }
        }
        assert_json_eq(
            &format!("agentProfileFor[{index}] ({input})"),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn profile_allows_tool_matches() {
    for (index, case) in cases("profileAllowsTool").iter().enumerate() {
        let tool = case["tool"]
            .as_str()
            .expect("profileAllowsTool tool is a string");
        let profile = if let Some(id) = case.get("profileId") {
            let id = id.as_str().expect("profileId is a string");
            agent_profiles()
                .iter()
                .find(|profile| profile.id == id)
                .unwrap_or_else(|| panic!("fixture references unknown profile `{id}`"))
                .clone()
        } else {
            let raw = case.get("profile").expect("case has profileId or profile");
            serde_json::from_value::<AgentProfileDefinition>(raw.clone())
                .expect("synthetic profile deserializes")
        };

        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        if let Some(id) = case.get("profileId") {
            actual.insert("profileId".into(), id.clone());
        } else {
            actual.insert("profile".into(), case["profile"].clone());
        }
        actual.insert("tool".into(), case["tool"].clone());
        actual.insert("result".into(), json!(profile_allows_tool(&profile, tool)));
        assert_json_eq(
            &format!("profileAllowsTool[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

// ---------------------------------------------------------------------------
// 并行上限
// ---------------------------------------------------------------------------

#[test]
fn normalize_subagent_limits_matches() {
    for (index, case) in cases("normalizeSubagentLimits").iter().enumerate() {
        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        actual.insert("input".into(), case["input"].clone());
        actual.insert(
            "output".into(),
            serde_json::to_value(normalize_subagent_limits(&case["input"]))
                .expect("limits serialize"),
        );
        assert_json_eq(
            &format!("normalizeSubagentLimits[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

#[test]
fn read_subagent_limits_from_env_matches() {
    for (index, case) in cases("readSubagentLimitsFromEnv").iter().enumerate() {
        // `env: null` = 未设置；Node 的 `process.env.X ?? "{}"` 只在 nullish 时回落默认。
        let raw = case["env"].as_str();
        let mut actual = Map::new();
        actual.insert("label".into(), case["label"].clone());
        actual.insert("env".into(), case["env"].clone());
        actual.insert(
            "output".into(),
            serde_json::to_value(read_subagent_limits_from_env(raw)).expect("limits serialize"),
        );
        assert_json_eq(
            &format!("readSubagentLimitsFromEnv[{index}] ({})", case["label"]),
            case,
            &Value::Object(actual),
        );
    }
}

// ---------------------------------------------------------------------------
// /agent-definitions 载荷
// ---------------------------------------------------------------------------

#[test]
fn agent_definitions_route_payload_matches() {
    assert_section_eq("agentDefinitionsRoute", agent_definitions_payload());
}

// ---------------------------------------------------------------------------
// 原型链继承键
// ---------------------------------------------------------------------------

#[test]
fn inherited_members_are_all_recorded() {
    let definition_cases = cases("definitionFor");
    let recorded: Vec<&str> = definition_cases
        .iter()
        .filter(|case| case["kind"] == json!("inherited"))
        .map(|case| case["input"].as_str().expect("input is a string"))
        .collect();
    let members: Vec<&str> = inherited_members()
        .iter()
        .map(|member| member.key)
        .collect();
    assert_eq!(recorded, members, "Object.prototype 成员必须与 Node 侧一致");
    assert_eq!(
        inherited_members().len(),
        12,
        "V8 的 Object.prototype 自有属性数量变化时要同步录制脚本"
    );
}
