//! MCP stdio Server 端到端自测：以子进程方式启动 `todo4agent mcp`，
//! 通过 stdin/stdout 收发 JSON-RPC，验证协议交互、全部工具、锁定拦截、
//! 多用户隔离、会话吊销与凭据/语言环境变量行为。

use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("todo4agent-mcp-e2e-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

fn line(v: Value) -> String {
    v.to_string()
}

fn req(id: i64, method: &str, params: Value) -> String {
    line(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
}

fn run_mcp(db: &Path, creds: Option<(&str, &str)>, extra_env: &[(&str, &str)], input: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_todo4agent"));
    cmd.arg("mcp")
        .env("TODO4AGENT_DB", db)
        .env_remove("TODO4AGENT_USERNAME")
        .env_remove("TODO4AGENT_PASSWORD")
        .env_remove("TODO4AGENT_LANG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((u, p)) = creds {
        cmd.env("TODO4AGENT_USERNAME", u).env("TODO4AGENT_PASSWORD", p);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("启动 todo4agent mcp 失败");
    let mut stdin = child.stdin.take().unwrap();
    let data = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
        drop(stdin);
    });
    let out = child.wait_with_output().expect("等待 MCP 子进程退出失败");
    writer.join().unwrap();
    out
}

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl McpClient {
    fn spawn(db: &Path, user: &str, pass: &str, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_todo4agent"));
        cmd.arg("mcp")
            .env("TODO4AGENT_DB", db)
            .env("TODO4AGENT_USERNAME", user)
            .env("TODO4AGENT_PASSWORD", pass)
            .env_remove("TODO4AGENT_LANG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("启动 todo4agent mcp 失败");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin: Some(stdin), stdout }
    }

    fn send_raw(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn read_msg(&mut self) -> Value {
        loop {
            let mut s = String::new();
            let n = self.stdout.read_line(&mut s).expect("读取 MCP stdout 失败");
            assert!(n > 0, "MCP 提前关闭了 stdout");
            if s.trim().is_empty() {
                continue;
            }
            return serde_json::from_str(&s).unwrap_or_else(|e| panic!("非 JSON 响应 {s:?}: {e}"));
        }
    }

    fn rpc(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send_raw(&req(id, method, params));
        let r = self.read_msg();
        assert_eq!(r["id"], json!(id), "响应 id 与请求不一致: {r}");
        r
    }

    fn call(&mut self, id: i64, name: &str, args: Value) -> Value {
        self.rpc(id, "tools/call", json!({ "name": name, "arguments": args }))
    }

    fn tool(&mut self, id: i64, name: &str, args: Value) -> Value {
        let r = self.call(id, name, args);
        assert!(!is_tool_error(&r), "工具 {name} 预期成功却报错: {r}");
        tool_payload(&r)
    }

    fn tool_err(&mut self, id: i64, name: &str, args: Value) {
        let r = self.call(id, name, args);
        assert!(is_tool_error(&r), "工具 {name} 预期被拒绝却成功了: {r}");
    }

    fn finish(self) {
        let McpClient { mut child, stdin, stdout } = self;
        drop(stdin);
        drop(stdout);
        let status = child.wait().expect("等待 MCP 退出失败");
        assert!(status.success(), "MCP 退出码非 0: {status}");
    }
}

fn is_tool_error(resp: &Value) -> bool {
    resp.pointer("/result/isError").and_then(Value::as_bool).unwrap_or(false)
}

fn tool_payload(resp: &Value) -> Value {
    let text = resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("缺少工具 text 输出: {resp}"));
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

#[test]
fn mcp_json_rpc_protocol_basics() {
    let db = TempDb::new();
    let input = [
        "{bad json".to_string(),
        String::new(),
        req(1, "initialize", json!({ "protocolVersion": "2025-03-26", "locale": "en-US" })),
        line(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        req(2, "ping", json!({})),
        req(3, "nonexistent/method", json!({})),
        req(4, "tools/list", json!({})),
    ]
    .join("\n")
        + "\n";
    let out = run_mcp(db.path(), Some(("admin", "admin123")), &[], &input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let resps: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 5, "通知与空行不应产生响应: {resps:#?}");
    assert!(resps.iter().any(|r| r["id"].is_null() && r["error"]["code"] == -32700));
    let by_id = |id: i64| resps.iter().find(|r| r["id"] == id).unwrap();

    assert_eq!(by_id(1)["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(by_id(1)["result"]["capabilities"]["tools"]["listChanged"], false);
    assert_eq!(by_id(2)["result"], json!({}));
    assert_eq!(by_id(3)["error"]["code"], -32601);

    let tools = by_id(4)["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19);
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 19);
    for t in tools {
        assert!(t["description"].as_str().unwrap().is_ascii(), "locale=en-US 描述应为英文: {t}");
        assert_eq!(t["inputSchema"]["type"], "object");
    }
}

#[test]
fn mcp_tools_full_lifecycle() {
    let db = TempDb::new();
    let mut m = McpClient::spawn(db.path(), "admin", "admin123", &[]);

    assert_eq!(m.rpc(1, "initialize", json!({ "locale": "zh-CN" }))["result"]["serverInfo"]["name"], "todo4agent");

    assert_eq!(m.tool(10, "app_version", json!({}))["version"], env!("CARGO_PKG_VERSION"));
    assert!(m.tool(11, "app_release", json!({}))["release_url"].as_str().unwrap().contains("github.com/Todo4Agent/Todo4Agent/releases"));
    assert_eq!(m.tool(12, "db_path", json!({}))["path"], db.path().display().to_string());

    let groups = m.tool(13, "group_list", json!({}));
    assert_eq!(groups.as_array().unwrap().len(), 2);
    assert_eq!(groups[0]["name"], "快速清单");
    assert_eq!(groups[1]["name"], "无分组");
    let no_group_id = groups[1]["id"].as_i64().unwrap();

    let g = m.tool(14, "group_create", json!({ "name": "  MCP项目组  ", "description": " 组说明 " }));
    assert_eq!(g["name"], "MCP项目组");
    assert_eq!(g["description"], "组说明");
    let gid = g["id"].as_i64().unwrap();
    m.tool_err(15, "group_create", json!({ "name": "   " }));
    m.tool_err(16, "group_create", json!({ "name": "MCP项目组" }));
    m.tool_err(17, "group_create", json!({}));

    let renamed = m.tool(18, "group_rename", json!({ "id": gid, "name": "MCP项目组2", "description": "改后描述" }));
    assert_eq!(renamed["name"], "MCP项目组2");
    assert_eq!(renamed["description"], "改后描述");
    m.tool_err(19, "group_rename", json!({ "id": gid, "name": "快速清单" }));

    let t1 = m.tool(20, "task_create", json!({ "group_id": gid, "title": " 任务A ", "description": " d ", "due_at": "2026-12-30T00:00:00Z" }));
    assert_eq!(t1["title"], "任务A");
    assert_eq!(t1["description"], "d");
    assert_eq!(t1["due_at"], "2026-12-30T00:00:00Z");
    assert_eq!(t1["status"], "pending");
    let tid1 = t1["id"].as_i64().unwrap();

    let t2 = m.tool(21, "task_create", json!({ "group_id": gid, "title": "任务B" }));
    let tid2 = t2["id"].as_i64().unwrap();
    let tn = m.tool(22, "task_create", json!({ "group_id": no_group_id, "title": "无分组任务" }));
    let tidn = tn["id"].as_i64().unwrap();

    m.tool_err(23, "task_create", json!({ "group_id": 999999, "title": "不存在组" }));
    m.tool_err(24, "task_create", json!({ "group_id": gid, "title": " " }));
    m.tool_err(25, "task_create", json!({ "group_id": "不是数字", "title": "类型错" }));

    // due_at 清空、修改、状态切换与非法参数
    assert!(m.tool(26, "task_update", json!({ "id": tid1, "due_at": null }))["due_at"].is_null());
    assert_eq!(m.tool(27, "task_update", json!({ "id": tid1, "due_at": "2027-01-01T08:00:00Z" }))["due_at"], "2027-01-01T08:00:00Z");
    m.tool_err(28, "task_update", json!({ "id": tid1, "status": "bogus" }));
    m.tool_err(29, "task_update", json!({ "id": tid1, "title": "   " }));
    m.tool_err(30, "task_update", json!({ "id": tid1, "group_id": 999999 }));
    assert_eq!(m.tool(31, "task_complete", json!({ "id": tid1, "done": true }))["status"], "done");
    assert_eq!(m.tool(32, "task_complete", json!({ "id": tid1, "done": false }))["status"], "pending");
    m.tool_err(33, "task_complete", json!({ "id": tid1, "done": "true" }));

    // B4 回归：归档一个其他组任务后，task_list(group_id=gid, include_archived=true) 不得混入别组归档
    assert_eq!(m.tool(34, "task_archive", json!({ "id": tidn })), json!({ "ok": true }));
    m.tool_err(35, "task_archive", json!({ "id": tidn }));
    assert_eq!(m.tool(36, "task_archive", json!({ "id": tid1 })), json!({ "ok": true }));
    let scoped_arch: Vec<Value> = serde_json::from_value(m.tool(37, "task_list", json!({ "group_id": gid, "include_archived": true }))).unwrap();
    assert_eq!(scoped_arch.len(), 2, "应为本组 1 个活跃任务 + 1 个归档任务: {scoped_arch:?}");
    assert!(scoped_arch.iter().all(|t| t["group_id"] == gid));

    let all_arch: Vec<Value> = serde_json::from_value(m.tool(38, "task_list", json!({ "group_id": no_group_id, "include_archived": true }))).unwrap();
    assert_eq!(all_arch.len(), 1);
    assert_eq!(all_arch[0]["id"], tidn);
    assert_eq!(m.tool(39, "task_list", json!({ "group_id": gid })).as_array().unwrap().len(), 1);
    assert_eq!(m.tool(40, "task_unarchive", json!({ "id": tid1 })), json!({ "ok": true }));
    assert_eq!(m.tool(54, "task_update", json!({ "id": tid2, "description": "  更新描述  " }))["description"], "更新描述");

    // 导出 / 导入（同名并入 + 新组新建）
    let doc = m.tool(41, "task_export", json!({}));
    assert_eq!(doc["version"], 1);
    let imp = m.tool(42, "task_import", json!({ "doc": {
        "version": 1,
        "exported_at": "2026-12-24T00:00:00Z",
        "groups": [
            { "name": "MCP项目组2", "tasks": [{ "title": "导入追加", "description": "", "status": "done", "due_at": null }] },
            { "name": "导入新分组", "tasks": [] }
        ]
    } }));
    assert_eq!(imp["groups_merged"], 1);
    assert_eq!(imp["groups_created"], 1);
    assert_eq!(imp["tasks_imported"], 1);
    m.tool_err(43, "task_import", json!({ "doc": { "version": 1, "groups": [] } }));
    m.tool_err(44, "task_import", json!({ "doc": "不是对象" }));

    // 提示词
    assert_eq!(m.tool(45, "prompt_get", json!({}))["is_default"], true);
    assert_eq!(m.tool(46, "prompt_update", json!({ "content": "规范A" }))["is_default"], false);
    assert_eq!(m.tool(47, "prompt_get", json!({}))["content"], "规范A");
    assert_eq!(m.tool(48, "prompt_update", json!({ "content": "   " }))["is_default"], true);

    m.tool_err(49, "nonexistent_tool", json!({}));

    // 改密吊销数据库会话，当前 MCP 连接不受影响
    m.tool_err(50, "user_password", json!({ "old_password": "wrong", "new_password": "admin4567" }));
    m.tool_err(51, "user_password", json!({ "old_password": "admin123", "new_password": "ab" }));
    m.tool(52, "user_password", json!({ "old_password": "admin123", "new_password": "admin4567" }));
    m.tool(53, "group_list", json!({}));
    m.finish();

    {
        let c = Connection::open(db.path()).unwrap();
        let sessions: i64 = c.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(sessions, 0);
    }
    let ok_new = run_mcp(db.path(), Some(("admin", "admin4567")), &[], &format!("{}\n", req(1, "ping", json!({}))));
    assert!(ok_new.status.success());
    let fail_old = run_mcp(db.path(), Some(("admin", "admin123")), &[], "");
    assert_eq!(fail_old.status.code(), Some(1));
}

#[test]
fn mcp_credentials_and_forced_language_env() {
    let db = TempDb::new();
    let seed = run_mcp(db.path(), Some(("admin", "admin123")), &[], "");
    assert!(seed.status.success());

    let no_creds = run_mcp(db.path(), None, &[], "");
    assert_eq!(no_creds.status.code(), Some(1));
    assert!(no_creds.stdout.is_empty());
    assert!(String::from_utf8_lossy(&no_creds.stderr).contains("TODO4AGENT_USERNAME"));

    let en_err = run_mcp(db.path(), Some(("admin", "wrong")), &[("TODO4AGENT_LANG", "en")], "");
    assert_eq!(en_err.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&en_err.stderr).contains("Invalid username or password"));

    // TODO4AGENT_LANG=en 强制英文：即使 initialize 传 zh-CN 也不被覆盖
    let mut m = McpClient::spawn(db.path(), "admin", "admin123", &[("TODO4AGENT_LANG", "en")]);
    m.rpc(1, "initialize", json!({ "locale": "zh-CN" }));
    let tools = m.rpc(2, "tools/list", json!({}))["result"]["tools"].clone();
    assert_eq!(tools[3]["name"], "group_list");
    assert!(tools[3]["description"].as_str().unwrap().is_ascii());
    let err = m.call(3, "group_create", json!({ "name": "快速清单" }));
    assert!(is_tool_error(&err));
    let msg = err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.is_ascii(), "TODO4AGENT_LANG=en 时错误消息应为英文: {msg}");
    m.finish();

    // 未设置环境变量时 initialize locale=en-US 生效
    let mut m2 = McpClient::spawn(db.path(), "admin", "admin123", &[]);
    m2.rpc(1, "initialize", json!({ "locale": "en-US" }));
    let tools = m2.rpc(2, "tools/list", json!({}))["result"]["tools"].clone();
    assert!(tools[3]["description"].as_str().unwrap().is_ascii());
    m2.finish();
}

#[test]
fn mcp_locks_no_group_and_multi_user_isolation() {
    let db = TempDb::new();
    let now = "2026-12-24T00:00:00Z";
    let admin_gid_locked: i64;
    let admin_gid_open: i64;
    let admin_no_group: i64;
    let alice_gid: i64;
    let alice_tid: i64;
    let task_in_locked: i64;
    let archived_in_locked: i64;
    let task_in_open: i64;

    {
        let c = Connection::open(db.path()).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS groups (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                sort_order INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, deleted_at TEXT,
                user_id INTEGER, locked INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT, username TEXT NOT NULL UNIQUE, salt TEXT NOT NULL,
                password_hash TEXT NOT NULL, created_at TEXT NOT NULL, default_password INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS tasks (
                id INTEGER PRIMARY KEY AUTOINCREMENT, group_id INTEGER NOT NULL, title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'pending', due_at TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL, sort_order INTEGER NOT NULL DEFAULT 0,
                deleted_at TEXT, archived_at TEXT);",
        )
        .unwrap();

        // 先让 MCP 打开一次以完成全部建表、迁移和 admin 播种，再预置测试数据
        drop(c);
    }
    let seed = run_mcp(db.path(), Some(("admin", "admin123")), &[], "");
    assert!(seed.status.success());

    {
        let c = Connection::open(db.path()).unwrap();
        let admin_id: i64 = c.query_row("SELECT id FROM users WHERE username='admin'", [], |r| r.get(0)).unwrap();
        c.execute("INSERT INTO groups (name, created_at, user_id, locked) VALUES ('锁定清单', ?1, ?2, 1)", rusqlite::params![now, admin_id]).unwrap();
        admin_gid_locked = c.last_insert_rowid();
        c.execute("INSERT INTO groups (name, created_at, user_id) VALUES ('普通清单', ?1, ?2)", rusqlite::params![now, admin_id]).unwrap();
        admin_gid_open = c.last_insert_rowid();
        admin_no_group = c.query_row("SELECT id FROM groups WHERE user_id=?1 AND name='无分组'", [admin_id], |r| r.get(0)).unwrap();

        c.execute("INSERT INTO tasks (group_id, title, created_at, updated_at) VALUES (?1, '锁内任务', ?2, ?2)", rusqlite::params![admin_gid_locked, now]).unwrap();
        task_in_locked = c.last_insert_rowid();
        c.execute("INSERT INTO tasks (group_id, title, archived_at, created_at, updated_at) VALUES (?1, '锁内归档', ?2, ?2, ?2)", rusqlite::params![admin_gid_locked, now]).unwrap();
        archived_in_locked = c.last_insert_rowid();
        c.execute("INSERT INTO tasks (group_id, title, created_at, updated_at) VALUES (?1, '普通任务', ?2, ?2)", rusqlite::params![admin_gid_open, now]).unwrap();
        task_in_open = c.last_insert_rowid();

        // 预置用户 alice（固定 1000 轮 PBKDF2 哈希，对应密码 pass1234）与她的分组和任务
        let alice_hash = "pbkdf2$1000$00112233445566778899aabbccddeeff$0519e08d2dd5697724afb4da486b334a6d51e2be8102fc83518ea6f151b65fab";
        c.execute(
            "INSERT INTO users (username, salt, password_hash, created_at) VALUES ('alice', '00112233445566778899aabbccddeeff', ?1, ?2)",
            rusqlite::params![alice_hash, now],
        ).unwrap();
        let alice_uid = c.last_insert_rowid();
        c.execute("INSERT INTO groups (name, sort_order, created_at, user_id) VALUES ('Alice组', 0, ?1, ?2)", rusqlite::params![now, alice_uid]).unwrap();
        alice_gid = c.last_insert_rowid();
        c.execute("INSERT INTO tasks (group_id, title, created_at, updated_at) VALUES (?1, 'Alice的任务', ?2, ?2)", rusqlite::params![alice_gid, now]).unwrap();
        alice_tid = c.last_insert_rowid();
    }

    let mut m = McpClient::spawn(db.path(), "admin", "admin123", &[]);
    m.tool_err(1, "task_create", json!({ "group_id": admin_gid_locked, "title": "写不进" }));
    m.tool_err(2, "group_rename", json!({ "id": admin_gid_locked, "name": "改名" }));
    m.tool_err(3, "group_delete", json!({ "id": admin_gid_locked }));
    m.tool_err(4, "task_update", json!({ "id": task_in_locked, "title": "改不了" }));
    m.tool_err(5, "task_complete", json!({ "id": task_in_locked, "done": true }));
    m.tool_err(6, "task_unarchive", json!({ "id": archived_in_locked }));
    m.tool_err(7, "task_delete", json!({ "id": task_in_locked }));
    m.tool_err(8, "task_update", json!({ "id": task_in_open, "group_id": admin_gid_locked }));

    // 导入文档含任一锁定组时整体原子拒绝（文档中的新组也不能落库）
    m.tool_err(9, "task_import", json!({ "doc": {
        "version": 1,
        "exported_at": "2026-12-24T00:00:00Z",
        "groups": [
            { "name": "本不该导入的新组", "tasks": [] },
            { "name": "锁定清单", "tasks": [{ "title": "塞入锁组", "description": "", "status": "pending", "due_at": null }] }
        ]
    } }));

    // 读取不受锁定影响；未锁定组可正常编辑
    let gl = m.tool(10, "group_list", json!({}));
    assert_eq!(gl.as_array().unwrap().len(), 4);
    assert_eq!(m.tool(11, "task_list", json!({ "group_id": admin_gid_locked })).as_array().unwrap().len(), 1);
    m.tool(12, "task_create", json!({ "group_id": admin_gid_open, "title": "可写" }));

    // 系统分组不可改名 / 删除
    m.tool_err(13, "group_rename", json!({ "id": admin_no_group, "name": "XX" }));
    m.tool_err(14, "group_delete", json!({ "id": admin_no_group }));

    // 跨用户隔离与合法移动
    m.tool_err(15, "task_update", json!({ "id": alice_tid, "title": "偷改" }));
    m.tool_err(16, "task_update", json!({ "id": task_in_open, "group_id": alice_gid, "title": "越界" }));
    assert_eq!(m.tool(17, "task_update", json!({ "id": task_in_open, "group_id": admin_no_group }))["group_id"], admin_no_group);
    m.finish();

    // alice 凭自己的凭据登录 MCP，只看到并操作自己的空间（无分组在启动时自动补齐）
    let mut ma = McpClient::spawn(db.path(), "alice", "pass1234", &[]);
    let agroups = ma.tool(1, "group_list", json!({}));
    let agroups_arr = agroups.as_array().unwrap();
    assert_eq!(agroups_arr.len(), 2);
    assert!(agroups_arr.iter().any(|g| g["name"] == "Alice组"));
    assert!(agroups_arr.iter().any(|g| g["name"] == "无分组"));
    let atasks = ma.tool(2, "task_list", json!({}));
    assert_eq!(atasks.as_array().unwrap().len(), 1);
    assert_eq!(atasks[0]["title"], "Alice的任务");
    ma.finish();

    let c = Connection::open(db.path()).unwrap();
    let alice_title: String = c.query_row("SELECT title FROM tasks WHERE id = ?1", [alice_tid], |r| r.get(0)).unwrap();
    assert_eq!(alice_title, "Alice的任务");
    let (open_group, open_title): (i64, String) = c.query_row("SELECT group_id, title FROM tasks WHERE id = ?1", [task_in_open], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(open_group, admin_no_group);
    assert_eq!(open_title, "普通任务");
    let count_partial: i64 = c.query_row("SELECT COUNT(*) FROM groups WHERE name = '本不该导入的新组'", [], |r| r.get(0)).unwrap();
    assert_eq!(count_partial, 0);
    let locked_cnt: i64 = c.query_row("SELECT COUNT(*) FROM tasks WHERE group_id = ?1", [admin_gid_locked], |r| r.get(0)).unwrap();
    assert_eq!(locked_cnt, 2);
}
