// 维护运行的备份写入器。
//
// 备份目录：data/maintenance/backups/{run_id}/，按源文件相对 data_root 的路径镜像。
// 只备份本步骤真正会改写的文件；写入前全部备份，任一失败则中止本次步骤。
// 向量索引与缓存不备份（可按会话文件重建）。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub struct BackupWriter {
    root: PathBuf,
    data_root: PathBuf,
    files: usize,
    bytes: u64,
}

impl BackupWriter {
    pub fn new(root: PathBuf, data_root: PathBuf) -> Self {
        Self {
            root,
            data_root,
            files: 0,
            bytes: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn files(&self) -> usize {
        self.files
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 把源文件复制到备份目录。同一文件重复调用只复制一次。
    ///
    /// 源文件必须位于 data_root 之内：备份路径按相对路径推导，
    /// 避免 `..` 或盘符进入备份目录结构。
    pub fn backup(&mut self, source: &Path) -> Result<()> {
        let relative = source.strip_prefix(&self.data_root).with_context(|| {
            format!(
                "拒绝备份数据根目录之外的文件: {}（data_root={}）",
                source.display(),
                self.data_root.display()
            )
        })?;
        if relative.as_os_str().is_empty() {
            bail!("备份源路径为空: {}", source.display());
        }

        let metadata = fs::metadata(source)
            .with_context(|| format!("读取待备份文件失败: {}", source.display()))?;
        if !metadata.is_file() {
            bail!("待备份路径不是文件: {}", source.display());
        }

        let dest = self.root.join(relative);
        if dest.exists() {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建备份目录失败: {}", parent.display()))?;
        }
        fs::copy(source, &dest)
            .with_context(|| format!("备份文件失败: {} → {}", source.display(), dest.display()))?;

        let copied =
            fs::metadata(&dest).with_context(|| format!("校验备份文件失败: {}", dest.display()))?;
        if copied.len() != metadata.len() {
            bail!(
                "备份文件大小不一致: {}（源 {} 字节，备份 {} 字节）",
                dest.display(),
                metadata.len(),
                copied.len()
            );
        }

        self.files += 1;
        self.bytes += metadata.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "avalon_maintenance_backup_{}_{}",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn copies_file_and_is_idempotent() {
        let root = temp_root("copy");
        let data = root.join("data");
        let session = data.join("memory/session/history/s_1/index.json");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, b"{\"id\":\"s_1\"}").unwrap();

        let mut writer = BackupWriter::new(root.join("backups/run-1"), data.clone());
        writer.backup(&session).unwrap();
        let dest = root
            .join("backups/run-1")
            .join("memory/session/history/s_1/index.json");
        assert_eq!(fs::read(&dest).unwrap(), b"{\"id\":\"s_1\"}");
        assert_eq!(writer.files(), 1);
        assert_eq!(writer.bytes(), 12);

        // 重复备份同一文件不重复计数
        writer.backup(&session).unwrap();
        assert_eq!(writer.files(), 1);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_source_outside_data_root() {
        let root = temp_root("outside");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let outside = root.join("outside.json");
        fs::write(&outside, b"x").unwrap();

        let mut writer = BackupWriter::new(root.join("backups/run-2"), data);
        assert!(writer.backup(&outside).is_err());
        assert!(!Path::new(&root.join("backups/run-2")).exists());
        let _ = fs::remove_dir_all(root);
    }
}
