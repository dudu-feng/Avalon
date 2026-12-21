// Tauri IPC 命令定义（按域拆分）
//
// 前端通过 invoke("command_name", { params }) 调用；命令名由函数名决定，模块路径不影响 IPC。

pub mod channel;
pub mod chat;
pub mod config;
pub mod contacts;
pub mod diary;
pub mod files;
pub mod heart;
pub mod maintenance;
pub mod scheduler;
pub mod session;
pub mod skill;
pub mod soul;
pub mod soul_migration;
pub mod usage;
pub mod vision;
