// 维护步骤注册表。
//
// 每个步骤声明所属域、风险、是否需要空闲与备份，并提供只读 check；
// 可执行步骤再提供 apply。P1 只接入向量重建，其余入口按设计文档分阶段补齐。

use std::collections::HashSet;

use anyhow::{bail, Result};

use super::steps;
use super::types::{CheckResult, Domain, MaintenanceCtx, ProgressSink, Risk, StepApply};

pub type CheckFn = for<'a, 'b> fn(&'a MaintenanceCtx<'b>) -> CheckResult;
pub type ApplyFn =
    for<'a, 'b, 'c, 'd> fn(&'a MaintenanceCtx<'b>, &'c ProgressSink<'d>) -> Result<StepApply>;

#[derive(Clone, Copy)]
pub struct StepDef {
    pub id: &'static str,
    /// 写入 state.json 的结构版本；步骤语义变化时递增
    pub version: u32,
    pub label: &'static str,
    pub description: &'static str,
    pub domain: Domain,
    pub risk: Risk,
    /// 可执行时按钮文案；None 表示纯检测项
    pub action_label: Option<&'static str>,
    pub auto_at_startup: bool,
    pub needs_idle: bool,
    pub needs_backup: bool,
    /// 高级/破坏性入口：前端折叠展示，不进入推荐组合
    pub advanced: bool,
    pub requires: &'static [&'static str],
    pub check: CheckFn,
    pub apply: Option<ApplyFn>,
}

#[derive(Clone, Copy)]
pub struct BundleDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub action_ids: &'static [&'static str],
}

pub const STEPS: &[StepDef] = &[
    StepDef {
        id: "config.legacy_llm",
        version: 1,
        label: "旧版 LLM 配置结构",
        description: "检查配置文件是否仍为旧版 [llm] 结构；加载阶段已自动兼容，只需在设置页保存一次。",
        domain: Domain::Config,
        risk: Risk::Safe,
        action_label: None,
        auto_at_startup: false,
        needs_idle: false,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::config::check,
        apply: None,
    },
    // 顺序与历史启动流程一致：先清洗半条工具链，再合并各渠道 current。
    StepDef {
        id: "session.toolchain_cleanup",
        version: 1,
        label: "旧工具链清洗",
        description: "删除旧版本取消时留下的不完整工具链消息；启动自动执行，标记缺失时可在此重试。",
        domain: Domain::Session,
        risk: Risk::Rewrite,
        action_label: Some("重新清洗"),
        auto_at_startup: true,
        needs_idle: true,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::session::toolchain_cleanup_check,
        apply: Some(steps::session::toolchain_cleanup_apply),
    },
    StepDef {
        id: "session.unified_main",
        version: 1,
        label: "统一主会话迁移",
        description: "把旧的分渠道 current 会话归档并合并到统一 main；启动自动执行，标记缺失时可在此重试。",
        domain: Domain::Session,
        risk: Risk::Rewrite,
        action_label: Some("重试迁移"),
        auto_at_startup: true,
        needs_idle: true,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::session::unified_main_check,
        apply: Some(steps::session::unified_main_apply),
    },
    StepDef {
        id: "session.chunks_v2_backfill",
        version: 1,
        label: "压缩块 v2 无损回填",
        description: "为旧普通块补齐 schema_version/title/keywords，并把旧阶段记忆转换为 v2 结构；不裁剪任何既有摘要，可重复执行。",
        domain: Domain::Session,
        risk: Risk::Rewrite,
        action_label: Some("无损回填"),
        auto_at_startup: false,
        needs_idle: true,
        needs_backup: true,
        advanced: false,
        requires: &[],
        check: steps::session::chunks_v2_check,
        apply: Some(steps::session::backfill_apply),
    },
    StepDef {
        id: "session.chunks_v2_compact",
        version: 1,
        label: "旧压缩块紧凑化",
        description: "高级操作：对旧结构块执行完整 v2 normalize，按字段上限压缩摘要与事实；可能丢失旧摘要细节，原始转录不受影响。",
        domain: Domain::Session,
        risk: Risk::Destructive,
        action_label: Some("紧凑化"),
        auto_at_startup: false,
        needs_idle: true,
        needs_backup: true,
        advanced: true,
        requires: &[],
        check: steps::session::chunks_v2_check,
        apply: Some(steps::session::compact_apply),
    },
    StepDef {
        id: "session.artifact_integrity",
        version: 1,
        label: "工具结果完整性",
        description: "只读检查活跃会话、归档和原始消息中的工具结果引用，统计缺失、不匹配、重复引用和孤立文件候选。",
        domain: Domain::Session,
        risk: Risk::Safe,
        action_label: None,
        auto_at_startup: false,
        needs_idle: false,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::session::artifact_integrity_check,
        apply: None,
    },
    StepDef {
        id: "vector.rebuild",
        version: 1,
        label: "重建会话向量库",
        description: "清空当前索引，按会话文件重新提取普通压缩块并入库；阶段记忆不参与向量化。",
        domain: Domain::Vector,
        risk: Risk::Safe,
        action_label: Some("重建"),
        auto_at_startup: false,
        needs_idle: true,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::vector::check,
        apply: Some(steps::vector::apply),
    },
    StepDef {
        id: "files.legacy_root_copy",
        version: 1,
        label: "旧文件目录",
        description: "把 v0.6 及更早版本的 project_root/file 复制到当前文件目录；跳过目标已存在的文件，不删除源目录。",
        domain: Domain::Files,
        risk: Risk::Rewrite,
        action_label: Some("复制到新目录"),
        auto_at_startup: false,
        needs_idle: true,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::files::legacy_root_check,
        apply: Some(steps::files::legacy_root_copy_apply),
    },
    StepDef {
        id: "files.cache_cleanup",
        version: 1,
        label: "临时与缓存清理",
        description: "按 TTL 清理 temp / quarantine / 视觉缓存；普通文件、聊天附件与隔离记录不会被删除。",
        domain: Domain::Files,
        risk: Risk::Safe,
        action_label: Some("清理"),
        auto_at_startup: false,
        needs_idle: true,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::files::cache_cleanup_check,
        apply: Some(steps::files::cache_cleanup_apply),
    },
    StepDef {
        id: "dream.ledger_info",
        version: 1,
        label: "梦境决策账本",
        description: "只读展示梦境折叠决策数量与运行记录；账本条目随源块版本变化自动失效。",
        domain: Domain::Dream,
        risk: Risk::Safe,
        action_label: None,
        auto_at_startup: false,
        needs_idle: false,
        needs_backup: false,
        advanced: false,
        requires: &[],
        check: steps::dream::ledger_info_check,
        apply: None,
    },
];

