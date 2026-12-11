//! 架构图 → 门禁序列 / 角色绑定 / 覆盖项的推导（↔ `harness-document.ts` 的私有 derive 族）。
//!
//! 文档校验与内置种子不在这里：它们已经在 [`meow_store::harness_document`] 里
//! 与 Node 契约对齐（同一份 `fixtures/harness/builtin/seeds.json`），本模块只消费文档。

use std::cmp::Ordering;
use std::collections::HashMap;

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use meow_store::js::trim_js;
use serde_json::{Map, Value};

/// `WorkflowTier`：三段式任务等级。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkflowTier {
    T0,
    T1,
    T2,
}

impl WorkflowTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::T0 => "T0",
            Self::T1 => "T1",
            Self::T2 => "T2",
        }
    }

    /// `tier === "T0" | "T1" | "T2"`：只认字符串，数字/缺省一律不是合法 tier。
    pub fn parse(value: Option<&Value>) -> Option<Self> {
        match value?.as_str()? {
            "T0" => Some(Self::T0),
            "T1" => Some(Self::T1),
            "T2" => Some(Self::T2),
            _ => None,
        }
    }
}

/// 门禁失败后的处理：`block` 直接阻塞 lane；`loop-to:<gateId>` 回跳返工。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateOnFail {
    Block,
    LoopTo(String),
}

impl GateOnFail {
    /// `data.onFail` 的解析：Node 只认 `"block"` 与 `"loop-to:"` 前缀，
    /// 其余字符串（含空串）等于没配。
    pub fn parse(data: &Value) -> Option<Self> {
        let raw = data.get("onFail")?.as_str()?;
        if raw == "block" {
            return Some(Self::Block);
        }
        let target = raw.strip_prefix("loop-to:")?;
        Some(Self::LoopTo(trim_js(target).to_owned()))
    }

    pub fn is_block(&self) -> bool {
        matches!(self, Self::Block)
    }

    pub fn loop_target(&self) -> Option<&str> {
        match self {
            Self::Block => None,
            Self::LoopTo(target) => Some(target),
        }
    }
}

/// 从架构图推导出的单步门禁：谁来关、失败后去哪。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessGateStep {
    pub id: String,
    pub name: String,
    /// `gate-role` 边指向的角色类型（`data.role`，缺省用角色节点 id）；无绑定为 `""`。
    pub closed_by: String,
    pub on_fail: Option<GateOnFail>,
}

/// 角色节点的工具 / 提示词覆盖：只收集显式配置过的字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessRoleOverride {
    pub system_prompt: Option<String>,
    pub tools: Option<Vec<String>>,
}

impl HarnessRoleOverride {
    /// 键序与 Node 的对象字面量一致：`systemPrompt` 在前、`tools` 在后。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(prompt) = &self.system_prompt {
            map.insert("systemPrompt".to_owned(), Value::String(prompt.clone()));
        }
        if let Some(tools) = &self.tools {
            map.insert(
                "tools".to_owned(),
                Value::Array(tools.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(map)
    }
}

/// `roleTypeOfNode`：只有 `role` 节点才算绑定；`data.role` 是字符串就用它（**空串也算**），
/// 否则回落节点 id。
fn role_type_of_node(node: &Value) -> Option<&str> {
    if node.get("type").and_then(Value::as_str) != Some("role") {
        return None;
    }
    match node.get("data").and_then(|data| data.get("role")) {
        Some(Value::String(role)) => Some(role.as_str()),
        _ => node.get("id").and_then(Value::as_str),
    }
}

/// 数组里的对象节点；文档非法时缺省为空（Node 在构造器里不校验，缺数组会抛 TypeError，
/// 这里选择宽容——可达路径上 `setHarness` 已经校验过）。
fn array_of<'a>(doc: &'a Value, key: &str) -> &'a [Value] {
    doc.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn node_with_id<'a>(nodes: &'a [Value], id: &str) -> Option<&'a Value> {
    nodes
        .iter()
        .find(|node| node.get("id").and_then(Value::as_str) == Some(id))
}

