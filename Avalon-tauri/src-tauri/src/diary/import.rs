use std::fs;
use std::io::ErrorKind;
use std::sync::RwLockWriteGuard;

use anyhow::{bail, Result};

use super::{now_utc, storage, DiaryEntry, DiaryRegistry, Index, Journal, Operation};

/// 跨库操作持有日记锁，不能再调用自动取锁的公开接口。
pub(crate) struct DiaryImport<'a> {
    registry: &'a DiaryRegistry,
    index: Index,
    _guard: RwLockWriteGuard<'a, ()>,
}

impl DiaryRegistry {
    pub(crate) fn lock_import(&self) -> Result<DiaryImport<'_>> {
        let guard = self.write_guard()?;
        Ok(DiaryImport {
            registry: self,
            index: storage::load_index(&self.diary_dir)?,
            _guard: guard,
        })
    }
}

impl DiaryImport<'_> {
    pub(crate) fn entries(&self) -> &[DiaryEntry] {
        &self.index.entries
    }

    pub(crate) fn read(&self, id: &str) -> Result<String> {
        storage::read_content(&self.registry.diary_dir, id)
    }

    pub(crate) fn plan(&self, title: &str, source_id: &str) -> DiaryEntry {
        let now = now_utc();
        DiaryEntry {
            id: format!("diary-{}", storage::unique_token()),
            title: title.to_string(),
            created_at: None,
            updated_at: now.clone(),
            revision: 1,
            source_soul_id: Some(source_id.to_string()),
            imported_at: Some(now),
        }
    }

    pub(crate) fn check_vacant(&self, id: &str) -> Result<()> {
        storage::validate_id(id)?;
        let dir = &self.registry.diary_dir;
        storage::reject_symlink(&dir.join("entries"))?;
        let path = storage::content_path(dir, id);
        storage::reject_symlink(&path)?;
        if path.try_exists()? {
            bail!("日记 '{id}' 已存在未登记的正文，拒绝覆盖");
        }
        // 日记可能已在两次恢复之间被用户删除；不能把删除当作尚未复制。
        let trash = dir.join("trash");
        storage::reject_symlink(&trash)?;
        match fs::read_dir(trash) {
            Ok(files) => {
                let prefix = format!("{id}-r");
                for file in files {
                    if file?.file_name().to_string_lossy().starts_with(&prefix) {
                        bail!("迁移目标日记 '{id}' 已删除，拒绝重新创建");
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    pub(crate) fn insert(&mut self, entry: &DiaryEntry, content: &str) -> Result<()> {
        if self
            .entries()
            .iter()
            .any(|item| item.id == entry.id || item.source_soul_id == entry.source_soul_id)
        {
            bail!("迁移目标已存在，拒绝覆盖");
        }
        self.check_vacant(&entry.id)?;
        let mut next = self.index.clone();
        next.entries.push(entry.clone());
        storage::commit(
            &self.registry.diary_dir,
            Journal::new(
                Operation::Import,
                entry.id.clone(),
                self.index.clone(),
                next.clone(),
                None,
                Some(content.to_string()),
            ),
        )?;
        self.index = next;
        Ok(())
    }

    pub(crate) fn remove(&mut self, entry: &DiaryEntry) -> Result<()> {
        self.registry
            .delete_locked(self.index.clone(), &entry.id, entry.revision)?;
        self.index.entries.retain(|item| item.id != entry.id);
        Ok(())
    }
}