pub const BUNDLES: &[BundleDef] = &[
    BundleDef {
        id: "bundle.memory_v2",
        label: "记忆压缩 v2 升级",
        description: "无损回填旧压缩块，再按回填后的内容重建向量索引；升级到 v2 结构的推荐路径。",
        action_ids: &["session.chunks_v2_backfill", "vector.rebuild"],
    },
    BundleDef {
        id: "bundle.vector_refresh",
        label: "刷新向量索引",
        description: "按当前会话文件重建向量库，适合检索结果缺失或索引与实际块数不一致时使用。",
        action_ids: &["vector.rebuild"],
    },
];

pub fn step(id: &str) -> Option<&'static StepDef> {
    STEPS.iter().find(|s| s.id == id)
}

/// 把操作 ID 解析为有序步骤列表：去重、校验存在性、按 `requires` 拓扑排序。
pub fn resolve(ids: &[String]) -> Result<Vec<&'static StepDef>> {
    let mut ordered = Vec::new();
    let mut done = HashSet::new();
    let mut visiting = HashSet::new();
    for id in ids {
        if let Some(step) = step(id) {
            visit(step, &mut ordered, &mut done, &mut visiting)?;
        } else {
            bail!("未知的维护操作: {id}");
        }
    }
    if ordered.is_empty() {
        bail!("没有选择任何维护操作");
    }
    Ok(ordered)
}

fn visit(
    step: &'static StepDef,
    ordered: &mut Vec<&'static StepDef>,
    done: &mut HashSet<&'static str>,
    visiting: &mut HashSet<&'static str>,
) -> Result<()> {
    if done.contains(step.id) {
        return Ok(());
    }
    if !visiting.insert(step.id) {
        bail!("维护操作存在循环依赖: {}", step.id);
    }
    for dep in step.requires {
        match self::step(dep) {
            Some(dep) => visit(dep, ordered, done, visiting)?,
            None => bail!("维护操作 {} 依赖了不存在的步骤 {dep}", step.id),
        }
    }
    visiting.remove(step.id);
    done.insert(step.id);
    ordered.push(step);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_keeps_order_and_dedupes() {
        let ids = vec!["vector.rebuild".to_string(), "vector.rebuild".to_string()];
        let steps = resolve(&ids).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].id, "vector.rebuild");
    }

    #[test]
    fn resolve_rejects_unknown() {
        assert!(resolve(&["nope".to_string()]).is_err());
        assert!(resolve(&[]).is_err());
    }

    #[test]
    fn every_requirement_exists() {
        for step in STEPS {
            for dep in step.requires {
                assert!(self::step(dep).is_some(), "{} -> {dep}", step.id);
            }
        }
    }

    #[test]
    fn artifact_integrity_is_read_only() {
        let audit = step("session.artifact_integrity").unwrap();
        assert_eq!(audit.domain, Domain::Session);
        assert!(audit.apply.is_none());
        assert!(audit.action_label.is_none());
        assert!(!audit.auto_at_startup);
        assert!(BUNDLES
            .iter()
            .all(|bundle| !bundle.action_ids.contains(&audit.id)));
    }

    #[test]
    fn startup_steps_are_executable_in_order() {
        let ids: Vec<&str> = STEPS
            .iter()
            .filter(|step| step.auto_at_startup)
            .map(|step| {
                assert!(
                    step.apply.is_some(),
                    "{} 需要 apply 才能由 run_auto_steps 执行",
                    step.id
                );
                step.id
            })
            .collect();
        assert_eq!(ids, ["session.toolchain_cleanup", "session.unified_main"]);
    }
}
