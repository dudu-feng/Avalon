// 基础文件/终端工具实现
//
// 5 个工具：read_file / write_file / delete_file / get_directory_contents 同步（std），
// run_shell_command 异步（tokio::process，带超时 + 进程树清理）。
// 工具签名统一：(args, &Sandbox) -> String，参数错误/越界/执行错误均以字符串返回。
//
// 所有路径先过 Sandbox::resolve，且用它返回的规范化路径去做实际 IO ——
// 拿原始字符串再做一次 open 等于把校验白做了。

#![allow(dead_code)] // tool 模块供未来 engine 引用，当前无调用方，接入后移除

use std::fs::File;
use std::io::Read;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use futures_util::future;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use super::sandbox::Sandbox;
use super::ToolProjectionEvidence;

/// 读文件上限：5MB，超限截断（防大文件塞爆上下文）
const MAX_READ: usize = 5 * 1024 * 1024;
/// 终端命令超时
const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
/// 命令输出上限：stdout/stderr 各 64KB
const OUT_LIMIT: usize = 64 * 1024;
/// 单条命令的参数个数上限，纯粹防跑飞
const MAX_ARGS: usize = 64;

/// 创建子进程时不新建控制台窗口。
///
/// 本程序是 GUI 子系统，自身没有控制台；子进程若是控制台程序，
/// 系统会为它新开一个窗口 —— 输出已由管道截走，用户只会看到黑框一闪而过。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 取出字符串参数并过一遍沙箱。
///
/// 被拒时落 warn 并带上模型原本想访问的路径 —— 用户据此判断
/// 要不要把某个目录加进 workspace_roots，而不是只看到模型说「我没权限」
fn resolve_arg(args: &Value, key: &str, sb: &Sandbox) -> Result<PathBuf, String> {
    let Some(raw) = args.get(key).and_then(Value::as_str) else {
        return Err(format!("参数错误: 缺少 {key} 或类型应为字符串"));
    };
    sb.resolve(raw).map_err(|e| {
        log::warn!(target: "tool", "沙箱拦截文件访问: {raw}（{e}）");
        format!("参数错误: {e}")
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileSnapshot {
    resolved_path: PathBuf,
    len: u64,
    modified: SystemTime,
    sha256: [u8; 32],
}

fn file_stamp(file: &File) -> Option<(u64, SystemTime)> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some((metadata.len(), metadata.modified().ok()?))
}

/// 读取指定文件内容（UTF-8 文本），超 5MB 截断
pub fn read_file(args: &Value, sb: &Sandbox) -> Result<String, String> {
    read_file_with_evidence(args, sb, false).map(|(content, _)| content)
}

pub(super) fn read_file_with_evidence(
    args: &Value,
    sb: &Sandbox,
    observe: bool,
) -> Result<(String, Option<ToolProjectionEvidence>), String> {
    let file_path = resolve_arg(args, "file_path", sb)?;
    let file = File::open(&file_path).map_err(|e| format!("读取文件失败: {e}"))?;
    let before = if observe { file_stamp(&file) } else { None };

    // 多读 1 字节判断是否超限
    let mut buf = Vec::new();
    (&file)
        .take((MAX_READ + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文件失败: {e}"))?;
    let truncated = buf.len() > MAX_READ;
    let stable = before
        .filter(|&(len, _)| !truncated && len == buf.len() as u64 && file_stamp(&file) == before);
    if truncated {
        buf.truncate(MAX_READ);
    }

    let content = String::from_utf8(buf)
        .map_err(|_| "读取文件失败: 文件不是有效的 UTF-8 文本（可能是二进制文件）".to_string())?;
    if truncated {
        return Ok((format!("{content}\n...[文件过大，已截断前 5MB]"), None));
    }

    let evidence = stable.map(|(len, modified)| {
        ToolProjectionEvidence::File(FileSnapshot {
            resolved_path: file_path,
            len,
            modified,
            sha256: Sha256::digest(content.as_bytes()).into(),
        })
    });
    Ok((content, evidence))
}

/// 创建或覆盖写入文件，自动创建父目录
pub fn write_file(args: &Value, sb: &Sandbox) -> String {
    let file_path = match resolve_arg(args, "file_path", sb) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return "参数错误: 缺少 content 或类型应为字符串".to_string();
    };

    // 自动建父目录（省去一次 mkdir 工具调用）。
    // 安全性由上面的 resolve 保证：父目录是已校验路径的前缀，必然也在工作区内
    if let Some(parent) = file_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return format!("写入文件失败: {e}");
            }
        }
    }

    match std::fs::write(&file_path, content) {
        Ok(_) => format!("文件 {} 写入成功", file_path.display()),
        Err(e) => format!("写入文件失败: {e}"),
    }
}

