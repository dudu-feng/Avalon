use std::fs;
use std::ops::Deref;
use std::sync::{Arc, Barrier};

use super::*;

struct TestDiary {
    registry: Arc<DiaryRegistry>,
}

impl TestDiary {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("avalon-diary-test-{}", storage::unique_token()));
        let registry = Arc::new(DiaryRegistry::new(dir));
        registry.init().unwrap();
        Self { registry }
    }

    fn index_path(&self) -> PathBuf {
        self.diary_dir.join("registry.json")
    }

    fn body_path(&self, id: &str) -> PathBuf {
        storage::content_path(&self.diary_dir, id)
    }

    fn journal_path(&self) -> PathBuf {
        self.diary_dir.join("operation.json")
    }

    fn write_index(&self, index: &Index) {
        fs::write(self.index_path(), serde_json::to_vec_pretty(index).unwrap()).unwrap();
    }

    fn write_journal(&self, journal: &Journal) {
        fs::write(
            self.journal_path(),
            serde_json::to_vec_pretty(journal).unwrap(),
        )
        .unwrap();
    }

    fn seed(&self, rows: Vec<(DiaryEntry, String)>) {
        let mut entries = Vec::new();
        for (entry, content) in rows {
            fs::write(self.body_path(&entry.id), content).unwrap();
            entries.push(entry);
        }
        self.write_index(&Index {
            version: 1,
            entries,
        });
    }
}

impl Deref for TestDiary {
    type Target = DiaryRegistry;

    fn deref(&self) -> &Self::Target {
        &self.registry
    }
}

impl Drop for TestDiary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.diary_dir);
    }
}

fn entry(id: &str, title: &str, created_at: Option<&str>) -> DiaryEntry {
    DiaryEntry {
        id: id.to_string(),
        title: title.to_string(),
        created_at: created_at.map(str::to_string),
        updated_at: "2026-12-18T06:30:00Z".to_string(),
        revision: 1,
        source_soul_id: None,
        imported_at: None,
    }
}

fn update_journal(diary: &TestDiary, id: &str) -> Journal {
    let old_index = storage::load_index(&diary.diary_dir).unwrap();
    let old_content = fs::read_to_string(diary.body_path(id)).unwrap();
    let mut new_index = old_index.clone();
    let entry = new_index
        .entries
        .iter_mut()
        .find(|entry| entry.id == id)
        .unwrap();
    entry.title = "新标题".to_string();
    entry.revision += 1;
    entry.updated_at = "2026-12-21T12:00:00Z".to_string();
    Journal::new(
        Operation::Update,
        id.to_string(),
        old_index,
        new_index,
        Some(old_content),
        Some("新正文 中文🦀".to_string()),
    )
}

fn trash_path(diary: &TestDiary, journal: &Journal) -> PathBuf {
    let old = journal
        .old_index
        .entries
        .iter()
        .find(|entry| entry.id == journal.id)
        .unwrap();
    diary.diary_dir.join("trash").join(format!(
        "{}-r{}-{}",
        journal.id, old.revision, journal.operation_id
    ))
}

#[test]
fn create_init_and_serialized_contract() {
    let diary = TestDiary::new();
    let created = diary.create("  工作流记录  ", "正文\n\n中文🦀").unwrap();
    storage::validate_id(&created.id).unwrap();
    assert_eq!(created.title, "工作流记录");
    assert_eq!(created.revision, 1);
    assert!(created.created_at.as_ref().unwrap().ends_with('Z'));
    assert_eq!(
        created.created_at.as_deref(),
        Some(created.updated_at.as_str())
    );
    assert_eq!(created.source_soul_id, None);
    assert_eq!(created.imported_at, None);
    diary.init().unwrap();
    assert_eq!(diary.list(1, 10, None, None).unwrap().total, 1);
    let detail = diary.get(&created.id, 0, 2_000, None).unwrap();
    assert_eq!(detail.content, "正文\n\n中文🦀");
    let json = serde_json::to_value(detail).unwrap();
    assert_eq!(json["id"], created.id);
    assert_eq!(json["revision"], 1);
    assert!(json.get("entry").is_none());
    let search = serde_json::to_value(diary.search("中文", 1, 10, None, None).unwrap()).unwrap();
    assert_eq!(search["items"][0]["id"], created.id);
    assert!(search["items"][0]["excerpt"].is_string());
    let index = fs::read_to_string(diary.index_path()).unwrap();
    assert!(!index.contains("正文"));
    assert!(!diary.journal_path().exists());
}

