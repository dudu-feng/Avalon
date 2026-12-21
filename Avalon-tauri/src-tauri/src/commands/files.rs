// IPC：聊天附件落盘、路径解析与过期文件清理。

use std::sync::Arc;
#[cfg(desktop)]
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::Path,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tauri::State;
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;
#[cfg(desktop)]
use tauri_plugin_opener::OpenerExt;

use crate::config::ConfigStore;
use crate::file::{
    CleanupReport, FileSource, FileStore, SaveRequest, StoredFile, MAX_FILE_BYTES,
    QUARANTINE_TTL_DAYS, TEMP_TTL_HOURS,
};
#[cfg(desktop)]
use crate::{engine::Engine, file::DesktopAttachmentKind, vision::VisionService};

/// 保存聊天附件。
///
/// WebView 里的 File 没有可读的本地路径，所以只能传 base64。解码、哈希与落盘
/// 都是阻塞操作，放进 spawn_blocking，避免 50MB 附件卡住主线程。
#[tauri::command]
pub async fn save_attachment(
    file_name: String,
    mime: String,
    data_base64: String,
    source: String,
    session_id: Option<String>,
    message_id: Option<String>,
    store: State<'_, Arc<FileStore>>,
) -> Result<StoredFile, String> {
    let source = FileSource::parse(&source).ok_or_else(|| format!("未知的文件来源: {source}"))?;

    // 先按 base64 长度预检：超限直接拒绝，不必解码一份 50MB 的字节
    if data_base64.len() as u64 > MAX_FILE_BYTES.saturating_mul(4) / 3 + 16 {
        return Err(format!("文件超过上限 {} MB", MAX_FILE_BYTES / 1024 / 1024));
    }

    let bytes = STANDARD
        .decode(data_base64.as_bytes())
        .map_err(|e| format!("base64 解码失败: {e}"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("文件超过上限 {} MB", MAX_FILE_BYTES / 1024 / 1024));
    }

    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || {
        store
            .save(SaveRequest {
                bytes: &bytes,
                original_name: &file_name,
                declared_mime: Some(&mime),
                source,
                session_id: session_id.as_deref(),
                message_id: message_id.as_deref(),
            })
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("保存任务失败: {e}"))?
}

/// 相对路径 → 绝对路径（已做越界校验），供前端预览或交给系统程序打开
#[tauri::command]
pub fn resolve_file_path(
    relative: String,
    store: State<'_, Arc<FileStore>>,
) -> Result<String, String> {
    store
        .resolve(&relative)
        .map(|path| path.to_string_lossy().to_string())
        .map_err(|e| format!("{e:#}"))
}

#[cfg(desktop)]
const DESKTOP_ATTACHMENT_UNAVAILABLE: &str = "桌面附件不可用";

#[cfg(desktop)]
fn resolve_desktop_image(engine: &Engine, attachment_id: &str) -> Result<String, String> {
    let (attachment, relative) = engine
        .resolve_desktop_attachment(attachment_id)
        .map_err(|_| DESKTOP_ATTACHMENT_UNAVAILABLE.to_string())?;
    if !matches!(attachment.kind, DesktopAttachmentKind::Image) {
        return Err("仅支持预览或打开图片附件".into());
    }
    Ok(relative)
}

#[cfg(desktop)]
#[tauri::command]
pub async fn desktop_attachment_preview(
    window: tauri::WebviewWindow,
    attachment_id: String,
    engine: State<'_, Arc<Engine>>,
    vision: State<'_, Arc<VisionService>>,
) -> Result<String, String> {
    if window.label() != "main" {
        return Err("权限不足".into());
    }
    let engine = Arc::clone(engine.inner());
    let relative =
        tokio::task::spawn_blocking(move || resolve_desktop_image(&engine, &attachment_id))
            .await
            .map_err(|e| format!("预览任务失败: {e}"))??;
    vision
        .thumbnail_data_url(&relative)
        .await
        .map_err(|_| "生成附件缩略图失败".to_string())
}

#[cfg(desktop)]
#[tauri::command]
pub async fn desktop_attachment_open(
    window: tauri::WebviewWindow,
    attachment_id: String,
    engine: State<'_, Arc<Engine>>,
    store: State<'_, Arc<FileStore>>,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("权限不足".into());
    }
    let engine = Arc::clone(engine.inner());
    let store = Arc::clone(store.inner());
    tokio::task::spawn_blocking(move || {
        let relative = resolve_desktop_image(&engine, &attachment_id)?;
        let path = store
            .resolve(&relative)
            .map_err(|_| DESKTOP_ATTACHMENT_UNAVAILABLE.to_string())?;
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| "系统打开接口不支持该附件路径的编码".to_string())?;
        window
            .opener()
            .open_path(path, None::<&str>)
            .map_err(|e| format!("打开附件失败: {e}"))
    })
    .await
    .map_err(|e| format!("打开任务失败: {e}"))?
}

