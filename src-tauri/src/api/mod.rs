//! HTTP API（axum）与内嵌 WebUI 静态资源服务。
//! 多用户模型：数据按当前登录用户隔离，除登录/注册/状态外的 /api 接口
//! 均需 Bearer token。静态资源始终可访问（登录页由前端渲染）。
//! 应用启动即播种初始用户 admin，故不存在无用户的“本地模式”。

use axum::{
    extract::{FromRequestParts, Request, State},
    http::{header, request::Parts, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use rusqlite::Connection;
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    future::{ready, Ready},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
};
use tokio::sync::watch;
use tower::Service;

use crate::db;
use crate::lang::{tr, Lang};

pub struct AppState {
    pub db: Mutex<Connection>,
    /// 实际监听的端口（供设置页展示）
    pub effective_port: u16,
    /// 桌面模式持有 Tauri 句柄：重启接口走 request_restart 整体重启（窗口随之重建）
    pub app_handle: Option<tauri::AppHandle>,
    /// 优雅停机信号（serve 模式重启接口触发，排空在途请求并释放端口）
    pub shutdown: watch::Sender<bool>,
    /// serve 模式重启标记：停机完成后由 serve_blocking 重新拉起进程
    pub respawn: Arc<AtomicBool>,
}
pub type SharedState = Arc<AppState>;

/// 中间件注入的当前登录用户（受保护接口必经认证，恒有值）
#[derive(Clone, Copy, Debug)]
pub struct CurrentUser(pub i64);

type ApiResult = (StatusCode, Json<Value>);

pub(crate) fn ok_json(v: Value) -> ApiResult {
    (StatusCode::OK, Json(v))
}

pub(crate) fn err(code: StatusCode, msg: &str) -> ApiResult {
    (code, Json(json!({ "error": msg })))
}

pub(crate) fn internal(lang: Lang, e: rusqlite::Error) -> ApiResult {
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        &crate::lang::tr_a(lang, "db-error", &[("err", &e.to_string())]),
    )
}

/// 从请求头提取 Bearer token
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// 请求语言提取器：依据 Accept-Language 头（缺省中文）。
/// 处理器加 `lang: Lang` 参数即可获得本请求的消息语言
impl<S> FromRequestParts<S> for Lang
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Lang::from_accept_language(
            parts.headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()),
        ))
    }
}


pub mod auth;
pub mod groups;
pub mod misc;
pub mod prompt;

pub use auth::*;
pub use groups::*;
pub use misc::*;
pub use prompt::*;
pub use tasks::*;
pub use trash::*;
pub mod tasks;
pub mod trash;

async fn require_auth(State(st): State<SharedState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api");
    // 静态资源与认证相关接口公开；其余 /api 接口需要有效 Bearer token
    let public =
        !is_api || matches!(path.as_str(), "/api/auth/status" | "/api/auth/login" | "/api/auth/register");
    if public {
        return next.run(req).await;
    }
    let unauthorized = {
        let lang = Lang::from_accept_language(
            req.headers().get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()),
        );
        err(StatusCode::UNAUTHORIZED, &tr(lang, "not-signed-in")).into_response()
    };
    // 会话直接查库：与桌面 / mcp 进程共享同一数据库，签发与吊销实时一致
    let uid = bearer_token(req.headers()).and_then(|t| {
        let c = st.db.lock().unwrap();
        db::session_user_id(&c, t).ok().flatten()
    });
    match uid {
        Some(uid) => {
            req.extensions_mut().insert(CurrentUser(uid));
            next.run(req).await
        }
        None => unauthorized,
    }
}

// ---------- 路由与内嵌静态资源 ----------

