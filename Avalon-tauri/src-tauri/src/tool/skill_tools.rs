//! 技能目录由 list_skills 按需查询，正文及参考文档由 use_skill 分别读取。
//! 从链接安装时只解析并保存资料，不执行其中的指令。

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::skill::{parse_skill, SkillRegistry};

/// 拉取内容的大小上限（字节），超限拒绝 —— 技能正文不会太大，防止误抓超大文件
const MAX_FETCH_BYTES: usize = 256 * 1024;

/// 仅返回目录元数据，按注册表的名称顺序先筛选再分页。
pub fn list_skills(args: &Value, registry: &SkillRegistry) -> Result<String, String> {
    const PAGE_SIZE: usize = 20;
    let params = args.as_object().ok_or("参数错误: 请传入对象")?;
    if params
        .keys()
        .any(|key| !matches!(key.as_str(), "query" | "page"))
    {
        return Err("参数错误: 仅支持 query 和 page".into());
    }
    let query = match params.get("query") {
        None => String::new(),
        Some(value) => value
            .as_str()
            .ok_or("参数错误: query 应为字符串")?
            .trim()
            .to_lowercase(),
    };
    let page = match params.get("page") {
        None => 1,
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0)
            .ok_or("参数错误: page 应为正整数")?,
    };
    let mut skills = registry.list().map_err(|_| "技能目录读取失败")?;
    if !query.is_empty() {
        skills.retain(|skill| {
            skill.name.to_lowercase().contains(&query)
                || skill.description.to_lowercase().contains(&query)
        });
    }
    let total = skills.len();
    let start = (page - 1).saturating_mul(PAGE_SIZE).min(total);
    let end = (start + PAGE_SIZE).min(total);
    Ok(serde_json::json!({
        "items": &skills[start..end], "page": page, "page_size": PAGE_SIZE, "total": total, "has_more": end < total
    }).to_string())
}

/// 加载指定技能的正文（流程指令）；带 reference 参数时改为加载二级参考文档。
pub fn use_skill(args: &Value, registry: &SkillRegistry) -> String {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name".to_string();
    };

    // 带了 reference → 读 references/ 下的二级文档
    if let Some(reference) = args.get("reference").and_then(Value::as_str) {
        let reference = reference.trim();
        if reference.is_empty() {
            return "参数错误: reference 不能为空".to_string();
        }
        return match registry.read_reference(name, reference) {
            Ok(text) => format!("=====技能「{name}」参考「{reference}」=====\n{text}"),
            Err(e) => format!("技能参考加载失败: {e}"),
        };
    }

    match registry.get(name) {
        Ok(d) => {
            let mut out = if d.content.trim().is_empty() {
                format!("技能「{}」已加载，但正文为空", d.name)
            } else {
                format!("=====技能「{}」=====\n{}", d.name, d.content)
            };
            if !d.references.is_empty() {
                out.push_str(&format!(
                    "\n\n（本技能还有参考文档：{}；需要时再调 use_skill 并带 reference 参数读取）",
                    d.references.join("、")
                ));
            }
            out
        }
        Err(e) => format!("技能加载失败: {e}"),
    }
}

/// 新增技能（name 用作目录名，只能含字母/数字/-/_）
pub fn create_skill(args: &Value, registry: &SkillRegistry) -> String {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name".to_string();
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return "参数错误: 缺少 content".to_string();
    };
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    match registry.create(name, description, content) {
        Ok(s) => format!("已创建技能「{}」", s.name),
        Err(e) => format!("技能创建失败: {e}"),
    }
}

/// 编辑技能（name 只读，改 description + content）
pub fn update_skill(args: &Value, registry: &SkillRegistry) -> String {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name".to_string();
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return "参数错误: 缺少 content".to_string();
    };
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    match registry.update(name, description, content) {
        Ok(s) => format!("已更新技能「{}」", s.name),
        Err(e) => format!("技能更新失败: {e}"),
    }
}