/// 删除指定文件（仅文件，删目录报错）
pub fn delete_file(args: &Value, sb: &Sandbox) -> String {
    let file_path = match resolve_arg(args, "file_path", sb) {
        Ok(p) => p,
        Err(e) => return e,
    };

    match std::fs::remove_file(&file_path) {
        Ok(_) => format!("文件 {} 已删除", file_path.display()),
        Err(e) => format!("删除文件失败: {e}"),
    }
}

/// 获取目录下文件与子目录，目录在前文件在后、各自按名排序
pub fn get_directory_contents(args: &Value, sb: &Sandbox) -> String {
    get_directory_contents_with_evidence(args, sb, false)
        .map(|(content, _)| content)
        .unwrap_or_else(|error| error)
}

pub(super) fn get_directory_contents_with_evidence(
    args: &Value,
    sb: &Sandbox,
    observe: bool,
) -> Result<(String, Option<ToolProjectionEvidence>), String> {
    let dir_path = resolve_arg(args, "directory_path", sb)?;
    let entries = std::fs::read_dir(&dir_path).map_err(|e| format!("获取目录内容失败: {e}"))?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => dirs.push(name),
            Ok(_) => files.push(name),
            Err(_) => {
                complete = false;
                files.push(name);
            }
        }
    }
    dirs.sort();
    files.sort();

    let evidence = (observe && complete).then_some(ToolProjectionEvidence::Directory {
        directories: dirs.len(),
        files: files.len(),
    });

    let mut out = String::new();
    for d in &dirs {
        out.push_str(&format!("[D] {d}\n"));
    }
    for f in &files {
        out.push_str(&format!("[F] {f}\n"));
    }

    let content = if out.is_empty() {
        "目录为空".to_string()
    } else {
        out.trim_end().to_string()
    };
    Ok((content, evidence))
}

/// 在终端执行白名单内的命令，返回 stdout+stderr，超时 30s 终止。
///
/// 不经过 cmd /C / sh -c —— 直接 spawn 可执行文件，argv 逐个传递。
/// 这是白名单能成立的前提：交给 shell 解释的话，检查「第一个词是不是 ping」
/// 挡不住 `ping x && del /s /q C:\`，而 && | > ; 在这里没有任何特殊含义。
/// 副作用是管道与重定向也一并没了，这是设计取舍不是缺陷。
pub async fn run_shell_command(args: &Value, sb: &Sandbox) -> Result<String, String> {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return Err("参数错误: 缺少 command 或类型应为字符串".to_string());
    };

    let exe = match sb.resolve_command(command) {
        Ok(p) => p,
        Err(e) => {
            log::warn!(target: "tool", "沙箱拦截终端命令: {command}（{e}）");
            return Err(format!("参数错误: {e}"));
        }
    };

    let argv = parse_args(args)?;

    let mut cmd = Command::new(&exe);
    cmd.args(&argv)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // stdin 给空管道而不是继承：交互式命令（等确认的 ping -t、要密码的工具）
        // 否则会一直等一个永远不会来的输入，白白耗满 30 秒超时
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // 不建控制台窗口，否则每次调用终端工具都会闪一个黑框
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    // cwd 落在工作区，让命令里的相对路径有个确定的落点。
    // 这不构成安全边界 —— 边界是白名单本身，cwd 只影响子进程自己怎么解释相对路径
    if let Some(dir) = sb.work_dir() {
        cmd.current_dir(dir);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("执行命令失败: {e}")),
    };
    let pid = child.id();

    match tokio::time::timeout(SHELL_TIMEOUT, collect_output(&mut child)).await {
        Ok(Ok((stdout, stderr, status))) => {
            let code = status.code().unwrap_or(-1);
            let mut out = decode_output(&stdout);
            let err = decode_output(&stderr);
            if !out.is_empty() && !err.is_empty() {
                out.push('\n');
            }
            out.push_str(&err);
            if code != 0 {
                out.push_str(&format!("\n[退出码: {code}]"));
                return Err(out);
            }
            Ok(out)
        }
        Ok(Err(e)) => Err(format!("执行命令失败: {e}")),
        Err(_) => {
            kill_tree(pid);
            Err(format!(
                "执行命令超时（{} 秒），已终止",
                SHELL_TIMEOUT.as_secs()
            ))
        }
    }
}

