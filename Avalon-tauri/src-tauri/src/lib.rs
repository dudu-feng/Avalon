// Avalon Tauri 应用入口
//
// 模块注册、配置加载、依赖链组装、Tauri Builder 配置。

mod channel;
mod commands;
mod config;
mod diary;
mod dream;
mod embedding;
mod engine;
mod file;
mod heart;
mod llm;
mod logging;
mod maintenance;
mod prompt;
mod scheduler;
mod session;
mod skill;
mod soul;
mod tool;
mod tray;
mod usage;
mod vector;
mod vision;

#[cfg(all(test, avalon_local_tests))]
mod test_file;

use std::sync::Arc;
use tauri::Manager;

use config::ConfigStore;
use llm::LlmState;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 日志插件要等 Tauri Builder 起来才接管 log 宏，而配置加载发生在那之前，
    // 此刻打的日志会被直接丢弃。先攒着，setup 里补记 ——
    // 否则打包后配置读不出来时，日志里一点痕迹都没有
    let mut boot_log: Vec<(log::Level, String)> = Vec::new();

    // 1. 加载配置（失败时用内存默认配置兜底，避免应用无法启动）
    let store = match ConfigStore::load() {
        Ok(s) => s,
        Err(e) => {
            boot_log.push((log::Level::Error, format!("加载配置失败: {e}")));
            boot_log.push((log::Level::Warn, "已使用内存默认配置兜底".to_string()));
            ConfigStore::recovery(e.to_string())
        }
    };

    // 2. 建默认工作区，再校验。
    //    顺序不能反：validate 会检查工作区根是否存在，而首次启动时它还没被创建，
    //    先校验的话每台新机器第一次开都会报一条假警告。
    //    只建默认那个 —— 用户显式配的路径由用户自己保证存在，替他创建
    //    等于把一个笔误的路径变成一个真目录，反而更难发现
    if store.get().tools.workspace_roots.is_none() {
        let ws = store.get().workspace_path();
        if let Err(e) = std::fs::create_dir_all(&ws) {
            boot_log.push((
                log::Level::Warn,
                format!(
                    "创建工作区目录失败（文件工具将不可用）: {} - {e}",
                    ws.display()
                ),
            ));
        }
    }

    for w in store.validate() {
        boot_log.push((log::Level::Warn, format!("配置校验: {w}")));
    }

    // v0.7 起 file_root 默认从 project_root/file 改为 data_root/file。
    // 旧目录不自动搬家 —— 静默移动用户文件比保留原状更危险，只提示一次
    if store.get().paths.file_root.as_os_str().is_empty() {
        let cfg = store.get();
        let legacy = cfg.legacy_file_root();
        if legacy.is_dir() && legacy != cfg.file_root() {
            boot_log.push((
                log::Level::Warn,
                format!(
                    "检测到旧文件目录 {}（新目录为 {}）；未自动迁移，如需保留请手动移动",
                    legacy.display(),
                    cfg.file_root().display()
                ),
            ));
        }
    }

    // 3. 组装依赖链（决策甲：EmbedderHandle 贯穿 embedding→vector→session，load_mode 由配置驱动）
    let cfg = store.get();
    // 心脏先于引擎/渠道创建：业务模块只拿到 Arc<Heart>，Heart 不反向依赖它们。
    // AppHandle 要等 setup 才可用，这里先不启动循环
    let heart = heart::Heart::new(cfg.heart.clone(), cfg.telemetry_dir());
    let heart_handle = heart.clone();
    let handle = embedding::EmbedderHandle::new(cfg.clone());
    let llm = LlmState::new(cfg.llm.timeout_secs);
    // 文件存储：根目录取自配置，所有落盘与路径解析都以它为边界
    let file_store = Arc::new(file::FileStore::from_config(&cfg));

    let (vector_store, memory_index) = match vector::build(&cfg, handle.clone()) {
        Ok(v) => v,
        Err(e) => {
            // 这里直接 return，Builder 不会运行，攒着的日志也就没机会补记 ——
            // 只能靠 stderr，dev 下看得到，打包后表现为「点了图标没反应」
            eprintln!("[Vector] 初始化向量库失败: {e}");
            eprintln!("[Vector] 应用无法启动（向量库为会话记忆核心依赖）");
            return;
        }
    };
    // 维护台需要直接持有具体实现（rebuild/迁移方法不在 SessionStore 契约中），
    // 因此这里用 Arc<FileSessionStore>，再以 trait object 视角注入 engine/tool。
    let file_session_store = Arc::new(session::FileSessionStore::new(
        store.clone(),
        llm.clone(),
        vector_store.clone(),
    ));
    // 启动自动迁移统一走维护注册表，行为与原直接调用一致（幂等 + marker）。
    // 失败只提示，不阻断启动。
    for outcome in maintenance::run_auto_steps(
        &store,
        &file_session_store,
        vector_store.as_ref(),
        file_store.as_ref(),
    ) {
        match (outcome.step.id, outcome.result) {
            ("session.toolchain_cleanup", Ok(apply)) if apply.changed > 0 => boot_log.push((
                log::Level::Info,
                format!("已清理旧会话中的 {} 条不完整/孤立工具链消息", apply.changed),
            )),
            ("session.toolchain_cleanup", Ok(_)) => {}
            ("session.toolchain_cleanup", Err(e)) => {
                boot_log.push((log::Level::Warn, format!("清理旧会话工具链失败: {e:#}")))
            }
            ("session.unified_main", Ok(apply)) if !apply.errors.is_empty() => boot_log.push((
                log::Level::Warn,
                format!(
                    "统一会话迁移未完成（{}），下次启动重试",
                    apply.errors.join("；")
                ),
            )),
            ("session.unified_main", Ok(apply)) if apply.processed > 0 || apply.changed > 0 => {
                boot_log.push((
                    log::Level::Info,
                    format!(
                        "统一会话迁移完成：归档 {} 个旧会话，合并 {} 条消息",
                        apply.processed, apply.changed
                    ),
                ))
            }
            ("session.unified_main", Ok(_)) => {}
            ("session.unified_main", Err(e)) => {
                boot_log.push((log::Level::Warn, format!("统一会话迁移失败: {e:#}")))
            }
            (id, Ok(apply)) => boot_log.push((
                log::Level::Info,
                format!("启动维护 {id} 完成：变更 {} 项", apply.changed),
            )),
            (id, Err(e)) => boot_log.push((log::Level::Warn, format!("启动维护 {id} 失败: {e:#}"))),
        }
    }
    let session_store: Arc<dyn session::SessionStore> = file_session_store.clone();
    // 灵魂注册表：统一管理灵魂/画像条目（registry.json），首次启动时从旧分节 .md 迁移
    let soul_registry: Arc<soul::SoulRegistry> = Arc::new(
        soul::SoulRegistry::new(cfg.prompt_file_path())
            .with_history(cfg.log_path().join("soul_history.md")),
    );
    if let Err(e) = soul_registry.init() {
        boot_log.push((log::Level::Error, format!("初始化灵魂注册表失败: {e}")));
    }
    // 日记与核心提示词隔离；初始化失败记录故障，不中断其他功能。
    let diary_registry = Arc::new(diary::DiaryRegistry::new(cfg.diary_path()));
    if let Err(e) = diary_registry.init() {
        boot_log.push((log::Level::Error, format!("初始化日记失败: {e}")));
    }
    // 技能注册表：data/skills/<name>/SKILL.md，可复用流程知识，按需加载
    let skill_registry: Arc<skill::SkillRegistry> =
        Arc::new(skill::SkillRegistry::new(cfg.skills_dir()));
    let prompt_asm: Arc<prompt::PromptAssembler> = Arc::new(
        prompt::PromptAssembler::new(soul_registry.clone())
            .with_skills(skill_registry.clone())
            .with_contacts_guidance(),
    );
    let usage_store: Arc<usage::UsageStore> = Arc::new(usage::UsageStore::new(cfg.usage_path()));
    // OCR 引擎只构造句柄，模型在首次 ocr_image 调用时才加载（启动不占内存）
    let ocr_engine = vision::build_engine(&cfg.vision.ocr, cfg.ocr_model_dir());
    // 视觉服务：预处理/观察/缓存都需要文件、模型与用量，放在 engine 之前组装
    let vision_service = Arc::new(vision::VisionService::new(
        store.clone(),
        llm.clone(),
        file_store.clone(),
        usage_store.clone(),
        ocr_engine,
    ));
    let task_store: Arc<scheduler::TaskStore> =
        Arc::new(scheduler::TaskStore::new(cfg.scheduler_path()));
    // 渠道通讯录：普通用户由智能体主动登记（id / name / profile）；
    // 主人由渠道在首次私聊时自动写入（id / 昵称），主人的画像归灵魂模块
    let contact_store: Arc<channel::contact::ContactStore> = Arc::new(
        channel::contact::ContactStore::new(cfg.channel_contacts_path()),
    );
    // 老配置里的 owner_open_id 只作为一次性迁移输入：
    // 通讯录还没有该渠道主人时迁入，之后运行期一律读 ContactStore
    for (channel, raw) in [
        ("feishu", cfg.feishu.owner_open_id.as_str()),
        ("qq", cfg.qq.owner_open_id.as_str()),
    ] {
        let raw = raw.trim();
        if raw.is_empty() { continue; }
        if contact_store.owner(channel).is_some() {
            store.retire_legacy_owner(channel);
            continue;
        }
        let canonical = if raw.starts_with("feishu:") || raw.starts_with("qq:") {
            raw.to_string()
        } else {
            format!("{channel}:{raw}")
        };
        // 旧版本可能把主人也记进用户区，借用它的显示名，但不删除原记录
        let name = contact_store
            .get(&canonical)
            .map(|c| c.name)
            .unwrap_or_default();
        match contact_store.migrate_legacy_owner(channel, raw, &name) {
            Ok(changed) => {
                store.retire_legacy_owner(channel);
                if changed { boot_log.push((
                    log::Level::Info,
                    format!("已将旧配置里的 {channel} 主人迁入通讯录"),
                )); }
            }
            Err(e) => boot_log.push((
                log::Level::Warn,
                format!("迁移 {channel} 主人到通讯录失败: {e}"),
            )),
        }
    }
    // 飞书发送句柄。必须先于 ToolSet 创建 —— 工具层拿的是这个 Arc，
    // 渠道启动时才往里填 api。空句柄下工具会如实回答「渠道未运行」
    let feishu_handle = Arc::new(channel::FeishuHandle::new());
    let qq_handle = Arc::new(channel::QqHandle::new());
    let mut tool_set = tool::ToolSet::new()
        .with_memory(memory_index.clone())
        .with_session(session_store.clone())
        .with_config(store.clone())
        .with_contacts(contact_store.clone())
        .with_scheduler(task_store.clone())
        .with_feishu(feishu_handle.clone())
        .with_qq(qq_handle.clone())
        .with_soul(soul_registry.clone())
        .with_diary(diary_registry.clone())
        .with_skill(skill_registry.clone())
        .with_prompt(prompt_asm.clone())
        // view_image 是否暴露由 [vision].enabled 实时决定，支持设置页热开关
        .with_vision(vision_service.clone());
    // 搜索工具按配置开关注入：不注入就等于对模型完全隐藏，
    // 比注入之后再在调用时拒绝要干净 —— 模型不会反复尝试一个用不了的工具
    if cfg.search.enabled {
        tool_set = tool_set.with_search(tool::web_tools::SearchClient::new(cfg.search.clone()));
        boot_log.push((log::Level::Info, "联网搜索工具已启用".to_string()));
    }
    let tool_registry: Arc<dyn tool::ToolRegistry> = Arc::new(tool_set);
    let engine = Arc::new(engine::Engine::new(
        store.clone(),
        llm.clone(),
        prompt_asm.clone(),
        tool_registry,
        session_store,
        usage_store.clone(),
        vision_service.clone(),
        contact_store.clone(),
    ));

    // 数据运维控制台：持有具体会话存储与向量库的维护视角，
    // 执行时经 engine 的全局队列获得独占许可。
    let maintenance_service = Arc::new(maintenance::MaintenanceService::new(
        store.clone(),
        file_session_store,
        vector_store,
        file_store.clone(),
        engine.clone(),
    ));

    // 供 setup 里启动心跳循环（manage 会 move 原句柄，这里提前 clone）
    let scheduler_engine = engine.clone();
    let scheduler_store = task_store.clone();
    let engine_handle = engine.clone();
    let maintenance_startup = maintenance_service.clone();

    // 渠道对接层：与 scheduler 一样，拿 engine 句柄在后台驱动 ReAct
    // 定时任务通知复用同一组渠道句柄与通讯录（ChannelManager::new 会 move 原句柄）
    let scheduler_feishu = feishu_handle.clone();
    let scheduler_qq = qq_handle.clone();
    let scheduler_contacts = contact_store.clone();
    let channels = Arc::new(channel::ChannelManager::new(
        feishu_handle,
        qq_handle,
        contact_store.clone(),
        heart.clone(),
    ));
    let channel_engine = engine.clone();
    let channel_manager = channels.clone();
    let feishu_cfg = cfg.feishu.clone();
    let qq_cfg = cfg.qq.clone();

    // 4. 构建 Tauri 应用
    tauri::Builder::default()
        // 单实例必须第一个注册：插件按添加顺序运行，第二个进程要在其余初始化之前就被拦下。
        // 这对飞书是硬需求 —— 长连接是集群模式且不广播，两个实例连同一个 app 会把消息
        // 随机分走，表现为「有时回有时不回」。托盘常驻放大了这个风险：用户看不见窗口，
        // 以为没开，又双击一次图标。回调顺带充当「双击图标唤起已隐藏窗口」。
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            tray::show_window(app);
        }))
        .plugin(tauri_plugin_notification::init())
        // 日志尽量早注册，这样后续插件与 setup 的输出都能落盘
        .plugin(logging::plugin(cfg.runtime_log_dir()))
        .plugin(tauri_plugin_log::Builder::new().skip_logger().build())
        .plugin(tauri_plugin_opener::init())
        // 设置页的目录选择器。只用来挑路径 —— 读写文件仍然走沙箱约束的工具层，
        // 这个插件不给模型任何能力，它面向的是坐在电脑前的人
        .plugin(tauri_plugin_dialog::init())
        // store / usage_store / vision_service 还要在 setup 里注册 Provider，
        // manage 传克隆，原句柄留给 setup 闭包
        .manage(store.clone())
        .manage(file_store)
        .manage(memory_index)
        .manage(dream::WorkerState::default())
        .manage(llm)
        .manage(engine)
        .manage(usage_store.clone())
        .manage(vision_service.clone())
        .manage(task_store)
        .manage(contact_store)
        .manage(soul_registry)
        .manage(diary_registry)
        .manage(skill_registry)
        .manage(prompt_asm)
        .manage(channels)
        .manage(heart)
        .manage(maintenance_service)
        .manage(maintenance::soul_diary::SoulDiaryMigration::new(cfg.data_root()))
        .invoke_handler(tauri::generate_handler![
            dream::dream_start,
            dream::dream_stop,
            dream::dream_status,
            dream::dream_logs,
            dream::dream_log_details,
            dream::dream_undo,
            commands::heart::get_heart_state,
            commands::config::get_config,
            commands::config::reload_config,
            commands::config::confirm_inbound_storage,
            commands::config::save_config,
            commands::config::set_active_model,
            commands::config::validate_config,
            commands::config::get_config_path,
            commands::config::init_app,
            commands::files::save_attachment,
            #[cfg(desktop)]
            commands::files::desktop_attachment_preview,
            #[cfg(desktop)]
            commands::files::desktop_attachment_open,
            #[cfg(desktop)]
            commands::files::desktop_attachment_save,
            #[cfg(desktop)]
            commands::files::channel_attachment_status,
            commands::files::resolve_file_path,
            commands::files::cleanup_files,
            commands::vision::vision_status,
            commands::vision::analyze_image,
            commands::vision::get_thumbnail,
            commands::vision::get_thumbnail_data_url,
            commands::chat::chat,
            commands::chat::stop_chat,
            commands::chat::active_runs,
            commands::session::init_session,
            commands::session::create_session,
            commands::session::save_session,
            commands::session::compress_session,
            commands::session::get_current_session,
            commands::session::get_context_usage,
            commands::session::list_sessions,
            commands::session::switch_session,
            commands::session::load_session_history,
            commands::session::read_tool_result_page,
            commands::session::delete_session,
            commands::session::rename_session,
            commands::session::rebuild_memory_index,
            commands::maintenance::maintenance_overview,
            commands::maintenance::maintenance_plan,
            commands::maintenance::run_maintenance,
            commands::maintenance::maintenance_history,
            commands::maintenance::cancel_maintenance,
            commands::maintenance::maintenance_backups,
            commands::maintenance::restore_maintenance_backup,
            commands::usage::query_daily_usage,
            commands::scheduler::create_scheduled_task,
            commands::scheduler::list_scheduled_tasks,
            commands::scheduler::delete_scheduled_task,
            commands::scheduler::toggle_scheduled_task,
            commands::scheduler::update_scheduled_task,
            commands::scheduler::mark_task_read,
            commands::scheduler::get_unread_task_count,
            commands::scheduler::retry_interrupted_task,
            commands::scheduler::reload_scheduled_tasks,
            commands::channel::feishu_start,
            commands::channel::feishu_stop,
            commands::channel::feishu_status,
            commands::channel::feishu_test_connection,
            commands::channel::qq_start,
            commands::channel::qq_stop,
            commands::channel::qq_status,
            commands::channel::qq_test_connection,
            commands::contacts::list_contacts,
            commands::contacts::reload_contacts,
            commands::contacts::update_contact,
            commands::contacts::update_owner,
            commands::contacts::delete_contact,
            commands::soul::list_soul_entries,
            commands::soul::get_soul_entry,
            commands::soul::create_soul_entry,
            commands::soul::update_soul_entry,
            commands::soul::delete_soul_entry,
            commands::soul::set_soul_entry_enabled,
            commands::soul::set_soul_entry_agent_editable,
            commands::soul_migration::preview_soul_diary_migration,
            commands::soul_migration::execute_soul_diary_migration,
            commands::soul_migration::list_soul_diary_migration_backups,
            commands::soul_migration::recover_soul_diary_migration,
            commands::soul_migration::restore_soul_diary_migration,
            commands::diary::list_diary_entries,
            commands::diary::search_diary_entries,
            commands::diary::get_diary_entry,
            commands::diary::get_diary_entry_for_edit,
            commands::diary::copy_diary_entry_to_soul,
            commands::diary::create_diary_entry,
            commands::diary::append_diary_entry,
            commands::diary::update_diary_entry,
            commands::diary::delete_diary_entry,
            commands::skill::list_skills,
            commands::skill::get_skill,
            commands::skill::create_skill,
            commands::skill::update_skill,
            commands::skill::delete_skill,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // 退出流程也要关窗口，此时必须放行，否则 prevent_close 会把退出反锁住
                if tray::is_quitting() {
                    return;
                }
                api.prevent_close();
                tray::hide_to_tray(window);
            }
        })
        .setup(move |app| {
            // 补记 Builder 之前攒下的启动日志，此刻日志插件已接管 log 宏
            for (level, message) in boot_log {
                log::log!(target: "boot", level, "{message}");
            }

            // 心脏先接管 AppHandle；周期任务注册完再 start（见下方调度器）
            heart_handle.attach_app(app.handle().clone());

            // Engine 拿到 AppHandle 后，所有来源的 run 事件都会广播为 session-event
            engine_handle.attach_app(app.handle().clone());
            // run 生命周期 / 工具结果以低频事件进入 Heart（delta 不进入）
            engine_handle.attach_heart(heart_handle.clone());

            // eager 预热：启动时后台加载，不阻塞主线程；失败降级（首次使用时 get_sync 再试）
            if cfg.embedding.load_mode == config::EmbeddingLoadMode::Eager {
                let handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = handle.warmup().await {
                        log::warn!(target: "embedding", "预热失败，将在首次使用时重试: {e}");
                    }
                });
            }
            // 启动定时任务心跳循环（30s tick，静默执行 + 全局事件通知）
            let notifier = Arc::new(scheduler::DefaultTaskNotifier::new(
                app.handle().clone(),
                scheduler_feishu,
                scheduler_qq,
                scheduler_contacts,
            ));
            let scheduler_tasks = scheduler_store.clone();
            if let Err(error) = scheduler_tasks.recover_interrupted() {
                log::error!(target: "scheduler", "保存中断任务失败: {error:#}");
            }
            let scheduler = Arc::new(scheduler::Scheduler::new(
                scheduler_engine,
                scheduler_store,
                app.handle().clone(),
                notifier,
                heart_handle.clone(),
            ));
            app.manage(scheduler.clone());
            // 调度检查必须保持 30s 精度：固定任务，空闲也不降频
            {
                let scheduler = scheduler.clone();
                heart_handle.register_task(heart::HeartTask::new(
                    "scheduler.check",
                    std::time::Duration::from_secs(30),
                    false,
                    move || scheduler.check_due(),
                ));
            }

            // —— 域快照：只读内存 / 轻量状态，不做阻塞 IO ——
            {
                let engine = engine_handle.clone();
                let config = store.clone();
                heart_handle.register_provider(Arc::new(heart::FnProvider::new(
                    "engine",
                    move || {
                        let active = engine.active_runs();
                        let cfg = config.get();
                        serde_json::json!({
                            "pending": engine.pending_count(),
                            "busy": engine.is_busy(),
                            "active_count": active.len(),
                            "active_runs": active,
                            "model": cfg
                                .active_model_config()
                                .map(|m| m.modelname.clone())
                                .unwrap_or_default(),
                        })
                    },
                )));
            }
            {
                let channels = channel_manager.clone();
                heart_handle.register_provider(Arc::new(heart::FnProvider::new(
                    "channels",
                    move || {
                        serde_json::json!({
                            "feishu": channels.status(channel::ChannelKind::Feishu),
                            "qq": channels.status(channel::ChannelKind::Qq),
                        })
                    },
                )));
            }
            {
                let tasks = scheduler_tasks.clone();
                heart_handle.register_provider(Arc::new(heart::FnProvider::new(
                    "scheduler",
                    move || {
                        let all = tasks.list();
                        let enabled = all.iter().filter(|t| t.enabled).count();
                        let items: Vec<_> = all
                            .iter()
                            .map(|t| {
                                serde_json::json!({
                                    "id": t.id,
                                    "name": t.name,
                                    "enabled": t.enabled,
                                    "last_run_at": t.last_run_at,
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "total": all.len(),
                            "enabled": enabled,
                            "unread": tasks.unread_count(),
                            "items": items,
                        })
                    },
                )));
            }
            {
                let vision = vision_service.clone();
                let config = store.clone();
                heart_handle.register_provider(Arc::new(heart::FnProvider::new(
                    "vision",
                    move || {
                        let enabled = config.get().vision.enabled;
                        let model = vision.resolve_model();
                        let available = model.is_some();
                        let model = model.map(|m| m.modelname).unwrap_or_default();
                        serde_json::json!({
                            "enabled": enabled,
                            "available": available,
                            "model": model,
                        })
                    },
                )));
            }

            // —— 健康探测 ——
            {
                let channels = channel_manager.clone();
                let config = store.clone();
                heart_handle.register_check(Arc::new(heart::FnHealthCheck::new(
                    "channels",
                    std::time::Duration::from_secs(30),
                    move || {
                        let cfg = config.get();
                        for (kind, ready) in [
                            (channel::ChannelKind::Feishu, cfg.feishu.is_ready()),
                            (channel::ChannelKind::Qq, cfg.qq.is_ready()),
                        ] {
                            if !ready {
                                continue;
                            }
                            let status = channels.status(kind);
                            if let channel::ChannelStatus::Error { .. } = status {
                                return Err(format!("{}: 连接错误", kind.as_str()));
                            }
                            if !status.is_active() {
                                return Err(format!("{}: 未连接", kind.as_str()));
                            }
                        }
                        Ok(())
                    },
                )));

                let config = store.clone();
                heart_handle.register_check(Arc::new(heart::FnHealthCheck::new(
                    "data_dir",
                    std::time::Duration::from_secs(300),
                    move || {
                        let root = config.get().data_root();
                        if root.is_dir() {
                            Ok(())
                        } else {
                            Err(format!("数据目录不存在: {}", root.display()))
                        }
                    },
                )));

                let config = store.clone();
                heart_handle.register_check(Arc::new(heart::FnHealthCheck::new(
                    "model_config",
                    std::time::Duration::from_secs(300),
                    move || {
                        let cfg = config.get();
                        let Some(model) = cfg.active_model_config() else {
                            return Err("没有可用模型".to_string());
                        };
                        if model.url.trim().is_empty()
                            || model.key.trim().is_empty()
                            || model.modelname.trim().is_empty()
                        {
                            return Err(format!("模型 {} 配置不完整", model.name));
                        }
                        Ok(())
                    },
                )));
            }

            // —— 读盘类的状态更新走 60s 自适应任务（空闲降为 90s）——
            {
                let engine = engine_handle.clone();
                let usage = usage_store.clone();
                let heart = heart_handle.clone();
                heart_handle.register_task(heart::HeartTask::new(
                    "state.session_usage",
                    std::time::Duration::from_secs(60),
                    true,
                    move || {
                        if let Ok(usage) = engine.get_context_usage() {
                            if let Ok(value) = serde_json::to_value(usage) {
                                heart.push_state("session", value);
                            }
                        }
                        if let Ok(value) = serde_json::to_value(usage.query_daily(1)) {
                            heart.push_state("usage", value);
                        }
                    },
                ));
            }

            // 启动即填一次 session / usage，避免首屏与 60s 内快照缺域
            if let Ok(usage) = engine_handle.get_context_usage() {
                if let Ok(value) = serde_json::to_value(usage) {
                    heart_handle.push_state("session", value);
                }
            }
            if let Ok(value) = serde_json::to_value(usage_store.query_daily(1)) {
                heart_handle.push_state("usage", value);
            }

            // 渠道自启：配置开启且凭证齐全才连，否则静默跳过。
            // 两个渠道互相独立，一个失败不影响另一个
            if feishu_cfg.is_ready() {
                match channel_manager.start_feishu(feishu_cfg, channel_engine.clone()) {
                    Ok(()) => log::info!(target: "feishu", "渠道已随应用自启"),
                    Err(e) => log::error!(target: "feishu", "渠道自启失败: {e}"),
                }
            }
            if qq_cfg.is_ready() {
                match channel_manager.start_qq(qq_cfg, channel_engine) {
                    Ok(()) => log::info!(target: "qq", "渠道已随应用自启"),
                    Err(e) => log::error!(target: "qq", "渠道自启失败: {e}"),
                }
            }

            // 周期任务与 Provider 都注册完再启动心脏：首次 refresh 就能带全所有域，
            // 渠道也已进入 Connecting，健康检查不会把正常启动误判为未连接
            heart_handle.start();

            // 托盘：关窗口后靠它承载进程的可见性与控制入口。
            // 放在渠道自启之后，这样首次 refresh 就能读到真实状态
            tray::setup(app.handle())?;

            // 启动体检提醒：延后 8 秒在后台扫描，每天最多一次，不阻塞启动
            {
                use tauri_plugin_notification::NotificationExt;
                let maintenance = maintenance_startup.clone();
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                    let result =
                        tokio::task::spawn_blocking(move || maintenance.startup_reminder()).await;
                    match result {
                        Ok(Ok(Some(count))) => {
                            if let Err(e) = app_handle
                                .notification()
                                .builder()
                                .title("数据运维控制台")
                                .body(format!("启动体检发现 {count} 项待处理，可在设置中查看"))
                                .show()
                            {
                                log::warn!(target: "maintenance", "发送启动提醒失败: {e}");
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            log::warn!(target: "maintenance", "启动体检失败: {e:#}")
                        }
                        Err(e) => {
                            log::warn!(target: "maintenance", "启动体检线程失败: {e}")
                        }
                    }
                });
            }

            log::info!(target: "app", "Avalon {} 启动完成", env!("CARGO_PKG_VERSION"));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