fn api_router(state: SharedState) -> Router {
    Router::new()
        .route("/groups", get(list_groups).post(create_group))
        .route("/groups/reorder", post(reorder_groups))
        .route("/groups/{id}", patch(update_group).delete(delete_group))
        .route("/groups/{id}/restore", post(restore_group))
        .route("/groups/{id}/purge", delete(purge_group))
        .route("/tasks", get(list_tasks).post(create_task))
        .route("/tasks/reorder/{group_id}", post(reorder_tasks))
        .route("/tasks/{id}", patch(update_task).delete(delete_task))
        .route("/tasks/{id}/restore", post(restore_task))
        .route("/tasks/{id}/purge", delete(purge_task))
        .route("/tasks/{id}/archive", post(archive_task))
        .route("/tasks/{id}/unarchive", post(unarchive_task))
        .route("/archive", get(get_archive))
        .route("/trash", get(get_trash).delete(empty_trash))
        .route("/export", get(export_json))
        .route("/export/file", post(export_file))
        .route("/import", post(import_json))
        .route("/settings", get(get_settings).patch(update_settings))
        .route("/settings/db-location", post(open_db_location))
        .route("/app/restart", post(restart_app))
        .route("/prompt", get(get_prompt).put(put_prompt))
        .route("/auth/status", get(auth_status))
        .route("/auth/login", post(auth_login))
        .route("/auth/register", post(auth_register))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/password", post(auth_password))
        // 未匹配的 /api 路径直接返回 404 JSON，避免落进外层 SPA 的 index.html 回退
        .fallback(|| async { err(StatusCode::NOT_FOUND, "Not Found") })
        .with_state(state)
}

/// 前端构建产物（编译期内嵌于二进制）
#[derive(Clone, RustEmbed)]
#[folder = "../dist"]
struct EmbeddedAssets;

/// 将内嵌资源作为后备服务：命中文件名则返回，未命中回退 index.html（SPA 路由）
impl Service<axum::extract::Request> for EmbeddedAssets {
    type Response = Response;
    type Error = Infallible;
    type Future = Ready<Result<Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: axum::extract::Request) -> Self::Future {
        let path = req.uri().path().trim_start_matches('/');
        let path = if path.is_empty() { "index.html" } else { path };
        let asset = EmbeddedAssets::get(path).or_else(|| EmbeddedAssets::get("index.html"));
        let response = match asset {
            Some(f) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, f.metadata.mimetype())
                .header(header::CACHE_CONTROL, "no-cache")
                .body(axum::body::Body::from(f.data.into_owned()))
                .unwrap(),
            None => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(axum::body::Body::from("404 Not Found"))
                .unwrap(),
        };
        ready(Ok(response))
    }
}

fn app(state: SharedState) -> Router {
    Router::new()
        .nest("/api", api_router(state.clone()))
        .fallback_service(EmbeddedAssets)
        .layer(middleware::from_fn_with_state(state, require_auth))
}

// ---------- 端口与启动 ----------

/// 从配置端口开始绑定（`lan=true` 监听 0.0.0.0，否则仅 127.0.0.1；
/// 占用时顺延最多 10 个端口），返回监听器与实际端口
pub async fn bind_tokio(preferred: u16, lan: bool) -> std::io::Result<(tokio::net::TcpListener, u16)> {
    let bind_addr: &str = if lan { "0.0.0.0" } else { "127.0.0.1" };
    let end = preferred.saturating_add(10).min(65535);
    for port in preferred..=end {
        match tokio::net::TcpListener::bind((bind_addr, port)).await {
            Ok(l) => return Ok((l, port)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        "端口被占用（含顺延 10 个端口）",
    ))
}

/// 在当前线程阻塞运行 HTTP 服务（headless serve 模式）。
/// port_override：命令行 --port 指定的端口，本次运行优先于设置页保存的端口
pub fn serve_blocking(port_override: Option<u16>) {
    let rt = tokio::runtime::Runtime::new().expect("创建 tokio runtime 失败");
    rt.block_on(async move {
        let conn = db::open(&db::db_path()).expect("打开数据库失败");
        let preferred =
            port_override.unwrap_or_else(|| db::get_port_setting(&conn).unwrap_or(db::DEFAULT_PORT));
        let lan = db::get_webui_lan(&conn).unwrap_or(true);
        let (listener, port) = bind_tokio(preferred, lan).await.expect("绑定端口失败");
        if lan {
            println!("Todo4Agent WebUI: http://127.0.0.1:{port} （已监听 0.0.0.0，局域网可访问）");
        } else {
            println!("Todo4Agent WebUI: http://127.0.0.1:{port} （仅本机可访问）");
        }
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let state = Arc::new(AppState {
            db: Mutex::new(conn),
            effective_port: port,
            app_handle: None,
            shutdown: shutdown_tx,
            respawn: Arc::new(AtomicBool::new(false)),
        });
        // 优雅停机：重启接口触发后排空在途请求、释放端口，再由下方重新拉起
        let serve = axum::serve(listener, app(state.clone()))
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.changed().await;
            });
        if let Err(e) = serve.await {
            eprintln!("HTTP 服务错误: {e}");
        }
        // serve 模式重启：停机完成后重新拉起自身（沿用原命令行参数），随后退出旧进程
        if state.respawn.load(Ordering::SeqCst) {
            let exe = std::env::current_exe().expect("定位当前可执行文件失败");
            let args: Vec<String> = std::env::args().skip(1).collect();
            match std::process::Command::new(exe).args(&args).spawn() {
                Ok(_) => println!("Todo4Agent 正在重启: todo4agent {}", args.join(" ")),
                Err(e) => eprintln!("重启失败（重新拉起进程出错），进程即将退出: {e}"),
            }
            std::process::exit(0);
        }
    });
}