/// 删除技能（删除其整个目录）
pub fn delete_skill(args: &Value, registry: &SkillRegistry) -> String {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name".to_string();
    };
    match registry.delete(name) {
        Ok(()) => format!("已删除技能「{name}」"),
        Err(e) => format!("技能删除失败: {e}"),
    }
}

/// 按链接拉取并安装技能，分两种形态：
///   - GitHub 目录链接（.../tree/<branch>/<path>）：拉取整个技能文件夹的 SKILL.md + references/*.md；
///   - 单文件链接（blob/raw/其它直链）：抓取 SKILL.md 解析后落库。
///     name 优先级：参数 name > frontmatter name > URL 推断名（目录链接取目录名）。
pub async fn install_skill(
    args: &Value,
    registry: &SkillRegistry,
    http: &reqwest::Client,
    ctx: &super::ToolContext,
    contacts: Option<&crate::channel::contact::ContactStore>,
) -> String {
    let Some(url) = args.get("url").and_then(Value::as_str) else {
        return "参数错误: 缺少 url".to_string();
    };
    let url = url.trim();

    // 只允许 http/https，file:// 之类直接拒绝（与 read_web_page 同一口径）
    match url::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => {}
        Ok(u) => return format!("参数错误: 只支持 http/https 链接，收到 {}", u.scheme()),
        Err(e) => return format!("参数错误: url 无法解析（{e}）"),
    }

    // GitHub 目录链接 → 拉取整个技能文件夹
    if let Some(directory) = parse_github_tree(url) {
        return install_from_dir(args, registry, http, &directory, ctx, contacts).await;
    }

    // 单文件形态：抓取 → 解析 → 落库（无 references）
    let raw_url = match to_raw_url(url) {
        Ok(u) => u,
        Err(e) => return format!("技能安装失败: {e}"),
    };
    let text = match fetch_text(http, &raw_url).await {
        Ok(t) => t,
        Err(e) => return format!("技能安装失败: {e}"),
    };
    let parsed = parse_skill(&text);

    let mut description = parsed.description;
    if description.is_empty() {
        if let Some(d) = args.get("description").and_then(Value::as_str) {
            description = d.trim().to_string();
        }
    }

    // name：参数 > frontmatter name > URL 文件名
    let name = match args.get("name").and_then(Value::as_str) {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ if !parsed.name.is_empty() => parsed.name,
        _ => match infer_name(url) {
            Some(n) => n,
            None => return "参数错误: 无法从链接推断技能名，请显式传入 name".to_string(),
        },
    };

    if let Err(error) = super::check_current_owner(ctx, contacts) {
        return error;
    }
    finish_install(registry, &name, &description, &parsed.content, &[])
}

/// 目录形态安装：GitHub API 递归列出 → 只收 SKILL.md + references/*.md → 逐个 raw 下载 → 落库
async fn install_from_dir(
    args: &Value,
    registry: &SkillRegistry,
    http: &reqwest::Client,
    directory: &(String, String, String, String),
    ctx: &super::ToolContext,
    contacts: Option<&crate::channel::contact::ContactStore>,
) -> String {
    let (owner, repo, branch, dirpath) = directory;
    let files = match fetch_skill_dir(http, owner, repo, branch, dirpath).await {
        Ok(f) => f,
        Err(e) => return format!("技能安装失败: {e}"),
    };

    let (skill_md, references) = match split_directory_downloads(files) {
        Ok(parts) => parts,
        Err(error) => return format!("技能安装失败: {error}"),
    };
    let parsed = parse_skill(&skill_md);

    let mut description = parsed.description;
    if description.is_empty() {
        if let Some(d) = args.get("description").and_then(Value::as_str) {
            description = d.trim().to_string();
        }
    }

    // name：参数 > frontmatter name > 目录名（dirpath 最后一段）
    let dir_name = dirpath.rsplit('/').next().unwrap_or(dirpath).to_string();
    let name = match args.get("name").and_then(Value::as_str) {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ if !parsed.name.is_empty() => parsed.name,
        _ => dir_name,
    };

    let ref_count = references.len();
    if let Err(error) = super::check_current_owner(ctx, contacts) {
        return error;
    }
    let msg = finish_install(registry, &name, &description, &parsed.content, &references);
    if ref_count > 0 && msg.starts_with("已安装") {
        format!("{msg}（含 {ref_count} 个参考文档）")
    } else {
        msg
    }
}

