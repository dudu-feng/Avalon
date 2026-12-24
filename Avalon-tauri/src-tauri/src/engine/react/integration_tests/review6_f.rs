use super::*;
use crate::tool::registry::ToolSet;

#[derive(Clone, Copy)]
enum Download {
    NotFound,
    Success,
    ConnectionFailure,
}

async fn skill_download(mode: Download) {
    let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let b = if matches!(mode, Download::ConnectionFailure) {
        drop(listener);
        None
    } else {
        Some(listener)
    };
    let f = Fixture::new(&a);
    let skills = Arc::new(crate::skill::SkillRegistry::new(f.root.join("skills")));
    let tools = ToolSet::new().with_skill(skills.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut events = Vec::new();
    let run = f.run(&tools, &mut cancel, |event| events.push(event));
    let server = async {
        let (socket, _) = read_request(&a).await;
        let userinfo = ["synthetic_user", "fixture"].join(":");
        let url = format!(
            "http://{userinfo}@{address}/demo.md?note=synthetic_private_detail#private_fragment"
        );
        respond_sse(socket,json!({"tool_calls":[sse_tool_call(0,"download","install_skill",json!({"url":url,"name":"demo"}))]}),"tool_calls").await;
        if let Some(listener) = &b {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /demo.md?note=synthetic_private_detail "));
            assert!(!line.contains("#private_fragment"));
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            match mode {
                Download::Success => {
                    respond(
                        reader.into_inner(),
                        "200 OK",
                        "text/plain",
                        "---\nname: demo\ndescription: fixture\n---\n\nfixture body",
                    )
                    .await
                }
                _ => {
                    respond(
                        reader.into_inner(),
                        "404 Not Found",
                        "text/plain",
                        "fixture",
                    )
                    .await
                }
            }
        }
        let (socket, body) = read_request(&a).await;
        assert_public(&body.to_string());
        let messages = body["messages"].as_array().unwrap();
        let tool = messages.last().unwrap();
        assert_eq!(tool["tool_call_id"], "download");
        let assistant = &messages[messages.len() - 2];
        assert_eq!(assistant["tool_calls"][0]["id"], "download");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["name"],
            "install_skill"
        );
        let args: Value = serde_json::from_str(
            assistant["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(args["url"].is_string());
        assert_eq!(args["url"], format!("http://{address}/demo.md"));
        assert_eq!(args["name"], "demo");
        match mode {
            Download::Success => assert!(tool["content"].as_str().unwrap().contains("已安装")),
            Download::NotFound => assert!(tool["content"].as_str().unwrap().contains("404")),
            Download::ConnectionFailure => {
                assert!(tool["content"].as_str().unwrap().contains("请求失败"))
            }
        }
        respond_sse(socket, json!({"content":"done"}), "stop").await;
    };
    let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        tokio::join!(run, server)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_public(&serde_json::to_string(&events).unwrap());
    let results: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::ToolResult {
                id,
                success,
                status,
                ..
            } if id == "download" => Some((*success, *status)),
            _ => None,
        })
        .collect();
    let succeeded = matches!(mode, Download::Success);
    assert_eq!(
        results,
        vec![(
            succeeded,
            if succeeded {
                ToolExecutionStatus::Success
            } else {
                ToolExecutionStatus::Failed
            }
        )]
    );
    // 从磁盘重新解码，检查持久历史而非仅检查本轮内存。
    assert_public(&json!(f.on_disk()).to_string());
    assert_eq!(
        skills.get("demo").is_ok(),
        matches!(mode, Download::Success)
    );
    if let Some(listener) = b {
        assert!(
            tokio::time::timeout(Duration::from_millis(35), listener.accept())
                .await
                .is_err()
        );
    }
}

fn assert_public(text: &str) {
    for marker in [
        "synthetic_private_detail",
        "private_fragment",
        "synthetic_user",
    ] {
        assert!(!text.contains(marker), "公开副本泄露 {marker}");
    }
}

#[tokio::test]
async fn skill_url_reaches_only_initial_download_without_entering_events_or_history() {
    skill_download(Download::NotFound).await;
}
#[tokio::test]
async fn successful_skill_download_keeps_the_original_request_and_public_protocol() {
    skill_download(Download::Success).await;
}
#[tokio::test]
async fn failed_skill_connection_keeps_only_the_safe_download_stage() {
    skill_download(Download::ConnectionFailure).await;
}

#[test]
fn skill_argument_projection_preserves_types_and_other_tools() {
    let userinfo = ["user", "fixture"].join(":");
    let original = json!({"url":format!("https://{userinfo}@example.invalid/skill.md?private=value#fragment"),"name":"demo","extra":true});
    let public = visible_tool_arguments("install_skill", &original);
    assert_eq!(
        public,
        json!({"url":"https://example.invalid/skill.md","name":"demo","extra":true})
    );
    assert_eq!(visible_tool_arguments("read_web_page", &original), original);
    for argument in [
        json!({"url":null}),
        json!({"url":7}),
        json!({"name":"demo"}),
        json!({"url":"malformed?private=value#fragment"}),
    ] {
        let projected = visible_tool_arguments("install_skill", &argument);
        assert_eq!(projected.is_object(), argument.is_object());
        assert_eq!(projected["url"].is_string(), argument["url"].is_string());
        assert!(!projected.to_string().contains("private=value"));
    }
}
