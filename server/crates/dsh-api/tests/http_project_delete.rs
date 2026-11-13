//! 项目删除前缀隔离回归（bug：Admin UI 删除项目 `gpu` 后 `gpu-old`/`gpu2` 被连带删除）。
//! 端到端覆盖 `DELETE /api/v1/projects/{pid}?force=true` —— 即 Admin UI 删除按钮使用的同一条请求链路。

use std::sync::{Arc, RwLock};

use dsh_api::{build_router, ApiState};
use dsh_core::{InMemoryStore, StateMachine};
use dsh_watch::WatchHub;

struct TestServer {
    base: String,
    _state: ApiState,
}

async fn start() -> TestServer {
    let sm = Arc::new(RwLock::new(StateMachine::new(Box::new(
        InMemoryStore::new(),
    ))));
    let state = ApiState::new(
        sm,
        WatchHub::new(),
        None,
        None,
        None,
        std::time::Duration::from_secs(86400),
        "admin-pw".into(),
        None,
    );
    let app = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    TestServer {
        base: format!("http://{addr}"),
        _state: state,
    }
}

async fn req(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut r = client.request(
        reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
        format!("{base}{path}"),
    );
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, json)
}

async fn admin_login(base: &str) -> String {
    let (code, body) = req(
        base,
        "POST",
        "/api/v1/login",
        None,
        Some(serde_json::json!({"password": "admin-pw"})),
    )
    .await;
    assert_eq!(code, 200, "admin login: {body}");
    body["token"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_gpu_keeps_gpu_prefixed_siblings() {
    let s = start().await;
    let admin = admin_login(&s.base).await;

    for name in ["gpu", "gpu-old", "gpu2"] {
        let (code, body) = req(
            &s.base,
            "POST",
            "/api/v1/projects",
            Some(&admin),
            Some(serde_json::json!({ "name": name })),
        )
        .await;
        assert_eq!(code, 200, "create {name}: {body}");
    }

    // Admin UI 删除按钮的等价请求
    let (code, body) = req(
        &s.base,
        "DELETE",
        "/api/v1/projects/gpu?force=true",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 204, "delete gpu: {body}");

    let (code, body) = req(&s.base, "GET", "/api/v1/projects", Some(&admin), None).await;
    assert_eq!(code, 200);
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert!(ids.contains(&"gpu-old"), "gpu-old 被连带删除: {body}");
    assert!(ids.contains(&"gpu2"), "gpu2 被连带删除: {body}");
    assert!(!ids.contains(&"gpu"), "gpu 未被删除: {body}");

    let (code, _) = req(&s.base, "GET", "/api/v1/projects/gpu", Some(&admin), None).await;
    assert_eq!(code, 404, "被删项目详情应为 404");
    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/projects/gpu-old",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["id"], "gpu-old");

    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/projects/gpu-old/branches",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 3, "默认分支被误删: {body}");
}