#[test]
fn pagination_caps_and_extreme_pages() {
    let diary = TestDiary::new();
    diary.seed(
        (0..35)
            .map(|n| {
                (
                    entry(
                        &format!("diary-{n:02}"),
                        "分页中文",
                        Some("2026-12-18T06:30:00Z"),
                    ),
                    format!("正文 {n}"),
                )
            })
            .collect(),
    );
    let first = diary.list(1, 100, None, None).unwrap();
    assert_eq!(first.page_size, 30);
    assert_eq!(first.total, 35);
    assert_eq!(first.items.len(), 30);
    assert_eq!(first.items[0].id, "diary-00");
    assert!(first.has_more);
    let second = diary.list(2, 30, None, None).unwrap();
    assert_eq!(second.items.len(), 5);
    assert!(!second.has_more);
    for page in [3, usize::MAX] {
        let result = diary.list(page, usize::MAX, None, None).unwrap();
        assert!(result.items.is_empty());
        assert!(!result.has_more);
    }
    assert!(diary.list(0, 10, None, None).is_err());
    assert!(diary.list(1, 0, None, None).is_err());
    let search = diary.search("中文 正文", 2, 30, None, None).unwrap();
    assert_eq!(search.total, 35);
    assert_eq!(search.items.len(), 5);
    assert!(!search.has_more);
    assert!(diary
        .search("中文", usize::MAX, 30, None, None)
        .unwrap()
        .items
        .is_empty());
}

#[test]
fn utc_order_range_and_unknown_creation_time() {
    let diary = TestDiary::new();
    let mut unknown = entry("diary-unknown", "未知", None);
    unknown.imported_at = Some("2026-12-21T00:00:00Z".to_string());
    diary.seed(vec![
        (unknown, "时间筛选".to_string()),
        (
            entry("diary-b", "较早", Some("2026-12-18T00:00:00Z")),
            "时间筛选".to_string(),
        ),
        (
            entry("diary-a", "同一时刻", Some("2026-12-18T00:00:00.000Z")),
            "时间筛选".to_string(),
        ),
        (
            entry("diary-latest", "较晚", Some("2026-12-19T00:00:00Z")),
            "时间筛选".to_string(),
        ),
    ]);
    let all = diary.list(1, 30, None, None).unwrap();
    assert_eq!(
        all.items
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["diary-latest", "diary-a", "diary-b", "diary-unknown"]
    );
    let filtered = diary
        .list(
            1,
            10,
            Some("2026-12-18T08:00:00+08:00"),
            Some("2026-12-19T00:00:00Z"),
        )
        .unwrap();
    assert_eq!(filtered.total, 2);
    assert_eq!(filtered.items[0].id, "diary-a");
    assert_eq!(
        diary
            .search("时间筛选", 1, 10, Some("2026-12-19T00:00:00Z"), None)
            .unwrap()
            .total,
        1
    );
    for (from, to) in [
        (Some("2026-12-18"), None),
        (None, Some("bad")),
        (Some("2026-12-19T00:00:00Z"), Some("2026-12-18T00:00:00Z")),
        (Some("2026-12-18T00:00:00Z"), Some("2026-12-18T00:00:00Z")),
    ] {
        assert!(diary.list(1, 10, from, to).is_err());
        assert!(diary.search("时间筛选", 1, 10, from, to).is_err());
    }
}

