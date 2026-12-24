use super::*;

#[tokio::test]
async fn failed_download_error_chain_excludes_url_credentials_query_and_fragment() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let userinfo = ["synthetic_user", "fixture"].join(":");
    let url = format!(
        "http://{userinfo}@{address}/demo.md?private=synthetic_private_detail#private_fragment"
    );
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = fetch_text(&http, &url).await.unwrap_err();
    let chain = format!("{error:#}");
    assert!(chain.contains("请求失败"));
    for marker in [
        "synthetic_user",
        "synthetic_private_detail",
        "private_fragment",
        &address.to_string(),
    ] {
        assert!(!chain.contains(marker), "完整下载错误链泄露 {marker}");
    }
}
