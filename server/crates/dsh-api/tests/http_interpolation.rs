//! 字符串字段引用装配（{field_name}）HTTP 集成：发布物化 / 预览 / 422 门禁 / 共享直接引用级联。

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
) -> (u16, serde_json::Value, String) {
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
    let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text.clone()));
    (status, json, text)
}

async fn admin_login(base: &str) -> String {
    let (code, body, raw) = req(
        base,
        "POST",
        "/api/v1/login",
        None,
        Some(serde_json::json!({"password": "admin-pw"})),
    )
    .await;
    assert_eq!(code, 200, "login: {raw}");
    body["token"].as_str().unwrap().to_string()
}

fn str_val(s: &str) -> serde_json::Value {
    serde_json::json!({"type": "string", "str_value": s})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interpolation_publish_preview_and_shared_cascade() {
    let s = start().await;
    let admin = admin_login(&s.base).await;
    let p = "interp";
    let (code, body, raw) = req(
        &s.base,
        "POST",
        "/api/v1/projects",
        Some(&admin),
        Some(serde_json::json!({"name": p})),
    )
    .await;
    assert_eq!(code, 200, "create project: {raw}: {body}");

    // 共享项 BASE_URL
    let (code, _, raw) = req(
        &s.base,
        "POST",
        "/api/v1/shared",
        Some(&admin),
        Some(serde_json::json!({
            "key": "BASE_URL", "type": "string", "value": str_val("https://one.example")
        })),
    )
    .await;
    assert_eq!(code, 200, "shared draft: {raw}");
    let (code, _, raw) = req(
        &s.base,
        "POST",
        "/api/v1/shared/publish",
        Some(&admin),
        Some(serde_json::json!({"comment": "s", "request_id": "sp-1"})),
    )
    .await;
    assert_eq!(code, 200, "shared publish: {raw}");

    let groups = serde_json::json!([
        {"name": "app", "items": [
            {"key": "host", "type": "string", "required": true},
            {"key": "path", "type": "string", "required": true},
            {"key": "url", "type": "string"},
            {"key": "direct", "type": "string"}
        ]}
    ]);
    let (code, _, raw) = req(
        &s.base,
        "PUT",
        &format!("/api/v1/projects/{p}/structure-draft"),
        Some(&admin),
        Some(serde_json::json!({"base_version": 1, "groups": groups})),
    )
    .await;
    assert_eq!(code, 200, "structure draft: {raw}");
    let (code, _, raw) = req(
        &s.base,
        "POST",
        &format!("/api/v1/projects/{p}/structure-draft/publish"),
        Some(&admin),
        Some(serde_json::json!({"comment": "s", "request_id": "st-1"})),
    )
    .await;
    assert_eq!(code, 200, "structure publish: {raw}");

    // 发布 dev：模板引用同组 host/path 与直接共享 BASE_URL
    let draft = serde_json::json!({
        "updates": [
            {"group": "app", "key": "host", "value": str_val("localhost")},
            {"group": "app", "key": "path", "value": str_val("api")},
            {"group": "app", "key": "url", "value": str_val("http://{host}:8080/{path}")},
            {"group": "app", "key": "direct", "value": str_val("{BASE_URL}:{host}/{path}")}
        ]
    });
    let (code, _, raw) = req(
        &s.base,
        "PUT",
        &format!("/api/v1/projects/{p}/branches/dev/draft"),
        Some(&admin),
        Some(draft),
    )
    .await;
    assert_eq!(code, 200, "draft: {raw}");
    let (code, body, raw) = req(
        &s.base,
        "POST",
        &format!("/api/v1/projects/{p}/branches/dev/publish"),
        Some(&admin),
        Some(serde_json::json!({"comment": "v", "request_id": "p-1"})),
    )
    .await;
    assert_eq!(code, 200, "publish: {raw}");
    assert_eq!(body["version"], 2);

    let (code, cfg, raw) = req(
        &s.base,
        "GET",
        &format!("/api/v1/projects/{p}/branches/dev/config"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "config: {raw}");
    assert_eq!(cfg["groups"]["app"]["url"], "http://localhost:8080/api");
    assert_eq!(
        cfg["groups"]["app"]["direct"],
        "https://one.example:localhost/api"
    );

    // 预览：错误诊断 + 纯读
    let (code, prev, raw) = req(
        &s.base,
        "POST",
        &format!("/api/v1/projects/{p}/branches/test/preview"),
        Some(&admin),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(code, 200, "preview: {raw}");
    let errs = prev["errors"].as_array().unwrap();
    assert!(
        errs.iter()
            .any(|e| e.as_str().unwrap_or("").contains("required")),
        "fresh test branch preview should list required errors: {errs:?}"
    );

    // test 分支发布非法引用 → 422 + diagnostics
    let bad_draft = serde_json::json!({
        "updates": [
            {"group": "app", "key": "host", "value": str_val("h")},
            {"group": "app", "key": "path", "value": str_val("p")},
            {"group": "app", "key": "url", "value": str_val("{NOPE}")}
        ]
    });
    let (code, _, raw) = req(
        &s.base,
        "PUT",
        &format!("/api/v1/projects/{p}/branches/test/draft"),
        Some(&admin),
        Some(bad_draft),
    )
    .await;
    assert_eq!(code, 200, "bad draft: {raw}");
    let (code, body, raw) = req(
        &s.base,
        "POST",
        &format!("/api/v1/projects/{p}/branches/test/publish"),
        Some(&admin),
        Some(serde_json::json!({"comment": "bad", "request_id": "p-bad"})),
    )
    .await;
    assert_eq!(code, 422, "bad ref must be 422: {raw}");
    assert_eq!(body["code"], "ERR_PUBLISH_BLOCKED");
    assert!(
        body["detail"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "undefined-ref"),
        "diagnostics missing undefined-ref: {body}"
    );

    // 共享更新 → Auto 级联 dev 整分支单版本，direct 更新
    let (code, _, raw) = req(
        &s.base,
        "POST",
        "/api/v1/shared",
        Some(&admin),
        Some(serde_json::json!({
            "key": "BASE_URL", "type": "string", "value": str_val("https://two.example")
        })),
    )
    .await;
    assert_eq!(code, 200, "shared update: {raw}");
    let (code, sp, raw) = req(
        &s.base,
        "POST",
        "/api/v1/shared/publish",
        Some(&admin),
        Some(serde_json::json!({"comment": "s2", "request_id": "sp-2"})),
    )
    .await;
    assert_eq!(code, 200, "shared publish 2: {raw}");
    let dev_hits = sp["affected"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["project"] == p && a["branch"] == "dev")
        .count();
    assert_eq!(dev_hits, 1, "dev must be cascaded once per publish: {sp}");
    let (code, cfg, raw) = req(
        &s.base,
        "GET",
        &format!("/api/v1/projects/{p}/branches/dev/config"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "config after cascade: {raw}");
    assert_eq!(
        cfg["groups"]["app"]["direct"],
        "https://two.example:localhost/api"
    );

    // 共享项被模板/绑定引用 → 删除拒绝 409
    let (code, _, raw) = req(
        &s.base,
        "DELETE",
        "/api/v1/shared/BASE_URL",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 409, "shared delete blocked: {raw}");
}