/// 在后台线程运行 HTTP 服务，返回实际端口（tauri 桌面模式使用）。
/// port_override：命令行 --port 指定的端口，本次运行优先于设置页保存的端口；
/// app_handle：桌面句柄，供重启接口触发整体重启
pub fn spawn_server(port_override: Option<u16>, app_handle: tauri::AppHandle) -> u16 {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio runtime 失败");
        rt.block_on(async move {
            let conn = db::open(&db::db_path()).expect("打开数据库失败");
            let preferred =
                port_override.unwrap_or_else(|| db::get_port_setting(&conn).unwrap_or(db::DEFAULT_PORT));
            let lan = db::get_webui_lan(&conn).unwrap_or(true);
            let (listener, port) = bind_tokio(preferred, lan).await.expect("绑定端口失败");
            if lan {
                println!("Todo4Agent WebUI: http://127.0.0.1:{port} （已监听 0.0.0.0，局域网可访问）");
            } else {
                println!("Todo4Agent WebUI: http://127.0.0.1:{port} （仅本机可访问）");
            }
            let _ = tx.send(port);
            // 桌面模式重启由 request_restart 直接退出进程，无需优雅停机通道
            let (shutdown, _shutdown_rx) = watch::channel(false);
            let state = Arc::new(AppState {
                db: Mutex::new(conn),
                effective_port: port,
                app_handle: Some(app_handle),
                shutdown,
                respawn: Arc::new(AtomicBool::new(false)),
            });
            if let Err(e) = axum::serve(listener, app(state)).await {
                eprintln!("HTTP 服务错误: {e}");
            }
        });
    });
    rx.recv().expect("服务线程启动失败")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    fn test_state() -> SharedState {
        let (conn, _admin) = db::test_conn();
        let (shutdown, _rx) = watch::channel(false);
        Arc::new(AppState {
            db: Mutex::new(conn),
            effective_port: 3999,
            app_handle: None,
            shutdown,
            respawn: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn raw_req(
        router: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        lang: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(l) = lang {
            b = b.header(header::ACCEPT_LANGUAGE, l);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(v.to_string()))
                .unwrap(),
            None => b.body(axum::body::Body::empty()).unwrap(),
        };
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap();
        (status, headers, bytes.to_vec())
    }

    async fn req(
        router: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (s, _h, bytes) = raw_req(router, method, uri, token, None, body).await;
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (s, v)
    }

    async fn login(router: &Router, username: &str, password: &str) -> String {
        let (s, v) = req(router, "POST", "/api/auth/login", None, Some(json!({
            "username": username, "password": password
        }))).await;
        assert_eq!(s, StatusCode::OK, "login failed: {v}");
        v["token"].as_str().unwrap().to_string()
    }

    async fn get_admin_token(router: &Router) -> String {
        login(router, "admin", "admin123").await
    }

    #[tokio::test]
    async fn public_and_protected_routes_and_spa_fallback() {
        let st = test_state();
        let r = app(st);

        // 未登录访问受保护接口：401，语言随 Accept-Language
        let (s, _, body) = raw_req(&r, "GET", "/api/groups", None, None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(String::from_utf8_lossy(&body).contains("未登录"));
        let (_, _, body_en) = raw_req(&r, "GET", "/api/groups", None, Some("en-US"), None).await;
        let err_zh: Value = serde_json::from_slice(&body).unwrap();
        let err_en: Value = serde_json::from_slice(&body_en).unwrap();
        assert_ne!(err_zh["error"], err_en["error"]);
        assert!(err_en["error"].as_str().unwrap().is_ascii());

        // 公开认证接口、未知 /api 路径（带 token 后 404 而非 SPA HTML）
        let (s, v) = req(&r, "GET", "/api/auth/status", None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(v["username"].is_null());

        let token = get_admin_token(&r).await;
        let (s, _) = req(&r, "GET", "/api/definitely-missing", Some(&token), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        // SPA 前端路径无需认证，回退 index.html 且禁缓存
        let (s, h, body) = raw_req(&r, "GET", "/group/123", None, None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap().starts_with("text/html"));
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert!(String::from_utf8_lossy(&body).to_lowercase().contains("<html"));

        // favicon 静态资源可直接访问
        let (s, h, _) = raw_req(&r, "GET", "/favicon.ico", None, None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap().contains("icon"));
    }

    #[tokio::test]
    async fn login_status_logout_and_bearer_variants() {
        let r = app(test_state());

        let (s, _) = req(&r, "POST", "/api/auth/login", None, Some(json!({"username":"admin","password":"wrong"}))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        let token = get_admin_token(&r).await;
        assert_eq!(token.len(), 48);

        let (s, v) = req(&r, "GET", "/api/auth/status", Some(&token), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["username"], "admin");
        assert_eq!(v["default_password"], true);

        // 非标准 Bearer 大小写或错误 token 不通过认证
        let (s, _, _) = raw_req(&r, "GET", "/api/groups", None, None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let lower = axum::http::Request::builder()
            .method("GET")
            .uri("/api/groups")
            .header(header::AUTHORIZATION, format!("bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(r.clone().oneshot(lower).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let (s, _) = req(&r, "POST", "/api/auth/logout", Some(&token), None).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = req(&r, "GET", "/api/groups", Some(&token), None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn register_rules_and_allow_register_setting() {
        let r = app(test_state());

        let (s, _) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":"   ","password":"pass1234"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":"bob","password":"abc"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, v) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":" bob ","password":"pass1234"}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["username"], "bob");
        let bob_token = v["token"].as_str().unwrap().to_string();

        // 新用户自带「无分组」，组名首尾空白被 trim 后判重
        let (s, v) = req(&r, "GET", "/api/groups", Some(&bob_token), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["groups"].as_array().unwrap().len(), 1);
        assert_eq!(v["groups"][0]["name"], db::NO_GROUP);

        let (s, _) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":"bob","password":"pass1234"}))).await;
        assert_eq!(s, StatusCode::CONFLICT);

        // 关闭注册后拒绝，但已有用户仍可登录
        let admin_token = get_admin_token(&r).await;
        let (s, _) = req(&r, "PATCH", "/api/settings", Some(&admin_token), Some(json!({"allow_register": false}))).await;
        assert_eq!(s, StatusCode::OK);
        let (s, v) = req(&r, "GET", "/api/auth/status", None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["allow_register"], false);
        let (s, _) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":"carol","password":"pass1234"}))).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(login(&r, "bob", "pass1234").await.len(), 48);
    }

    #[tokio::test]
    async fn user_isolation_and_cross_user_operations_rejected() {
        let r = app(test_state());
        let admin_token = get_admin_token(&r).await;
        let (_, bv) = req(&r, "POST", "/api/auth/register", None, Some(json!({"username":"eve","password":"pass1234"}))).await;
        let eve_token = bv["token"].as_str().unwrap().to_string();

        let (_, g) = req(&r, "POST", "/api/groups", Some(&admin_token), Some(json!({"name":"Admin专属","description":"秘密"}))).await;
        let admin_gid = g["id"].as_i64().unwrap();
        let (_, t) = req(&r, "POST", "/api/tasks", Some(&admin_token), Some(json!({"group_id":admin_gid,"title":"Admin任务"}))).await;
        let admin_tid = t["id"].as_i64().unwrap();

        // eve 看不到 admin 的分组与任务（自己的任务列表为空）
        let (_, v) = req(&r, "GET", "/api/groups", Some(&eve_token), None).await;
        assert!(v["groups"].as_array().unwrap().iter().all(|x| x["id"] != admin_gid));
        let (_, v) = req(&r, "GET", "/api/tasks", Some(&eve_token), None).await;
        assert!(v["tasks"].as_array().unwrap().is_empty());

        // eve 对 admin 资源的所有操作都失败且不生效
        assert_eq!(req(&r, "PATCH", &format!("/api/groups/{admin_gid}"), Some(&eve_token), Some(json!({"name":"劫持"}))).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "DELETE", &format!("/api/groups/{admin_gid}"), Some(&eve_token), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "PATCH", &format!("/api/tasks/{admin_tid}"), Some(&eve_token), Some(json!({"title":"劫持","group_id":1}))).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "DELETE", &format!("/api/tasks/{admin_tid}"), Some(&eve_token), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{admin_tid}/archive"), Some(&eve_token), None).await.0, StatusCode::NOT_FOUND);

        // 创建到他人分组返回 400；移动 admin 的任务到他人分组也返回 400 且不修改标题
        assert_eq!(req(&r, "POST", "/api/tasks", Some(&admin_token), Some(json!({"group_id":99999,"title":"x"}))).await.0, StatusCode::BAD_REQUEST);
        let eve_gid = req(&r, "GET", "/api/groups", Some(&eve_token), None).await.1["groups"][0]["id"].as_i64().unwrap();
        let (s, _) = req(&r, "PATCH", &format!("/api/tasks/{admin_tid}"), Some(&admin_token), Some(json!({"group_id":eve_gid,"title":"越权"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (_, v) = req(&r, "GET", "/api/tasks", Some(&admin_token), None).await;
        let task = v["tasks"].as_array().unwrap().iter().find(|x| x["id"] == admin_tid).unwrap();
        assert_eq!(task["title"], "Admin任务");
        assert_eq!(task["group_id"], admin_gid);
    }

    #[tokio::test]
    async fn group_crud_and_no_group_rules_and_locked_ui_edit() {
        let r = app(test_state());
        let token = get_admin_token(&r).await;

        assert_eq!(req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":"  "}))).await.0, StatusCode::BAD_REQUEST);
        let (s, g) = req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":" 工作 ","description":" 备注 "}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(g["name"], "工作");
        assert_eq!(g["description"], "备注");
        let gid = g["id"].as_i64().unwrap();

        assert_eq!(req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":"工作"}))).await.0, StatusCode::CONFLICT);
        assert_eq!(req(&r, "PATCH", &format!("/api/groups/{gid}"), Some(&token), Some(json!({}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(req(&r, "PATCH", &format!("/api/groups/{gid}"), Some(&token), Some(json!({"name":"快速清单"}))).await.0, StatusCode::CONFLICT);

        let (_, groups) = req(&r, "GET", "/api/groups", Some(&token), None).await;
        let no_group_id = groups["groups"].as_array().unwrap().iter().find(|x| x["name"] == db::NO_GROUP).unwrap()["id"].as_i64().unwrap();
        assert_eq!(req(&r, "PATCH", &format!("/api/groups/{no_group_id}"), Some(&token), Some(json!({"name":"改名"}))).await.0, StatusCode::CONFLICT);
        assert_eq!(req(&r, "PATCH", &format!("/api/groups/{no_group_id}"), Some(&token), Some(json!({"locked":true}))).await.0, StatusCode::CONFLICT);
        assert_eq!(req(&r, "DELETE", &format!("/api/groups/{no_group_id}"), Some(&token), None).await.0, StatusCode::CONFLICT);
        assert_eq!(req(&r, "DELETE", &format!("/api/groups/{no_group_id}/purge"), Some(&token), None).await.0, StatusCode::CONFLICT);

        // 锁定后界面（HTTP）仍可正常增改任务
        let (_, g) = req(&r, "PATCH", &format!("/api/groups/{gid}"), Some(&token), Some(json!({"locked":true}))).await;
        assert_eq!(g["locked"], true);
        let (s, t) = req(&r, "POST", "/api/tasks", Some(&token), Some(json!({"group_id":gid,"title":"锁定组内界面任务"}))).await;
        assert_eq!(s, StatusCode::OK);
        let tid = t["id"].as_i64().unwrap();
        assert_eq!(req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({"status":"done"}))).await.0, StatusCode::OK);

        // 分组与任务排序接口校验空列表
        assert_eq!(req(&r, "POST", "/api/groups/reorder", Some(&token), Some(json!({"group_ids":[]}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(req(&r, "POST", "/api/tasks/reorder/9999", Some(&token), Some(json!({"task_ids":[tid]}))).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/reorder/{gid}"), Some(&token), Some(json!({"task_ids":[tid]}))).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn task_crud_and_due_at_clear_over_http() {
        let r = app(test_state());
        let token = get_admin_token(&r).await;
        let gid = req(&r, "GET", "/api/groups", Some(&token), None).await.1["groups"][0]["id"].as_i64().unwrap();

        assert_eq!(req(&r, "POST", "/api/tasks", Some(&token), Some(json!({"group_id":gid,"title":"   "}))).await.0, StatusCode::BAD_REQUEST);
        let (s, t) = req(&r, "POST", "/api/tasks", Some(&token), Some(json!({
            "group_id": gid, "title": "  有截止时间的任务  ", "description": " 说明 ", "due_at": "2026-12-31T15:00:00Z"
        }))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(t["title"], "有截止时间的任务");
        assert_eq!(t["description"], "说明");
        let tid = t["id"].as_i64().unwrap();

        assert_eq!(req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({"status":"invalid"}))).await.0, StatusCode::BAD_REQUEST);

        // 空 patch 不改业务字段；due_at null 清空截止时间
        let (_, v) = req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({}))).await;
        assert_eq!(v["due_at"], "2026-12-31T15:00:00Z");
        let (s, v) = req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({"due_at":null}))).await;
        assert_eq!(s, StatusCode::OK);
        assert!(v["due_at"].is_null(), "due_at should be cleared, got {v}");

        // due_at 类型错误返回 4xx
        let (s, _, _) = raw_req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), None, Some(json!({"due_at":123}))).await;
        assert!(s.is_client_error());

        // 移动分组到不存在的 id 返回 400 而非 500
        assert_eq!(req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({"group_id":424242}))).await.0, StatusCode::BAD_REQUEST);

        assert_eq!(req(&r, "DELETE", &format!("/api/tasks/{tid}"), Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "DELETE", &format!("/api/tasks/{tid}"), Some(&token), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(req(&r, "PATCH", &format!("/api/tasks/{tid}"), Some(&token), Some(json!({"title":"x"}))).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn archive_and_trash_lifecycle_over_http() {
        let r = app(test_state());
        let token = get_admin_token(&r).await;

        let gid = req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":"项目甲"}))).await.1["id"].as_i64().unwrap();
        let t = req(&r, "POST", "/api/tasks", Some(&token), Some(json!({"group_id":gid,"title":"归档我"}))).await.1;
        let tid = t["id"].as_i64().unwrap();

        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/archive"), Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/archive"), Some(&token), None).await.0, StatusCode::NOT_FOUND);
        assert!(req(&r, "GET", &format!("/api/tasks?group_id={gid}"), Some(&token), None).await.1["tasks"].as_array().unwrap().is_empty());
        assert_eq!(req(&r, "GET", "/api/archive", Some(&token), None).await.1["tasks"].as_array().unwrap().len(), 1);

        // 归档后删除再恢复，保持归档态
        assert_eq!(req(&r, "DELETE", &format!("/api/tasks/{tid}"), Some(&token), None).await.0, StatusCode::OK);
        assert!(req(&r, "GET", "/api/archive", Some(&token), None).await.1["tasks"].as_array().unwrap().is_empty());
        assert_eq!(req(&r, "GET", "/api/trash", Some(&token), None).await.1["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/restore"), Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "GET", "/api/archive", Some(&token), None).await.1["tasks"].as_array().unwrap().len(), 1);

        // 取消归档、再删除并彻底删除
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/unarchive"), Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/unarchive"), Some(&token), None).await.0, StatusCode::NOT_FOUND);
        req(&r, "DELETE", &format!("/api/tasks/{tid}"), Some(&token), None).await;
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/restore"), Some(&token), None).await.0, StatusCode::OK);
        req(&r, "DELETE", &format!("/api/tasks/{tid}"), Some(&token), None).await;
        assert_eq!(req(&r, "DELETE", &format!("/api/tasks/{tid}/purge"), Some(&token), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "POST", &format!("/api/tasks/{tid}/restore"), Some(&token), None).await.0, StatusCode::NOT_FOUND);

        // 删除分组 -> 任务移入「无分组」 -> 重建同名组 -> 恢复旧组自动改名
        let gid2 = req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":"重名组"}))).await.1["id"].as_i64().unwrap();
        req(&r, "POST", "/api/tasks", Some(&token), Some(json!({"group_id":gid2,"title":"组任务"}))).await;
        assert_eq!(req(&r, "DELETE", &format!("/api/groups/{gid2}"), Some(&token), None).await.0, StatusCode::OK);
        req(&r, "POST", "/api/groups", Some(&token), Some(json!({"name":"重名组"}))).await;
        let (s, v) = req(&r, "POST", &format!("/api/groups/{gid2}/restore"), Some(&token), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["renamed_to"], "重名组 (2)");

        assert_eq!(req(&r, "DELETE", "/api/trash", Some(&token), None).await.0, StatusCode::OK);
        let v = req(&r, "GET", "/api/trash", Some(&token), None).await.1;
        assert!(v["groups"].as_array().unwrap().is_empty());
        assert!(v["tasks"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn export_import_and_prompt_over_http() {
        let r = app(test_state());
        let token = get_admin_token(&r).await;

        let v = req(&r, "GET", "/api/prompt", Some(&token), None).await.1;
        assert_eq!(v["is_default"], true);
        let v = req(&r, "PUT", "/api/prompt", Some(&token), Some(json!({"content":"协作规范：先写测试"}))).await.1;
        assert_eq!(v["is_default"], false);
        assert_eq!(v["content"], "协作规范：先写测试");

        let doc = req(&r, "GET", "/api/export", Some(&token), None).await.1;
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["prompt"], "协作规范：先写测试");

        // 导入空分组文档拒绝；导入合法文档合并分组与提示词
        assert_eq!(req(&r, "POST", "/api/import", Some(&token), Some(json!({"version":1,"exported_at":"2026-01-01T00:00:00Z","groups":[]}))).await.0, StatusCode::BAD_REQUEST);

        // 服务端（无 Tauri 句柄）不支持写入本机下载目录，返回 supported=false 让前端走浏览器下载
        let v = req(&r, "POST", "/api/export/file", Some(&token), None).await.1;
        assert_eq!(v["supported"], false);

        let new_doc = json!({
            "version": 1,
            "exported_at": "2026-12-24T00:00:00Z",
            "prompt": "新规范",
            "groups": [{ "name": db::DEFAULT_GROUP, "description": "", "tasks": [
                { "title": "导入的任务", "description": "", "status": "done", "due_at": null }
            ] }]
        });
        let (s, v) = req(&r, "POST", "/api/import", Some(&token), Some(new_doc)).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["groups_merged"], 1);
        assert_eq!(v["tasks_imported"], 1);
        assert_eq!(req(&r, "GET", "/api/prompt", Some(&token), None).await.1["content"], "新规范");

        let v = req(&r, "PUT", "/api/prompt", Some(&token), Some(json!({"content":"   "}))).await.1;
        assert_eq!(v["is_default"], true);
    }

    #[tokio::test]
    async fn settings_and_password_change_sessions() {
        let r = app(test_state());
        let token1 = get_admin_token(&r).await;
        let token2 = get_admin_token(&r).await;

        let v = req(&r, "GET", "/api/settings", Some(&token1), None).await.1;
        assert_eq!(v["port"], db::DEFAULT_PORT);
        assert_eq!(v["effective_port"], 3999);

        assert_eq!(req(&r, "PATCH", "/api/settings", Some(&token1), Some(json!({"port":1023}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(req(&r, "PATCH", "/api/settings", Some(&token1), Some(json!({"port":0}))).await.0, StatusCode::BAD_REQUEST);
        let (s, v) = req(&r, "PATCH", "/api/settings", Some(&token1), Some(json!({"port":18080,"webui_lan":false}))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["port"], 18080);
        assert_eq!(v["webui_lan"], false);

        // 改密：短密码 400、旧密码错误 400、成功后保留当前 token 吊销其他会话
        assert_eq!(req(&r, "POST", "/api/auth/password", Some(&token1), Some(json!({"old_password":"admin123","new_password":"ab"}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(req(&r, "POST", "/api/auth/password", Some(&token1), Some(json!({"old_password":"bad","new_password":"newpass123"}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(req(&r, "POST", "/api/auth/password", Some(&token1), Some(json!({"old_password":"admin123","new_password":"newpass123"}))).await.0, StatusCode::OK);

        assert_eq!(req(&r, "GET", "/api/groups", Some(&token1), None).await.0, StatusCode::OK);
        assert_eq!(req(&r, "GET", "/api/groups", Some(&token2), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(req(&r, "POST", "/api/auth/login", None, Some(json!({"username":"admin","password":"admin123"}))).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(login(&r, "admin", "newpass123").await.len(), 48);
    }

    #[tokio::test]
    async fn bind_tokio_falls_back_when_port_occupied() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = occupied.local_addr().unwrap().port();
        if p > 65525 {
            return;
        }
        let (listener, actual) = bind_tokio(p, false).await.unwrap();
        assert!(actual > p && actual <= p + 10);
        assert!(listener.local_addr().unwrap().port() == actual);
        drop(listener);
        drop(occupied);

        let (listener2, actual2) = bind_tokio(p, false).await.unwrap();
        assert_eq!(actual2, p);
        drop(listener2);
    }

    #[test]
    fn bearer_token_extraction_rules() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, "bearer abc".parse().unwrap());
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer token-123".parse().unwrap());
        assert_eq!(bearer_token(&h), Some("token-123"));
        h.insert(header::AUTHORIZATION, axum::http::HeaderValue::from_bytes(b"Bearer \x80").unwrap());
        assert_eq!(bearer_token(&h), None);
    }

    #[tokio::test]
    async fn restart_endpoint_signals_shutdown_and_respawn_in_serve_mode() {
        let (conn, _admin) = db::test_conn();
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let respawn = Arc::new(AtomicBool::new(false));
        let st = Arc::new(AppState {
            db: Mutex::new(conn),
            effective_port: 3998,
            app_handle: None,
            shutdown,
            respawn: respawn.clone(),
        });
        let r = app(st);

        let (s, _) = req(&r, "POST", "/api/app/restart", None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        let token = get_admin_token(&r).await;
        let (s, v) = req(&r, "POST", "/api/app/restart", Some(&token), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v, json!({ "restarting": true }));
        assert!(!respawn.load(Ordering::SeqCst), "响应应立即返回，延迟触发重启");

        tokio::time::timeout(std::time::Duration::from_secs(2), shutdown_rx.changed())
            .await
            .expect("停机信号应在延迟后触发")
            .expect("watch 通道应保持开启");
        assert!(*shutdown_rx.borrow());
        assert!(respawn.load(Ordering::SeqCst), "serve 模式重启标记应置位");
    }

    #[tokio::test]
    async fn import_prompt_null_keeps_existing_prompt() {
        let r = app(test_state());
        let token = get_admin_token(&r).await;
        req(&r, "PUT", "/api/prompt", Some(&token), Some(json!({ "content": "保留的提示词" }))).await;

        let doc = json!({
            "version": 1,
            "exported_at": "2026-12-24T00:00:00Z",
            "prompt": null,
            "groups": [{ "name": "导入组", "tasks": [] }]
        });
        let (s, v) = req(&r, "POST", "/api/import", Some(&token), Some(doc)).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["prompt_imported"], false);
        assert_eq!(req(&r, "GET", "/api/prompt", Some(&token), None).await.1["content"], "保留的提示词");
    }
}