#[test]
fn chinese_and_english_search_ranking_and_excerpts() {
    let diary = TestDiary::new();
    diary.seed(vec![
        (
            entry("diary-a", "FLOW 工作流", Some("2026-12-01T00:00:00Z")),
            "成功".to_string(),
        ),
        (
            entry("diary-b", "工作流经验", Some("2026-12-03T00:00:00Z")),
            "Flow 成功".to_string(),
        ),
        (
            entry("diary-c", "普通记录", Some("2026-12-04T00:00:00Z")),
            "flow 工作流".to_string(),
        ),
        (
            entry("diary-d", "Flow 工作流", Some("2026-12-02T00:00:00Z")),
            "成功".to_string(),
        ),
        (
            entry("diary-e", "工作流 FLOW 反序", Some("2026-12-05T00:00:00Z")),
            "成功".to_string(),
        ),
    ]);
    let result = diary.search("  fLoW 工作流  ", 1, 30, None, None).unwrap();
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| item.entry.id.as_str())
            .collect::<Vec<_>>(),
        ["diary-d", "diary-a", "diary-e", "diary-b", "diary-c"]
    );
    assert_eq!(result.skipped_count, 0);
    assert_eq!(
        diary
            .search("FLOW 不存在", 1, 10, None, None)
            .unwrap()
            .total,
        0
    );
    assert!(diary.search(" \t\n ", 1, 10, None, None).is_err());
    assert!(diary.search("flow", 0, 10, None, None).is_err());
    assert!(diary.search("flow", 1, 0, None, None).is_err());
    let body = format!("{}关键FLOW{}", "前🦀".repeat(150), "后文".repeat(150));
    let created = diary.create("长篇检索", &body).unwrap();
    let result = diary.search("关键 flow", 1, 10, None, None).unwrap();
    assert_eq!(result.items[0].entry.id, created.id);
    assert_eq!(result.items[0].excerpt.chars().count(), 120);
    assert!(result.items[0].excerpt.contains("关键FLOW"));
}

#[test]
fn unicode_detail_continuation_cap_and_revision_conflict() {
    let diary = TestDiary::new();
    let content = "中文🦀e\u{301}\n".repeat(1_500);
    let created = diary.create("长日记", &content).unwrap();
    let first = diary.get(&created.id, 0, usize::MAX, None).unwrap();
    assert_eq!(first.content.chars().count(), MAX_DETAIL_CHARS);
    assert_eq!(first.total_chars, content.chars().count());
    assert_eq!(first.next_offset, Some(MAX_DETAIL_CHARS));
    let second = diary
        .get(
            &created.id,
            first.next_offset.unwrap(),
            MAX_DETAIL_CHARS,
            Some(1),
        )
        .unwrap();
    assert_eq!(format!("{}{}", first.content, second.content), content);
    assert_eq!(second.next_offset, None);
    let beyond = diary.get(&created.id, usize::MAX, 10, Some(1)).unwrap();
    assert!(beyond.content.is_empty());
    assert_eq!(beyond.offset, usize::MAX);
    assert_eq!(beyond.next_offset, None);
    assert!(diary.get(&created.id, 0, 0, None).is_err());
    let updated = diary
        .update(&created.id, 1, None, Some("修订后的正文"))
        .unwrap();
    assert_eq!(updated.entry.revision, 2);
    assert!(diary
        .get(&created.id, 0, 10, Some(1))
        .unwrap_err()
        .to_string()
        .contains("conflict"));
    assert_eq!(
        diary.get(&created.id, 0, 10, Some(2)).unwrap().content,
        "修订后的正文"
    );
}

