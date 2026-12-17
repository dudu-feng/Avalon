//! 对已读取的工具原文分页。

use std::iter::once;

use super::{ArtifactRead, MAX_READ_LIMIT};

const MAX_LINE_COUNT: usize = 200;
const MAX_CONTEXT_LINES: usize = 10;

pub enum Query {
    Chars {
        offset: usize,
        limit: usize,
    },
    Lines {
        /// 从 1 开始的行号。
        start_line: usize,
        line_count: usize,
        /// 起始行内从 0 开始的 Unicode 字符偏移。
        column_offset: usize,
        limit: usize,
    },
    Keyword {
        /// 区分大小写的单行字面关键词。
        keyword: String,
        /// 从该行开始搜索，行号从 1 开始。
        start_line: usize,
        /// 命中行上下各保留的最大行数。
        context_lines: usize,
        limit: usize,
    },
}

pub fn page(id: &str, text: &str, offset: usize, limit: usize) -> ArtifactRead {
    let total_chars = text.chars().count();
    let offset = offset.min(total_chars);
    let limit = limit.clamp(1, MAX_READ_LIMIT);
    let content = text.chars().skip(offset).take(limit).collect();
    ArtifactRead {
        id: id.to_string(),
        content,
        offset,
        total_chars,
        next_offset: offset + limit.min(total_chars - offset),
    }
}

pub fn render(id: &str, text: &str, query: Query) -> String {
    let label = if id.is_empty() {
        "[已保存参数]".to_string()
    } else {
        format!("[artifact:{id}]")
    };
    match query {
        Query::Chars { offset, limit } => {
            let read = page(id, text, offset, limit);
            let mut out = format!(
                "{label} 字符 {}-{} / 共 {}",
                read.offset, read.next_offset, read.total_chars
            );
            if read.content.is_empty() {
                out.push_str("\n（该偏移之后没有内容，offset 从 0 开始）");
                return out;
            }
            out.push_str("\n\n");
            out.push_str(&read.content);
            if read.next_offset < read.total_chars {
                out.push_str(&format!(
                    "\n\n还有更多内容，继续读取请传 offset={}。",
                    read.next_offset
                ));
            }
            out
        }
        Query::Lines {
            start_line,
            line_count,
            column_offset,
            limit,
        } => render_lines(&label, text, start_line, line_count, column_offset, limit),
        Query::Keyword {
            keyword,
            start_line,
            context_lines,
            limit,
        } => render_keyword(&label, text, &keyword, start_line, context_lines, limit),
    }
}

fn render_lines(
    label: &str,
    text: &str,
    start_line: usize,
    line_count: usize,
    column_offset: usize,
    limit: usize,
) -> String {
    let start_line = start_line.max(1);
    let mut lines = text.lines().skip(start_line - 1).peekable();
    if lines.peek().is_none() {
        return format!("{label} 行 {start_line}\n（该起始行之后没有内容，start_line 从 1 开始）");
    }

    let mut remaining = limit.clamp(1, MAX_READ_LIMIT);
    let mut content = String::new();
    let mut end_line = start_line;
    let mut next = None;
    for index in 0..line_count.clamp(1, MAX_LINE_COUNT) {
        let Some(line) = lines.next() else { break };
        if index > 0 {
            if remaining == 1 && !line.is_empty() {
                break;
            }
            content.push('\n');
            remaining -= 1;
        }
        end_line = start_line + index;
        let mut chars = line.chars();
        let mut column = if index == 0 {
            chars.by_ref().take(column_offset).count()
        } else {
            0
        };
        for ch in chars.by_ref().take(remaining) {
            content.push(ch);
            column += 1;
            remaining -= 1;
        }
        if chars.next().is_some() {
            next = Some((end_line, column));
            break;
        }
        next = lines.peek().map(|_| (end_line + 1, 0));
        if remaining == 0 {
            break;
        }
    }

    let mut out =
        format!("{label} 行 {start_line}-{end_line}（column_offset={column_offset}）\n\n{content}");
    if let Some((line, column)) = next {
        out.push_str(&format!(
            "\n\n还有更多内容，继续读取请传 start_line={line}, column_offset={column}。"
        ));
    }
    out
}