/// 解析 args 数组。缺省视为无参数，非数组或含非字符串项则报错。
///
/// 刻意不接受「一个大字符串再由我们切分」：带空格的路径、引号嵌套怎么切
/// 全是坑，而切错的后果是参数错位。要数组就没有猜的余地
fn parse_args(args: &Value) -> Result<Vec<String>, String> {
    let Some(list) = args.get("args") else {
        return Ok(Vec::new());
    };
    if list.is_null() {
        return Ok(Vec::new());
    }
    let Some(list) = list.as_array() else {
        return Err(
            "参数错误: args 必须是字符串数组，例如 [\"-n\", \"1\", \"127.0.0.1\"]".to_string(),
        );
    };
    if list.len() > MAX_ARGS {
        return Err(format!("参数错误: args 最多 {MAX_ARGS} 项"));
    }
    list.iter()
        .map(|v| {
            v.as_str().map(str::to_string).ok_or_else(|| {
                format!("参数错误: args 的每一项都必须是字符串（收到 {v}），数字也要加引号")
            })
        })
        .collect()
}

/// 并发读 stdout/stderr（各限 OUT_LIMIT）并等待进程退出
async fn collect_output(
    child: &mut Child,
) -> std::io::Result<(Vec<u8>, Vec<u8>, std::process::ExitStatus)> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout 未捕获"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("stderr 未捕获"))?;

    let (out, err, status) = future::join3(
        read_limited(stdout, OUT_LIMIT),
        read_limited(stderr, OUT_LIMIT),
        child.wait(),
    )
    .await;

    Ok((out?, err?, status?))
}

/// 读最多 limit 字节
async fn read_limited<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(limit.min(8192));
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await? {
            0 => break,
            n => {
                if buf.len() + n > limit {
                    buf.extend_from_slice(&chunk[..limit - buf.len()]);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        }
    }
    Ok(buf)
}