#[test]
fn mutation_noops_conflicts_and_validation() {
    let diary = TestDiary::new();
    let created = diary
        .create("标题", "首段\r\n\r\n末段\r\n第二行\r\n")
        .unwrap();
    let before_index = fs::read(diary.index_path()).unwrap();
    let before_body = fs::read(diary.body_path(&created.id)).unwrap();
    let before_modified = fs::metadata(diary.body_path(&created.id))
        .unwrap()
        .modified()
        .unwrap();
    let unchanged = diary.append(&created.id, 1, " 末段\n第二行\n ").unwrap();
    assert!(!unchanged.changed);
    assert_eq!(unchanged.entry, created);
    let unchanged = diary
        .update(
            &created.id,
            1,
            Some(" 标题 "),
            Some("首段\r\n\r\n末段\r\n第二行\r\n"),
        )
        .unwrap();
    assert!(!unchanged.changed);
    assert_eq!(before_index, fs::read(diary.index_path()).unwrap());
    assert_eq!(before_body, fs::read(diary.body_path(&created.id)).unwrap());
    assert_eq!(
        before_modified,
        fs::metadata(diary.body_path(&created.id))
            .unwrap()
            .modified()
            .unwrap()
    );
    assert!(!diary.journal_path().exists());
    assert!(diary.update(&created.id, 1, None, None).is_err());
    assert!(diary.update(&created.id, 1, Some("  "), None).is_err());
    assert!(diary.update(&created.id, 1, None, Some(" \n")).is_err());
    assert!(diary.append(&created.id, 1, " \n").is_err());
    assert!(diary.create(" ", "正文").is_err());
    assert!(diary.create("标题", " ").is_err());
    let changed = diary.append(&created.id, 1, "新段").unwrap();
    assert!(changed.changed);
    assert_eq!(changed.entry.revision, 2);
    assert!(diary
        .get(&created.id, 0, 100, None)
        .unwrap()
        .content
        .ends_with("\n\n新段"));
    for result in [
        diary.append(&created.id, 1, "另一段").map(|_| ()),
        diary
            .update(&created.id, 1, Some("旧版本标题"), None)
            .map(|_| ()),
        diary.delete(&created.id, 1).map(|_| ()),
    ] {
        assert!(result.unwrap_err().to_string().contains("conflict"));
    }
    let title_only = diary
        .update(&created.id, 2, Some("修订标题"), None)
        .unwrap();
    assert_eq!(title_only.entry.revision, 3);
    assert_eq!(title_only.entry.created_at, created.created_at);
    assert_eq!(title_only.entry.title, "修订标题");
}

#[test]
fn missing_or_invalid_body_does_not_block_other_entries() {
    let diary = TestDiary::new();
    let missing = diary.create("丢失正文", "可检索内容").unwrap();
    let invalid = diary.create("无效正文", "可检索内容").unwrap();
    let good = diary.create("正常正文", "可检索内容").unwrap();
    fs::remove_file(diary.body_path(&missing.id)).unwrap();
    fs::write(diary.body_path(&invalid.id), [0xff, 0xfe]).unwrap();
    diary.init().unwrap();
    assert_eq!(diary.list(1, 10, None, None).unwrap().total, 3);
    assert!(diary
        .get(&missing.id, 0, 20, None)
        .unwrap_err()
        .to_string()
        .contains("缺失"));
    assert!(diary.get(&invalid.id, 0, 20, None).is_err());
    assert_eq!(
        diary.get(&good.id, 0, 20, None).unwrap().content,
        "可检索内容"
    );
    let result = diary.search("可检索", 1, 10, None, None).unwrap();
    assert_eq!(result.skipped_count, 2);
    assert_eq!(result.total, 1);
    assert_eq!(result.items[0].entry.id, good.id);
    assert!(diary
        .update(&missing.id, 1, None, Some("不能静默重建"))
        .is_err());
    assert!(diary.delete(&missing.id, 1).is_err());
}

#[test]
fn broken_index_is_never_reinitialized_and_missing_index_preserves_bodies() {
    for raw in ["{broken", "[]", "{\"version\":2,\"entries\":[]}"] {
        let diary = TestDiary::new();
        fs::write(diary.index_path(), raw).unwrap();
        assert!(diary.init().is_err());
        assert!(diary.list(1, 10, None, None).is_err());
        assert!(diary.create("标题", "正文").is_err());
        assert_eq!(fs::read_to_string(diary.index_path()).unwrap(), raw);
    }
    let diary = TestDiary::new();
    let created = diary.create("保留原文", "不可丢失的正文").unwrap();
    fs::remove_file(diary.index_path()).unwrap();
    assert!(diary.init().is_err());
    assert!(!diary.index_path().exists());
    assert_eq!(
        fs::read_to_string(diary.body_path(&created.id)).unwrap(),
        "不可丢失的正文"
    );
}

