//! 预览与执行之间复用同一份回滚计划（对齐 `rewind.ts` 的 `planCache`）。
//!
//! Node 的是模块级 `Map`：TTL 5 分钟、最多 8 条、取出即删。这里做成实例，server 持有一个
//! 全局实例即可；时钟由调用方传入，便于单测。

use crate::model::RewindPlan;

/// 计划缓存有效期。
pub const PLAN_TTL_MS: i64 = 5 * 60 * 1000;
/// 计划缓存条数上限。
pub const PLAN_CACHE_MAX: usize = 8;

#[derive(Default)]
pub struct PlanCache {
    entries: Vec<(String, RewindPlan, i64)>,
}

impl PlanCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, plan: RewindPlan, now_ms: i64) {
        self.entries.retain(|(id, _, _)| id != &plan.plan_id);
        self.entries.push((plan.plan_id.clone(), plan, now_ms));
        if self.entries.len() > PLAN_CACHE_MAX {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, _, at))| *at)
                .map(|(index, _)| index);
            if let Some(index) = oldest {
                self.entries.remove(index);
            }
        }
    }

    /// 取出即删；过期返回 `None`（与 Node 一样，过期项也已经被删掉）。
    pub fn take(&mut self, plan_id: &str, now_ms: i64) -> Option<RewindPlan> {
        let index = self.entries.iter().position(|(id, _, _)| id == plan_id)?;
        let (_, plan, at) = self.entries.remove(index);
        if now_ms - at > PLAN_TTL_MS {
            return None;
        }
        Some(plan)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConversationCounts, PlanCheckpoint, RewindMode};

    fn plan(id: &str) -> RewindPlan {
        RewindPlan {
            plan_id: id.to_owned(),
            mode: RewindMode::Code,
            checkpoint: PlanCheckpoint {
                id: "cp".to_owned(),
                label: None,
                timestamp: "2026-01-02T03:04:05.000Z".to_owned(),
                message_index: 0,
            },
            cwd: "D:\\ws".to_owned(),
            files: Vec::new(),
            skipped: Vec::new(),
            conversation: ConversationCounts {
                drop_messages: 0,
                total_messages: 0,
            },
            warnings: Vec::new(),
            requires_force: false,
        }
    }

    #[test]
    fn take_is_single_use_and_expires() {
        let mut cache = PlanCache::new();
        cache.put(plan("plan-a"), 1_000);
        assert_eq!(
            cache.take("plan-a", 1_000).map(|p| p.plan_id),
            Some("plan-a".into())
        );
        assert!(cache.take("plan-a", 1_000).is_none());

        cache.put(plan("plan-b"), 1_000);
        assert!(cache.take("plan-b", 1_000 + PLAN_TTL_MS + 1).is_none());
    }

    #[test]
    fn capacity_evicts_the_oldest() {
        let mut cache = PlanCache::new();
        for index in 0..PLAN_CACHE_MAX {
            cache.put(plan(&format!("p{index}")), index as i64);
        }
        cache.put(plan("new"), 100);
        assert_eq!(cache.len(), PLAN_CACHE_MAX);
        assert!(cache.take("p0", 100).is_none());
        assert!(cache.take("p1", 100).is_some());
    }
}
