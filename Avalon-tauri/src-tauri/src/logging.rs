// 运行日志：文件输出故障独立降级；全局 logger 与其他插件的初始化错误继续传播。
use std::path::PathBuf;
use tauri_plugin_log::{Builder, Target, TargetKind, TimezoneStrategy};

const MAX_FILE_SIZE: u128 = 5 * 1024 * 1024;
const DEGRADED: &str = "文件日志暂不可用，本次仅输出到控制台。请检查日志目录权限或文件占用后重启。";

fn file_target(dir: PathBuf) -> Option<Target> {
    let ready = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        // 预检已有目录内的实际文件；真正初始化时仍需处理预检后的竞争。
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("avalon.log"))?;
        Ok(())
    })();
    match ready {
        Ok(()) => Some(Target::new(TargetKind::Folder {
            path: dir,
            file_name: Some("avalon".into()),
        })),
        Err(e) => {
            eprintln!("[Log] {DEGRADED} ({e})");
            None
        }
    }
}

fn builder(target: Option<Target>) -> Builder {
    let mut builder = Builder::new()
        .clear_targets()
        .target(Target::new(TargetKind::Stdout));
    if let Some(target) = target {
        builder = builder.target(target);
    }
    builder
        .level(if cfg!(debug_assertions) {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Info
        })
        .level_for("tao", log::LevelFilter::Warn)
        .level_for("wry", log::LevelFilter::Warn)
        .level_for("hyper", log::LevelFilter::Warn)
        .level_for("reqwest", log::LevelFilter::Warn)
        .level_for("tungstenite", log::LevelFilter::Warn)
        .level_for("tokio_tungstenite", log::LevelFilter::Warn)
        .max_file_size(MAX_FILE_SIZE)
        .timezone_strategy(TimezoneStrategy::UseLocal)
}

// split 只构造当前日志插件的输出；仅文件 I/O 错误允许重建为 stdout。
fn file_fallback<T>(
    primary: impl FnOnce() -> Result<T, tauri_plugin_log::Error>,
    fallback: impl FnOnce() -> Result<T, tauri_plugin_log::Error>,
) -> Result<(T, bool), tauri_plugin_log::Error> {
    match primary() {
        Ok(value) => Ok((value, false)),
        Err(tauri_plugin_log::Error::Io(e)) => {
            eprintln!("[Log] {DEGRADED} ({e})");
            fallback().map(|value| (value, true))
        }
        Err(e) => Err(e),
    }
}

/// 文件目标在此插件内构造和降级，不要求调用方吞掉 Tauri build/run 的错误。
pub fn plugin(dir: PathBuf) -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("avalon-logging")
        .setup(move |app, _| {
            let target = file_target(dir);
            let preflight_failed = target.is_none();
            let ((_plugin, level, logger), setup_failed) =
                file_fallback(|| builder(target).split(app), || builder(None).split(app))?;
            // 注册失败（包括已存在全局 logger）绝不能伪装成文件输出故障。
            tauri_plugin_log::attach_logger(level, logger)?;
            if preflight_failed || setup_failed {
                log::warn!(target: "logging", "{DEGRADED}");
                use tauri_plugin_notification::NotificationExt;
                if let Err(e) = app
                    .notification()
                    .builder()
                    .title("Avalon 日志已降级")
                    .body(DEGRADED)
                    .show()
                {
                    log::warn!(target: "logging", "无法展示日志降级通知: {e}");
                }
            }
            Ok(())
        })
        .build()
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    #[test]
    #[cfg(windows)]
    fn storage_logging_locked_file_only_disables_file_target() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!(
            "avalon-storage-log-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("avalon.log");
        std::fs::write(&path, b"original").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(
            file_target(dir.clone()).is_none(),
            "file logging failure must degrade before plugin setup"
        );
        drop(held);
        assert_eq!(std::fs::read(path).unwrap(), b"original");
        assert!(file_target(dir.clone()).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn storage_logging_fallback_handles_only_file_io_errors() {
        let recovered = file_fallback::<u8>(
            || Err(std::io::Error::other("synthetic I/O failure").into()),
            || Ok(7),
        )
        .unwrap();
        assert_eq!(recovered, (7, true));
        assert!(matches!(
            file_fallback::<u8>(
                || Err(tauri_plugin_log::Error::LoggerNotInitialized),
                || panic!("must propagate other plugin errors")
            ),
            Err(tauri_plugin_log::Error::LoggerNotInitialized)
        ));
        let dir = std::env::temp_dir().join(format!(
            "avalon-storage-log-dir-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::write(&dir, b"blocker").unwrap();
        assert!(file_target(dir.clone()).is_none());
        std::fs::remove_file(dir).unwrap();
    }
}
