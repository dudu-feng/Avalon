use super::*;
use std::io::{Read, Write};

struct Capture(Mutex<Vec<String>>);
impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target() == "search"
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            self.0.lock().unwrap().push(format!("{}", r.args()));
            self.0.lock().unwrap().push(json!({"target":r.target(),"level":r.level().to_string(),"message":r.args().to_string()}).to_string());
        }
    }
    fn flush(&self) {}
}
static LOGS: Capture = Capture(Mutex::new(Vec::new()));

#[test]
fn storage_web_errors_do_not_log_query_url_or_error_chain() {
    // Dedicated process: installing a logger must not interfere with existing admission tests.
    const CHILD: &str = "AVALON_STORAGE_WEB_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tool::web_tools::storage_tests::storage_web_errors_do_not_log_query_url_or_error_chain", "--nocapture"])
            .env(CHILD, "1").env_remove("AVALON_LOCAL_TESTS").env_remove("AVALON_SESSION_SAMPLE")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    log::set_logger(&LOGS).unwrap();
    log::set_max_level(log::LevelFilter::Debug);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = [0; 8192];
            let _ = stream.read(&mut input).unwrap();
            let body = r#"{"code":-1,"message":"ERROR_BODY_MARKER QUERY_MARKER https://example.invalid/?token=URL_MARKER"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
    });
    let client = SearchClient {
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        config: SearchConfig {
            base_url,
            ..Default::default()
        },
        cache: Mutex::new(None),
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(client
            .search(&json!({"query":"QUERY_MARKER"}))
            .await
            .contains("搜索失败"));
        assert!(client
            .extract(&json!({"url":"https://example.invalid/?token=URL_MARKER"}))
            .await
            .contains("读取网页失败"));
    });
    server.join().unwrap();
    let logs = LOGS.0.lock().unwrap();
    assert!(!logs.is_empty());
    for marker in [
        "QUERY_MARKER",
        "URL_MARKER",
        "ERROR_BODY_MARKER",
        "example.invalid",
    ] {
        assert!(
            !logs.iter().any(|line| line.contains(marker)),
            "sensitive marker in ordinary/structured logs: {marker}"
        );
    }
}
