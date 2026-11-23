//! 新建项目「从 .env 导入结构与值」（project-env-import）HTTP 集成测试。
//! 覆盖：导入成功（结构/三支 v1/回读/env round-trip）、误删重建、行级错误 422、
//! 超限 422、重名 409、非法项目名 422、PA/GA 403、审计不含值、项目名 import-env 不受影响。

use std::sync::{Arc, RwLock};

use dsh_api::{build_router, ApiState};
use dsh_core::command::Command;
use dsh_core::model::ProjectId;
use dsh_core::{token_hash, InMemoryStore, StateMachine};
use dsh_watch::WatchHub;

struct TestServer {
    base: String,
    _state: ApiState,
}

async fn start() -> TestServer {
    let sm = Arc::new(RwLock::new(StateMachine::new(Box::new(
        InMemoryStore::new(),
    ))));
    {
        let mut g = sm.write().unwrap();
        // PA 所属项目 p1 / alice（密码 alicepw）
        g.apply(
            &Command::ProjectCreate {
                name: "p1".to_string(),
                operator: String::new(),
                ts: 0,
                clone_from: None,
            },
            1,
        )
        .unwrap();
        g.apply(
            &Command::ProjectAdminCreate {
                project: ProjectId("p1".into()),
                username: "alice".into(),
                salt: "s1".into(),
                password_hash: token_hash("s1alicepw"),
                ts: 0,
            },
            2,
        )
        .unwrap();
        // 全局管理员 bob（密码 bobpw）
        g.apply(
            &Command::GlobalAdminCreate {
                username: "bob".into(),
                salt: "g1".into(),
                password_hash: token_hash("g1bobpw"),
                ts: 0,
            },
            3,
        )
        .unwrap();
    }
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

const ENV: &str = "# demo\nexport HOST=10.0.0.1\nPORT=6379\nWELCOME=\"hello world\"\nPORT=6380\n";

fn import_body(name: &str, content: &str) -> serde_json::Value {
    serde_json::json!({ "name": name, "env_content": content, "env_filename": "api.env" })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_creates_structure_and_three_published_branches() {
    let s = start().await;
    let admin = admin_login(&s.base).await;

    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", ENV)),
    )
    .await;
    assert_eq!(code, 200, "import: {body}");
    assert_eq!(body["id"], "api");
    assert_eq!(body["branches"], serde_json::json!(["dev", "test", "prod"]));
    assert_eq!(body["imported_items"], 3);
    assert_eq!(body["warning_count"], 1, "重复键 PORT 应产生 1 条 warning");
    assert_eq!(body["warnings"][0]["line"], 5);

    // 结构：单组 default、键保序、全 string / 非必填 / 非 secret
    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/projects/api/structure",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "structure: {body}");
    assert_eq!(body["version"], 1);
    assert_eq!(body["groups"][0]["name"], "default");
    let items = body["groups"][0]["items"].as_array().unwrap();
    let keys: Vec<&str> = items.iter().map(|i| i["key"].as_str().unwrap()).collect();
    assert_eq!(keys, vec!["HOST", "PORT", "WELCOME"]);
    for item in items {
        assert_eq!(item["type"], "string");
        assert_eq!(item["required"], false);
        assert_eq!(item["secret"], false);
    }

    // 三支：active_version=1、structure_version=1、草稿清空
    for b in ["dev", "test", "prod"] {
        let (code, body) = req(
            &s.base,
            "GET",
            &format!("/api/v1/projects/api/branches/{b}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(code, 200, "{b} detail: {body}");
        assert_eq!(body["active_version"], 1, "{b}");
        assert_eq!(body["structure_version"], 1, "{b}");
        assert_eq!(body["draft_rev"], 1, "{b}");
        assert_eq!(body["draft"], serde_json::json!({}), "{b} 草稿应清空");
        assert_eq!(
            body["active"]["default"]["HOST"]["value"]["str_value"],
            "10.0.0.1"
        );
        assert_eq!(
            body["active"]["default"]["PORT"]["value"]["str_value"],
            "6380"
        );
    }

    // 管理面 config 读值
    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/projects/api/branches/dev/config",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "admin config: {body}");
    assert_eq!(body["groups"]["default"]["HOST"], "10.0.0.1");
    assert_eq!(body["groups"]["default"]["PORT"], "6380");
    assert_eq!(body["groups"]["default"]["WELCOME"], "hello world");

    // env 渲染回读：导出文本可被 parse_env 还原为同一键值
    let (code, text) = req(
        &s.base,
        "GET",
        "/v1/projects/api/branches/dev/config?format=env",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "env render: {text}");
    let text = text.as_str().expect("env render should be plain text");
    let parsed = dsh_core::env_import::parse_env(text).expect("exported env should parse");
    let vals = &parsed.values["default"];
    assert_eq!(
        vals["HOST"],
        dsh_core::model::Value::String("10.0.0.1".into())
    );
    assert_eq!(vals["PORT"], dsh_core::model::Value::String("6380".into()));
    assert_eq!(
        vals["WELCOME"],
        dsh_core::model::Value::String("hello world".into())
    );

    // 审计：动作存在，detail 不含任何导入值
    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/audit?action=project_import_env",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "audit: {body}");
    let entry = body
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["project"] == "api")
        .expect("project_import_env audit entry");
    assert_eq!(entry["detail"]["items"], 3);
    assert_eq!(entry["detail"]["filename"], "api.env");
    assert_eq!(entry["detail"]["warning_count"], 1);
    let detail = serde_json::to_string(&entry["detail"]).unwrap();
    for secret in ["10.0.0.1", "hello world", "6380"] {
        assert!(!detail.contains(secret), "审计 detail 不得包含值 {secret}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reimport_after_delete_restores_values() {
    let s = start().await;
    let admin = admin_login(&s.base).await;
    let (code, _) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", ENV)),
    )
    .await;
    assert_eq!(code, 200);
    let (code, before) = req(
        &s.base,
        "GET",
        "/api/v1/projects/api/branches/dev/config",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200);

    let (code, _) = req(
        &s.base,
        "DELETE",
        "/api/v1/projects/api?force=true",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 204);
    let (code, _) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", ENV)),
    )
    .await;
    assert_eq!(code, 200, "同名重建");
    let (code, after) = req(
        &s.base,
        "GET",
        "/api/v1/projects/api/branches/dev/config",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(before["groups"], after["groups"], "误删重建应恢复键值");
    assert_eq!(after["version"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_error_is_422_with_line_and_creates_nothing() {
    let s = start().await;
    let admin = admin_login(&s.base).await;
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("bad", "GOOD=1\nBAD KEY=2\n")),
    )
    .await;
    assert_eq!(code, 422, "parse error: {body}");
    assert_eq!(body["code"], "ERR_VALIDATION");
    assert_eq!(body["detail"]["errors"][0]["line"], 2);
    assert!(body["message"].as_str().unwrap().contains("第 2 行"));
    // 错误文案不回显值/整行
    assert!(!body["message"].as_str().unwrap().contains("BAD KEY=2"));
    let (code, _) = req(&s.base, "GET", "/api/v1/projects/bad", Some(&admin), None).await;
    assert_eq!(code, 404, "解析失败不得留下项目");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_are_422_at_parse_time() {
    let s = start().await;
    let admin = admin_login(&s.base).await;

    // 文件超限（256KiB + 1）
    let big = format!("A={}", "x".repeat(dsh_core::env_import::MAX_ENV_BYTES));
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("big", &big)),
    )
    .await;
    assert_eq!(code, 422, "oversize: {body}");
    assert!(body["message"].as_str().unwrap().contains("超过上限"));

    // 项数超限（10001）
    let mut many = String::new();
    for n in 0..=dsh_core::limits::MAX_ITEMS_PER_PROJECT {
        many.push_str(&format!("K{n}=1\n"));
    }
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("many", &many)),
    )
    .await;
    assert_eq!(code, 422, "too many: {body}");
    assert!(body["message"].as_str().unwrap().contains("项数超过上限"));

    // 空文件
    let (code, _) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("empty", "# only\n")),
    )
    .await;
    assert_eq!(code, 422);

    for p in ["big", "many", "empty"] {
        let (code, _) = req(
            &s.base,
            "GET",
            &format!("/api/v1/projects/{p}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(code, 404, "{p} 不得创建");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_name_conflict_and_invalid_name_rejected() {
    let s = start().await;
    let admin = admin_login(&s.base).await;
    let (code, _) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", ENV)),
    )
    .await;
    assert_eq!(code, 200);
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", ENV)),
    )
    .await;
    assert_eq!(code, 409, "duplicate: {body}");
    assert_eq!(body["code"], "ERR_CONFLICT");

    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("Bad Name", "A=1\n")),
    )
    .await;
    assert_eq!(code, 422, "invalid name: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pa_and_ga_are_forbidden() {
    let s = start().await;
    // PA（p1: alice）
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/login",
        None,
        Some(serde_json::json!({"username": "alice", "password": "alicepw"})),
    )
    .await;
    assert_eq!(code, 200, "pa login: {body}");
    let pa = body["token"].as_str().unwrap().to_string();
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&pa),
        Some(import_body("pa-proj", "A=1\n")),
    )
    .await;
    assert_eq!(code, 403, "PA import must 403: {body}");
    assert_eq!(body["code"], "ERR_FORBIDDEN");

    // GA（bob）
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/login",
        None,
        Some(serde_json::json!({"username": "bob", "password": "bobpw"})),
    )
    .await;
    assert_eq!(code, 200, "ga login: {body}");
    let ga = body["token"].as_str().unwrap().to_string();
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&ga),
        Some(import_body("ga-proj", "A=1\n")),
    )
    .await;
    assert_eq!(code, 403, "GA import must 403: {body}");
    assert_eq!(body["code"], "ERR_FORBIDDEN");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_named_import_env_is_still_manageable() {
    let s = start().await;
    let admin = admin_login(&s.base).await;
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/projects",
        Some(&admin),
        Some(serde_json::json!({ "name": "import-env" })),
    )
    .await;
    assert_eq!(code, 200, "create import-env: {body}");
    let (code, body) = req(
        &s.base,
        "GET",
        "/api/v1/projects/import-env",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 200, "GET import-env: {body}");
    assert_eq!(body["id"], "import-env");
    // 新导入端点仍可用，且不与该项目名冲突
    let (code, body) = req(
        &s.base,
        "POST",
        "/api/v1/project-imports/env",
        Some(&admin),
        Some(import_body("api", "A=1\n")),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(
        body["warnings"],
        serde_json::json!([]),
        "干净导入 warnings 为空"
    );
    assert_eq!(body["warning_count"], 0);
    let (code, _) = req(
        &s.base,
        "DELETE",
        "/api/v1/projects/import-env?force=true",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(code, 204);
}