type DownloadedFiles = Vec<(String, String)>;

/// 下载路径相对技能目录；注册表路径相对 references，且只剥离最外一层。
fn split_directory_downloads(files: DownloadedFiles) -> Result<(String, DownloadedFiles)> {
    let mut skill_md = None;
    let mut references = Vec::new();
    for (path, text) in files {
        if path.eq_ignore_ascii_case("SKILL.md") {
            if skill_md.replace(text).is_some() {
                bail!("目录含多个技能入口，无法唯一识别");
            }
        } else if let Some((outer, relative)) = path.split_once('/') {
            if !outer.eq_ignore_ascii_case("references") || relative.is_empty() {
                bail!("目录下载结果含不支持的参考路径");
            }
            references.push((relative.to_string(), text));
        } else {
            bail!("目录下载结果含不支持的参考路径");
        }
    }
    Ok((skill_md.context("目录中未找到 SKILL.md")?, references))
}

/// 统一落库并格式化结果
fn finish_install(
    registry: &SkillRegistry,
    name: &str,
    description: &str,
    content: &str,
    references: &[(String, String)],
) -> String {
    match registry.install(name, description, content, references) {
        Ok(s) => {
            let desc = if s.description.is_empty() {
                "（无描述）"
            } else {
                s.description.as_str()
            };
            format!("已安装技能「{}」：{desc}", s.name)
        }
        Err(e) => format!("技能安装失败: {e}"),
    }
}

/// 把 GitHub 页面链接转成 raw 直链。
///   github.com/<owner>/<repo>/blob/<branch>/<path>  → raw.githubusercontent.com/<owner>/<repo>/<branch>/<path>
///   github.com/<owner>/<repo>/raw/<branch>/<path>   → 同上
/// 非 github.com 的链接原样返回。
fn to_raw_url(url: &str) -> Result<String> {
    let u = url::Url::parse(url).context("url 无法解析")?;
    if u.host_str() != Some("github.com") {
        return Ok(url.to_string());
    }
    let segs: Vec<&str> = u.path_segments().map(|s| s.collect()).unwrap_or_default();
    // 期望至少 [owner, repo, blob|raw, branch, 文件名]
    if segs.len() < 5 || (segs[2] != "blob" && segs[2] != "raw") {
        bail!("GitHub 链接需指向具体文件（.../blob/<branch>/<path>），无法确定 raw 地址");
    }
    let path = segs[4..].join("/");
    Ok(format!(
        "https://raw.githubusercontent.com/{}/{}/{}/{path}",
        segs[0], segs[1], segs[3]
    ))
}

/// 从链接推断技能名：取末尾文件名去掉 .md；若是 SKILL.md 这类通用名，退回上一段目录名。
/// 无法推断（无 .md 后缀）返回 None，由调用方要求显式传 name。
fn infer_name(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let segs: Vec<&str> = u.path_segments()?.collect();
    let last = *segs.last()?;
    let stripped = last.strip_suffix(".md").or_else(|| last.strip_suffix(".MD"))?;
    let candidate = if stripped.eq_ignore_ascii_case("skill") {
        segs.get(segs.len().wrapping_sub(2)).copied()?
    } else {
        stripped
    };
    if candidate.is_empty() {
        None
    } else {
        Some(candidate.to_string())
    }
}

