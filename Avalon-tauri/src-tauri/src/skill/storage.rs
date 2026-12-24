//! 技能存储的路径保护和发布原语。未知暂存目录不参与恢复或自动清理。
#[cfg(unix)]
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

pub(super) fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法确认技能路径归属"),
    }
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // 包括目录 junction 等 reparse point，不能只拦截文件 symlink。
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(super) fn check_path(path: &Path) -> Result<()> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if let Some(meta) = metadata(&prefix)? {
            if is_link(&meta) {
                return Err(anyhow!("技能路径含符号链接或重解析点，已拒绝操作"));
            }
        }
    }
    Ok(())
}

pub(super) fn check_tree(path: &Path) -> Result<()> {
    check_path(path)?;
    let meta = metadata(path)?.ok_or_else(|| anyhow!("技能路径不存在"))?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).context("读取技能目录失败")? {
            check_tree(&entry?.path())?;
        }
    } else if !meta.is_file() {
        return Err(anyhow!("技能目录含不支持的文件类型"));
    }
    Ok(())
}

pub(super) fn write_new_sync(path: &Path, content: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .context("独占创建技能文件失败")?;
    file.write_all(content.as_bytes())
        .context("写入技能文件失败")?;
    file.sync_all().context("同步技能文件失败")
}

pub(super) fn verify_file(path: &Path, content: &str) -> Result<()> {
    check_path(path)?;
    if std::fs::read(path).context("核对技能文件失败")? != content.as_bytes() {
        return Err(anyhow!("技能文件写入校验失败"));
    }
    Ok(())
}

pub(super) fn sync_dir(path: &Path) -> Result<()> {
    // Windows 的目录句柄不能用普通 File::open；文件本身均已 sync_all，
    // 目录发布使用 MOVEFILE_WRITE_THROUGH。Unix 在发布前同步目录元数据。
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 只清理本次 create_dir 成功得到的独占目录，不搜索或接管历史暂存件。
pub(super) struct Staging(pub PathBuf, bool);
impl Staging {
    pub(super) fn new(parent: &Path) -> Result<Self> {
        for _ in 0..16 {
            let path = parent.join(format!(
                ".avalon-skill-stage-{:032x}",
                rand::random::<u128>()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path, true)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("创建技能暂存目录失败"),
            }
        }
        Err(anyhow!("无法建立独占技能暂存目录"))
    }

    pub(super) fn published(mut self) {
        // rename 后原路径已不再归本次所有，不能清理后来占用该名字的材料。
        self.1 = false;
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        if self.1 {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// 一次发布完整目录；绝不使用会覆盖已有空目录的普通 Unix rename。
pub(super) fn publish_new(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let destination: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // 不设置 REPLACE_EXISTING，也不允许跨文件系统复制。
        let success = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0x8) };
        if success == 0 {
            return Err(std::io::Error::last_os_error()).context("发布技能失败，目标可能已被占用");
        }
        Ok(())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let source = CString::new(source.as_os_str().as_bytes())?;
        let destination = CString::new(destination.as_os_str().as_bytes())?;
        #[cfg(target_os = "linux")]
        let result = {
            extern "C" {
                fn renameat2(
                    oldfd: i32,
                    old: *const std::ffi::c_char,
                    newfd: i32,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // AT_FDCWD / RENAME_NOREPLACE；旧内核或不支持的文件系统明确失败。
            unsafe { renameat2(-100, source.as_ptr(), -100, destination.as_ptr(), 1) }
        };
        #[cfg(target_os = "macos")]
        let result = {
            extern "C" {
                fn renamex_np(
                    old: *const std::ffi::c_char,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), 4) } // RENAME_EXCL
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error()).context("无覆盖发布技能失败");
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (source, destination);
        Err(anyhow!("当前平台不支持技能目录的原子无覆盖发布"))
    }
}
