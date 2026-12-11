use crate::{
    session::{SessionData, SessionStatus},
    vector::MemoryHit,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

pub fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Item {
    pub doc: String,
    pub version: String,
    pub text: String,
    pub session: String,
    pub raw: Vec<u64>,
    pub index: PathBuf,
}

pub fn snapshot(root: &Path) -> Result<Vec<Item>> {
    let mut paths = vec![(root.join("current/main.json"), SessionStatus::Active)];
    let history = root.join("history");
    if history.is_dir() {
        for entry in fs::read_dir(history)? {
            paths.push((entry?.path().join("index.json"), SessionStatus::Archived));
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    let mut items = Vec::new();
    for (index, status) in paths {
        if !index.is_file() {
            continue;
        }
        let data: SessionData = serde_json::from_slice(&fs::read(&index)?)
            .with_context(|| format!("无法读取会话 {}", index.display()))?;
        if data.status != status
            || data.id.is_empty()
            || data.id.contains(['/', '\\', ':'])
            || data.id.starts_with('.')
        {
            continue;
        }
        for c in data.compressed.iter().chain(&data.super_compressed) {
            let text = c.index_text();
            let raw: Vec<u64> = c
                .merged_from_chunks
                .iter()
                .chain(std::iter::once(&c.chunk))
                .filter_map(|s| s.parse().ok())
                .collect();
            for line in text.lines().collect::<BTreeSet<_>>() {
                if line.trim().is_empty() {
                    continue;
                }
                items.push(Item {
                    doc: format!("{}_chunk_{}", data.id, c.chunk),
                    version: digest(&text),
                    text: line.into(),
                    session: data.id.clone(),
                    raw: raw.clone(),
                    index: index.clone(),
                });
            }
        }
    }
    Ok(items)
}

impl Item {
    pub fn current(&self) -> bool {
        fs::read(&self.index)
            .ok()
            .and_then(|b| serde_json::from_slice::<SessionData>(&b).ok())
            .is_some_and(|d| {
                d.id == self.session
                    && d.compressed.iter().chain(&d.super_compressed).any(|c| {
                        self.doc == format!("{}_chunk_{}", d.id, c.chunk)
                            && digest(&c.index_text()) == self.version
                    })
            })
    }
    pub fn evidence(&self, root: &Path) -> Result<String> {
        let mut evidence = Vec::new();
        for n in self.raw.iter().take(3) {
            let path = root
                .join("history")
                .join(&self.session)
                .join("raw")
                .join(format!("{n}.json"));
            if !path.is_file() {
                continue;
            }
            let raw: crate::session::store::RawChunkContent =
                serde_json::from_slice(&fs::read(path)?)?;
            let excerpt: String = crate::session::compress::build_transcript(&raw.into_messages())
                .chars()
                .take(1600)
                .collect();
            evidence.push(format!("块 {n} 的转录节选：{excerpt}"));
        }
        Ok(if evidence.is_empty() {
            "无可定位的原话，只有块摘要".into()
        } else {
            evidence.join("\n")
        })
    }
}

pub fn candidates(items: &[Item]) -> Vec<(usize, usize)> {
    let mut postings: HashMap<String, Vec<usize>> = HashMap::new();
    let mut pairs = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let chars: Vec<_> = item
            .text
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(512)
            .collect();
        let grams: BTreeSet<String> = chars.windows(2).map(|w| w.iter().collect()).collect();
        let mut votes = BTreeMap::new();
        for gram in &grams {
            if let Some(previous) = postings.get(gram) {
                for &j in previous.iter().rev().take(32) {
                    if items[j].doc != item.doc {
                        *votes.entry(j).or_insert(0usize) += 1;
                    }
                }
            }
        }
        let mut ranked: Vec<_> = votes
            .into_iter()
            .filter(|(_, n)| *n >= 2 && *n * 3 >= grams.len())
            .collect();
        ranked.sort_by_key(|(j, n)| (std::cmp::Reverse(*n), *j));
        pairs.extend(ranked.into_iter().take(3).map(|(j, _)| (j, i)));
        for gram in grams {
            postings.entry(gram).or_default().push(i);
        }
    }
    pairs
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Decision {
    pub run: String,
    pub key: String,
    pub members: [Item; 2],
    pub summary: Option<String>,
    pub reason: String,
    pub model: String,
    pub tokens: u32,
    pub revoked: bool,
}

pub fn ledger(root: &Path) -> PathBuf {
    root.join("dream/decisions-v1.json")
}
pub fn load(root: &Path) -> Result<Vec<Decision>> {
    let p = ledger(root);
    match fs::read(p) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}
pub fn save(root: &Path, rows: &[Decision]) -> Result<()> {
    let p = ledger(root);
    fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(rows)?)?;
    fs::rename(tmp, p)?;
    Ok(())
}

// 只有两处出处同时命中并匹配发布时版本，才合并重复行。保留块内所有其余内容。
pub fn fold(hits: &mut Vec<MemoryHit>, rows: &[Decision]) {
    let versions: HashMap<_, _> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| (h.doc_id.clone(), (i, digest(&h.description))))
        .collect();
    for row in rows.iter().filter(|r| !r.revoked && r.summary.is_some()) {
        let [a, b] = &row.members;
        let (Some((i, va)), Some((j, vb))) = (versions.get(&a.doc), versions.get(&b.doc)) else {
            continue;
        };
        if va != &a.version || vb != &b.version || i == j {
            continue;
        }
        let (first, last, primary, secondary) = if i < j {
            (*i, *j, a, b)
        } else {
            (*j, *i, b, a)
        };
        if !hits[first].description.lines().any(|s| s == primary.text)
            || !hits[last].description.lines().any(|s| s == secondary.text)
        {
            continue;
        }
        hits[first].description = hits[first]
            .description
            .lines()
            .map(|s| {
                if s == primary.text {
                    format!(
                        "{} [出处 {}、{}]",
                        row.summary.as_deref().unwrap(),
                        primary.doc,
                        secondary.doc
                    )
                } else {
                    s.into()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        hits[last].description = hits[last]
            .description
            .lines()
            .filter(|s| *s != secondary.text)
            .collect::<Vec<_>>()
            .join("\n");
    }
    hits.retain(|h| !h.description.is_empty());
}

pub fn write_report(path: &Path, report: &super::Progress) -> Result<()> {
    fs::create_dir_all(path.parent().context("运行记录路径无效")?)?;
    fs::write(path, serde_json::to_vec_pretty(report)?)?;
    Ok(())
}

/// 回放实际关键词查询，验证两处命中能被折叠且同块的其他内容仍在。
pub fn verify(
    index: &dyn crate::vector::MemoryIndex,
    proposed: &Decision,
    published: &[Decision],
) -> Result<bool> {
    let mut observed = false;
    for item in &proposed.members {
        let mut before = index.search(&item.text, crate::config::SearchMode::Keyword, 20, "")?;
        if !proposed.members.iter().all(|m| {
            before
                .iter()
                .any(|h| h.doc_id == m.doc && digest(&h.description) == m.version)
        }) {
            continue;
        }
        fold(&mut before, published);
        let mut after = before.clone();
        // 同组既有折叠可能已经改写这两个块，保守跳过冲突提案。
        fold(&mut after, std::slice::from_ref(proposed));
        if before
            .iter()
            .map(|h| &h.description)
            .eq(after.iter().map(|h| &h.description))
        {
            return Ok(false);
        }
        for member in &proposed.members {
            let Some(hit) = before.iter().find(|h| h.doc_id == member.doc) else {
                return Ok(false);
            };
            for line in hit.description.lines().filter(|s| *s != member.text) {
                if !after
                    .iter()
                    .any(|h| h.doc_id == member.doc && h.description.lines().any(|s| s == line))
                {
                    return Ok(false);
                }
            }
        }
        observed = true;
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hit(id: &str, text: &str) -> MemoryHit {
        MemoryHit {
            doc_id: id.into(),
            description: text.into(),
            keywords: vec![],
            timestamp: String::new(),
            score: 1.0,
        }
    }
    fn fixture() -> (Vec<MemoryHit>, Decision) {
        let hits = vec![hit("a", "梦境独立"), hit("b", "梦境独立\n桌宠重设计")];
        let members = std::array::from_fn(|i| Item {
            doc: hits[i].doc_id.clone(),
            version: digest(&hits[i].description),
            text: "梦境独立".into(),
            session: "s".into(),
            raw: vec![],
            index: PathBuf::new(),
        });
        (
            hits,
            Decision {
                run: "r".into(),
                key: "test".into(),
                members,
                summary: Some("梦境独立".into()),
                reason: String::new(),
                model: String::new(),
                tokens: 0,
                revoked: false,
            },
        )
    }
    #[test]
    fn folds_duplicate_and_preserves_independent_decision() {
        let (mut hits, row) = fixture();
        fold(&mut hits, &[row]);
        assert_eq!(hits[1].description, "桌宠重设计");
        assert!(hits[0].description.contains("a、b"));
    }
    #[test]
    fn revoked_or_changed_sources_remain_visible() {
        let (mut hits, mut row) = fixture();
        row.revoked = true;
        fold(&mut hits, std::slice::from_ref(&row));
        assert!(hits[1].description.contains("梦境独立"));
        row.revoked = false;
        hits[0].description.push('!');
        fold(&mut hits, &[row]);
        assert!(hits[1].description.contains("梦境独立"));
    }
    #[test]
    fn rejects_chat_tools_and_out_of_group_refs() {
        let allowed = vec!["A".into(), "B".into()];
        assert!(crate::dream::validate(
            "read_memory_evidence",
            &serde_json::json!({"item":"C"}),
            &allowed
        )
        .is_err());
        assert!(
            crate::dream::validate("search_session_memory", &serde_json::json!({}), &allowed)
                .is_err()
        );
    }
}
