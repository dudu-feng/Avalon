// 结构化事件日志（同源双轨中的第二轨）
//
// 运行时文本日志继续由 tauri-plugin-log 负责；这里把同一批事件再加一份 JSONL，
// 供程序与未来的桌宠等消费方读取。独立线程写入，不阻塞心跳与业务线程。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;

use chrono::{Local, NaiveDate};
use serde_json::Value;

use crate::config::HeartConfig;

use super::types::HeartEvent;

pub struct Telemetry {
    tx: Sender<Arc<HeartEvent>>,
}

impl Telemetry {
    pub fn new(cfg: &HeartConfig, dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<Arc<HeartEvent>>();
        let max_bytes = cfg.telemetry_max_file_mb.max(1) * 1024 * 1024;

        let spawned = std::thread::Builder::new()
            .name("heart-telemetry".to_string())
            .spawn(move || {
                let mut writer = JsonlWriter::new(dir, max_bytes);
                while let Ok(event) = rx.recv() {
                    if !event.level.is_telemetry() {
                        continue;
                    }
                    let line = match serde_json::to_value(&*event) {
                        Ok(mut value) => {
                            redact(&mut value);
                            value.to_string()
                        }
                        Err(e) => {
                            log::warn!(target: "heart.telemetry", "序列化事件失败: {e}");
                            continue;
                        }
                    };
                    writer.write_line(&format!("{line}\n"));
                }
            });

        if let Err(e) = spawned {
            // 写不了盘不影响主流程：结构化日志是观测设施，不是功能依赖
            log::error!(target: "heart.telemetry", "启动写入线程失败，结构化日志将不可用: {e}");
        }

        Self { tx }
    }

    /// 非阻塞投递。writer 已退出时静默丢弃
    pub fn publish(&self, event: Arc<HeartEvent>) {
        let _ = self.tx.send(event);
    }
}

struct JsonlWriter {
    dir: PathBuf,
    max_bytes: u64,
    date: Option<NaiveDate>,
    index: u32,
    file: Option<File>,
    size: u64,
    warned: bool,
}

impl JsonlWriter {
    fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            dir,
            max_bytes,
            date: None,
            index: 0,
            file: None,
            size: 0,
            warned: false,
        }
    }

    fn write_line(&mut self, line: &str) {
        let today = Local::now().date_naive();
        if self.date != Some(today) {
            self.open(today, 0);
        }

        // 单文件超限才轮转；空文件不轮转，否则一条超长事件会无限开新文件
        let line_len = line.len() as u64;
        if self.size > 0 && self.size + line_len > self.max_bytes {
            let next = self.index + 1;
            self.open(today, next);
        }

        let Some(file) = self.file.as_mut() else {
            return;
        };
        match file.write_all(line.as_bytes()) {
            Ok(()) => self.size += line_len,
            Err(e) => {
                // 磁盘满/权限问题会持续发生，只提醒一次，避免刷屏
                if !self.warned {
                    self.warned = true;
                    log::warn!(target: "heart.telemetry", "写入结构化日志失败: {e}");
                }
            }
        }
    }

    fn open(&mut self, date: NaiveDate, index: u32) {
        self.date = Some(date);
        self.index = index;
        self.file = None;
        self.size = 0;

        if let Err(e) = fs::create_dir_all(&self.dir) {
            self.warn_once(&format!("创建 telemetry 目录失败: {e}"));
            return;
        }

        let suffix = if index == 0 {
            String::new()
        } else {
            format!("-{index}")
        };
        let path = self.dir.join(format!("{date}{suffix}.jsonl"));
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
            }
            Err(e) => self.warn_once(&format!("打开 telemetry 文件失败: {e}")),
        }
    }

    fn warn_once(&mut self, message: &str) {
        if !self.warned {
            self.warned = true;
            log::warn!(target: "heart.telemetry", "{message}");
        }
    }
}

/// 敏感字段二次脱敏。
///
/// 调用方本就不该把凭证写进事件；这里是保险丝，防止某次疏忽把密钥带进长期留档。
fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *item = Value::String("***".to_string());
                } else {
                    redact_scalar_or_nested(item);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item);
            }
        }
        _ => {}
    }
}

fn redact_scalar_or_nested(value: &mut Value) {
    match value {
        Value::String(s) if s.starts_with("sk-") => {
            *value = Value::String("***".to_string());
        }
        Value::Object(_) | Value::Array(_) => redact(value),
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "secret",
        "token",
        "api_key",
        "password",
        "authorization",
        "cookie",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_sensitive_keys_and_sk_values() {
        let mut value = json!({
            "api_key": "abc",
            "nested": { "app_secret": "x", "name": "safe" },
            "list": [ { "authorization": "Bearer x" } ],
            "note": "sk-123456",
            "message": "hello"
        });
        redact(&mut value);

        assert_eq!(value["api_key"], json!("***"));
        assert_eq!(value["nested"]["app_secret"], json!("***"));
        assert_eq!(value["nested"]["name"], json!("safe"));
        assert_eq!(value["list"][0]["authorization"], json!("***"));
        assert_eq!(value["note"], json!("***"));
        assert_eq!(value["message"], json!("hello"));
    }
}