/// 识别 GitHub 目录链接：github.com/<owner>/<repo>/tree/<branch>/<path...>
/// 返回 (owner, repo, branch, dirpath)；非该形态返回 None。
fn parse_github_tree(url: &str) -> Option<(String, String, String, String)> {
    let u = url::Url::parse(url).ok()?;
    if u.host_str() != Some("github.com") {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.collect();
    if segs.len() < 5 || segs[2] != "tree" {
        return None;
    }
    Some((
        segs[0].to_string(),
        segs[1].to_string(),
        segs[3].to_string(),
        segs[4..].join("/"),
    ))
}

/// 只收技能入口与二级参考：SKILL.md（大小写不敏感）与 references/ 下的 .md/.txt；
/// scripts/、assets/、sub-agents/ 等「可执行/二进制配套」不在本次范围，跳过。
fn should_fetch(relpath: &str) -> bool {
    if relpath.eq_ignore_ascii_case("SKILL.md") {
        return true;
    }
    let lower = relpath.to_lowercase();
    if let Some(rest) = lower.strip_prefix("references/") {
        return rest.ends_with(".md") || rest.ends_with(".txt");
    }
    false
}

/// 从 GitHub 目录拉取整个技能文件夹：API 递归列目录 → 过滤 → 逐个 raw 下载。
/// 返回 (相对技能目录的路径, 内容) 列表，如 ("SKILL.md", ...)、("references/auth.md", ...)。
async fn fetch_skill_dir(
    http: &reqwest::Client,
    owner: &str,
    repo: &str,
    branch: &str,
    dirpath: &str,
) -> Result<Vec<(String, String)>> {
    let api = format!("https://api.github.com/repos/{owner}/{repo}/git/trees/{branch}?recursive=1");
    let json_text = fetch_text(http, &api).await?;
    let json: serde_json::Value =
        serde_json::from_str(&json_text).context("GitHub API 响应不是合法 JSON")?;
    let tree = json
        .get("tree")
        .and_then(Value::as_array)
        .context("GitHub API 响应缺少 tree 数组")?;

    let prefix = format!("{dirpath}/");
    let mut rel_paths = Vec::new();
    for item in tree {
        if item.get("type").and_then(Value::as_str) != Some("blob") {
            continue;
        }
        let Some(path) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        if let Some(rel) = path.strip_prefix(&prefix) {
            if should_fetch(rel) {
                rel_paths.push(rel.to_string());
            }
        }
    }
    if rel_paths.is_empty() {
        bail!("目录 {dirpath} 下未找到 SKILL.md 或 references");
    }

    let mut out = Vec::with_capacity(rel_paths.len());
    for rel in rel_paths {
        let raw = format!(
            "https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{dirpath}/{rel}"
        );
        let content = fetch_text(http, &raw).await?;
        out.push((rel, content));
    }
    Ok(out)
}

/// 抓取文本内容，限制大小，只接受 UTF-8 成功响应
async fn fetch_text(http: &reqwest::Client, url: &str) -> Result<String> {
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|error| error.without_url())
        .context("技能下载请求失败")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("技能下载失败（HTTP {}）", status.as_u16());
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|error| error.without_url())
        .context("读取技能下载响应失败")?;
    if bytes.len() > MAX_FETCH_BYTES {
        bail!("内容超过 {}KB 上限，已拒绝", MAX_FETCH_BYTES / 1024);
    }
    String::from_utf8(bytes.to_vec()).context("内容不是合法 UTF-8 文本")
}