/// 超时后杀进程树（Windows taskkill /T /F，Unix kill）
fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };

    #[cfg(target_os = "windows")]
    {
        let mut kill = std::process::Command::new("taskkill");
        kill.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        kill.creation_flags(CREATE_NO_WINDOW);
        let _ = kill.status();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

/// 命令输出解码：优先 UTF-8，Windows 上回退 GBK（cmd 默认代码页）
fn decode_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(target_os = "windows")]
    {
        let (cow, _, _) = encoding_rs::GBK.decode(bytes);
        cow.into_owned()
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("avalon_fs_test/{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sb(tag: &str) -> Sandbox {
        Sandbox::with(vec![workspace(tag)], vec!["hostname", "ping"])
    }

    #[test]
    fn 工作区内可以写读删() {
        let sb = sb("rw");
        let p = workspace("rw").join("子目录/笔记.txt");
        let p = p.to_str().unwrap();

        let content = "读取文件失败: 这是文件里的文字";
        let out = write_file(&json!({"file_path": p, "content": content}), &sb);
        assert!(out.contains("写入成功"), "实际: {out}");
        assert_eq!(read_file(&json!({"file_path": p}), &sb).unwrap(), content);
        assert!(delete_file(&json!({"file_path": p}), &sb).contains("已删除"));
    }

    #[test]
    fn file_evidence_records_resolved_path_metadata_and_full_digest() {
        let root = workspace("snapshot");
        let path = root.join("sample.txt");
        let alias = root.join("./sample.txt");
        let other = root.join("other.txt");
        std::fs::write(&path, b"abc").unwrap();
        std::fs::write(&other, b"abc").unwrap();
        let sb = sb("snapshot");
        let observe = |path: &std::path::Path| {
            read_file_with_evidence(&json!({"file_path": path}), &sb, true).unwrap()
        };
        let (content, Some(ToolProjectionEvidence::File(snapshot))) = observe(&path) else {
            panic!("complete text read must have a snapshot");
        };
        assert_eq!(content, "abc");
        assert_eq!(
            snapshot.resolved_path,
            std::fs::canonicalize(&path).unwrap()
        );
        assert_eq!(snapshot.len, 3);
        assert_eq!(
            snapshot.modified,
            std::fs::metadata(&path).unwrap().modified().unwrap()
        );
        assert_eq!(
            hex::encode(snapshot.sha256),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut snapshots = std::collections::HashSet::from([snapshot]);
        for (path, expected_new) in [(&alias, false), (&other, true)] {
            let (_, Some(ToolProjectionEvidence::File(snapshot))) = observe(path) else {
                panic!("complete text read must have a snapshot");
            };
            assert_eq!(snapshots.insert(snapshot), expected_new);
        }
    }

    #[test]
    fn missing_invalid_or_truncated_files_have_no_candidate() {
        let path = workspace("snapshot_limit").join("sample.txt");
        let args = json!({"file_path": path});
        let sb = sb("snapshot_limit");
        let _ = std::fs::remove_file(&path);
        assert!(read_file_with_evidence(&args, &sb, true).is_err());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_file_with_evidence(&args, &sb, true).is_err());
        let bytes = vec![b'x'; MAX_READ + 1];
        std::fs::write(&path, &bytes[..MAX_READ]).unwrap();
        assert!(read_file_with_evidence(&args, &sb, true)
            .unwrap()
            .1
            .is_some());
        std::fs::write(&path, &bytes).unwrap();
        let (content, evidence) = read_file_with_evidence(&args, &sb, true).unwrap();
        assert!(evidence.is_none());
        assert_eq!(content, read_file(&args, &sb).unwrap());
        assert_eq!(&content[MAX_READ..], "\n...[文件过大，已截断前 5MB]");
    }

    #[test]
    fn directory_evidence_counts_entries_in_the_legacy_lists() {
        let root = workspace("directory_evidence");
        let dirs = [root.join("z-dir"), root.join("a-dir")];
        let files = [root.join("z-file"), root.join("a-file")];
        for path in &dirs {
            std::fs::create_dir_all(path).unwrap();
        }
        for path in &files {
            std::fs::write(path, "").unwrap();
        }
        let sb = sb("directory_evidence");
        let args = json!({"directory_path": root});
        let (content, evidence) = get_directory_contents_with_evidence(&args, &sb, true).unwrap();
        assert_eq!(content, "[D] a-dir\n[D] z-dir\n[F] a-file\n[F] z-file");
        assert_eq!(content, get_directory_contents(&args, &sb));
        assert_eq!(
            evidence,
            Some(ToolProjectionEvidence::Directory {
                directories: 2,
                files: 2
            })
        );
        let empty = json!({"directory_path": dirs[0]});
        let (content, evidence) = get_directory_contents_with_evidence(&empty, &sb, true).unwrap();
        assert_eq!(content, "目录为空");
        assert_eq!(
            evidence,
            Some(ToolProjectionEvidence::Directory {
                directories: 0,
                files: 0
            })
        );
        let not_a_directory = json!({"directory_path": files[0]});
        assert_eq!(
            get_directory_contents_with_evidence(&not_a_directory, &sb, true).unwrap_err(),
            get_directory_contents(&not_a_directory, &sb),
        );
    }

    #[test]
    fn 越界读取被拒且不落到磁盘操作() {
        // 拒绝必须发生在 open 之前，错误里不能出现「系统找不到文件」这类 IO 措辞
        let out = read_file(
            &json!({"file_path": "../../Avalon-config.toml"}),
            &sb("deny"),
        )
        .unwrap_err();
        assert!(out.starts_with("参数错误"), "实际: {out}");
    }

    #[test]
    fn 越界写入不会创建父目录() {
        let outside = std::env::temp_dir().join("avalon_fs_test_越界/x.txt");
        let out = write_file(
            &json!({"file_path": outside.to_str().unwrap(), "content": "x"}),
            &sb("deny2"),
        );
        assert!(out.starts_with("参数错误"), "实际: {out}");
        // write_file 会自动建父目录，校验若放在建目录之后就会留下痕迹
        assert!(!outside.parent().unwrap().exists(), "越界路径的父目录不该被创建");
    }

    #[test]
    fn args缺省与类型校验() {
        assert_eq!(parse_args(&json!({"command": "hostname"})).unwrap().len(), 0);
        assert_eq!(parse_args(&json!({"args": null})).unwrap().len(), 0);
        assert_eq!(parse_args(&json!({"args": ["-n", "1"]})).unwrap().len(), 2);
        // 数字项要明确报错并说明怎么改，不能静默转成字符串
        let err = parse_args(&json!({"args": ["-n", 1]})).unwrap_err();
        assert!(err.contains("加引号"), "实际: {err}");
        let err = parse_args(&json!({"args": "-n 1"})).unwrap_err();
        assert!(err.contains("字符串数组"), "实际: {err}");
    }

    #[tokio::test]
    async fn 白名单命令能正常执行() {
        let out = run_shell_command(&json!({"command": "hostname"}), &sb("run"))
            .await
            .unwrap();
        assert!(!out.is_empty());
        assert!(!out.starts_with("参数错误"), "实际: {out}");
        assert!(!out.starts_with("执行命令失败"), "实际: {out}");
    }

    /// 这条是整个终端改造的核心断言。
    /// 走 cmd /C 的话 `>` 会被解释成重定向、凭空造出一个文件；
    /// 直接 spawn 则只是把 ">" 当成 hostname 的一个普通参数
    #[tokio::test]
    async fn 重定向符号不再有特殊含义() {
        let ws = workspace("meta");
        let target = ws.join("被重定向出来的文件.txt");
        let _ = std::fs::remove_file(&target);

        let _ = run_shell_command(
            &json!({"command": "hostname", "args": [">", target.to_str().unwrap()]}),
            &sb("meta"),
        )
        .await;

        assert!(!target.exists(), "> 被当成了重定向，shell 逃逸没堵住");
    }

    #[tokio::test]
    async fn 白名单外的命令被拒() {
        let out = run_shell_command(&json!({"command": "curl"}), &sb("deny3"))
            .await
            .unwrap_err();
        assert!(out.starts_with("参数错误"), "实际: {out}");
        assert!(out.contains("不在白名单"), "实际: {out}");
    }

    #[tokio::test]
    async fn 旧形态整串命令给出迁移提示() {
        let out = run_shell_command(&json!({"command": "ping -n 1 127.0.0.1"}), &sb("legacy"))
            .await
            .unwrap_err();
        assert!(out.contains("args"), "实际: {out}");
    }
}