#[cfg(desktop)]
#[tauri::command]
pub async fn desktop_attachment_save(
    window: tauri::WebviewWindow,
    attachment_id: String,
    engine: State<'_, Arc<Engine>>,
    store: State<'_, Arc<FileStore>>,
) -> Result<bool, String> {
    if window.label() != "main" {
        return Err("权限不足".into());
    }
    let engine = Arc::clone(engine.inner());
    let store = Arc::clone(store.inner());
    tokio::task::spawn_blocking(move || {
        let (attachment, relative) = engine
            .resolve_desktop_attachment(&attachment_id)
            .map_err(|_| DESKTOP_ATTACHMENT_UNAVAILABLE.to_string())?;
        let Some(target) = window
            .dialog()
            .file()
            .set_title("另存附件")
            .set_parent(&window)
            .set_file_name(attachment.name)
            .blocking_save_file()
        else {
            return Ok(false);
        };
        let target = target
            .into_path()
            .map_err(|e| format!("保存位置无效: {e}"))?;
        let source = store
            .resolve(&relative)
            .map_err(|_| DESKTOP_ATTACHMENT_UNAVAILABLE.to_string())?;
        save_desktop_attachment(&source, &target, attachment.size)
            .map_err(|e| format!("另存附件失败: {e}"))?;
        Ok(true)
    })
    .await
    .map_err(|e| format!("另存任务失败: {e}"))?
}

#[cfg(desktop)]
fn save_desktop_attachment(source: &Path, target: &Path, size: u64) -> io::Result<()> {
    let source = File::open(source)?;
    let parent = target.parent().filter(|path| !path.as_os_str().is_empty());
    let parent = parent.ok_or_else(|| io::Error::other("保存位置缺少父目录"))?;
    let temporary_path = parent.join(format!(".avalon-{:032x}.tmp", rand::random::<u128>()));
    let mut temporary = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)?;

    let staged = (|| {
        let written = io::copy(&mut source.take(size.saturating_add(1)), &mut temporary)?;
        if written != size {
            return Err(io::Error::other("附件大小与记录不符"));
        }
        temporary.sync_all()
    })();
    drop(temporary);

    // 对话框确认目标后才落盘，写完整后再替换目标。
    let result = staged.and_then(|()| fs::rename(&temporary_path, target));
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

#[cfg(desktop)]
#[tauri::command]
pub async fn channel_attachment_status(
    window: tauri::WebviewWindow,
    attachment_id: String,
    engine: State<'_, Arc<Engine>>,
) -> Result<crate::channel::delivery::Outcome, String> {
    if window.label() != "main" { return Err("权限不足".into()); }
    let engine = Arc::clone(engine.inner());
    tokio::task::spawn_blocking(move || engine.channel_attachment_status(&attachment_id))
        .await.map_err(|_| "读取投递状态失败".to_string())?
        .map_err(|_| "未找到投递状态".to_string())
}

/// 清理过期 temp / quarantine / 视觉缓存。TTL 不传时用默认值或配置值
#[tauri::command]
pub async fn cleanup_files(
    temp_ttl_hours: Option<i64>,
    quarantine_ttl_days: Option<i64>,
    cache_ttl_days: Option<i64>,
    store: State<'_, Arc<FileStore>>,
    config: State<'_, ConfigStore>,
) -> Result<CleanupReport, String> {
    let hours = temp_ttl_hours.unwrap_or(TEMP_TTL_HOURS);
    let days = quarantine_ttl_days.unwrap_or(QUARANTINE_TTL_DAYS);
    // 缓存 TTL 以配置为默认值；命令参数只用于临时覆盖
    let cache_days = cache_ttl_days.unwrap_or(config.get().vision.cache_ttl_days);
    let store = store.inner().clone();

    tokio::task::spawn_blocking(move || {
        let now = chrono::Local::now();
        let mut report = store
            .cleanup_with_ttl(now, hours, days)
            .map_err(|e| format!("{e:#}"))?;
        let cache = store
            .cleanup_cache(now, cache_days)
            .map_err(|e| format!("{e:#}"))?;

        report.removed_files += cache.removed_files;
        report.removed_dirs += cache.removed_dirs;
        report.freed_bytes += cache.freed_bytes;
        Ok(report)
    })
    .await
    .map_err(|e| format!("清理任务失败: {e}"))?
}