#[test]
fn invalid_index_metadata_is_rejected() {
    let diary = TestDiary::new();
    let valid = entry("diary-valid", "标题", Some("2026-12-18T00:00:00Z"));
    let mut cases = Vec::new();
    let mut invalid = valid.clone();
    invalid.revision = 0;
    cases.push(vec![invalid]);
    let mut invalid = valid.clone();
    invalid.created_at = Some("not-a-date".to_string());
    cases.push(vec![invalid]);
    let mut invalid = valid.clone();
    invalid.updated_at = "2026-12-18T08:00:00+08:00".to_string();
    cases.push(vec![invalid]);
    let mut invalid = valid.clone();
    invalid.title = "  ".to_string();
    cases.push(vec![invalid]);
    let mut invalid = valid.clone();
    invalid.id = "diary-../../outside".to_string();
    cases.push(vec![invalid]);
    cases.push(vec![valid.clone(), valid]);
    for entries in cases {
        let index = Index {
            version: 1,
            entries,
        };
        diary.write_index(&index);
        let raw = fs::read(diary.index_path()).unwrap();
        assert!(diary.init().is_err());
        assert_eq!(fs::read(diary.index_path()).unwrap(), raw);
    }
}

#[test]
fn unsafe_and_unregistered_ids_never_resolve_files() {
    let diary = TestDiary::new();
    fs::write(diary.body_path("diary-orphan"), "未注册的正文").unwrap();
    for id in [
        "",
        "diary-",
        "../registry.json",
        "diary-../outside",
        "diary-x/y",
        "diary-x\\y",
        "diary-C:secret",
        "diary-%2foutside",
        "diary-中文",
        "diary-orphan",
    ] {
        assert!(diary.get(id, 0, 100, None).is_err(), "{id}");
        assert!(diary.append(id, 1, "追加").is_err(), "{id}");
        assert!(diary.update(id, 1, None, Some("替换")).is_err(), "{id}");
        assert!(diary.delete(id, 1).is_err(), "{id}");
    }
    assert_eq!(
        fs::read_to_string(diary.body_path("diary-orphan")).unwrap(),
        "未注册的正文"
    );
    assert!(diary.list(1, 10, None, None).unwrap().items.is_empty());
}

#[test]
fn delete_preserves_exact_body_and_metadata_in_trash() {
    let diary = TestDiary::new();
    let mut imported = entry("diary-imported", "原时间未知", None);
    imported.source_soul_id = Some("soul-original".to_string());
    imported.imported_at = Some("2026-12-21T00:00:00Z".to_string());
    let original = "正文\r\n\r\n末行🦀\n";
    diary.seed(vec![(imported.clone(), original.to_string())]);
    assert_eq!(diary.delete(&imported.id, 1).unwrap(), imported);
    assert!(diary.list(1, 10, None, None).unwrap().items.is_empty());
    assert!(!diary.body_path(&imported.id).exists());
    assert!(diary.get(&imported.id, 0, 20, None).is_err());
    let trash: Vec<_> = fs::read_dir(diary.diary_dir.join("trash"))
        .unwrap()
        .map(|item| item.unwrap().path())
        .collect();
    assert_eq!(trash.len(), 1);
    assert_eq!(
        fs::read_to_string(trash[0].join("content.md")).unwrap(),
        original
    );
    let saved: DiaryEntry =
        serde_json::from_slice(&fs::read(trash[0].join("entry.json")).unwrap()).unwrap();
    assert_eq!(saved, imported);
    assert!(!diary.journal_path().exists());
}

