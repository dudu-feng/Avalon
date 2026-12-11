// 注册表中的具体步骤实现。
//
// 每个步骤拆成 check（只读检测）与 apply（执行）；P1 只有向量重建提供 apply，
// 其余步骤先接入可见性，执行入口按设计文档在 P2/P3 补齐。

pub mod config;
pub mod dream;
pub mod files;
pub mod session;
pub mod vector;
