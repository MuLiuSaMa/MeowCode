//! lane / 门禁 / run 的状态与 JSON 形状（键序即 Node 的 `JSON.stringify` 顺序）。

use serde_json::{Map, Value};

use crate::harness::WorkflowTier;

/// 单道门禁的状态。`failed` 在 Node 端只有类型、没有写入点，保留是为了形状对齐。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateStatus {
    Pending,
    Passed,
    Failed,
}

impl GateStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }

    fn to_value(self) -> Value {
        Value::String(self.as_str().to_owned())
    }
}

/// lane 的生命周期：`queued` → `active` → `done`；返工超限 → `blocked`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneStatus {
    Queued,
    Active,
    Done,
    Blocked,
}

impl LaneStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }
}

/// 一道门禁的落账位：状态 + 关账者。`closers` 的 `undefined` 在序列化时省略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateSlot {
    pub id: String,
    pub status: GateStatus,
    pub closer: Option<String>,
}

/// 一条 lane 的全部状态。
#[derive(Clone, Debug)]
pub struct Lane {
    pub id: String,
    pub objective: String,
    pub owned_paths: Vec<String>,
    pub verification_commands: Vec<String>,
    pub depends_on: Vec<String>,
    pub status: LaneStatus,
    /// 门禁执行序（可能含重复 id，与 Node 的 `gateOrder` 一致）。
    pub gate_order: Vec<String>,
    /// 按 `gate_order` 首次出现顺序排列的唯一门禁位。
    pub gates: Vec<GateSlot>,
    pub repair_count: u32,
}

impl Lane {
    pub fn gate(&self, id: &str) -> Option<&GateSlot> {
        self.gates.iter().find(|slot| slot.id == id)
    }

    pub(crate) fn gate_mut(&mut self, id: &str) -> Option<&mut GateSlot> {
        self.gates.iter_mut().find(|slot| slot.id == id)
    }

    pub(crate) fn set_gate_status(&mut self, id: &str, status: GateStatus) {
        if let Some(slot) = self.gate_mut(id) {
            slot.status = status;
        }
    }

    pub(crate) fn reset_all_gates(&mut self) {
        for slot in &mut self.gates {
            slot.status = GateStatus::Pending;
            slot.closer = None;
        }
    }

    /// 当前待关门禁：序列里第一道非 passed 的门禁 id。
    pub fn pending_gate_id(&self) -> Option<&str> {
        self.gate_order
            .iter()
            .find(|id| {
                self.gate(id)
                    .is_none_or(|slot| slot.status != GateStatus::Passed)
            })
            .map(String::as_str)
    }

    /// Node `Lane` 对象：`id, objective, ownedPaths, verificationCommands, dependsOn,
    /// status, gateOrder, gates, closers, repairCount`。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_owned(), Value::String(self.id.clone()));
        map.insert(
            "objective".to_owned(),
            Value::String(self.objective.clone()),
        );
        map.insert(
            "ownedPaths".to_owned(),
            Value::Array(
                self.owned_paths
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        map.insert(
            "verificationCommands".to_owned(),
            Value::Array(
                self.verification_commands
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        map.insert(
            "dependsOn".to_owned(),
            Value::Array(self.depends_on.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "status".to_owned(),
            Value::String(self.status.as_str().to_owned()),
        );
        map.insert(
            "gateOrder".to_owned(),
            Value::Array(self.gate_order.iter().cloned().map(Value::String).collect()),
        );
        let mut gates = Map::new();
        for slot in &self.gates {
            gates.insert(slot.id.clone(), slot.status.to_value());
        }
        map.insert("gates".to_owned(), Value::Object(gates));
        let mut closers = Map::new();
        for slot in &self.gates {
            if let Some(closer) = &slot.closer {
                closers.insert(slot.id.clone(), Value::String(closer.clone()));
            }
        }
        map.insert("closers".to_owned(), Value::Object(closers));
        map.insert("repairCount".to_owned(), Value::from(self.repair_count));
        Value::Object(map)
    }
}

/// 一次治理运行的完整状态（Node 的 `WorkflowRun`）。
#[derive(Clone, Debug)]
pub struct WorkflowRun {
    pub tier: WorkflowTier,
    pub task_shape: String,
    pub lanes: Vec<Lane>,
    pub completed: bool,
}

impl WorkflowRun {
    /// 键序：`tier, taskShape, lanes, completed`。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "tier".to_owned(),
            Value::String(self.tier.as_str().to_owned()),
        );
        map.insert(
            "taskShape".to_owned(),
            Value::String(self.task_shape.clone()),
        );
        map.insert(
            "lanes".to_owned(),
            Value::Array(self.lanes.iter().map(Lane::to_json).collect()),
        );
        map.insert("completed".to_owned(), Value::Bool(self.completed));
        Value::Object(map)
    }
}

/// UI / 事件用的全量快照（Node 的 `snapshot()`）：比 `state` 少 `closers` 等内部字段。
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub tier: WorkflowTier,
    pub task_shape: String,
    pub completed: bool,
    pub lanes: Vec<SnapshotLane>,
}

#[derive(Clone, Debug)]
pub struct SnapshotLane {
    pub id: String,
    pub objective: String,
    pub status: LaneStatus,
    pub gates: Vec<(String, GateStatus)>,
    pub repair_count: u32,
}

impl Snapshot {
    /// 键序：`tier, taskShape, completed, lanes`；lane 内 `id, objective, status, gates, repairCount`。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "tier".to_owned(),
            Value::String(self.tier.as_str().to_owned()),
        );
        map.insert(
            "taskShape".to_owned(),
            Value::String(self.task_shape.clone()),
        );
        map.insert("completed".to_owned(), Value::Bool(self.completed));
        let lanes = self
            .lanes
            .iter()
            .map(|lane| {
                let mut map = Map::new();
                map.insert("id".to_owned(), Value::String(lane.id.clone()));
                map.insert(
                    "objective".to_owned(),
                    Value::String(lane.objective.clone()),
                );
                map.insert(
                    "status".to_owned(),
                    Value::String(lane.status.as_str().to_owned()),
                );
                let mut gates = Map::new();
                for (id, status) in &lane.gates {
                    gates.insert(id.clone(), status.to_value());
                }
                map.insert("gates".to_owned(), Value::Object(gates));
                map.insert("repairCount".to_owned(), Value::from(lane.repair_count));
                Value::Object(map)
            })
            .collect();
        map.insert("lanes".to_owned(), Value::Array(lanes));
        Value::Object(map)
    }
}