#[cfg(test)]
#[path = "skill_tools_review6_f.rs"]
mod review6_f;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_registry(name: &str) -> SkillRegistry {
        let dir = std::env::temp_dir().join(format!(
            "avalon_skilltool_test_{}_{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        SkillRegistry::new(dir)
    }

    #[test]
    fn review6_e_directory_downloads_strip_only_one_outer_reference_layer() {
        let (entry, references) = split_directory_downloads(vec![
            ("skill.md".into(), "plain body".into()),
            ("references/auth.md".into(), "auth".into()),
            ("References/references/deep.md".into(), "deep".into()),
        ]).unwrap();
        assert_eq!(entry, "plain body");
        assert_eq!(references, vec![
            ("auth.md".to_string(), "auth".to_string()),
            ("references/deep.md".to_string(), "deep".to_string()),
        ]);
        let root = std::env::temp_dir().join(format!("avalon-review6-e-download-{:032x}", rand::random::<u128>()));
        let registry = SkillRegistry::new(root.join("skills"));
        let result = registry.install("sample", "", &entry, &references);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(registry.read_reference("sample", "auth.md").unwrap(), "auth");
        assert_eq!(registry.get("sample").unwrap().references, vec!["auth.md", "references/deep.md"]);
        assert!(root.join("skills/sample/references/auth.md").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review6_e_directory_downloads_require_one_unambiguous_entry() {
        assert!(split_directory_downloads(vec![("references/a.md".into(), "a".into())]).is_err());
        assert!(split_directory_downloads(vec![
            ("SKILL.md".into(), "one".into()), ("skill.md".into(), "different".into())
        ]).is_err());
    }

    #[test]
    fn to_raw_url转换github_blob与raw() {
        assert_eq!(
            to_raw_url("https://github.com/owner/repo/blob/main/skills/pr/SKILL.md").unwrap(),
            "https://raw.githubusercontent.com/owner/repo/main/skills/pr/SKILL.md"
        );
        assert_eq!(
            to_raw_url("https://github.com/owner/repo/raw/main/skills/pr/SKILL.md").unwrap(),
            "https://raw.githubusercontent.com/owner/repo/main/skills/pr/SKILL.md"
        );
    }

    #[test]
    fn to_raw_url非github原样返回() {
        let url = "https://example.com/foo.md";
        assert_eq!(to_raw_url(url).unwrap(), url);
    }

    #[test]
    fn to_raw_url非文件链接报错() {
        assert!(to_raw_url("https://github.com/owner/repo").is_err());
        assert!(to_raw_url("https://github.com/owner/repo/tree/main").is_err());
    }

    #[test]
    fn infer_name取文件名去掉md() {
        assert_eq!(
            infer_name("https://example.com/github-pr.md"),
            Some("github-pr".to_string())
        );
    }

    #[test]
    fn infer_name通用skill名退回目录名() {
        assert_eq!(
            infer_name("https://github.com/o/r/blob/main/skills/github-pr/SKILL.md"),
            Some("github-pr".to_string())
        );
    }

    #[test]
    fn infer_name无md后缀返回空() {
        assert_eq!(infer_name("https://example.com/dir/"), None);
    }

    #[test]
    fn parse_github_tree解析目录链接() {
        let (o, r, b, d) = parse_github_tree(
            "https://github.com/heygen-com/hyperframes/tree/main/skills/figma",
        )
        .unwrap();
        assert_eq!(o, "heygen-com");
        assert_eq!(r, "hyperframes");
        assert_eq!(b, "main");
        assert_eq!(d, "skills/figma");
    }

    #[test]
    fn parse_github_tree非tree返回none() {
        assert!(parse_github_tree(
            "https://github.com/o/r/blob/main/skills/figma/SKILL.md"
        )
        .is_none());
        assert!(parse_github_tree("https://example.com/o/r/tree/main/x").is_none());
        assert!(parse_github_tree("https://github.com/o/r/tree/main").is_none()); // 无 path
    }

    #[test]
    fn should_fetch只收skillmd与references() {
        assert!(should_fetch("SKILL.md"));
        assert!(should_fetch("skill.md"));
        assert!(should_fetch("references/foo.md"));
        assert!(should_fetch("references/sub/bar.txt"));
        assert!(!should_fetch("scripts/run.py"));
        assert!(!should_fetch("assets/logo.png"));
        assert!(!should_fetch("sub-agents/x.md"));
        assert!(!should_fetch("README.md"));
        assert!(!should_fetch("references/foo.py"));
    }

    #[test]
    fn use_skill读正文并提示参考文档() {
        let r = temp_registry("use_ref");
        r.install("figma", "导入 Figma", "正文", &[("auth.md".to_string(), "认证说明\n".to_string())])
            .unwrap();

        let out = use_skill(&json!({"name": "figma"}), &r);
        assert!(out.contains("=====技能「figma」====="));
        assert!(out.contains("正文"));
        assert!(out.contains("auth.md")); // 参考文档清单提示

        let out = use_skill(&json!({"name": "figma", "reference": "auth.md"}), &r);
        assert!(out.contains("参考「auth.md」"));
        assert!(out.contains("认证说明"));
    }
}
