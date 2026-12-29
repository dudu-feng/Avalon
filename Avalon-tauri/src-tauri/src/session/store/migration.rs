// 旧数据迁移：工具链清洗、分渠道 current → 统一 main 会话。
//
// 迁移只写标记成功的批次；任何文件失败都不写标记，下次启动重试，失败文件不删除。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use std::fs;

type CleanupChange = (PathBuf, Vec<u8>, Vec<u8>, usize);

fn entries_if_present(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries.collect::<std::io::Result<Vec<_>>>()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("读取迁移目录失败: {}", dir.display())),
    }
}
fn json_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in entries_if_present(dir)? {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            anyhow::ensure!(
                entry.file_type()?.is_file(),
                "迁移来源不是普通文件: {}",
                path.display()
            );
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}
fn child_directories(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in entries_if_present(dir)? {
        let kind = entry.file_type()?;
        anyhow::ensure!(!kind.is_symlink(), "迁移目录存在重定向");
        if kind.is_dir() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}
fn plan_message_cleanup(path: &Path, raw: bool, changes: &mut Vec<CleanupChange>) -> Result<()> {
    let before = fs::read(path)?;
    let mut value: serde_json::Value = serde_json::from_slice(&before)?;
    let items = if raw && value.is_array() {
        &value
    } else {
        &value["messages"]
    };
    // 缺省空消息的旧会话兼容，raw 则必须有明确消息数组。
    if items.is_null() && !raw {
        return Ok(());
    }
    if raw && items.get(0).is_some_and(|m| m.get("turn_id").is_some()) {
        // 此清洗器仅处理旧版扁平消息，不能重写已转换的轮次。
        return Ok(());
    }
    let originals = items.as_array().context("清洗来源缺少消息数组")?;
    let parsed: Vec<Message> = serde_json::from_value(items.clone())?;
    let mut cleaned = parsed.clone();
    let removed = sanitize_tool_chains(&mut cleaned);
    if removed == 0 {
        return Ok(());
    }
    let wanted = cleaned
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut next = wanted.iter().peekable();
    let mut kept = Vec::new();
    for (original, parsed) in originals.iter().zip(parsed.iter()) {
        let parsed = serde_json::to_value(parsed)?;
        if next.peek().is_some_and(|v| **v == parsed) {
            kept.push(original.clone());
            next.next();
        }
    }
    anyhow::ensure!(next.next().is_none(), "清洗消息映射失败");
    let kept = serde_json::Value::Array(kept);
    if raw && value.is_array() {
        value = kept;
    } else {
        value["messages"] = kept;
    }
    changes.push((
        path.to_path_buf(),
        before,
        serde_json::to_vec_pretty(&value)?,
        removed,
    ));
    Ok(())
}
use super::{
    FileSessionStore, ACTIVE_SESSION_KEY, TOOLCHAIN_CLEANUP_MARKER, UNIFIED_SESSION_MARKER,
};
use crate::session::context::{build_history_messages, estimate_messages_tokens, ContextBudget};
use crate::session::migrate::{
    complete_tool_turn, dedup_key, group_turns, prepare_merge_group, sanitize_tool_chains,
    MigrationReport,
};
use crate::session::types::{Message, SessionData, SessionStats, SessionStatus};
use crate::session::{now_id_ts, RecallAccess, RecallTarget, SessionStore};

impl FileSessionStore {
    /// 先只读校验整批来源，再保护原件并清洗；旧 v1 标记不替代本次核验。
    pub fn cleanup_legacy_tool_chains(&self) -> Result<usize> {
        let marker = self.session_path().join(TOOLCHAIN_CLEANUP_MARKER);
        if marker.try_exists()? {
            return Ok(0);
        }
        let mut changes = Vec::new();
        for path in json_files(&self.session_path().join("current"))? {
            let data = self.read_session_file(&path)?;
            anyhow::ensure!(!data.id.is_empty(), "会话缺少 ID: {}", path.display());
            plan_message_cleanup(&path, false, &mut changes)?;
        }
        for dir in child_directories(&self.history_dir())? {
            let id = dir
                .file_name()
                .and_then(|n| n.to_str())
                .context("归档目录名非法")?;
            super::files::ensure_safe_session_id(id)?;
            let index = dir.join("index.json");
            if index.try_exists()? {
                let data = self.read_session_file(&index)?;
                anyhow::ensure!(data.id == id, "归档目录与会话 ID 不符: {}", index.display());
                plan_message_cleanup(&index, false, &mut changes)?;
            }
            for path in json_files(&dir.join("raw"))? {
                let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
                    .with_context(|| format!("解析原始块失败: {}", path.display()))?;
                let stem = path
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .context("原始块名非法")?;
                if stem.starts_with("merged_")
                    && matches!(value["type"].as_str(), Some("stage_memory" | "merged_summary"))
                    && value["merged_from_chunks"].as_array().is_some_and(|ids| !ids.is_empty() && ids.iter().all(serde_json::Value::is_string))
                    && value.get("messages").is_none()
                {
                    continue;
                }
                if !value.is_array() {
                    anyhow::ensure!(
                        value["kind"] == "messages"
                            && value["session_id"] == id
                            && value["chunk"].as_str() == Some(stem),
                        "原始块归属或形状不符: {}",
                        path.display()
                    );
                }
                anyhow::ensure!(
                    stem.parse::<u64>()
                        .is_ok_and(|n| n > 0 && n.to_string() == stem)
                        || (stem.starts_with("merged_") && value.is_array()),
                    "原始块编号非法"
                );
                plan_message_cleanup(&path, true, &mut changes)?;
            }
        }
        // 任何预检错误都不会写入；任一备份失败也不开始改写。
        for (path, before, _, _) in &changes {
            let saved = self.preserve_file(path, "cleanup", false)?;
            anyhow::ensure!(std::fs::read(saved)? == *before, "清洗原件备份校验失败");
        }
        let mut removed = 0;
        for (path, before, after, n) in changes {
            anyhow::ensure!(std::fs::read(&path)? == before, "清洗来源已变化");
            self.write_atomic(&path, &after)?;
            removed += n;
        }
        self.write_atomic(&marker, format!("removed={removed}\n").as_bytes())?;
        Ok(removed)
    }

    /// 一次性把旧的分渠道 current 迁移到统一会话 `current/main.json`。
    ///
    /// 步骤：app → main（保留原 id）→ 其余 current 归档为 Archived →
    /// 合并未压缩消息（去重 + token 预算）→ 删除旧 current → 写标记。
    /// 任何文件失败都不写标记，下次启动重试；失败文件不删除。
    pub fn migrate_to_main_session(&self) -> Result<MigrationReport> {
        let root = self.session_path();
        let marker = root.join(UNIFIED_SESSION_MARKER);
        if marker.is_file() {
            return Ok(MigrationReport::default());
        }

        let current_dir = root.join("current");
        if !current_dir.is_dir() {
            std::fs::create_dir_all(&current_dir)
                .with_context(|| format!("创建 current 目录失败: {}", current_dir.display()))?;
        }

        // 直接从维护台重试也必须经过可信清洗；失败时不消耗任何旧来源。
        self.cleanup_legacy_tool_chains()?;
        let main_path = current_dir.join(format!("{ACTIVE_SESSION_KEY}.json"));
        let app_path = current_dir.join("app.json");
        let mut report = MigrationReport::default();
        // 全量分类先于 app 发布、归档或删除，不能让枚举顺序决定谁覆盖谁。
        let inputs: Vec<_> = json_files(&current_dir)?
            .into_iter()
            .filter(|p| p != &main_path)
            .map(|p| self.read_session_file(&p).map(|d| (p, d)))
            .collect::<Result<_>>()?;
        let main = if main_path.try_exists()? {
            Some(self.read_session_file(&main_path)?)
        } else {
            inputs
                .iter()
                .find(|(p, _)| p == &app_path)
                .map(|(_, d)| d.clone())
        };
        let mut identities = std::collections::HashMap::new();
        for (path, data) in &inputs {
            let check = (|| -> Result<()> {
                super::files::ensure_safe_session_id(&data.id)?;
                let identity = migration_identity(path, data)?;
                if let Some(prior) = identities.insert(data.id.clone(), identity.clone()) {
                    anyhow::ensure!(prior == identity, "多个旧渠道同 ID 内容冲突: {}", data.id);
                }
                if let Some(main) = main.as_ref().filter(|m| m.id == data.id) {
                    let main_source = if main_path.try_exists()? {
                        &main_path
                    } else {
                        &app_path
                    };
                    anyhow::ensure!(
                        migration_identity(main_source, main)? == identity,
                        "旧渠道与主槽位内容冲突: {}",
                        data.id
                    );
                    return Ok(());
                }
                let index = self.history_dir().join(&data.id).join("index.json");
                if index.try_exists()? {
                    let saved = self.read_session_file(&index)?;
                    anyhow::ensure!(saved.id == data.id, "归档 ID 与目录不符");
                    anyhow::ensure!(
                        migration_identity(&index, &saved)? == identity
                            || (saved.status != SessionStatus::Archived
                                && super::session_empty(&saved)
                                && saved.compress_round == 0),
                        "旧渠道与现存归档内容冲突: {}",
                        data.id
                    );
                }
                if super::session_empty(data) {
                    anyhow::ensure!(data.compress_round == 0, "空尾部仍有原始历史");
                    let dir = self.history_dir().join(&data.id);
                    anyhow::ensure!(
                        entries_if_present(&dir)?
                            .iter()
                            .all(|e| e.file_name() == "index.json")
                            && !self
                                .session_path()
                                .join("artifacts")
                                .join(&data.id)
                                .try_exists()?,
                        "空旧会话仍有恢复材料: {}",
                        data.id
                    );
                }
                Ok(())
            })();
            if let Err(e) = check {
                log::warn!(target: "session", "迁移预检失败 {}: {e:#}", path.display());
                report.failures += 1;
            }
        }
        if !report.is_clean() {
            return Ok(report);
        }
        let mut consumed_app: Option<PathBuf> = None;

        // ① app → main：保留旧 id，raw / 向量 chunk / artifact 都不失效
        if !main_path.is_file() && app_path.is_file() {
            match self.read_session_file(&app_path) {
                Ok(app) => {
                    let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&app_path)?)?;
                    raw["status"] = serde_json::json!(SessionStatus::Active);
                    let bytes = serde_json::to_vec_pretty(&raw)?;
                    self.write_atomic(&main_path, &bytes)?;
                    self.write_atomic(&self.history_dir().join(&app.id).join("index.json"), &bytes)?;
                    consumed_app = Some(app_path.clone());
                }
                Err(e) => {
                    log::warn!(
                        target: "session",
                        "迁移：解析 app 会话失败，本次不删除任何旧 current: {e:#}"
                    );
                    report.failures += 1;
                }
            }
        }

        // 没有可迁移的 app 时，创建全新的 main 槽位
        if !main_path.is_file() {
            let fresh = self.allocate_session(&now_id_ts())?;
            self.write_session_file(&main_path, &fresh)?;
            self.write_session_index(&fresh)?;
        }

        let mut main_data = self.read_session_file(&main_path)?;
        main_data.status = SessionStatus::Active;
        if main_data.id.is_empty() {
            anyhow::bail!("迁移失败：main 会话缺少 id");
        }
        let main_id = main_data.id.clone();
        let uses_turns = serde_json::from_slice::<serde_json::Value>(&fs::read(&main_path)?)?
            .get("turns").is_some();

        // ② 归档其余旧 current，并收集未压缩消息
        let cfg = self.config.get();
        let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory)
            .trigger_tokens;
        let mut merge: Vec<(String, Vec<Message>)> = Vec::new();
        let mut delete_paths: Vec<PathBuf> = consumed_app.into_iter().collect();

        for entry in std::fs::read_dir(&current_dir)
            .with_context(|| format!("读取 current 目录失败: {}", current_dir.display()))?
        {
            let path = entry.context("读取 current 条目失败")?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if path == main_path || delete_paths.iter().any(|p| p == &path) {
                continue;
            }

            let mut data = match self.read_session_file(&path) {
                Ok(data) => data,
                Err(e) => {
                    log::warn!(
                        target: "session",
                        "迁移：跳过无法解析的 session {}: {e:#}",
                        path.display()
                    );
                    report.failures += 1;
                    continue;
                }
            };
            if data.id.is_empty() {
                log::warn!(target: "session", "迁移：跳过缺少 id 的 session {}", path.display());
                report.failures += 1;
                continue;
            }

            // 同文主槽位已是权威副本；不能把它的索引降为 Archived。
            if data.id == main_id {
                delete_paths.push(path);
                continue;
            }
            // 空旧输入已经过恢复材料预检，只在主文件和索引提交后清理一次。
            if super::session_empty(&data) {
                delete_paths.push(path);
                continue;
            }

            data.status = SessionStatus::Archived;
            let index = self.history_dir().join(&data.id).join("index.json");
            let reusable = index.try_exists()? && {
                let saved = self.read_session_file(&index)?;
                saved.status == SessionStatus::Archived
                    && migration_identity(&index, &saved)? == migration_identity(&path, &data)?
            };
            if let Err(e) = if reusable {
                Ok(())
            } else {
                // 先保存原始来源和全部扩展字段；只改变状态，不能先写展示默认值。
                let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
                raw["status"] = serde_json::json!(SessionStatus::Archived);
                self.write_atomic(&index, &serde_json::to_vec_pretty(&raw)?)
            } {
                log::warn!(
                    target: "session",
                    "迁移：归档会话 {} 失败: {e:#}",
                    data.id
                );
                report.failures += 1;
                continue;
            }
            report.archived += 1;

            for (turn, mut group) in group_turns(&data.messages).into_iter().enumerate() {
                // 参数也属于受限工具记录，即使没有全文引用也不能用轮次补齐授信。
                if !verifiable_tool_origins(&group)? {
                    report.skipped_turns += 1;
                    log::warn!(target: "session", "迁移：工具来源无法核实，整轮保留在归档 {}", data.id);
                    continue;
                }
                if uses_turns {
                    // 同一轮重试时比较写入后可回读的记录。无法安全合并的轮次只留原归档。
                    match super::turns::project_legacy_turn(&group, &data.id, turn + 1) {
                        Ok(saved) => group = saved,
                        Err(_) => {
                            report.skipped_turns += 1;
                            continue;
                        }
                    }
                } else {
                    prepare_merge_group(&mut group, Some((&data.id, turn)));
                }
                merge.push((data.id.clone(), group));
            }
            delete_paths.push(path);
        }

        // ③ 按轮次时间排序，从新到旧在预算内选入；main 原有消息始终保留
        merge.sort_by(|a, b| turn_time(&a.1).cmp(turn_time(&b.1)));
        // 已合并的轮次可能已进入主会话 raw，重试也必须识别，不能再次追加。
        let main_history = self.read_session_raw_messages(&main_id)?;
        let mut seen = HashSet::new();
        for mut group in group_turns(&main_history) {
            prepare_merge_group(&mut group, None);
            seen.insert(dedup_key(&group)?);
        }
        let main_tokens = estimate_messages_tokens(&build_history_messages(&main_data));
        let mut remaining = budget.saturating_sub(main_tokens);
        let mut selected_rev: Vec<(String, Vec<Message>)> = Vec::new();

        for (idx, (old_id, group)) in merge.into_iter().enumerate().rev() {
            let key = dedup_key(&group)?;
            if seen.contains(&key) {
                continue;
            }
            if !complete_tool_turn(&group) {
                report.skipped_turns += 1;
                log::warn!(target: "session", "迁移：工具配对无法确认，整轮保留在归档 {old_id}");
                continue;
            }
            let mut projection = SessionData::empty();
            projection.messages = group.clone();
            let cost = estimate_messages_tokens(&build_history_messages(&projection));
            if cost > remaining {
                // 选满即停止，更旧的轮次完整留在归档会话里
                report.skipped_turns += idx + 1;
                break;
            }
            remaining -= cost;
            seen.insert(key);
            selected_rev.push((old_id, group));
        }

        let selected: Vec<(String, Vec<Message>)> = selected_rev.into_iter().rev().collect();
        let mut merged_messages: Vec<Message> = Vec::new();
        let mut references: HashSet<String> = main_history
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    artifact: Some(a), ..
                } => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        for (old_id, group) in &selected {
            if let Err(error) = self.copy_artifacts_to(&main_id, old_id, group, &references) {
                report.failures += 1;
                report.skipped_turns += 1;
                log::warn!(target: "session", "迁移：工具全文无法安全复制，整轮保留在归档 {old_id}: {error:#}");
                continue;
            }
            for message in group {
                if let Message::Tool {
                    artifact: Some(a), ..
                } = message
                {
                    references.insert(a.id.clone());
                }
            }
            merged_messages.extend(group.iter().cloned());
        }
        report.merged_messages = merged_messages.len();

        if !merged_messages.is_empty() {
            merged_messages.extend(std::mem::take(&mut main_data.messages));
            main_data.messages = merged_messages;
            // 旧轮次的时间早于 main 原消息，锚点已失效，交给 provider 重新锚定
            main_data.stats = SessionStats::default();
        }
        self.write_session_file(&main_path, &main_data)?;
        self.write_session_index(&main_data)?;

        // ④ 归档与合并都成功后删除旧 current
        for path in delete_paths {
            if let Err(e) = std::fs::remove_file(&path) {
                log::warn!(
                    target: "session",
                    "迁移：删除旧 current 失败 {}: {e:#}",
                    path.display()
                );
                report.failures += 1;
            }
        }

        if report.is_clean() {
            std::fs::write(
                &marker,
                format!(
                    "archived={}\nmerged={}\nskipped={}\n",
                    report.archived, report.merged_messages, report.skipped_turns
                ),
            )
            .with_context(|| format!("写入迁移标记失败: {}", marker.display()))?;
            log::info!(
                target: "session",
                "统一会话迁移完成：归档 {} 个旧会话，合并 {} 条消息，跳过 {} 个超预算轮次",
                report.archived,
                report.merged_messages,
                report.skipped_turns
            );
        } else {
            log::warn!(
                target: "session",
                "统一会话迁移未完全成功（{} 个文件失败），下次启动将重试",
                report.failures
            );
        }

        Ok(report)
    }

    /// 整轮预检来源与同名正文后才复制；目标只复用相同字节，发布引用前必须全部成功。
    fn copy_artifacts_to(
        &self,
        main_id: &str,
        old_id: &str,
        messages: &[Message],
        reserved: &HashSet<String>,
    ) -> Result<()> {
        use std::io::Write;
        let root = self.session_path().canonicalize()?;
        let mut files = Vec::new();
        let mut ids = HashSet::new();
        let mut bytes = 0usize;
        for message in messages {
            let Message::Tool {
                artifact: Some(reference),
                ..
            } = message
            else {
                continue;
            };
            anyhow::ensure!(
                crate::session::artifact::is_safe_id(&reference.id)
                    && !reserved.contains(&reference.id)
                    && ids.insert(reference.id.clone()),
                "工具全文引用在主会话中无法保持唯一"
            );
            // 复用真实回读的归属、来源、唯一性和扫描限制，不能拼路径绕过。
            let text = self.recall_tool_record(
                old_id,
                RecallTarget::Artifact(&reference.id),
                RecallAccess::Desktop,
            )?;
            bytes = bytes.checked_add(text.len()).context("工具全文大小溢出")?;
            anyhow::ensure!(
                bytes <= super::recall::MAX_SCAN_BYTES,
                "整轮工具全文超过校验预算"
            );
            let relative = PathBuf::from("artifacts")
                .join(main_id)
                .join(format!("{}.txt", reference.id));
            crate::maintenance::backup::ensure_safe_path(&root, &relative)?;
            let target = root.join(relative);
            if target.try_exists()? {
                anyhow::ensure!(
                    crate::session::artifact::is_available(&root, main_id, reference)
                        && fs::read(&target)? == text.as_bytes(),
                    "主会话存在同名异文工具全文"
                );
            }
            files.push((target, text));
        }
        for (target, text) in files {
            fs::create_dir_all(target.parent().context("工具全文缺少父目录")?)?;
            let mut output = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    anyhow::ensure!(
                        fs::read(&target)? == text.as_bytes(),
                        "工具全文在预检后发生冲突"
                    );
                    continue;
                }
                Err(e) => return Err(e).context("创建工具全文副本失败"),
            };
            let result = (|| -> Result<()> {
                output.write_all(text.as_bytes())?;
                output.sync_all()?;
                anyhow::ensure!(
                    fs::read(&target)? == text.as_bytes(),
                    "工具全文副本校验失败"
                );
                Ok(())
            })();
            drop(output);
            if result.is_err() {
                // 只清理本调用独占创建但未成功发布引用的文件。
                let _ = fs::remove_file(&target);
            }
            result?;
        }
        Ok(())
    }
}

fn verifiable_tool_origins(group: &[Message]) -> Result<bool> {
    for message in group {
        if let Message::Tool { origin, .. } = message {
            let Some(origin) = origin else {
                return Ok(false);
            };
            let raw = serde_json::to_value(origin)?;
            if !super::recall::identifiable_source(&raw)
                || !crate::session::recall_origin_matches(origin, origin)
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// 比较正文和未知字段，只有活动/归档状态差异可以忽略。
fn migration_identity(path: &Path, data: &SessionData) -> Result<serde_json::Value> {
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    let mut value = serde_json::to_value(data)?;
    let fields = value.as_object_mut().context("会话形状非法")?;
    for (key, item) in raw.as_object().context("会话形状非法")? {
        if key != "turns" && !fields.contains_key(key) {
            fields.insert(key.clone(), item.clone());
        }
    }
    fields.remove("status");
    Ok(value)
}

/// 一轮消息的排序时间（取首条消息的 time）
fn turn_time(group: &[Message]) -> &str {
    match group.first() {
        Some(Message::User { time, .. })
        | Some(Message::Assistant { time, .. })
        | Some(Message::Tool { time, .. }) => time,
        None => "",
    }
}
