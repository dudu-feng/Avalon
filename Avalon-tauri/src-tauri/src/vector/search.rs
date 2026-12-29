// 检索算法：semantic（暴力余弦）/ keyword（BM25 + 字符 bigram）/ hybrid（RRF）+ 时间过滤
//
// 纯函数、无状态，便于单测。索引数据由 InMemoryStore 维护，检索时传入。

use std::collections::HashMap;

use super::doc::MemoryDoc;
use crate::session::compress::{format_time_range, parse_time_range as parse_block_range};

/// 定长、有效的本地日期可直接按字典序比较，不能截取旧会话时间的前十位。
fn valid_day(day: &str) -> bool {
    day.len() == 10 && parse_block_range(day).is_some()
}

/// 查询用逗号分隔，单日参数只限定起点。非法边界不能降级成无限制查询。
pub fn parse_time_range(time_range: &str) -> anyhow::Result<(Option<&str>, Option<&str>)> {
    let (start, end) = time_range.split_once(',').unwrap_or((time_range, ""));
    let (start, end) = (start.trim(), end.trim());
    anyhow::ensure!(
        (start.is_empty() || valid_day(start)) && (end.is_empty() || valid_day(end)),
        "日期须为 YYYY-MM-DD，起止日以逗号分隔"
    );
    anyhow::ensure!(end.is_empty() || start <= end, "起始日期不能晚于结束日期");
    Ok((
        (!start.is_empty()).then_some(start),
        (!end.is_empty()).then_some(end),
    ))
}

/// 复用 bincode 的 String 槽位，只有带来源标记的值才是块日期。
/// 旧索引即使碰巧只有日期（旧会话 ID），也须等待从块来源重建。
const BLOCK_DATE: &str = "block:";

pub(super) fn indexed_date(range: &str) -> String {
    let Some((first, last)) = parse_block_range(range) else {
        return String::new();
    };
    format!("{BLOCK_DATE}{}", format_time_range(first, last))
}

pub(super) fn block_date(timestamp: &str) -> &str {
    timestamp.strip_prefix(BLOCK_DATE).unwrap_or_default()
}

/// 块与查询闭区间相交；未知日期仅在查询两端均未限制时可见。
pub fn in_range(range: &str, start: Option<&str>, end: Option<&str>) -> bool {
    if range.is_empty() {
        return start.is_none() && end.is_none();
    }
    let (first, last) = range.split_once(" ~ ").unwrap_or((range, range));
    start.is_none_or(|s| last >= s) && end.is_none_or(|e| first <= e)
}

/// 字符级 bigram 切词（中文检索零依赖方案；不足两字符时按单字符返回）
pub fn bigrams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 {
        return chars.iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|w| w.iter().collect::<String>())
        .collect()
}

/// 点积（向量均已 L2 归一化，点积 = 余弦相似度）
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// 语义检索：对每个 doc 算余弦相似度，按分数降序返回 (doc_id, score)
pub fn semantic_rank(query_vec: &[f32], docs: &HashMap<String, MemoryDoc>) -> Vec<(String, f32)> {
    let mut scored: Vec<(String, f32)> = docs
        .iter()
        .map(|(id, doc)| (id.clone(), dot(query_vec, &doc.vector)))
        .collect();
    sort_desc(&mut scored);
    scored
}

/// BM25 关键词检索：按分数降序返回 (doc_id, score)
pub fn keyword_rank(
    query: &str,
    inverted: &HashMap<String, HashMap<String, u32>>, // term → (doc_id → tf)
    doc_len: &HashMap<String, usize>,                 // doc_id → bigram 数量
    avgdl: f32,
    total: usize,
) -> Vec<(String, f32)> {
    const K1: f32 = 1.5;
    const B: f32 = 0.75;

    let query_terms = bigrams(query);
    let mut scores: HashMap<String, f32> = HashMap::new();

    for term in &query_terms {
        let Some(posting) = inverted.get(term) else {
            continue;
        };
        let df = posting.len() as f32;
        if df == 0.0 || total == 0 {
            continue;
        }
        let idf = ((total as f32 - df + 0.5) / (df + 0.5) + 1.0).ln();

        for (doc_id, tf) in posting {
            let tf = *tf as f32;
            let dl = *doc_len.get(doc_id).unwrap_or(&1) as f32;
            let norm = tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * dl / avgdl.max(1.0)));
            *scores.entry(doc_id.clone()).or_insert(0.0) += idf * norm;
        }
    }

    let mut scored: Vec<(String, f32)> = scores.into_iter().collect();
    sort_desc(&mut scored);
    scored
}

/// RRF 融合两个排序：score = Σ 1/(k + rank)，只看排名、标度无关
pub fn rrf_fuse(a: &[(String, f32)], b: &[(String, f32)], k: f32) -> Vec<(String, f32)> {
    let mut fused: HashMap<String, f32> = HashMap::new();
    for (rank, (doc_id, _)) in a.iter().enumerate() {
        *fused.entry(doc_id.clone()).or_insert(0.0) += 1.0 / (k + rank as f32 + 1.0);
    }
    for (rank, (doc_id, _)) in b.iter().enumerate() {
        *fused.entry(doc_id.clone()).or_insert(0.0) += 1.0 / (k + rank as f32 + 1.0);
    }
    let mut scored: Vec<(String, f32)> = fused.into_iter().collect();
    sort_desc(&mut scored);
    scored
}

/// 按分数降序排序（分数相等用 doc_id 兜底，保证确定性）
fn sort_desc(scored: &mut [(String, f32)]) {
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_dates_intersect_inclusive_and_open_bounds() {
        let date = indexed_date("2026-11-30 ~ 2026-12-02");
        for (query, expected) in [
            ("", true),
            (",2026-11-29", false),
            (",2026-11-30", true),
            ("2026-11-01", true),
            ("2026-11-01,2026-11-01", false),
            ("2026-12-01,2026-12-01", true),
            ("2026-12-02,", true),
            ("2026-12-03", false),
        ] {
            let (start, end) = parse_time_range(query).unwrap();
            assert_eq!(in_range(block_date(&date), start, end), expected, "{query}");
            assert_eq!(in_range("", start, end), query.is_empty());
        }
        let day = indexed_date("2026-12-01");
        assert!(in_range(
            block_date(&day),
            Some("2026-12-01"),
            Some("2026-12-01")
        ));
        assert!(!in_range(block_date(&day), Some("2026-12-02"), None));
    }

    #[test]
    fn unknown_and_legacy_dates_never_become_block_dates() {
        for old in ["2026-12-01-01_02_03", "2026-12-01"] {
            assert_eq!(block_date(old), "");
        }
        for invalid in [
            "",
            "2026-02-29",
            "2026-12-01-01_02_03",
            "2026-12-02 ~ 2026-12-01",
            "2026-12-01 ~ ",
        ] {
            assert_eq!(indexed_date(invalid), "");
        }
        for invalid in ["2026-02-29", "2026-12-02,2026-12-01", "2026-12-01,,"] {
            assert!(parse_time_range(invalid).is_err());
        }
    }
}
