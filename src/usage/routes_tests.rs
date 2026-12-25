use super::*;
use crate::transport::{ByteStream, Headers};
use crate::usage::db::{StoreOptions, close_usage_store, open_usage_store};

async fn ask(method: &str, url: &str, store: Option<&Store>) -> Option<(u16, Headers, String)> {
    let req = Request::detached(method, url, Headers::new(), ByteStream::empty());
    let (res, mut client) = Response::detached();
    if !handle_usage_route(&req, &res, store) {
        return None;
    }
    let (status, headers) = client.head().await.unwrap();
    let body = String::from_utf8(client.body().await.unwrap().to_vec()).unwrap();
    Some((status, headers, body))
}

#[tokio::test(flavor = "local")]
async fn the_route_serves_a_window_and_refuses_an_unknown_one() {
    let store = open_usage_store(StoreOptions { path: ":memory:".into(), ..StoreOptions::default() });
    let (status, headers, body) = ask("GET", "/teamclaude/usage?window=7d", Some(&store)).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(headers.get("content-type"), Some("application/json"));
    assert_eq!(headers.get("cache-control"), Some("no-store"));
    assert_eq!(js::parse(&body).unwrap()["window"], "7d");

    let unknown = r#"{"error":"unknown window","windows":["5h","24h","7d","30d"]}"#;
    for (url, store) in [("/teamclaude/usage", Some(&*store)), ("/teamclaude/usage?window=5h", None)] {
        let (status, _, body) = ask("GET", url, store).await.unwrap();
        assert_eq!((status, body.as_str()), (400, unknown));
    }
    assert!(ask("GET", "/teamclaude/usage-x", Some(&store)).await.is_none());
    assert!(ask("POST", "/teamclaude/usage", Some(&store)).await.is_none());
    assert!(ask("GET", "/v1/messages", Some(&store)).await.is_none());
    close_usage_store(&store);
}
