#![cfg(feature = "acp-http")]
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use goose::acp::a2a::{router, A2aSettings};
use goose::acp::server::AcpBuiltinSelection;
use goose::acp::server_factory::{AcpServer, AcpServerFactoryConfig};
use goose::agents::GoosePlatform;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "a2a-test-token";

fn test_router(dir: &tempfile::TempDir) -> Router {
    let server = Arc::new(AcpServer::new(AcpServerFactoryConfig {
        builtins: AcpBuiltinSelection::default(),
        config_dir: dir.path().join("config"),
        goose_platform: GoosePlatform::GooseCli,
        additional_source_roots: Vec::new(),
        session_cwd: None,
        enable_scheduler: false,
    }));
    router(
        server,
        &A2aSettings {
            listen: "127.0.0.1:0".parse().unwrap(),
            token: TOKEN.to_string(),
            public_url: "http://goose.test:7860".to_string(),
            working_dir: PathBuf::from(dir.path()),
        },
    )
}

async fn call(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn send_message(token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/a2a")
        .header(header::CONTENT_TYPE, "application/json")
        .header("A2A-Version", "1.0");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "SendMessage",
        "params": {"message": {
            "messageId": "m1",
            "contextId": "ctx-1",
            "role": "ROLE_USER",
            "parts": [{"text": "What does this repo do?"}],
        }},
    });
    builder.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn the_agent_card_is_public() {
    let dir = tempfile::tempdir().unwrap();
    let request = Request::get("/.well-known/agent-card.json")
        .body(Body::empty())
        .unwrap();
    let (status, card) = call(&test_router(&dir), request).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(card["name"], "goose");
    assert_eq!(
        card["supportedInterfaces"][0]["url"],
        "http://goose.test:7860/a2a"
    );
}

#[tokio::test]
async fn rpc_needs_the_bearer_token() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(&dir);

    assert_eq!(
        call(&router, send_message(None)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&router, send_message(Some("wrong"))).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_task_without_a_goose_window_fails_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (status, response) = call(&test_router(&dir), send_message(Some(TOKEN))).await;

    assert_eq!(status, StatusCode::OK);
    let task = &response["result"]["task"];
    assert_eq!(task["contextId"], "ctx-1", "{response}");
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED", "{response}");
    assert!(
        task["status"]["message"]["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("no window open")),
        "{response}"
    );
}
