// 两条旧格式升级路径共用整批预检；任何已有正文均不得被迁移覆盖。
use super::*;
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

const LEGACY_BACKUP_DIR: &str = "legacy-originals";

struct LegacyDocument {
    file: &'static str,
    original: Option<Vec<u8>>,
    sections: Vec<(String, String)>,
}

impl SoulRegistry {
    /// 缺索引不等于首次启动；中断材料和孤立正文必须交由恢复处理。
    pub(super) fn check_unindexed_directory(&self, allow_legacy: bool) -> Result<()> {
        check_directory(&self.prompt_dir)?;
        let dir = match fs::read_dir(&self.prompt_dir) {
            Ok(dir) => dir,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).context("检查无索引的灵魂目录失败"),
        };
        for item in dir {
            let item = item.context("读取灵魂目录项失败")?;
            let name = item.file_name();
            if allow_legacy && (name == LEGACY_SOUL_FILE || name == LEGACY_PROFILE_FILE) {
                continue;
            }
            if name == ENTRIES_DIR {
                check_directory(&item.path())?;
                if fs::read_dir(item.path())?.next().transpose()?.is_none() {
                    continue;
                }
            }
            anyhow::bail!(
                "灵魂注册表索引缺失，但存在正文或中断材料：{}；请恢复索引，原件未改动",
                item.path().display()
            );
        }
        Ok(())
    }

    pub(super) fn initialize_missing_index(&self) -> Result<()> {
        self.check_unindexed_directory(true)?;
        // 两份源文档均读完并解析成功，才允许创建备份、种子或索引。
        let soul = read_legacy(&self.prompt_dir, LEGACY_SOUL_FILE, SOUL_SEED)?;
        let profile = read_legacy(&self.prompt_dir, LEGACY_PROFILE_FILE, PROFILE_SEED)?;
        let documents = [soul, profile];
        let items = self
            .build_initial_entries(documents[0].sections.clone(), documents[1].sections.clone());
        let mut files = Vec::new();
        for document in &documents {
            if let Some(bytes) = &document.original {
                files.push((
                    self.prompt_dir.join(LEGACY_BACKUP_DIR).join(document.file),
                    bytes.as_slice(),
                ));
            }
        }
        for (entry, content) in &items {
            files.push((self.migration_content_path(entry)?, content.as_bytes()));
        }
        publish_new_files(&files)?;
        let entries: Vec<_> = items.into_iter().map(|(entry, _)| entry).collect();
        self.write_all(&entries)?;
        for document in &documents {
            if let Some(original) = &document.original {
                let path = self.prompt_dir.join(document.file);
                anyhow::ensure!(
                    fs::read(&path)? == *original,
                    "旧文档在迁移时发生变化，已保留原路径与备份：{}",
                    path.display()
                );
                fs::remove_file(&path).with_context(|| {
                    format!(
                        "迁移已提交，旧文档清理失败，逐字备份位于 {LEGACY_BACKUP_DIR}/{}",
                        document.file
                    )
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn upgrade_existing_index(&self) -> Result<()> {
        check_directory(&self.prompt_dir)?;
        let meta = fs::symlink_metadata(&self.path)?;
        anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "灵魂注册表索引不是普通文件，原件未改动"
        );
        let raw = fs::read(&self.path)
            .with_context(|| format!("读取灵魂注册表失败: {}", self.path.display()))?;
        let value: serde_json::Value =
            serde_json::from_slice(&raw).context("解析灵魂注册表失败，原索引未改动")?;
        let array = value.as_array().context("灵魂注册表必须是条目数组")?;
        let mut items = Vec::with_capacity(array.len());
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        let mut inline_count = 0;
        for value in array {
            let (entry, content) = match (value.get("content"), value.get("content_file")) {
                (Some(serde_json::Value::String(_)), None) => {
                    let old: LegacyEntry = serde_json::from_value(value.clone())
                        .context("旧版灵魂条目形状不合法，整批未迁移")?;
                    inline_count += 1;
                    let entry = SoulEntry {
                        content_file: Self::content_file_for(&old.id),
                        agent_editable: old.kind != EntryKind::System
                            && old.agent_editable.unwrap_or(old.kind == EntryKind::Seed),
                        id: old.id,
                        kind: old.kind,
                        category: old.category,
                        title: old.title,
                        order: old.order,
                        enabled: old.enabled,
                    };
                    (entry, Some(old.content))
                }
                (None, Some(serde_json::Value::String(_))) => {
                    let entry: SoulEntry =
                        serde_json::from_value(value.clone()).context("灵魂索引条目形状不合法")?;
                    (entry, None)
                }
                _ => anyhow::bail!("灵魂条目必须明确使用内嵌或外置正文，整批未迁移"),
            };
            self.migration_content_path(&entry)?;
            anyhow::ensure!(
                ids.insert(entry.id.clone())
                    && paths.insert(entry.content_file.to_ascii_lowercase()),
                "灵魂条目 ID 或正文路径重复，整批未迁移"
            );
            items.push((entry, content));
        }
        if inline_count == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            inline_count == items.len(),
            "灵魂注册表混合了内嵌与外置正文，请恢复一致格式；索引及正文未改动"
        );
        let files = items
            .iter()
            .map(|(entry, content)| {
                Ok((
                    self.migration_content_path(entry)?,
                    content.as_ref().expect("内嵌格式已整批预检").as_bytes(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let entries = items
            .iter()
            .map(|(entry, _)| entry.clone())
            .collect::<Vec<_>>();
        // 索引替换失败会留下同文临时索引，可重试；不明临时索引不能覆盖。
        let temporary = self.path.with_extension("json.tmp");
        match fs::symlink_metadata(&temporary) {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.is_file()
                        && !meta.file_type().is_symlink()
                        && fs::read(&temporary)? == serde_json::to_vec_pretty(&entries)?,
                    "灵魂注册表存在不同内容或类型异常的临时索引，请先恢复；原件未改动"
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("预检灵魂临时索引失败"),
        }
        publish_new_files(&files)?;
        self.write_all(&entries)
    }
}

fn read_legacy(
    dir: &Path,
    file: &'static str,
    fallback: &[(&str, &str)],
) -> Result<LegacyDocument> {
    let path = dir.join(file);
    match fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "旧文档不是普通文件，未初始化，原件仍在：{}",
            path.display()
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).context("预检旧文档失败，未初始化"),
    }
    let original = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("读取旧文档失败，未初始化：{}", path.display()))
        }
    };
    let text = original
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .with_context(|| {
            format!(
                "旧文档不是有效 UTF-8，请先恢复编码，原字节仍在：{}",
                path.display()
            )
        })?
        .unwrap_or("");
    let sections = if text.trim().is_empty() {
        fallback
            .iter()
            .map(|(t, c)| (t.to_string(), c.to_string()))
            .collect()
    } else {
        let sections = extract_sections(text);
        anyhow::ensure!(
            !sections.is_empty() && sections.iter().all(|(title, _)| !title.is_empty()),
            "旧文档没有可安全迁移的二级标题节，请手动整理；原字节仍在：{}",
            path.display()
        );
        if text
            .lines()
            .take_while(|line| !line.starts_with("## "))
            .any(|line| !line.trim().is_empty())
        {
            log::warn!(target: "soul", "旧文档 {} 的首节前文字未注入核心，仅迁移明确节；迁移成功后可在 {LEGACY_BACKUP_DIR}/{file} 找回完整原字节", path.display());
        }
        sections
    };
    Ok(LegacyDocument {
        file,
        original,
        sections,
    })
}

fn check_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "迁移目录类型异常，原件未改动：{}",
            path.display()
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("检查迁移目录失败：{}", path.display()))
        }
    }
    Ok(())
}

