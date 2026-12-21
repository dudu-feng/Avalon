// 数据运维控制台后端模块。
//
// 把散落在启动流程与设置页的“读取兼容 / 字段回填 / 派生重建”收拢为可检测、
// 可预览、可独占执行、可追踪的维护步骤。P1 只提供框架、可见性与向量重建。

pub mod backup;
pub mod journal;
pub mod registry;
pub mod runner;
pub mod scan;
pub mod soul_diary;
pub mod steps;
pub mod types;

pub use runner::{run_auto_steps, MaintenanceService};
