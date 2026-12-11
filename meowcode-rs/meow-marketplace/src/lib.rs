//! 插件市场与技能来源：官方 bundles、社区、第三方（clawhub / skillhub）。
//!
//! 三个来源各自独立成模块，对应 Node 侧的 `src/server/marketplace.ts`、
//! `marketplace-community.ts`、`marketplace-thirdparty.ts`。
//!
//! 只做**读**（列表 / 详情 / 官方 id 集合）：安装、卸载、手动导入要动插件系统，
//! 留给 P3。

pub mod community;
pub mod install;
pub mod marketplace;
pub mod thirdparty;
