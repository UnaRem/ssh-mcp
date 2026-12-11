//! 通过真实 MCP stdio 接缝验证 `terminal_exec`。
//!
//! 集成用例需要靶机环境变量；缺省时整组打印说明并跳过，契约用例不依赖网络。
//! 每次启动一个独立的桥进程，并把它指向隔离的 known_hosts / ssh config 文件。

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestTarget {
    host: String,
    user: String,
    password: String,
}

impl TestTarget {
    fn spec(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

fn test_target() -> Option<TestTarget> {
    let host = std::env::var("SSH_BRIDGE_TEST_HOST").ok();
    let user = std::env::var("SSH_BRIDGE_TEST_USER").ok();
    let password = std::env::var("SSH_BRIDGE_TEST_PASSWORD").ok();
    match (host, user, password) {
        (Some(host), Some(user), Some(password)) => Some(TestTarget {
            host,
            user,
            password,
        }),
        _ => {
            eprintln!(
                "跳过集成用例：需要同时设置 SSH_BRIDGE_TEST_HOST、SSH_BRIDGE_TEST_USER、SSH_BRIDGE_TEST_PASSWORD"
            );
            None
        }
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    work_dir: PathBuf,
}

impl Mcp {
    fn start(password: &str) -> Self {
        Self::start_with_known_hosts(password, None)
    }

    fn start_with_known_hosts(password: &str, known_hosts_entry: Option<&str>) -> Self {
        let work_dir = std::env::temp_dir().join(format!(
            "ssh-bridge-mcp-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&work_dir).expect("创建测试临时目录");
        let known_hosts = work_dir.join("ssh_bridge_known_hosts");
        let ssh_config = work_dir.join("ssh_config_missing");
        if let Some(entry) = known_hosts_entry {
            std::fs::write(&known_hosts, entry).expect("预置 known_hosts");
        }

        let mut command = Command::new(env!("CARGO_BIN_EXE_ssh-bridge"));
        command
            .env("SSH_BRIDGE_PASSWORD", password)
            .env("SSH_BRIDGE_KNOWN_HOSTS", &known_hosts)
            .env("SSH_BRIDGE_SSH_CONFIG", &ssh_config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().expect("启动 ssh-bridge 子进程");
        let stdin = child.stdin.take().expect("取到子进程 stdin");
        let stdout = child.stdout.take().expect("取到子进程 stdout");
        let (sender, lines) = channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            child,
            stdin,
            lines,
            next_id: 1,
            work_dir,
        }
    }

    fn initialize(&mut self) {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "ssh-bridge-test", "version": "0" }
            }),
        );
        assert!(
            response.get("result").is_some(),
            "initialize 失败：{response}"
        );
        self.notify("notifications/initialized", json!({}));
    }

    fn list_tools(&mut self) -> Value {
        let response = self.request("tools/list", json!({}));
        assert!(
            response.get("error").is_none(),
            "tools/list 失败：{response}"
        );
        response
            .get("result")
            .cloned()
            .expect("tools/list 应有 result")
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call 返回协议错误：{response}"))
    }

    fn exec(&mut self, host: &str, command: &str, timeout_ms: Option<u64>) -> Value {
        let mut arguments = json!({ "host": host, "command": command });
        if let Some(timeout_ms) = timeout_ms {
            arguments["timeout_ms"] = json!(timeout_ms);
        }
        self.call("terminal_exec", arguments)
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{message}").expect("写入 MCP 请求");
        self.stdin.flush().expect("刷新 MCP stdin");

        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|error| panic!("等待 {method} 响应超时：{error}"));
            let value: Value = serde_json::from_str(&line).expect("MCP 输出不是合法 JSON");
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{message}").expect("写入 MCP 通知");
        self.stdin.flush().expect("刷新 MCP stdin");
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.work_dir);
    }
}

fn structured(result: &Value) -> &Value {
    result
        .get("structuredContent")
        .unwrap_or_else(|| panic!("结果缺少 structuredContent：{result}"))
}

fn assert_not_error(result: &Value) {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(!is_error, "命令层结果不应是工具错误：{result}");
}

#[test]
fn tool_contract_is_served_over_stdio() {
    let mut mcp = Mcp::start("unused");
    mcp.initialize();

    let result = mcp.list_tools();
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools/list 应返回 tools 数组");
    let mut names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["terminal_exec"], "工具名集合被锁死");

    let schema = tools[0].get("inputSchema").expect("工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(parameter_names, ["command", "host", "timeout_ms"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "未知参数必须在 schema 层被拒绝"
    );
}

#[test]
fn unknown_parameter_is_rejected_and_unknown_host_lists_aliases() {
    let mut mcp = Mcp::start("unused");
    mcp.initialize();

    let rejected = mcp.call(
        "terminal_exec",
        json!({
            "host": "127.0.0.1",
            "command": "true",
            "timeout_ms": 10,
            "unexpected": true
        }),
    );
    assert_eq!(
        rejected.get("isError").and_then(Value::as_bool),
        Some(true),
        "未知参数必须被拒绝：{rejected}"
    );

    let unknown = mcp.exec("definitely-not-a-known-host", "true", None);
    assert_eq!(
        unknown.get("isError").and_then(Value::as_bool),
        Some(true),
        "未知主机必须是工具错误：{unknown}"
    );
    let payload = structured(&unknown);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("unknown_host")
    );
    assert!(
        payload.get("hosts").and_then(Value::as_array).is_some(),
        "未知主机应返回可用别名清单：{payload}"
    );
}