/// 先核对全部最终路径，再暂存全部内容，最后只发布不存在的文件。
/// 已有同文用于断点重试；异文、目录或读取故障均在写入前拒绝。
fn publish_new_files(files: &[(PathBuf, &[u8])]) -> Result<()> {
    let mut missing = Vec::new();
    for (path, bytes) in files {
        check_directory(path.parent().context("迁移目标缺少父目录")?)?;
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.is_file() && !meta.file_type().is_symlink(),
                    "迁移正文目标不是普通文件：{}",
                    path.display()
                );
                anyhow::ensure!(
                    fs::read(path)? == *bytes,
                    "迁移正文与已有文件冲突，未覆盖：{}",
                    path.display()
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => missing.push((path, bytes)),
            Err(err) => {
                return Err(err).with_context(|| format!("预检迁移正文失败：{}", path.display()))
            }
        }
    }
    let mut staged = StagedFiles(Vec::new());
    for (path, bytes) in &missing {
        fs::create_dir_all(path.parent().context("迁移目标缺少父目录")?)?;
        let temporary = path.with_extension(format!("upgrade-{:032x}.tmp", rand::random::<u128>()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("创建迁移暂存文件失败：{}", temporary.display()))?;
        staged.0.push(temporary);
        file.write_all(bytes).context("暂存迁移正文失败")?;
        file.sync_all().context("同步迁移正文失败")?;
    }
    for ((path, bytes), temporary) in missing.iter().zip(&staged.0) {
        // 同目录硬链接以独占方式发布完整字节，不会覆盖预检后出现的正文。
        match fs::hard_link(temporary, path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                anyhow::ensure!(
                    fs::read(path)? == **bytes,
                    "发布时正文发生冲突，未覆盖：{}",
                    path.display()
                );
            }
            Err(err) => {
                return Err(err).with_context(|| format!("发布迁移正文失败：{}", path.display()))
            }
        }
    }
    Ok(())
}

struct StagedFiles(Vec<PathBuf>);
impl Drop for StagedFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}
