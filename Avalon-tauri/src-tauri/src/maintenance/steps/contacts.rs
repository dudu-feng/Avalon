//! 只负责把旧版通讯录转换成按渠道分区的新结构，先备份原件。

use crate::maintenance::types::{
    CheckResult, ItemState, MaintenanceCtx, ProgressPhase, ProgressSink, StepApply,
};
use anyhow::{bail, Context, Result};

pub fn check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let Some(store) = ctx.contacts else {
        return CheckResult::new(ItemState::Blocked, "缺少通讯录存储，无法检查通讯录结构");
    };
    match store.legacy_inspect() {
        crate::channel::contact::LegacyInspect::Missing => {
            CheckResult::new(ItemState::Ok, "没有通讯录文件，无需转换")
        }
        crate::channel::contact::LegacyInspect::Current => {
            CheckResult::new(ItemState::Ok, "通讯录已是当前结构，无需转换")
        }
        crate::channel::contact::LegacyInspect::Legacy {
            version,
            bytes,
            records,
        } => CheckResult::new(
            ItemState::Pending,
            format!(
                "发现旧版通讯录（version={version}，{records} 条记录）。将先备份原件，再转换为按渠道分区结构：保留主人绑定和备注，补全缺失名称；旧绑定缺少的主人私聊保持缺失，不推算。"
            ),
        )
        .with_counts(1, records.max(1), bytes),
        crate::channel::contact::LegacyInspect::Blocked(message) => {
            CheckResult::new(ItemState::Blocked, message)
        }
    }
}

pub fn apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    let Some(store) = ctx.contacts else {
        bail!("缺少通讯录存储，无法转换通讯录结构");
    };
    match store.legacy_inspect() {
        crate::channel::contact::LegacyInspect::Missing
        | crate::channel::contact::LegacyInspect::Current => {
            return Ok(StepApply {
                processed: 1,
                ..Default::default()
            });
        }
        crate::channel::contact::LegacyInspect::Blocked(message) => {
            return Ok(StepApply {
                processed: 1,
                errors: vec![message],
                ..Default::default()
            });
        }
        crate::channel::contact::LegacyInspect::Legacy { .. } => {}
    }
    let backup = ctx.backup.context("转换通讯录结构需要备份")?;
    let cancelled = || {
        ctx.cancel
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    };
    if cancelled() {
        return Ok(StepApply {
            cancelled: true,
            ..Default::default()
        });
    }
    let archive = {
        let mut writer = backup.borrow_mut();
        writer.reserve_unique()?;
        let id = writer.path().file_name().context("备份目录缺少标识")?;
        sink.backup_id
            .get_or_init(|| id.to_string_lossy().into_owned());
        sink.emit(ProgressPhase::Backup, 0, 1, "备份通讯录原件");
        writer.backup(store.path())?;
        writer.publish()?;
        writer
            .path()
            .join(crate::maintenance::backup::CONTACTS_FILE)
    };
    sink.emit(ProgressPhase::Apply, 0, 1, "转换通讯录结构");
    if cancelled() {
        return Ok(StepApply {
            cancelled: true,
            ..Default::default()
        });
    }
    let original = std::fs::read(archive).context("读取通讯录备份原件失败")?;
    let fallback = ctx.config.get().wecom.bot_id.clone();
    let converted = store.convert_legacy(Some(&fallback), &original)?;
    sink.emit(ProgressPhase::Verify, 1, 1, "核对通讯录转换结果");
    Ok(StepApply {
        processed: 1,
        changed: usize::from(converted.changed),
        skipped: 0,
        errors: if matches!(
            store.legacy_inspect(),
            crate::channel::contact::LegacyInspect::Current
        ) {
            Vec::new()
        } else {
            vec!["通讯录已写入，但未能核实新版文件，请检查主文件与备份原件".into()]
        },
        cancelled: false,
    })
}