fn known_hosts_label(host: &str) -> String {
    if host.starts_with('[') {
        return host.to_string();
    }
    match host.rsplit_once(':') {
        Some((hostname, port)) if !hostname.contains(':') => format!("[{hostname}]:{port}"),
        _ => host.to_string(),
    }
}

#[test]
fn host_key_mismatch_reports_fingerprint_and_recorded_entry() {
    let Some(target) = test_target() else {
        return;
    };
    let label = known_hosts_label(&target.host);
    let recorded = format!("{label} SHA256:definitely-not-the-server-key\n");
    let mut mcp = Mcp::start_with_known_hosts(&target.password, Some(&recorded));
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "true", None);
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "host key 冲突必须是工具错误：{result}"
    );
    let payload = structured(&result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("host_key_mismatch")
    );
    let fingerprint = payload
        .get("fingerprint")
        .and_then(Value::as_str)
        .expect("冲突结果应回报服务器指纹");
    assert!(
        fingerprint.starts_with("SHA256:"),
        "指纹格式：{fingerprint}"
    );
    let recorded_entries = payload
        .get("recorded")
        .and_then(Value::as_array)
        .expect("冲突结果应回报已记录条目");
    assert!(
        recorded_entries
            .iter()
            .any(|entry| entry.as_str() == Some("SHA256:definitely-not-the-server-key")),
        "已记录条目应原样带回：{recorded_entries:?}"
    );
    assert!(
        payload.get("known_hosts_file").is_some(),
        "应说明指纹文件位置：{payload}"
    );
}

#[test]
fn echo_returns_exit_zero_and_stdout() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "printf 'hello-from-bridge\\n'", None);
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("last_exit_code"), Some(&json!(0)));
    assert_eq!(
        payload.get("stdout").and_then(Value::as_str),
        Some("hello-from-bridge\n")
    );
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    assert_eq!(
        payload.get("connection").and_then(Value::as_str),
        Some("new")
    );
}

#[test]
fn nonzero_exit_is_data_not_tool_error() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "exit 7", None);
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("last_exit_code"), Some(&json!(7)));
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
}

#[test]
fn timeout_returns_partial_output_and_does_not_claim_termination() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let started = Instant::now();
    let result = mcp.exec(
        &target.spec(),
        "printf 'before-timeout\\n'; sleep 6",
        Some(3000),
    );
    let elapsed = started.elapsed();
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("timed_out"), Some(&json!(true)));
    assert_eq!(payload.get("timeout_ms"), Some(&json!(3000)));
    assert_eq!(payload.get("timeout_ms_requested"), Some(&json!(3000)));
    assert_eq!(payload.get("timeout_capped"), Some(&json!(false)));
    let stdout = payload
        .get("stdout")
        .and_then(Value::as_str)
        .expect("超时结果应带回已到达输出");
    assert!(
        stdout.contains("before-timeout"),
        "超时前的输出不能丢：{stdout:?}"
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "桥应在 3000ms 后停止等待，实际 {elapsed:?}"
    );
    let message = serde_json::to_string(payload).expect("结果可序列化");
    assert!(
        !message.contains("已终止") && !message.contains("terminated"),
        "返回体不得声称命令被终止"
    );
}

#[test]
fn oversized_timeout_is_capped_and_reported() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "printf 'ok\\n'", Some(9000));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("timeout_ms"), Some(&json!(5000)));
    assert_eq!(payload.get("timeout_ms_requested"), Some(&json!(9000)));
    assert_eq!(payload.get("timeout_capped"), Some(&json!(true)));
}

#[test]
fn second_call_reuses_the_same_connection() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let first = mcp.exec(&target.spec(), "printf 'first\\n'", None);
    assert_not_error(&first);
    let first_payload = structured(&first);
    assert_eq!(
        first_payload.get("connection").and_then(Value::as_str),
        Some("new")
    );

    let second = mcp.exec(&target.spec(), "printf 'second\\n'", None);
    assert_not_error(&second);
    let second_payload = structured(&second);
    assert_eq!(
        second_payload.get("connection").and_then(Value::as_str),
        Some("reused"),
        "同一进程内同一 user@host:port 必须复用连接：{second_payload}"
    );
}

#[test]
fn stdout_and_stderr_are_separate() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(
        &target.spec(),
        "printf 'out-line\\n'; printf 'err-line\\n' >&2",
        None,
    );
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(
        payload.get("stdout").and_then(Value::as_str),
        Some("out-line\n")
    );
    assert_eq!(
        payload.get("stderr").and_then(Value::as_str),
        Some("err-line\n")
    );
}