/// `Number.MAX_SAFE_INTEGER`：没写 `order` 的 tier-gate 边排在最后。
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// 门禁序列里的待排序项。
struct OrderedStep {
    id: String,
    name: String,
    closed_by: String,
    on_fail: Option<GateOnFail>,
    order: f64,
}

/// `new Intl.Collator("en")` 的默认选项：`sensitivity: "variant"`（三级）、
/// `ignorePunctuation: false`、`numeric: false`、`caseFirst: "false"`（en 默认小写在前）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// `deriveGateSteps`：`tier-gate` 边按 `order` 升序，并列时按
/// `id.localeCompare(other, "en")`；`gate-role` 边给绑定。
pub(crate) fn derive_gate_steps(doc: &Value) -> HashMap<String, Vec<HarnessGateStep>> {
    let nodes = array_of(doc, "nodes");
    let edges = array_of(doc, "edges");

    // `new Map(nodes.filter(gate).map([id, node]))`：同 id 后者覆盖。
    let mut gate_nodes: HashMap<&str, &Value> = HashMap::new();
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("gate") {
            continue;
        }
        if let Some(id) = node.get("id").and_then(Value::as_str) {
            gate_nodes.insert(id, node);
        }
    }

    let mut closed_by: HashMap<&str, String> = HashMap::new();
    for edge in edges {
        if edge.get("type").and_then(Value::as_str) != Some("gate-role") {
            continue;
        }
        let Some(source) = edge.get("source").and_then(Value::as_str) else {
            continue;
        };
        let Some(target) = edge.get("target").and_then(Value::as_str) else {
            continue;
        };
        if let Some(role) = node_with_id(nodes, target).and_then(role_type_of_node) {
            closed_by.insert(source, role.to_owned());
        }
    }

    let mut by_tier: HashMap<String, Vec<OrderedStep>> = HashMap::new();
    for edge in edges {
        if edge.get("type").and_then(Value::as_str) != Some("tier-gate") {
            continue;
        }
        let Some(source) = edge.get("source").and_then(Value::as_str) else {
            continue;
        };
        let Some(target) = edge.get("target").and_then(Value::as_str) else {
            continue;
        };
        if node_with_id(nodes, source)
            .and_then(|node| node.get("type"))
            .and_then(Value::as_str)
            != Some("tier")
        {
            continue;
        }
        let Some(gate) = gate_nodes.get(target) else {
            continue;
        };
        let data = gate.get("data").unwrap_or(&Value::Null);
        let name = match data.get("name").and_then(Value::as_str) {
            Some(name) => name.to_owned(),
            None => target.to_owned(),
        };
        by_tier
            .entry(source.to_owned())
            .or_default()
            .push(OrderedStep {
                id: target.to_owned(),
                name,
                closed_by: closed_by.get(target).cloned().unwrap_or_default(),
                on_fail: GateOnFail::parse(data),
                order: edge
                    .get("order")
                    .and_then(Value::as_f64)
                    .unwrap_or(MAX_SAFE_INTEGER),
            });
    }

    if by_tier.is_empty() {
        return HashMap::new();
    }
    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    by_tier
        .into_iter()
        .map(|(tier, mut steps)| {
            // `sort` 是稳定排序；`a.order - b.order` 为 0（或 NaN）时交给 localeCompare。
            steps.sort_by(|left, right| {
                left.order
                    .partial_cmp(&right.order)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| collator.compare(&left.id, &right.id))
            });
            let steps = steps
                .into_iter()
                .map(|step| HarnessGateStep {
                    id: step.id,
                    name: step.name,
                    closed_by: step.closed_by,
                    on_fail: step.on_fail,
                })
                .collect();
            (tier, steps)
        })
        .collect()
}

