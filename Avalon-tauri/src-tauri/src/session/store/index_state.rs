// 索引来源的持久脏状态；独立于运行日志，零改动与失败重试不能覆盖它。
use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const FILE: &str = "index-source-state.json";

#[derive(Serialize, Deserialize)]
struct IndexState {
    version: u32,
    dirty: bool,
}

/// 缺失表示旧版本尚无记录；损坏和读取失败由体检保留为无法检测。
pub(crate) fn dirty(root: &Path) -> Result<Option<bool>> {
    let path = root.join("maintenance").join(FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("读取索引来源状态失败"),
    };
    let state: IndexState = serde_json::from_slice(&bytes).context("索引来源状态损坏")?;
    anyhow::ensure!(state.version == 1, "无法识别索引来源状态版本");
    Ok(Some(state.dirty))
}

/// 先同步临时文件再原子发布；失败时调用方必须停止业务改写。
pub(super) fn save(root: &Path, dirty: bool) -> Result<()> {
    fs::create_dir_all(root.join("maintenance"))?;
    let path = root.join("maintenance").join(FILE);
    let tmp = super::files::temp_path(&path);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(&IndexState { version: 1, dirty })?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path).context("发布索引来源状态失败")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
