//! 维护操作由用户单独选择，沿用已有 ID 以便读取历史记录。
use anyhow::{bail, Result};

use super::steps;
use super::types::{CheckResult, MaintenanceCtx, ProgressSink, StepApply};

pub const STRUCTURE: &str = "session.chunks_v2_backfill";
pub const CONTACTS: &str = "contacts.v2_convert";
pub const VECTOR: &str = "vector.rebuild";

pub struct StepDef {
    pub id: &'static str,
    pub needs_backup: bool,
    pub check: fn(&MaintenanceCtx<'_>) -> CheckResult,
    pub apply: fn(&MaintenanceCtx<'_>, &ProgressSink<'_>) -> Result<StepApply>,
}

const STEPS: &[StepDef] = &[
    StepDef {
        id: STRUCTURE,
        needs_backup: true,
        check: steps::session::structure_check,
        apply: steps::session::structure_apply,
    },
    StepDef {
        id: CONTACTS,
        needs_backup: true,
        check: steps::contacts::check,
        apply: steps::contacts::apply,
    },
    StepDef {
        id: VECTOR,
        needs_backup: false,
        check: steps::vector::check,
        apply: steps::vector::apply,
    },
];

pub fn resolve(ids: &[String]) -> Result<&'static StepDef> {
    let [id] = ids else {
        bail!("请一次选择一项维护操作")
    };
    STEPS
        .iter()
        .find(|step| step.id == id)
        .ok_or_else(|| anyhow::anyhow!("不支持此维护操作"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_independent_structure_and_vector_actions_are_exposed() {
        assert!(resolve(&[STRUCTURE.into()]).unwrap().needs_backup);
        assert!(resolve(&[CONTACTS.into()]).unwrap().needs_backup);
        assert!(!resolve(&[VECTOR.into()]).unwrap().needs_backup);
        assert!(resolve(&[STRUCTURE.into(), VECTOR.into()]).is_err());
        assert!(resolve(&[CONTACTS.into(), VECTOR.into()]).is_err());
        assert!(resolve(&[]).is_err());
        for id in [
            "session.chunks_v2_compact",
            "session.toolchain_cleanup",
            "session.unified_main",
            "files.cache_cleanup",
            "files.legacy_root_copy",
            "session.artifact_integrity",
            "unknown",
        ] {
            assert!(resolve(&[id.into()]).is_err());
        }
    }
}