/// `deriveRoleOverrides`：按节点顺序收集，同角色类型后者整体覆盖（不是合并）。
pub(crate) fn derive_role_overrides(doc: &Value) -> HashMap<String, HarnessRoleOverride> {
    let mut overrides = HashMap::new();
    for node in array_of(doc, "nodes") {
        if node.get("type").and_then(Value::as_str) != Some("role") {
            continue;
        }
        let Some(data) = node.get("data") else {
            continue;
        };
        let system_prompt = data
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let tools = data.get("tools").and_then(Value::as_array).map(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        });
        if system_prompt.is_none() && tools.is_none() {
            continue;
        }
        if let Some(role) = role_type_of_node(node) {
            overrides.insert(
                role.to_owned(),
                HarnessRoleOverride {
                    system_prompt,
                    tools,
                },
            );
        }
    }
    overrides
}

/// 根 agent 节点：优先 `main`，否则第一个 `agent`。
fn root_agent_node(nodes: &[Value]) -> Option<&Value> {
    node_with_id(nodes, "main")
        .filter(|node| node.get("type").and_then(Value::as_str) == Some("agent"))
        .or_else(|| {
            nodes
                .iter()
                .find(|node| node.get("type").and_then(Value::as_str) == Some("agent"))
        })
}

/// `deriveAgentTools`：`data.tools` 不是数组 = 跟随档位（`None`）；数组按插入序去重，
/// 空串保留（`filter` 只筛类型）。
pub(crate) fn derive_agent_tools(doc: &Value) -> Option<Vec<String>> {
    let raw = root_agent_node(array_of(doc, "nodes"))?
        .get("data")?
        .get("tools")?
        .as_array()?;
    let mut tools: Vec<String> = Vec::new();
    for tool in raw.iter().filter_map(Value::as_str) {
        if !tools.iter().any(|existing| existing == tool) {
            tools.push(tool.to_owned());
        }
    }
    Some(tools)
}

/// `deriveAgentPrompt`：非字符串 = 未覆盖；trim 后为空 = 未覆盖。
pub(crate) fn derive_agent_prompt(doc: &Value) -> Option<String> {
    let raw = root_agent_node(array_of(doc, "nodes"))?
        .get("data")?
        .get("systemPrompt")?
        .as_str()?;
    let trimmed = trim_js(raw);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `deriveTierInstructions`：`tier` 节点的 `instructions`（trim 后非空）按节点 id 索引。
pub(crate) fn derive_tier_instructions(doc: &Value) -> HashMap<String, String> {
    let mut instructions = HashMap::new();
    for node in array_of(doc, "nodes") {
        if node.get("type").and_then(Value::as_str) != Some("tier") {
            continue;
        }
        let Some(raw) = node
            .get("data")
            .and_then(|data| data.get("instructions"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let trimmed = trim_js(raw);
        if trimmed.is_empty() {
            continue;
        }
        if let Some(id) = node.get("id").and_then(Value::as_str) {
            instructions.insert(id.to_owned(), trimmed.to_owned());
        }
    }
    instructions
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gate_steps_sort_by_order_then_locale() {
        let doc = json!({
            "version": 1,
            "nodes": [
                {"id": "T1", "type": "tier", "data": {"id": "T1", "name": "T1"}},
                {"id": "b", "type": "gate", "data": {"id": "b", "name": "B"}},
                {"id": "a", "type": "gate", "data": {"id": "a", "name": "A"}},
                {"id": "z", "type": "gate", "data": {"id": "z", "name": "Z"}},
                {"id": "reviewer", "type": "role", "data": {"id": "reviewer", "name": "R", "role": "reviewer"}}
            ],
            "edges": [
                {"id": "1", "source": "T1", "target": "b", "type": "tier-gate", "order": 1},
                {"id": "2", "source": "T1", "target": "a", "type": "tier-gate", "order": 1},
                {"id": "3", "source": "T1", "target": "z", "type": "tier-gate"},
                {"id": "4", "source": "a", "target": "reviewer", "type": "gate-role"}
            ]
        });
        let steps = derive_gate_steps(&doc);
        let t1 = &steps["T1"];
        assert_eq!(
            t1.iter().map(|step| step.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "z"]
        );
        assert_eq!(t1[0].closed_by, "reviewer");
        assert_eq!(t1[1].closed_by, "");
    }
}