#[test]
fn interrupted_create_recovers_before_reads() {
    for committed in [false, true] {
        for body_written in [false, true] {
            let diary = TestDiary::new();
            let old_index = storage::load_index(&diary.diary_dir).unwrap();
            let mut new_index = old_index.clone();
            new_index.entries.push(entry(
                "diary-interrupted-create",
                "中断新建",
                Some("2026-12-18T00:00:00Z"),
            ));
            let journal = Journal::new(
                Operation::Create,
                "diary-interrupted-create".to_string(),
                old_index,
                new_index,
                None,
                Some("完整新建正文".to_string()),
            );
            diary.write_journal(&journal);
            if body_written {
                fs::write(
                    diary.body_path(&journal.id),
                    journal.new_content.as_deref().unwrap(),
                )
                .unwrap();
            }
            if committed {
                diary.write_index(&journal.new_index);
            }
            // 不依赖重新 init；同进程下次读取也必须恢复。
            let page = diary.list(1, 10, None, None).unwrap();
            assert_eq!(page.total, usize::from(committed));
            assert_eq!(diary.body_path(&journal.id).exists(), committed);
            if committed {
                assert_eq!(
                    diary.get(&journal.id, 0, 100, None).unwrap().content,
                    "完整新建正文"
                );
            }
            assert!(!diary.journal_path().exists());
            diary.init().unwrap();
        }
    }
}

#[test]
fn interrupted_update_rolls_back_or_completes_from_index_commit_point() {
    for committed in [false, true] {
        for body_state in ["old", "new", "missing"] {
            let diary = TestDiary::new();
            let created = diary.create("旧标题", "完整旧正文").unwrap();
            let journal = update_journal(&diary, &created.id);
            diary.write_journal(&journal);
            match body_state {
                "old" => {}
                "new" => fs::write(
                    diary.body_path(&created.id),
                    journal.new_content.as_deref().unwrap(),
                )
                .unwrap(),
                _ => fs::remove_file(diary.body_path(&created.id)).unwrap(),
            }
            if committed {
                diary.write_index(&journal.new_index);
            }
            diary.init().unwrap();
            let detail = diary.get(&created.id, 0, 100, None).unwrap();
            assert_eq!(detail.entry.revision, if committed { 2 } else { 1 });
            assert_eq!(
                detail.content,
                if committed {
                    "新正文 中文🦀"
                } else {
                    "完整旧正文"
                }
            );
            assert_eq!(
                detail.entry.title,
                if committed { "新标题" } else { "旧标题" }
            );
            assert!(!diary.journal_path().exists());
        }
    }
}

#[test]
fn interrupted_delete_restores_or_finishes_trash() {
    for committed in [false, true] {
        for body_missing in [false, true] {
            let diary = TestDiary::new();
            let created = diary.create("待删除", "完整删除前正文🦀").unwrap();
            let old_index = storage::load_index(&diary.diary_dir).unwrap();
            let journal = Journal::new(
                Operation::Delete,
                created.id.clone(),
                old_index,
                Index {
                    version: 1,
                    entries: vec![],
                },
                Some("完整删除前正文🦀".to_string()),
                None,
            );
            diary.write_journal(&journal);
            let trash = trash_path(&diary, &journal);
            // 模拟只写了回收元数据就中断。
            fs::create_dir_all(&trash).unwrap();
            fs::write(
                trash.join("entry.json"),
                serde_json::to_vec_pretty(&created).unwrap(),
            )
            .unwrap();
            if body_missing {
                fs::remove_file(diary.body_path(&created.id)).unwrap();
            }
            if committed {
                diary.write_index(&journal.new_index);
            }
            diary.init().unwrap();
            assert_eq!(
                diary.list(1, 10, None, None).unwrap().total,
                usize::from(!committed)
            );
            if committed {
                assert!(!diary.body_path(&created.id).exists());
                assert_eq!(
                    fs::read_to_string(trash.join("content.md")).unwrap(),
                    "完整删除前正文🦀"
                );
                let saved: DiaryEntry =
                    serde_json::from_slice(&fs::read(trash.join("entry.json")).unwrap()).unwrap();
                assert_eq!(saved, created);
            } else {
                assert_eq!(
                    diary.get(&created.id, 0, 100, None).unwrap().content,
                    "完整删除前正文🦀"
                );
                assert!(!trash.exists());
            }
            assert!(!diary.journal_path().exists());
        }
    }
}