fn render_keyword(
    label: &str,
    text: &str,
    keyword: &str,
    start_line: usize,
    context_lines: usize,
    limit: usize,
) -> String {
    if keyword.is_empty() {
        return "参数错误: keyword 不能为空".to_string();
    }

    let start_line = start_line.max(1);
    let context_lines = context_lines.min(MAX_CONTEXT_LINES);
    let mut lines = text
        .split_inclusive('\n')
        .scan(0, |offset, raw_line| {
            let line_offset = *offset;
            *offset += raw_line.len();
            Some((line_offset, raw_line.lines().next().unwrap_or_default()))
        })
        .enumerate()
        .skip(start_line - 1)
        .peekable();
    let Some((index, line_offset, line, match_offset)) =
        lines.by_ref().find_map(|(index, (offset, line))| {
            line.find(keyword)
                .map(|match_offset| (index, offset, line, match_offset))
        })
    else {
        return format!("{label} 从第 {start_line} 行开始未找到匹配内容。");
    };
    let match_line = index + 1;
    let next_line = lines.peek().map(|_| match_line + 1);

    // 先为命中文字预留字符额度，再补两侧上下文。
    let limit = limit.clamp(1, MAX_READ_LIMIT);
    let before_limit = limit.saturating_sub(keyword.chars().count()) / 2;
    let mut before = line[..match_offset].chars().rev().chain(
        text[..line_offset]
            .lines()
            .rev()
            .take(context_lines)
            .flat_map(|line| once('\n').chain(line.chars().rev())),
    );
    let mut after = line[match_offset..].chars().chain(
        lines
            .take(context_lines)
            .flat_map(|(_, (_, line))| once('\n').chain(line.chars())),
    );
    let mut prefix: Vec<char> = before.by_ref().take(before_limit).collect();
    let suffix: Vec<char> = after.by_ref().take(limit - prefix.len()).collect();
    // 后侧文字不足时，把剩余字符额度分给前侧。
    prefix.extend(before.by_ref().take(limit - prefix.len() - suffix.len()));
    let first_line = match_line - prefix.iter().filter(|&&ch| ch == '\n').count();
    let last_line = match_line + suffix.iter().filter(|&&ch| ch == '\n').count();
    let clipped = if before.next().is_some() || after.next().is_some() {
        "（上下文已按字符数截断）"
    } else {
        ""
    };
    let content: String = prefix.into_iter().rev().chain(suffix).collect();
    let mut out = format!(
        "{label} 匹配行 {match_line} / 显示行 {first_line}-{last_line}{clipped}\n\n{content}"
    );
    if let Some(next_line) = next_line {
        out.push_str(&format!("\n\n继续搜索请传 start_line={next_line}。"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(
        text: &str,
        start_line: usize,
        line_count: usize,
        column_offset: usize,
        limit: usize,
    ) -> String {
        render(
            "test",
            text,
            Query::Lines {
                start_line,
                line_count,
                column_offset,
                limit,
            },
        )
    }

    fn keyword(
        text: &str,
        keyword: &str,
        start_line: usize,
        context_lines: usize,
        limit: usize,
    ) -> String {
        render(
            "test",
            text,
            Query::Keyword {
                keyword: keyword.to_string(),
                start_line,
                context_lines,
                limit,
            },
        )
    }

    #[test]
    fn character_output_matches_legacy_format() {
        let chars = |offset, limit| render("test", "甲🦀\r\n乙", Query::Chars { offset, limit });
        assert_eq!(
            chars(1, 3),
            "[artifact:test] 字符 1-4 / 共 5\n\n🦀\r\n\n\n还有更多内容，继续读取请传 offset=4。"
        );
        assert_eq!(chars(4, 0), "[artifact:test] 字符 4-5 / 共 5\n\n乙");
        assert_eq!(
            chars(usize::MAX, 1),
            "[artifact:test] 字符 5-5 / 共 5\n（该偏移之后没有内容，offset 从 0 开始）"
        );
    }

    #[test]
    fn character_page_clamps_limits_and_reports_offsets() {
        let text = "甲".repeat(MAX_READ_LIMIT + 1);
        let read = page("test", &text, 0, usize::MAX);
        assert_eq!(read.id, "test");
        assert_eq!(read.content.chars().count(), MAX_READ_LIMIT);
        assert_eq!(read.offset, 0);
        assert_eq!(read.next_offset, MAX_READ_LIMIT);
        assert_eq!(read.total_chars, MAX_READ_LIMIT + 1);
        let end = page("test", "", usize::MAX, 0);
        assert!(end.content.is_empty());
        assert_eq!((end.offset, end.next_offset, end.total_chars), (0, 0, 0));
    }

    #[test]
    fn line_pages_resume_mid_line_and_reset_column_on_next_line() {
        let text = "甲🦀乙丙\r\n末尾\r\n";
        assert_eq!(lines(text, 0, 2, 0, 2), "[artifact:test] 行 1-1（column_offset=0）\n\n甲🦀\n\n还有更多内容，继续读取请传 start_line=1, column_offset=2。");
        assert_eq!(lines(text, 1, 2, 2, 2), "[artifact:test] 行 1-1（column_offset=2）\n\n乙丙\n\n还有更多内容，继续读取请传 start_line=2, column_offset=0。");
        assert_eq!(
            lines(text, 2, 2, 0, 2),
            "[artifact:test] 行 2-2（column_offset=0）\n\n末尾"
        );
    }

    #[test]
    fn line_pages_count_empty_lines_and_normalize_crlf() {
        let text = "a\r\n\r\nb\nc";
        assert_eq!(lines(text, 1, 3, 0, 4), "[artifact:test] 行 1-3（column_offset=0）\n\na\n\nb\n\n还有更多内容，继续读取请传 start_line=4, column_offset=0。");
        assert!(lines(text, 2, 0, usize::MAX, 0).ends_with("start_line=3, column_offset=0。"));
        assert!(lines("a\n", 2, 1, 0, 1).contains("没有内容"));
        assert!(lines("", usize::MAX, 1, 0, 1).contains("没有内容"));
    }

    #[test]
    fn line_pages_defer_a_nonempty_line_when_only_its_separator_fits() {
        assert_eq!(lines("a\nb", 1, 2, 0, 2), "[artifact:test] 行 1-1（column_offset=0）\n\na\n\n还有更多内容，继续读取请传 start_line=2, column_offset=0。");
    }

    #[test]
    fn maximum_line_and_context_counts_are_enforced() {
        let text = "row\n".repeat(MAX_LINE_COUNT + 1);
        let result = lines(&text, 1, usize::MAX, 0, usize::MAX);
        assert!(result.starts_with("[artifact:test] 行 1-200"));
        assert!(result.ends_with("start_line=201, column_offset=0。"));

        let neighbors = "row\n".repeat(MAX_CONTEXT_LINES + 1);
        let text = format!("{neighbors}hit\n{neighbors}");
        let result = keyword(&text, "hit", 1, usize::MAX, usize::MAX);
        assert_eq!(
            result.lines().filter(|line| *line == "row").count(),
            2 * MAX_CONTEXT_LINES
        );
    }

    #[test]
    fn empty_id_labels_saved_arguments() {
        assert_eq!(
            render(
                "",
                "{}",
                Query::Chars {
                    offset: 0,
                    limit: 10
                }
            ),
            "[已保存参数] 字符 0-2 / 共 2\n\n{}"
        );
    }

    #[test]
    fn keyword_resumes_on_the_next_line_even_inside_previous_context() {
        let text = "外\r\n前\r\n命中1\r\n命中2\r\n后\r\n外";
        assert_eq!(
            keyword(text, "命中", 2, 1, 20),
            "[artifact:test] 匹配行 3 / 显示行 2-4\n\n前\n命中1\n命中2\n\n继续搜索请传 start_line=4。"
        );
        assert_eq!(
            keyword(text, "命中", 4, 1, 20),
            "[artifact:test] 匹配行 4 / 显示行 3-5\n\n命中1\n命中2\n后\n\n继续搜索请传 start_line=5。"
        );
        assert!(keyword(text, "命中", 5, 1, 20).contains("未找到"));
        assert_eq!(
            keyword("命中\r\n", "命中", 0, usize::MAX, 20),
            "[artifact:test] 匹配行 1 / 显示行 1-1\n\n命中"
        );
    }

    #[test]
    fn keyword_context_is_bounded_and_keeps_the_match_visible() {
        let text = format!("{}\r\n甲甲甲甲🦀中乙乙乙乙", "前".repeat(MAX_READ_LIMIT));
        assert_eq!(
            keyword(&text, "🦀中", 1, usize::MAX, 6),
            "[artifact:test] 匹配行 2 / 显示行 2-2（上下文已按字符数截断）\n\n甲甲🦀中乙乙"
        );
        assert_eq!(
            keyword(&text, "🦀中", 1, usize::MAX, 1),
            "[artifact:test] 匹配行 2 / 显示行 2-2（上下文已按字符数截断）\n\n🦀"
        );
        assert!(keyword("Alpha", "alpha", 1, 0, 20).contains("未找到"));
        assert!(keyword("Alpha", "", 1, 0, 20).contains("不能为空"));
    }
}
