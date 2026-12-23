use super::*;

#[test]
fn real_reopen_after_copy() {
    let f = Fixture::new();
    let a = f.create("允许编辑", true);
    let a = f.soul.set_agent_editable(&a.id, true).unwrap().value;
    let j = f.interrupted(&a);
    for restore in [false, false, true, true] {
        let s = SoulRegistry::new(f.root.join("memory/prompt"));
        let d = DiaryRegistry::new(f.root.join("memory/diary"));
        s.init().unwrap();
        d.init().unwrap();
        let m = SoulDiaryMigration::new(f.root.clone());
        m.resume((&s, &d), &j.backup_id, restore, || {}).unwrap();
        let locked = d.lock_import().unwrap();
        if restore {
            assert!(locked.entries().is_empty());
            let got = s.get(&a.id).unwrap();
            assert_eq!(got.entry, a);
            assert_eq!(got.content, BODY);
        } else {
            assert!(s.get(&a.id).is_err());
            assert_eq!(locked.entries(), std::slice::from_ref(&j.items[0].target));
            assert_eq!(locked.read(&j.items[0].target.id).unwrap(), BODY);
        }
    }
}