fn recovery_backup(diary: &TestDiary) -> PathBuf {
    fs::read_dir(diary.diary_dir.join("recovery"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn ambiguous_body_or_index_preserves_raw_copies_and_refuses_to_guess() {
    for state in ["body", "corrupt_index", "newer_index"] {
        let diary = TestDiary::new();
        let created = diary.create("旧标题", "完整旧正文").unwrap();
        let journal = update_journal(&diary, &created.id);
        diary.write_journal(&journal);
        match state {
            "corrupt_index" => fs::write(diary.index_path(), b"{broken external index").unwrap(),
            "newer_index" => {
                let mut external = journal.new_index.clone();
                external.entries[0].revision += 1;
                external.entries[0].title = "操作记录之外的新版本".to_string();
                diary.write_index(&external);
            }
            _ => fs::write(diary.body_path(&created.id), [0xff, 0xfe, 0x42]).unwrap(),
        }
        let before_index = fs::read(diary.index_path()).unwrap();
        let before_body = fs::read(diary.body_path(&created.id)).unwrap();
        let error = diary.init().unwrap_err();
        assert!(error.to_string().contains("conflict"));
        assert!(diary.journal_path().exists());
        assert_eq!(fs::read(diary.index_path()).unwrap(), before_index);
        assert_eq!(fs::read(diary.body_path(&created.id)).unwrap(), before_body);
        let backup = recovery_backup(&diary);
        assert_eq!(
            fs::read(backup.join("registry.json")).unwrap(),
            before_index
        );
        assert_eq!(fs::read(backup.join("content.md")).unwrap(), before_body);
        let copy: Journal =
            serde_json::from_slice(&fs::read(backup.join("operation.json")).unwrap()).unwrap();
        assert_eq!(copy.old_content, journal.old_content);
        assert_eq!(copy.new_content, journal.new_content);
    }
}

#[test]
fn failed_index_rename_retains_journal_and_next_read_rolls_back() {
    let diary = TestDiary::new();
    let created = diary.create("旧标题", "写入失败也保留旧正文").unwrap();
    let journal = update_journal(&diary, &created.id);
    // 用同名目录制造可移植的索引 rename 故障，无须权限或本地特殊设备。
    fs::remove_file(diary.index_path()).unwrap();
    fs::create_dir(diary.index_path()).unwrap();
    assert!(storage::commit(&diary.diary_dir, journal.clone()).is_err());
    assert!(diary.journal_path().exists());
    assert_eq!(
        fs::read_to_string(diary.body_path(&created.id)).unwrap(),
        journal.new_content.as_deref().unwrap()
    );
    fs::remove_dir(diary.index_path()).unwrap();
    diary.write_index(&journal.old_index);
    let detail = diary.get(&created.id, 0, 100, None).unwrap();
    assert_eq!(detail.entry.revision, 1);
    assert_eq!(detail.content, "写入失败也保留旧正文");
    assert!(!diary.journal_path().exists());
    assert!(!fs::read_dir(&diary.diary_dir).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[test]
fn unknown_trash_contents_are_preserved_during_recovery() {
    let diary = TestDiary::new();
    let created = diary.create("待删除", "原正文").unwrap();
    let journal = Journal::new(
        Operation::Delete,
        created.id.clone(),
        storage::load_index(&diary.diary_dir).unwrap(),
        Index {
            version: 1,
            entries: vec![],
        },
        Some("原正文".to_string()),
        None,
    );
    diary.write_journal(&journal);
    diary.write_index(&journal.new_index);
    let trash = trash_path(&diary, &journal);
    fs::create_dir_all(&trash).unwrap();
    fs::write(trash.join("content.md"), "不明的回收副本").unwrap();
    assert!(diary.init().unwrap_err().to_string().contains("conflict"));
    assert_eq!(
        fs::read_to_string(trash.join("content.md")).unwrap(),
        "不明的回收副本"
    );
    assert_eq!(
        fs::read_to_string(diary.body_path(&created.id)).unwrap(),
        "原正文"
    );
    assert!(recovery_backup(&diary).join("operation.json").exists());
    assert!(diary.journal_path().exists());
}

#[test]
fn revision_overflow_only_rejects_actual_changes() {
    let diary = TestDiary::new();
    let mut max_revision = entry("diary-overflow", "标题", Some("2026-12-18T00:00:00Z"));
    max_revision.revision = u64::MAX;
    diary.seed(vec![(max_revision.clone(), "原文".to_string())]);
    assert!(
        !diary
            .update(&max_revision.id, u64::MAX, Some("标题"), None)
            .unwrap()
            .changed
    );
    assert!(
        !diary
            .append(&max_revision.id, u64::MAX, "原文")
            .unwrap()
            .changed
    );
    assert!(diary
        .append(&max_revision.id, u64::MAX, "追加新段")
        .is_err());
    assert_eq!(
        diary
            .get(&max_revision.id, 0, 100, None)
            .unwrap()
            .entry
            .revision,
        u64::MAX
    );
    assert!(!diary.journal_path().exists());
}

#[test]
fn damaged_or_unsafe_journal_never_overwrites_existing_data() {
    let diary = TestDiary::new();
    let created = diary.create("旧标题", "原文").unwrap();
    let mut journal = update_journal(&diary, &created.id);
    journal.operation_id = "../outside".to_string();
    for raw in [
        b"{broken journal".to_vec(),
        serde_json::to_vec_pretty(&journal).unwrap(),
    ] {
        fs::write(diary.journal_path(), &raw).unwrap();
        assert!(diary.init().is_err());
        assert_eq!(fs::read(diary.journal_path()).unwrap(), raw);
        assert_eq!(
            fs::read_to_string(diary.body_path(&created.id)).unwrap(),
            "原文"
        );
    }
}

#[test]
fn concurrency_revision_check_and_read_consistency() {
    let diary = TestDiary::new();
    let created = diary.create("title=1", "version=1").unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let registry = diary.registry.clone();
        let id = created.id.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            registry.update(&id, 1, Some("title=2"), Some("version=2"))
        }));
    }
    barrier.wait();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(results
        .iter()
        .find_map(|result| result.as_ref().err())
        .unwrap()
        .to_string()
        .contains("conflict"));
    let writer = {
        let registry = diary.registry.clone();
        let id = created.id.clone();
        std::thread::spawn(move || {
            for revision in 2..12 {
                registry
                    .update(
                        &id,
                        revision,
                        Some(&format!("title={}", revision + 1)),
                        Some(&format!("version={}", revision + 1)),
                    )
                    .unwrap();
            }
        })
    };
    for _ in 0..30 {
        let detail = diary.get(&created.id, 0, 100, None).unwrap();
        assert_eq!(detail.content, format!("version={}", detail.entry.revision));
        assert_eq!(
            detail.entry.title,
            format!("title={}", detail.entry.revision)
        );
    }
    writer.join().unwrap();
    assert_eq!(
        diary.get(&created.id, 0, 100, None).unwrap().entry.revision,
        12
    );
}

#[cfg(unix)]
#[test]
fn symlink_body_is_not_followed() {
    use std::os::unix::fs::symlink;
    let diary = TestDiary::new();
    let created = diary.create("条目", "原文").unwrap();
    let outside = diary.diary_dir.join("unrelated.md");
    fs::write(&outside, "不可读取的外部数据").unwrap();
    fs::remove_file(diary.body_path(&created.id)).unwrap();
    symlink(&outside, diary.body_path(&created.id)).unwrap();
    assert!(diary.get(&created.id, 0, 100, None).is_err());
    assert_eq!(
        diary
            .search("数据", 1, 10, None, None)
            .unwrap()
            .skipped_count,
        1
    );
    assert!(diary.update(&created.id, 1, None, Some("替换")).is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "不可读取的外部数据");
}
