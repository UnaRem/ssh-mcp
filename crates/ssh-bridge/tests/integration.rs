//! 通过真实 MCP stdio 接缝验证 `terminal_exec`、`terminal_screen` 与 `terminal_wait`。
//!
//! 集成用例需要靶机环境变量；缺省时整组打印说明并跳过，契约用例不依赖网络。
//! 每次启动一个独立的桥进程，并把它指向隔离的 known_hosts / ssh config 文件。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static NETWORK_SLOT: OnceLock<Mutex<()>> = OnceLock::new();

/// 靶机（WSL 里的 sshd）默认 MaxStartups 很低：十几个测试进程同时握手会被随机重置。
/// 集成用例按进程串行，避免把靶机的连接限流误判成桥的缺陷。
fn network_slot() -> MutexGuard<'static, ()> {
    NETWORK_SLOT
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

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

/// 生成给别名使用的 ssh config；`HostName` 只放主机，端口必须单独写在 `Port`。
fn alias_ssh_config(alias: &str, target: &TestTarget) -> String {
    let resolved = ssh_bridge::config::SshConfig::parse("")
        .resolve(&target.spec())
        .expect("测试目标应能解析为主机与端口");
    format!(
        "Host {alias}\n  HostName {}\n  User {}\n  Port {}\n",
        resolved.host, resolved.user, resolved.port
    )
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
    /// 并发请求时先到达的响应，按 json-rpc id 暂存，稍后再取。
    pending: HashMap<u64, Value>,
    work_dir: PathBuf,
    /// 子进程的审计文件位置（经 SSH_BRIDGE_AUDIT 注入临时目录，不污染 home）。
    audit_path: PathBuf,
    /// 子进程读取的 ssh config 路径（经 SSH_BRIDGE_SSH_CONFIG 注入临时目录）。
    ssh_config_path: PathBuf,
    /// 靶机连接串行槽，随 MCP 进程一起释放。
    _network: MutexGuard<'static, ()>,
}

impl Mcp {
    fn start(password: &str) -> Self {
        Self::start_with(password, None, None)
    }

    fn start_with_known_hosts(password: &str, known_hosts_entry: Option<&str>) -> Self {
        Self::start_with(password, known_hosts_entry, None)
    }

    /// 用自定义策略配置启动。`None` 时 `SSH_BRIDGE_CONFIG` 指向一个不存在的路径，
    /// 保证用例不受开发机 `~/.ssh_bridge/config.toml` 的影响。
    fn start_with_policy(password: &str, policy_config: Option<&str>) -> Self {
        Self::start_with(password, None, policy_config)
    }

    fn start_with(
        password: &str,
        known_hosts_entry: Option<&str>,
        policy_config: Option<&str>,
    ) -> Self {
        Self::start_full(
            password,
            known_hosts_entry,
            policy_config,
            None,
            None,
            None,
            None,
        )
    }

    /// 用自定义本地凭据文件启动（验证 sudo 注入的开关与口令）。
    fn start_with_credentials(password: &str, credentials: &str) -> Self {
        Self::start_full(password, None, None, None, None, None, Some(credentials))
    }

    /// 用指定 Web 观察页端口启动（`None` 使用系统分配的端口，避免用例互相抢占 9527）。
    fn start_with_web_port(password: &str, web_port: Option<u16>) -> Self {
        Self::start_full(password, None, None, None, None, web_port, None)
    }

    /// 用自定义审计路径启动（验证写失败不阻断调用）。
    fn start_with_audit(password: &str, audit_path: PathBuf) -> Self {
        Self::start_full(password, None, None, Some(audit_path), None, None, None)
    }

    /// 用自定义策略配置启动，并把回看落盘目录注入临时目录。
    fn start_with_scrollback(
        password: &str,
        policy_config: Option<&str>,
        spill_dir: PathBuf,
    ) -> Self {
        Self::start_full(
            password,
            None,
            policy_config,
            None,
            Some(spill_dir),
            None,
            None,
        )
    }

    /// 审计文件固定落在工作目录里，避免用例写到用户 home。
    fn audit_path(&self) -> &std::path::Path {
        &self.audit_path
    }

    fn ssh_config_path(&self) -> &std::path::Path {
        &self.ssh_config_path
    }

    fn start_full(
        password: &str,
        known_hosts_entry: Option<&str>,
        policy_config: Option<&str>,
        audit_path: Option<PathBuf>,
        spill_dir: Option<PathBuf>,
        web_port: Option<u16>,
        credentials: Option<&str>,
    ) -> Self {
        let network = network_slot();
        let work_dir = std::env::temp_dir().join(format!(
            "ssh-bridge-mcp-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&work_dir).expect("创建测试临时目录");
        let audit_path = audit_path.unwrap_or_else(|| work_dir.join("audit.jsonl"));
        let known_hosts = work_dir.join("ssh_bridge_known_hosts");
        if let Some(entry) = known_hosts_entry {
            std::fs::write(&known_hosts, entry).expect("预置 known_hosts");
        }
        let ssh_config = work_dir.join("ssh_config_missing");
        let policy_config_path = work_dir.join("policy.toml");
        let policy_config_path = match policy_config {
            Some(content) => {
                std::fs::write(&policy_config_path, content).expect("写入策略配置");
                policy_config_path
            }
            None => work_dir.join("policy_missing.toml"),
        };
        let credentials_path = work_dir.join("credentials.toml");
        let credentials_path = match credentials {
            Some(content) => {
                std::fs::write(&credentials_path, content).expect("写入本地凭据");
                credentials_path
            }
            None => work_dir.join("credentials_missing.toml"),
        };

        let mut command = Command::new(env!("CARGO_BIN_EXE_ssh-bridge"));
        // 隔离开发机的按主机口令与本地凭据文件，避免测试被宿主环境污染。
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("SSH_BRIDGE_PASSWORD_") {
                command.env_remove(key);
            }
        }
        if let Some(spill_dir) = spill_dir {
            command.env("SSH_BRIDGE_SCROLLBACK_DIR", spill_dir);
        }
        // 每来个桥进程都开一个观察页：用 0 让系统分配随机端口，避免测试间抢 9527。
        command.env("SSH_BRIDGE_WEB_PORT", web_port.unwrap_or(0).to_string());
        command
            .env("SSH_BRIDGE_PASSWORD", password)
            .env("SSH_BRIDGE_KNOWN_HOSTS", &known_hosts)
            .env("SSH_BRIDGE_SSH_CONFIG", &ssh_config)
            .env("SSH_BRIDGE_CONFIG", &policy_config_path)
            .env("SSH_BRIDGE_AUDIT", &audit_path)
            .env("SSH_BRIDGE_LOCAL_CONFIG", &credentials_path)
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
            pending: HashMap::new(),
            work_dir,
            audit_path,
            ssh_config_path: ssh_config,
            _network: network,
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
        self.exec_on(host, None, command, timeout_ms)
    }

    /// 在指定终端上执行；`terminal` 为 None 时落到默认终端。
    fn exec_on(
        &mut self,
        host: &str,
        terminal: Option<&str>,
        command: &str,
        timeout_ms: Option<u64>,
    ) -> Value {
        let mut arguments = json!({ "host": host, "command": command });
        if let Some(terminal) = terminal {
            arguments["terminal"] = json!(terminal);
        }
        if let Some(timeout_ms) = timeout_ms {
            arguments["timeout_ms"] = json!(timeout_ms);
        }
        self.call("terminal_exec", arguments)
    }

    /// 调 `terminal` 工具：op 决定哪些可选参数有意义。
    fn manage(
        &mut self,
        host: &str,
        op: &str,
        label: Option<&str>,
        terminal: Option<&str>,
    ) -> Value {
        let mut arguments = json!({ "host": host, "op": op });
        if let Some(label) = label {
            arguments["label"] = json!(label);
        }
        if let Some(terminal) = terminal {
            arguments["terminal"] = json!(terminal);
        }
        self.call("terminal", arguments)
    }

    /// 调 `terminal_screen`；不带的参数就不出现在请求里。
    fn screen(
        &mut self,
        host: &str,
        terminal: Option<&str>,
        since_cursor: Option<u64>,
        lines: Option<usize>,
    ) -> Value {
        let mut arguments = json!({ "host": host });
        if let Some(terminal) = terminal {
            arguments["terminal"] = json!(terminal);
        }
        if let Some(since_cursor) = since_cursor {
            arguments["since_cursor"] = json!(since_cursor);
        }
        if let Some(lines) = lines {
            arguments["lines"] = json!(lines);
        }
        self.call("terminal_screen", arguments)
    }

    /// 调 `terminal_input`；参数形状由调用方决定（data / keys 二选一）。
    fn input(&mut self, host: &str, terminal: Option<&str>, arguments: Value) -> Value {
        let mut arguments = match arguments {
            Value::Object(map) => map,
            other => panic!("terminal_input 参数必须是对象：{other}"),
        };
        arguments.insert("host".to_string(), json!(host));
        if let Some(terminal) = terminal {
            arguments.insert("terminal".to_string(), json!(terminal));
        }
        self.call("terminal_input", Value::Object(arguments))
    }

    /// 调 `transfer`：参数形状由调用方决定。
    fn transfer(&mut self, arguments: Value) -> Value {
        self.call("transfer", arguments)
    }

    /// 调 `terminal_wait`；不带的参数就不出现在请求里。
    fn wait(
        &mut self,
        host: &str,
        terminal: Option<&str>,
        kind: &str,
        arg: Option<&str>,
        quiet_ms: Option<u64>,
        timeout_ms: Option<u64>,
    ) -> Value {
        let id = self.send_wait(host, terminal, kind, arg, quiet_ms, timeout_ms);
        self.await_call(id)
    }

    /// 发出一次 `terminal_wait` 但不等待响应，用于并发场景。
    fn send_wait(
        &mut self,
        host: &str,
        terminal: Option<&str>,
        kind: &str,
        arg: Option<&str>,
        quiet_ms: Option<u64>,
        timeout_ms: Option<u64>,
    ) -> u64 {
        let mut arguments = json!({ "host": host, "kind": kind });
        if let Some(terminal) = terminal {
            arguments["terminal"] = json!(terminal);
        }
        if let Some(arg) = arg {
            arguments["arg"] = json!(arg);
        }
        if let Some(quiet_ms) = quiet_ms {
            arguments["quiet_ms"] = json!(quiet_ms);
        }
        if let Some(timeout_ms) = timeout_ms {
            arguments["timeout_ms"] = json!(timeout_ms);
        }
        self.send_call("terminal_wait", arguments)
    }

    /// 发出一次工具调用但不等待响应；响应由 `await_response` 取。
    fn send_call(&mut self, name: &str, arguments: Value) -> u64 {
        self.send_request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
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
        id
    }

    /// 取指定 id 的响应；中间先到的其它响应暂存，之后按 id 取回。
    fn await_response(&mut self, id: u64) -> Value {
        if let Some(value) = self.pending.remove(&id) {
            return value;
        }
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|error| panic!("等待 id={id} 的响应超时：{error}"));
            let value: Value = serde_json::from_str(&line).expect("MCP 输出不是合法 JSON");
            match value.get("id").and_then(Value::as_u64) {
                Some(other) if other == id => return value,
                Some(other) => {
                    self.pending.insert(other, value);
                }
                // 通知（如日志）没有 id，忽略。
                None => {}
            }
        }
    }

    /// 取指定工具调用的 `result` 字段；协议层错误直接暴露。
    fn await_call(&mut self, id: u64) -> Value {
        let response = self.await_response(id);
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call 返回协议错误：{response}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        self.await_response(id)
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

/// 用未知主机拿到当前可用别名清单；按当前实现，别名只来自 ssh config。
fn unknown_host_aliases(mcp: &mut Mcp, host: &str) -> Vec<String> {
    let result = mcp.exec(host, "true", None);
    let payload = structured(&result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("unknown_host"),
        "未知主机必须返回 unknown_host：{payload}"
    );
    payload
        .get("hosts")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("unknown_host 应附带别名清单：{payload}"))
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

#[test]
fn ssh_config_change_is_visible_without_restart() {
    let mut mcp = Mcp::start("unused");
    mcp.initialize();
    assert!(unknown_host_aliases(&mut mcp, "missing").is_empty());

    // 同一个 MCP 进程运行期间：先写入配置，再追加新主机，两次都应立即生效。
    let path = mcp.ssh_config_path().to_path_buf();
    std::fs::write(&path, "Host alpha\n  HostName 127.0.0.1\n  Port 1\n").expect("写入 ssh config");
    assert_eq!(unknown_host_aliases(&mut mcp, "missing"), ["alpha"]);

    std::fs::write(
        &path,
        "Host alpha\n  HostName 127.0.0.1\n  Port 1\n\nHost beta\n  HostName 127.0.0.1\n  Port 1\n",
    )
    .expect("改写 ssh config");
    assert_eq!(unknown_host_aliases(&mut mcp, "missing"), ["alpha", "beta"]);
}

/// 同一连接键换别名调用时，凭据必须按本次调用的别名解析，不能沿用第一次调用的 Target。
#[test]
fn alias_ssh_config_separates_host_and_port() {
    let target = TestTarget {
        host: "127.0.0.1:2222".to_string(),
        user: "bridge".to_string(),
        password: "unused".to_string(),
    };
    let config = alias_ssh_config("omp_cred_probe", &target);
    let resolved = ssh_bridge::config::SshConfig::parse(&config)
        .resolve("omp_cred_probe")
        .expect("别名应可解析");
    assert_eq!(resolved.host, "127.0.0.1", "config:\n{config}");
    assert_eq!(resolved.port, 2222, "config:\n{config}");
    assert_eq!(resolved.user, "bridge");
}

#[test]
fn alias_call_after_different_spec_uses_its_own_credentials() {
    let Some(target) = test_target() else {
        return;
    };
    let alias = "omp_cred_probe";
    let credentials = format!("[hosts.{alias}]\npassword = \"{}\"\n", target.password);
    // 全局口令留空，逼密码认证只走本地凭据文件里的别名条目。
    let mut mcp = Mcp::start_with_credentials("", &credentials);
    mcp.initialize();
    std::fs::write(mcp.ssh_config_path(), alias_ssh_config(alias, &target))
        .expect("写入 ssh config");

    // 先用 user@host 调用同一目标：按连接键建立主机条目，但找不到该写法的口令而失败。
    let failed = mcp.exec(&target.spec(), "echo POISON", Some(5000));
    let payload = structured(&failed);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("auth_failed"),
        "首次 user@host 调用应因缺少口令失败：{payload}"
    );

    // 再按别名调用：必须按本次别名取到口令并成功，而不是复用上一次缓存的 Target。
    let ok = mcp.exec(alias, "echo ALIAS_OK", Some(5000));
    assert_ok(&ok);
    assert_eq!(stdout_of(&ok), "ALIAS_OK\n");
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
    assert_eq!(
        names,
        [
            "terminal",
            "terminal_exec",
            "terminal_input",
            "terminal_screen",
            "terminal_wait",
            "transfer"
        ],
        "工具名集合被锁死"
    );

    let exec = tool_by_name(tools, "terminal_exec");
    let schema = exec.get("inputSchema").expect("工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(
        parameter_names,
        ["command", "host", "terminal", "timeout_ms"]
    );
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["command", "host"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "未知参数必须在 schema 层被拒绝"
    );

    let terminal = tool_by_name(tools, "terminal");
    let schema = terminal
        .get("inputSchema")
        .expect("terminal 工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("terminal inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(parameter_names, ["host", "label", "op", "terminal"]);
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("terminal inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["host", "op"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "未知参数必须在 schema 层被拒绝"
    );

    let screen = tool_by_name(tools, "terminal_screen");
    let schema = screen
        .get("inputSchema")
        .expect("terminal_screen 工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("terminal_screen inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(
        parameter_names,
        ["host", "lines", "since_cursor", "terminal"]
    );
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("terminal_screen inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["host"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "未知参数必须在 schema 层被拒绝"
    );

    let wait = tool_by_name(tools, "terminal_wait");
    let schema = wait
        .get("inputSchema")
        .expect("terminal_wait 工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("terminal_wait inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(
        parameter_names,
        ["arg", "host", "kind", "quiet_ms", "terminal", "timeout_ms"]
    );
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("terminal_wait inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["host", "kind"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "未知参数必须在 schema 层被拒绝"
    );
    let kind = properties.get("kind").expect("terminal_wait 应有 kind");
    let mut kinds: Vec<&str> = kind
        .get("oneOf")
        .and_then(Value::as_array)
        .expect("kind 应是 oneOf 枚举")
        .iter()
        .filter_map(|variant| variant.get("const").and_then(Value::as_str))
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["exit", "idle", "pattern"]);

    let input = tool_by_name(tools, "terminal_input");
    let schema = input
        .get("inputSchema")
        .expect("terminal_input 工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("terminal_input inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(parameter_names, ["data", "host", "keys", "terminal"]);
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("terminal_input inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["host"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "terminal_input 的未知参数必须在 schema 层被拒绝"
    );
    let shapes = schema
        .get("oneOf")
        .and_then(Value::as_array)
        .expect("terminal_input 应声明 data 与 keys 二选一");
    assert_eq!(shapes.len(), 2, "data 与 keys 必须互斥：{shapes:?}");
    let keys = properties.get("keys").expect("terminal_input 应有 keys");
    assert_eq!(keys.get("maxItems"), Some(&json!(8)));
    assert_eq!(keys.get("minItems"), Some(&json!(1)));
    let mut variants: Vec<&str> = keys
        .get("items")
        .and_then(|items| items.get("oneOf"))
        .and_then(Value::as_array)
        .expect("keys 应是 oneOf 枚举")
        .iter()
        .filter_map(|variant| variant.get("const").and_then(Value::as_str))
        .collect();
    variants.sort_unstable();
    assert_eq!(variants, ["ctrl-c", "ctrl-d"]);

    let transfer = tool_by_name(tools, "transfer");
    let schema = transfer
        .get("inputSchema")
        .expect("transfer 工具应带 inputSchema");
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("transfer inputSchema 应有 properties");
    let mut parameter_names: Vec<&str> = properties.keys().map(String::as_str).collect();
    parameter_names.sort_unstable();
    assert_eq!(
        parameter_names,
        ["entries", "host", "local", "op", "overwrite", "remote"]
    );
    let mut required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .expect("transfer inputSchema 应有 required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["host"]);
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "transfer 的未知参数必须在 schema 层被拒绝"
    );
    let shapes = schema
        .get("oneOf")
        .and_then(Value::as_array)
        .expect("transfer 应声明两种互斥形状");
    assert_eq!(shapes.len(), 2, "entries[] 与扁平形必须二选一：{shapes:?}");
    let entries_schema = properties.get("entries").expect("transfer 应有 entries");
    assert_eq!(entries_schema.get("maxItems"), Some(&json!(32)));
    assert_eq!(entries_schema.get("minItems"), Some(&json!(1)));
    let item = entries_schema
        .get("items")
        .expect("entries.items 应有 schema");
    let mut item_required: Vec<&str> = item
        .get("required")
        .and_then(Value::as_array)
        .expect("每个条目都应要求 op/local/remote")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    item_required.sort_unstable();
    assert_eq!(item_required, ["local", "op", "remote"]);
    assert_eq!(
        item.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "条目里的未知字段必须在 schema 层被拒绝"
    );
}

fn tool_by_name<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| panic!("tools/list 缺少工具 {name}"))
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

    let rejected = mcp.call(
        "terminal",
        json!({
            "host": "127.0.0.1",
            "op": "list",
            "unexpected": true
        }),
    );
    assert_eq!(
        rejected.get("isError").and_then(Value::as_bool),
        Some(true),
        "terminal 的未知参数必须被拒绝：{rejected}"
    );

    let rejected = mcp.call(
        "terminal_screen",
        json!({
            "host": "127.0.0.1",
            "unexpected": true
        }),
    );
    assert_eq!(
        rejected.get("isError").and_then(Value::as_bool),
        Some(true),
        "terminal_screen 的未知参数必须被拒绝：{rejected}"
    );

    let rejected = mcp.call(
        "terminal_wait",
        json!({
            "host": "127.0.0.1",
            "kind": "idle",
            "unexpected": true
        }),
    );
    assert_eq!(
        rejected.get("isError").and_then(Value::as_bool),
        Some(true),
        "terminal_wait 的未知参数必须被拒绝：{rejected}"
    );
}

/// 认证失败路径：返回体、错误文本与 attempted_methods 都不得出现口令原串。
#[test]
fn auth_failure_never_echoes_the_password() {
    let Some(target) = test_target() else {
        return;
    };
    let wrong = format!(
        "wrong-password-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    );
    let mut mcp = Mcp::start(&wrong);
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "true", None);
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "错误口令应返回工具错误：{result}"
    );
    let payload = structured(&result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("auth_failed"),
        "错误口令应返回 auth_failed：{payload}"
    );
    assert_eq!(
        payload.get("user").and_then(Value::as_str),
        Some(target.user.as_str()),
        "错误体应带用户：{payload}"
    );
    let methods = payload
        .get("attempted_methods")
        .and_then(Value::as_array)
        .expect("错误体应带 attempted_methods");
    assert!(!methods.is_empty(), "attempted_methods 不应为空：{payload}");

    let rendered = serde_json::to_string(&result).expect("结果应可序列化");
    assert!(!rendered.contains(&wrong), "返回体不得出现口令：{rendered}");
    assert!(
        !payload.to_string().contains(&wrong),
        "错误文本不得出现口令：{payload}"
    );
}

/// 取 `structuredContent` 里的 stdout。
fn stdout_of(result: &Value) -> &str {
    structured(result)
        .get("stdout")
        .and_then(Value::as_str)
        .expect("结果应带 stdout")
}

fn assert_ok(result: &Value) {
    assert_not_error(result);
    assert_eq!(
        structured(result).get("ok").and_then(Value::as_bool),
        Some(true),
        "结果应标记 ok：{result}"
    );
}

/// 执行 create 并取回分配的终端 id。
fn created_id(result: &Value) -> String {
    assert_ok(result);
    structured(result)
        .get("terminal")
        .and_then(Value::as_str)
        .expect("create 应返回终端 id")
        .to_string()
}

fn is_error(result: &Value) -> bool {
    result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[test]
fn default_terminal_keeps_cwd_between_calls() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let moved = mcp.exec(&target.spec(), "cd /tmp", None);
    assert_not_error(&moved);
    let moved_payload = structured(&moved);
    assert_eq!(
        moved_payload.get("terminal").and_then(Value::as_str),
        Some("main"),
        "省略 terminal 应落到默认终端：{moved_payload}"
    );
    assert_eq!(
        moved_payload.get("pwd").and_then(Value::as_str),
        Some("/tmp"),
        "状态头的 pwd 应来自哨兵的 $PWD：{moved_payload}"
    );

    let read_back = mcp.exec(&target.spec(), "pwd", None);
    assert_not_error(&read_back);
    assert_eq!(
        stdout_of(&read_back),
        "/tmp\n",
        "默认终端免 cd：第二条命令应继承上一条的目录"
    );
    let payload = structured(&read_back);
    assert_eq!(payload.get("last_exit_code"), Some(&json!(0)));
    assert_eq!(payload.get("state").and_then(Value::as_str), Some("IDLE"));
}

#[test]
fn terminals_keep_independent_directories() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let first = created_id(&mcp.manage(&host, "create", Some("build"), None));
    let second = created_id(&mcp.manage(&host, "create", None, None));
    assert_ne!(first, second, "两个终端应有不同的 id");

    assert_not_error(&mcp.exec_on(&host, Some(&first), "cd /tmp", None));
    assert_not_error(&mcp.exec_on(&host, Some(&second), "cd /", None));

    let first_pwd = mcp.exec_on(&host, Some(&first), "pwd", None);
    assert_not_error(&first_pwd);
    assert_eq!(stdout_of(&first_pwd), "/tmp\n");
    assert_eq!(
        structured(&first_pwd).get("pwd").and_then(Value::as_str),
        Some("/tmp")
    );

    let second_pwd = mcp.exec_on(&host, Some(&second), "pwd", None);
    assert_not_error(&second_pwd);
    assert_eq!(stdout_of(&second_pwd), "/\n");
    assert_eq!(
        structured(&second_pwd).get("pwd").and_then(Value::as_str),
        Some("/")
    );

    // 默认终端没参与上面的 cd，不应串台到 /tmp。
    let default_pwd = mcp.exec(&host, "pwd", None);
    assert_not_error(&default_pwd);
    assert_eq!(
        structured(&default_pwd)
            .get("terminal")
            .and_then(Value::as_str),
        Some("main")
    );
    assert_ne!(stdout_of(&default_pwd), "/tmp\n");
}

#[test]
fn omitted_terminal_lands_on_default_and_named_terminal_stays_isolated() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let named = created_id(&mcp.manage(&host, "create", None, Some("probe")));
    assert_eq!(named, "probe");

    let exported = mcp.exec_on(&host, Some(&named), "export BRIDGE_PROBE=probe", None);
    assert_not_error(&exported);

    let on_named = mcp.exec_on(
        &host,
        Some(&named),
        "printf '%s\\n' \"$BRIDGE_PROBE\"",
        None,
    );
    assert_not_error(&on_named);
    assert_eq!(stdout_of(&on_named), "probe\n");
    assert_eq!(
        structured(&on_named)
            .get("terminal")
            .and_then(Value::as_str),
        Some("probe")
    );

    let on_default = mcp.exec(&host, "printf '%s\\n' \"${BRIDGE_PROBE:-unset}\"", None);
    assert_not_error(&on_default);
    assert_eq!(
        structured(&on_default)
            .get("terminal")
            .and_then(Value::as_str),
        Some("main"),
        "省略 terminal 必须落到默认终端"
    );
    assert_eq!(
        stdout_of(&on_default),
        "unset\n",
        "不同终端的环境变量不串台"
    );
}

#[test]
fn terminal_list_reports_state_pwd_and_default() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    assert_not_error(&mcp.exec(&host, "true", None));
    let derived = created_id(&mcp.manage(&host, "create", Some("log_watcher"), None));
    assert!(
        derived.starts_with("term_"),
        "自动 id 应形如 term_02：{derived}"
    );
    assert_not_error(&mcp.exec_on(&host, Some(&derived), "cd /tmp", None));

    let listing = mcp.manage(&host, "list", None, None);
    assert_ok(&listing);
    let payload = structured(&listing);
    assert_eq!(
        payload.get("default_terminal").and_then(Value::as_str),
        Some("main")
    );
    let terminals = payload
        .get("terminals")
        .and_then(Value::as_array)
        .expect("list 应返回终端数组");

    let main = terminals
        .iter()
        .find(|terminal| terminal.get("terminal").and_then(Value::as_str) == Some("main"))
        .expect("默认终端应在清单里");
    assert_eq!(main.get("is_default"), Some(&json!(true)));
    assert_eq!(main.get("state").and_then(Value::as_str), Some("IDLE"));
    assert_eq!(main.get("last_exit_code"), Some(&json!(0)));
    assert!(
        main.get("pwd").and_then(Value::as_str).is_some(),
        "默认终端应带目录：{main}"
    );

    let watcher = terminals
        .iter()
        .find(|terminal| terminal.get("terminal").and_then(Value::as_str) == Some(&derived))
        .expect("派生终端应在清单里");
    assert_eq!(watcher.get("is_default"), Some(&json!(false)));
    assert_eq!(
        watcher.get("label").and_then(Value::as_str),
        Some("log_watcher")
    );
    assert_eq!(watcher.get("pwd").and_then(Value::as_str), Some("/tmp"));
    assert_eq!(watcher.get("state").and_then(Value::as_str), Some("IDLE"));
}

#[test]
fn closing_default_is_rejected_and_closed_terminal_becomes_unknown() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    assert_not_error(&mcp.exec(&host, "true", None));
    let derived = created_id(&mcp.manage(&host, "create", None, None));

    let refused = mcp.manage(&host, "close", None, Some("main"));
    assert!(is_error(&refused), "默认终端不可关闭：{refused}");
    assert_eq!(
        structured(&refused).get("code").and_then(Value::as_str),
        Some("bad_input")
    );

    let closed = mcp.manage(&host, "close", None, Some(&derived));
    assert_ok(&closed);
    assert_eq!(structured(&closed).get("closed"), Some(&json!(true)));

    let gone = mcp.exec_on(&host, Some(&derived), "pwd", None);
    assert!(is_error(&gone), "关闭后再执行应是工具错误：{gone}");
    let payload = structured(&gone);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("unknown_terminal")
    );
    let terminals = payload
        .get("terminals")
        .and_then(Value::as_array)
        .expect("未知终端应附活动终端清单");
    assert!(
        terminals
            .iter()
            .any(|terminal| { terminal.get("terminal").and_then(Value::as_str) == Some("main") }),
        "清单里应能看到默认终端：{terminals:?}"
    );

    let ghost = mcp.manage(&host, "close", None, Some("ghost"));
    assert!(is_error(&ghost), "关闭未知终端应是工具错误：{ghost}");
    assert_eq!(
        structured(&ghost).get("code").and_then(Value::as_str),
        Some("unknown_terminal")
    );
    assert!(
        structured(&ghost)
            .get("terminals")
            .and_then(Value::as_array)
            .is_some(),
        "关闭未知终端也应附活动终端清单"
    );
}

#[test]
fn exported_environment_survives_across_calls() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    assert_not_error(&mcp.exec(&target.spec(), "export SSH_BRIDGE_TEST_MARK=kept-42", None));
    let read = mcp.exec(
        &target.spec(),
        "printf '%s\\n' \"$SSH_BRIDGE_TEST_MARK\"",
        None,
    );
    assert_not_error(&read);
    assert_eq!(stdout_of(&read), "kept-42\n");
}

#[test]
fn quotes_semicolons_and_pipes_do_not_break_the_boundary() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(
        &target.spec(),
        "printf '%s\\n' \"it's; fine\"; printf 'piped\\n' | tr 'a-z' 'A-Z'; printf 'err-line\\n' >&2",
        None,
    );
    assert_not_error(&result);
    assert_eq!(stdout_of(&result), "it's; fine\nPIPED\n");
    assert_eq!(
        structured(&result).get("stderr").and_then(Value::as_str),
        Some("err-line\n")
    );
    assert_eq!(structured(&result).get("last_exit_code"), Some(&json!(0)));
    let rendered = serde_json::to_string(structured(&result)).expect("结果可序列化");
    assert!(
        !rendered.contains("MCPEND"),
        "哨兵不能泄漏进输出：{rendered}"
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
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("RUNNING"),
        "超时只代表桥停止等待，终端仍在跑：{payload}"
    );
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

    // 终端仍被占用时，错误文案要给出 ctrl-c 这条解法。
    let blocked = mcp.exec(&target.spec(), "echo late", Some(1000));
    let blocked_payload = structured(&blocked);
    let blocked_message = blocked_payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        blocked_message.contains("terminal_input") && blocked_message.contains("ctrl-c"),
        "锁死提示应给出中断方式：{blocked_payload}"
    );
    let interrupted = mcp.input(&target.spec(), None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let _ = mcp.wait(&target.spec(), None, "exit", None, None, Some(5000));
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

/// 从读屏结果里取 `text`。
fn screen_text(result: &Value) -> &str {
    assert_not_error(result);
    structured(result)
        .get("text")
        .and_then(Value::as_str)
        .expect("读屏结果应带 text")
}

fn cursor_of(result: &Value) -> u64 {
    structured(result)
        .get("cursor")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("读屏结果应带 cursor：{result}"))
}

#[test]
fn screen_collapses_carriage_return_progress_bar() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let executed = mcp.exec(&target.spec(), "printf '10%%\\r50%%\\r100%%\\n'", None);
    assert_not_error(&executed);
    assert!(
        stdout_of(&executed).contains('\r'),
        "原始 stdout 仍应保留 \\r：{:?}",
        stdout_of(&executed)
    );

    let screen = mcp.screen(&target.spec(), None, None, None);
    assert_not_error(&screen);
    let payload = structured(&screen);
    assert_eq!(
        payload.get("text").and_then(Value::as_str),
        Some("100%\n"),
        "进度条应只保留最终可见行：{payload}"
    );
    assert_eq!(payload.get("line_count"), Some(&json!(1)));
    assert_eq!(payload.get("cursor"), Some(&json!(1)));
    assert_eq!(payload.get("total_lines"), Some(&json!(1)));
    assert_eq!(
        payload.get("terminal").and_then(Value::as_str),
        Some("main")
    );
    assert_eq!(payload.get("state").and_then(Value::as_str), Some("IDLE"));
    let rendered = serde_json::to_string(payload).expect("读屏结果可序列化");
    assert!(
        !rendered.contains("\\r") && !rendered.contains("\\u001b"),
        "读屏返回体不得含裸控制序列：{rendered}"
    );
}

#[test]
fn screen_strips_color_sequences() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    assert_not_error(&mcp.exec(&target.spec(), "printf '\\033[31mred\\033[0m\\n'", None));
    let screen = mcp.screen(&target.spec(), None, None, None);
    assert_eq!(screen_text(&screen), "red\n");
    assert_eq!(structured(&screen).get("line_count"), Some(&json!(1)));
}

#[test]
fn screen_merges_stdout_and_stderr_in_arrival_order() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    assert_not_error(&mcp.exec(
        &target.spec(),
        "printf 'out-line\\n'; printf 'err-line\\n' >&2",
        None,
    ));
    let screen = mcp.screen(&target.spec(), None, None, None);
    assert_eq!(screen_text(&screen), "out-line\nerr-line\n");
    assert_eq!(structured(&screen).get("line_count"), Some(&json!(2)));
}

#[test]
fn screen_cursor_is_monotonic_and_incremental() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let before = mcp.screen(&host, None, None, None);
    assert_not_error(&before);
    let start = cursor_of(&before);

    assert_not_error(&mcp.exec(&host, "echo a; echo b", None));
    let incremental = mcp.screen(&host, None, Some(start), None);
    assert_eq!(screen_text(&incremental), "a\nb\n");
    let payload = structured(&incremental);
    assert_eq!(payload.get("line_count"), Some(&json!(2)));
    let cursor = cursor_of(&incremental);
    assert!(cursor > start, "游标必须单调递增：{start} -> {cursor}");
    let total = payload
        .get("total_lines")
        .and_then(Value::as_u64)
        .expect("读屏结果应带 total_lines");
    assert!(
        total >= cursor,
        "total_lines 应不小于最后一行序号：{total} vs {cursor}"
    );

    let replay = mcp.screen(&host, None, Some(cursor), None);
    assert_eq!(screen_text(&replay), "", "旧游标不重复给已读的行");
    assert_eq!(cursor_of(&replay), cursor, "没有新行时游标停在原处");

    assert_not_error(&mcp.exec(&host, "echo c", None));
    let next = mcp.screen(&host, None, Some(cursor), None);
    assert_eq!(screen_text(&next), "c\n");
    assert!(
        cursor_of(&next) > cursor,
        "新行必须带来更大的游标：{} -> {}",
        cursor,
        cursor_of(&next)
    );
}

#[test]
fn screen_tail_honours_lines_limit() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    assert_not_error(&mcp.exec(&target.spec(), "printf 'l1\\nl2\\nl3\\n'", None));
    let screen = mcp.screen(&target.spec(), None, None, Some(2));
    assert_eq!(screen_text(&screen), "l2\nl3\n");
    let payload = structured(&screen);
    assert_eq!(payload.get("line_count"), Some(&json!(2)));
    assert_eq!(payload.get("cursor"), Some(&json!(3)));
    assert_eq!(payload.get("total_lines"), Some(&json!(3)));
}

/// 找到落盘目录里某个终端的某个流文件，并按 `<seq>\t<text>` 解析成记录。
fn spill_records(dir: &Path, terminal: &str, stream: &str) -> Vec<(u64, String)> {
    let needle = format!("__{terminal}__{stream}__");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("读取落盘目录 {} 失败：{error}", dir.display()))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(&needle) && name.ends_with(".log"))
        })
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        1,
        "每个终端的每个流应恰好一个落盘文件：{files:?}"
    );
    let content = std::fs::read_to_string(&files[0]).expect("落盘文件应可读");
    content
        .lines()
        .map(|line| {
            let (seq, text) = line
                .split_once('\t')
                .unwrap_or_else(|| panic!("落盘行缺少 seq 前缀：{line:?}"));
            (seq.parse::<u64>().expect("seq 应是整数"), text.to_string())
        })
        .collect()
}

fn assert_contiguous(records: &[(u64, String)], expected_start: u64) {
    for (index, (seq, _)) in records.iter().enumerate() {
        assert_eq!(
            *seq,
            expected_start + index as u64,
            "落盘 seq 必须连续递增，位置 {index}"
        );
    }
}

#[test]
fn scrollback_spills_beyond_memory_limit_without_losing_lines() {
    let Some(target) = test_target() else {
        return;
    };
    let spill_dir = std::env::temp_dir().join(format!(
        "ssh-bridge-scrollback-big-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let mut mcp = Mcp::start_with_scrollback(&target.password, None, spill_dir.clone());
    mcp.initialize();
    let host = target.spec();

    let executed = mcp.exec(&host, "seq 1 15000", None);
    assert_not_error(&executed);
    assert_eq!(
        structured(&executed).get("spill_write_failures"),
        Some(&json!(0)),
        "正常情况下不应有落盘失败：{}",
        structured(&executed)
    );

    let screen = mcp.screen(&host, None, None, Some(100));
    let payload = structured(&screen);
    assert_eq!(payload.get("total_lines"), Some(&json!(15000)));
    assert_eq!(payload.get("cursor"), Some(&json!(15000)));
    assert_eq!(payload.get("line_count"), Some(&json!(100)));
    assert!(
        screen_text(&screen).ends_with("15000\n"),
        "最新行必须在屏幕里：{}",
        screen_text(&screen)
    );

    let spilled = spill_records(&spill_dir, "main", "stdout");
    assert_eq!(spilled.len(), 5000, "15000 - 10000 行应落盘");
    assert_contiguous(&spilled, 0);
    assert_eq!(spilled.first().map(|(_, text)| text.as_str()), Some("1"));
    assert_eq!(spilled.last().map(|(_, text)| text.as_str()), Some("5000"));

    let executed = mcp.exec(&host, "seq 15001 16000", None);
    assert_not_error(&executed);
    let screen = mcp.screen(&host, None, None, Some(100));
    assert_eq!(
        structured(&screen).get("total_lines"),
        Some(&json!(16000)),
        "总行数按已产生行计，不受落盘影响"
    );
    assert!(screen_text(&screen).ends_with("16000\n"));

    let spilled = spill_records(&spill_dir, "main", "stdout");
    assert_eq!(spilled.len(), 6000);
    assert_contiguous(&spilled, 0);
    assert_eq!(spilled.last().map(|(_, text)| text.as_str()), Some("6000"));
    assert_eq!(
        16_000usize - spilled.len(),
        10_000,
        "内存保留行数应恰好等于上限"
    );
    drop(mcp);
    let _ = std::fs::remove_dir_all(&spill_dir);
}

#[test]
fn scrollback_limit_change_takes_effect_immediately() {
    let Some(target) = test_target() else {
        return;
    };
    let spill_dir = std::env::temp_dir().join(format!(
        "ssh-bridge-scrollback-small-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let policy = "mode = \"blacklist\"\n[scrollback]\nmax_lines = 10\n";
    let mut mcp = Mcp::start_with_scrollback(&target.password, Some(policy), spill_dir.clone());
    mcp.initialize();

    let executed = mcp.exec(&target.spec(), "seq 1 25", None);
    assert_not_error(&executed);

    let screen = mcp.screen(&target.spec(), None, None, Some(25));
    assert_eq!(structured(&screen).get("total_lines"), Some(&json!(25)));
    assert_eq!(
        screen_text(&screen),
        (1..=25).map(|line| format!("{line}\n")).collect::<String>()
    );

    let spilled = spill_records(&spill_dir, "main", "stdout");
    assert_eq!(spilled.len(), 15, "超过 10 行的部分立即落盘");
    assert_contiguous(&spilled, 0);
    assert_eq!(spilled.first().map(|(_, text)| text.as_str()), Some("1"));
    assert_eq!(spilled.last().map(|(_, text)| text.as_str()), Some("15"));
    assert_eq!(25usize - spilled.len(), 10);
    drop(mcp);
    let _ = std::fs::remove_dir_all(&spill_dir);
}

#[test]
fn scrollback_write_failure_is_reported_but_does_not_fail_command() {
    let Some(target) = test_target() else {
        return;
    };
    let blocker = std::env::temp_dir().join(format!(
        "ssh-bridge-scrollback-blocker-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&blocker, b"not a directory").expect("预置阻塞文件");
    let policy = "mode = \"blacklist\"\n[scrollback]\nmax_lines = 5\n";
    let mut mcp = Mcp::start_with_scrollback(&target.password, Some(policy), blocker.clone());
    mcp.initialize();

    let executed = mcp.exec(&target.spec(), "seq 1 10", None);
    assert_not_error(&executed);
    let payload = structured(&executed);
    // 上限只有 5 行：更早的行按设计已从内存移除，但命令本身照常执行成功。
    let expected: String = (6..=10).map(|line| format!("{line}\n")).collect();
    assert_eq!(
        payload.get("stdout").and_then(Value::as_str),
        Some(expected.as_str()),
        "落盘失败不得影响命令执行与内存里剩余的输出"
    );
    assert_eq!(payload.get("last_exit_code"), Some(&json!(0)));
    assert_eq!(payload.get("truncated"), Some(&json!(true)));
    assert!(
        payload
            .get("spill_write_failures")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 5,
        "落盘失败应计数并出现在结果里：{payload}"
    );
    assert!(
        payload
            .get("spill_warning")
            .and_then(Value::as_str)
            .is_some_and(|warning| warning.contains("回看落盘")),
        "落盘失败应带非致命提示：{payload}"
    );
    drop(mcp);
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn invalid_scrollback_config_is_bad_input() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start_with_policy(
        &target.password,
        Some("mode = \"blacklist\"\n[scrollback]\nmax_lines = 0\n"),
    );
    mcp.initialize();
    let result = mcp.exec(&target.spec(), "echo hi", None);
    assert!(is_error(&result), "非法回看配置应是工具错误：{result}");
    assert_eq!(
        structured(&result).get("code").and_then(Value::as_str),
        Some("bad_input")
    );
}

#[test]
fn screen_of_unknown_terminal_is_a_tool_error() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let ghost = mcp.screen(&target.spec(), Some("ghost"), None, None);
    assert!(is_error(&ghost), "未知终端的读屏应是工具错误：{ghost}");
    assert_eq!(
        structured(&ghost).get("code").and_then(Value::as_str),
        Some("unknown_terminal")
    );
}

/// 从等待结果里取匹配数组。
fn matches_of(result: &Value) -> &[Value] {
    assert_not_error(result);
    structured(result)
        .get("matches")
        .and_then(Value::as_array)
        .expect("等待结果应带 matches")
}

#[test]
fn wait_pattern_hits_line_from_command_that_outlived_exec_timeout() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    // 执行只等 800ms，命令在 2 秒后才打印 READY：超时后命令仍在跑。
    let exec_started = Instant::now();
    let queued = mcp.exec(
        &host,
        "printf 'phase-one\\n'; sleep 2; echo READY",
        Some(800),
    );
    let exec_elapsed = exec_started.elapsed();
    assert_not_error(&queued);
    let payload = structured(&queued);
    assert_eq!(payload.get("timed_out"), Some(&json!(true)));
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("RUNNING"),
        "超时只表示桥停止等待：{payload}"
    );
    assert!(
        exec_elapsed < Duration::from_secs(2),
        "exec 应在 800ms 后返回，实际 {exec_elapsed:?}"
    );

    // 一次 wait 取代多轮轮询：命中 ~2 秒后才出现的 READY。
    let wait_started = Instant::now();
    let waited = mcp.wait(&host, None, "pattern", Some("^READY$"), None, Some(10_000));
    let wait_elapsed = wait_started.elapsed();
    assert_not_error(&waited);
    let payload = structured(&waited);
    assert_eq!(payload.get("kind").and_then(Value::as_str), Some("pattern"));
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(false)),
        "命令结束前 READY 已出现，等待应命中：{payload}"
    );
    assert_eq!(payload.get("state").and_then(Value::as_str), Some("IDLE"));
    let matches = matches_of(&waited);
    assert_eq!(matches.len(), 1, "只返回第一处命中：{matches:?}");
    let line = matches[0]
        .get("line")
        .and_then(Value::as_u64)
        .expect("命中行应带行号");
    assert_eq!(
        matches[0].get("text").and_then(Value::as_str),
        Some("READY"),
        "命中行应带可见文本：{matches:?}"
    );
    assert_eq!(
        payload.get("cursor").and_then(Value::as_u64),
        Some(line),
        "pattern 的 cursor 应停在命中行"
    );
    assert!(
        wait_elapsed >= Duration::from_millis(500),
        "wait 应真的等到 sleep 结束，而不是立即返回：{wait_elapsed:?}"
    );
    assert!(
        wait_elapsed < Duration::from_secs(6),
        "wait 应在 READY 出现后立即返回：{wait_elapsed:?}"
    );
}

#[test]
fn wait_pattern_ignores_lines_that_existed_before_the_call() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    assert_not_error(&mcp.exec(&host, "echo OLD_MARK", None));
    let stale_started = Instant::now();
    let stale = mcp.wait(&host, None, "pattern", Some("OLD_MARK"), None, Some(800));
    let stale_elapsed = stale_started.elapsed();
    assert_not_error(&stale);
    let payload = structured(&stale);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(true)),
        "调用前就存在的行不算命中：{payload}"
    );
    assert!(matches_of(&stale).is_empty());
    assert_eq!(payload.get("timeout_ms"), Some(&json!(800)));
    assert!(
        stale_elapsed >= Duration::from_millis(600),
        "未命中应等满 800ms 再以数据返回：{stale_elapsed:?}"
    );

    // 同样的文本在调用之后再次出现时应当命中。
    let queued = mcp.exec(&host, "sleep 0.5; echo OLD_MARK", Some(150));
    assert_not_error(&queued);
    assert_eq!(
        structured(&queued).get("state").and_then(Value::as_str),
        Some("RUNNING")
    );
    let fresh = mcp.wait(&host, None, "pattern", Some("OLD_MARK"), None, Some(10_000));
    assert_not_error(&fresh);
    let payload = structured(&fresh);
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    let matches = matches_of(&fresh);
    assert_eq!(matches.len(), 1, "新出现的那一行应命中：{matches:?}");
    assert_eq!(
        matches[0].get("text").and_then(Value::as_str),
        Some("OLD_MARK")
    );
}

#[test]
fn wait_exit_returns_real_exit_code_and_is_immediate_when_idle() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let queued = mcp.exec(
        &host,
        "printf 'before-exit\\n'; sleep 0.7; false",
        Some(250),
    );
    assert_not_error(&queued);
    assert_eq!(
        structured(&queued).get("state").and_then(Value::as_str),
        Some("RUNNING"),
        "命令应仍在跑：{queued}"
    );

    let waited = mcp.wait(&host, None, "exit", None, None, Some(10_000));
    assert_not_error(&waited);
    let payload = structured(&waited);
    assert_eq!(payload.get("kind").and_then(Value::as_str), Some("exit"));
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("IDLE"),
        "exit 命中时终端应回到 IDLE：{payload}"
    );
    assert_eq!(
        payload.get("last_exit_code"),
        Some(&json!(1)),
        "非 0 退出码应作为数据返回：{payload}"
    );
    assert!(
        payload
            .get("cursor")
            .and_then(Value::as_u64)
            .is_some_and(|cursor| cursor > 0),
        "exit 结果应带游标：{payload}"
    );

    // 终端本就 IDLE：立即返回，不等到 timeout。
    let immediate_started = Instant::now();
    let immediate = mcp.wait(&host, None, "exit", None, None, Some(5_000));
    let immediate_elapsed = immediate_started.elapsed();
    assert_not_error(&immediate);
    let payload = structured(&immediate);
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    assert_eq!(payload.get("last_exit_code"), Some(&json!(1)));
    assert!(
        immediate_elapsed < Duration::from_millis(1_500),
        "IDLE 时的 exit 应立即返回：{immediate_elapsed:?}"
    );
}

#[test]
fn wait_idle_requires_idle_state_and_quiet_window() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let queued = mcp.exec(&host, "sleep 0.7; echo DONE", Some(250));
    assert_not_error(&queued);
    assert_eq!(
        structured(&queued).get("state").and_then(Value::as_str),
        Some("RUNNING")
    );

    let wait_started = Instant::now();
    let waited = mcp.wait(&host, None, "idle", None, Some(200), Some(10_000));
    let wait_elapsed = wait_started.elapsed();
    assert_not_error(&waited);
    let payload = structured(&waited);
    assert_eq!(payload.get("kind").and_then(Value::as_str), Some("idle"));
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("IDLE"),
        "idle 命中时终端必须已空闲：{payload}"
    );
    assert_eq!(payload.get("quiet_ms"), Some(&json!(200)));
    assert_eq!(payload.get("quiet_ms_requested"), Some(&json!(200)));
    assert_eq!(payload.get("quiet_capped"), Some(&json!(false)));
    assert!(
        payload
            .get("cursor")
            .and_then(Value::as_u64)
            .is_some_and(|cursor| cursor > 0),
        "idle 结果应带当前游标：{payload}"
    );
    assert!(
        wait_elapsed >= Duration::from_millis(300),
        "命令还要数百毫秒才结束，再加 200ms 静默窗口：{wait_elapsed:?}"
    );
    assert!(
        wait_elapsed < Duration::from_secs(5),
        "命令结束后 wait 应很快返回：{wait_elapsed:?}"
    );
}

#[test]
fn wait_pattern_timeout_is_data_not_tool_error() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let started = Instant::now();
    let waited = mcp.wait(
        &host,
        None,
        "pattern",
        Some("NEVER_APPEARS_5b0f"),
        None,
        Some(800),
    );
    let elapsed = started.elapsed();
    assert_not_error(&waited);
    let payload = structured(&waited);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(true)),
        "等不到不是工具错误：{payload}"
    );
    assert!(matches_of(&waited).is_empty());
    assert_eq!(payload.get("timeout_ms"), Some(&json!(800)));
    assert_eq!(payload.get("timeout_ms_requested"), Some(&json!(800)));
    assert_eq!(payload.get("timeout_capped"), Some(&json!(false)));
    assert!(payload.get("state").and_then(Value::as_str).is_some());
    assert!(
        payload.get("cursor").and_then(Value::as_u64).is_some(),
        "超时结果应带截至当时的游标：{payload}"
    );
    assert!(
        elapsed >= Duration::from_millis(600),
        "应等满约 800ms：{elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "超时后应立即返回：{elapsed:?}"
    );
}

#[test]
fn wait_timeout_is_capped_and_reported() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    // 让 READY 在调用之后才出现，避免依赖旧行。
    let queued = mcp.exec(&host, "sleep 0.5; echo CAPPED_READY", Some(150));
    assert_not_error(&queued);
    let waited = mcp.wait(
        &host,
        None,
        "pattern",
        Some("CAPPED_READY"),
        None,
        Some(200_000),
    );
    assert_not_error(&waited);
    let payload = structured(&waited);
    assert_eq!(payload.get("timed_out"), Some(&json!(false)));
    assert_eq!(payload.get("timeout_ms"), Some(&json!(120_000)));
    assert_eq!(payload.get("timeout_ms_requested"), Some(&json!(200_000)));
    assert_eq!(payload.get("timeout_capped"), Some(&json!(true)));
    assert_eq!(matches_of(&waited).len(), 1);
}

#[test]
fn wait_on_one_terminal_does_not_block_another_terminal() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let waiting_terminal = created_id(&mcp.manage(&host, "create", None, None));
    let other_terminal = created_id(&mcp.manage(&host, "create", None, None));

    let wait_id = mcp.send_wait(
        &host,
        Some(&waiting_terminal),
        "pattern",
        Some("NEVER_APPEARS_5b0f"),
        None,
        Some(1_500),
    );
    // 给等待一个注册窗口，确保后面的执行发生在 wait 期间。
    thread::sleep(Duration::from_millis(200));

    let exec_started = Instant::now();
    let executed = mcp.exec_on(&host, Some(&other_terminal), "printf 'from-b\\n'", None);
    let exec_elapsed = exec_started.elapsed();
    assert_not_error(&executed);
    assert_eq!(stdout_of(&executed), "from-b\n");
    assert!(
        exec_elapsed < Duration::from_secs(1),
        "另一个终端不应被 A 的等待阻塞：{exec_elapsed:?}"
    );

    let waited = mcp.await_call(wait_id);
    assert_not_error(&waited);
    assert_eq!(
        structured(&waited).get("timed_out"),
        Some(&json!(true)),
        "A 的等待应照常超时：{waited}"
    );
}

#[test]
fn second_concurrent_wait_on_same_terminal_is_rejected() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let terminal = created_id(&mcp.manage(&host, "create", None, None));
    let first_id = mcp.send_wait(
        &host,
        Some(&terminal),
        "pattern",
        Some("NEVER_APPEARS_5b0f"),
        None,
        Some(1_500),
    );
    thread::sleep(Duration::from_millis(200));

    let second = mcp.wait(&host, Some(&terminal), "idle", None, Some(100), Some(1_500));
    assert!(
        is_error(&second),
        "同一终端的第二个并发 wait 必须被拒：{second}"
    );
    let payload = structured(&second);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("bad_input"),
        "拒绝原因应是 bad_input：{payload}"
    );
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .expect("错误应带 message");
    assert!(
        message.contains("wait"),
        "错误应说明已有 wait 在等待：{message}"
    );

    let first = mcp.await_call(first_id);
    assert_not_error(&first);
    assert_eq!(structured(&first).get("timed_out"), Some(&json!(true)));
}

#[test]
fn closing_terminal_interrupts_pending_wait() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let terminal = created_id(&mcp.manage(&host, "create", None, None));
    let wait_id = mcp.send_wait(
        &host,
        Some(&terminal),
        "pattern",
        Some("NEVER_APPEARS_5b0f"),
        None,
        Some(8_000),
    );
    thread::sleep(Duration::from_millis(200));

    let close_started = Instant::now();
    let closed = mcp.manage(&host, "close", None, Some(&terminal));
    assert_ok(&closed);

    let waited = mcp.await_call(wait_id);
    let elapsed = close_started.elapsed();
    assert!(
        is_error(&waited),
        "终端关闭后等待必须以工具错误结束：{waited}"
    );
    let code = structured(&waited)
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        code == "internal" || code == "unknown_terminal",
        "错误码应是 internal 或 unknown_terminal：{code}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "关闭应立刻打断等待，而不是等到 8000ms 上限：{elapsed:?}"
    );
}

/// 策略拒绝必须是工具错误，并带规则名、命中命令与「未执行」标记。
fn assert_policy_denied<'a>(result: &'a Value, rule: &str) -> &'a Value {
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "策略拒绝必须是工具错误：{result}"
    );
    let payload = structured(result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("policy_denied"),
        "错误码应为 policy_denied：{payload}"
    );
    assert_eq!(
        payload.get("rule").and_then(Value::as_str),
        Some(rule),
        "命中的规则名不对：{payload}"
    );
    assert_eq!(
        payload.get("executed"),
        Some(&json!(false)),
        "被拒命令不能执行：{payload}"
    );
    assert!(
        payload
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty()),
        "拒绝结果应回报命中的原子命令：{payload}"
    );
    payload
}

fn policy_of(result: &Value) -> &Value {
    structured(result)
        .get("policy")
        .unwrap_or_else(|| panic!("执行结果应带 policy 说明：{result}"))
}

#[test]
fn policy_rejection_has_no_side_effect_and_creates_no_terminal() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let marker = format!("/tmp/ssh-bridge-policy-marker-{}", std::process::id());
    let compound = format!("echo ok > {marker} && rm -rf /");

    let denied = mcp.exec(&host, &compound, None);
    let payload = assert_policy_denied(&denied, "redline:rm-root");
    assert_eq!(
        payload
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim),
        Some("rm -rf /"),
        "应回报命中的原子单元，而不是整条命令：{payload}"
    );

    // 被拒绝时连终端都不应建立：请求没有离开本机。
    let listing = mcp.manage(&host, "list", None, None);
    assert_not_error(&listing);
    assert_eq!(
        structured(&listing)
            .get("terminals")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "被拒请求不应创建终端：{listing}"
    );

    // 清理后重发同一条复合命令，并验证前半个 echo 也没有执行。
    assert_not_error(&mcp.exec(&host, &format!("rm -f {marker}"), None));
    let denied = mcp.exec(&host, &compound, None);
    assert_policy_denied(&denied, "redline:rm-root");
    let check = mcp.exec(&host, &format!("test -e {marker}"), None);
    assert_not_error(&check);
    assert_eq!(
        structured(&check).get("last_exit_code"),
        Some(&json!(1)),
        "echo 部分不能执行：标记文件不应存在"
    );
}

#[test]
fn redline_path_prefixes_block_protected_deletes_without_side_effects() {
    let Some(target) = test_target() else {
        return;
    };
    // 用 /tmp 下的绝对路径：CI 容器里登录用户的 home 是 /config，不一定是 /home/bridge。
    let root = format!("/tmp/ssh-bridge-protected-{}", std::process::id());
    let config = format!(
        r#"
[[redlines]]
name = "no-data-delete"
command = "rm"
args_prefix = ["-rf"]
path_prefixes = ["{root}"]
"#
    );
    let mut mcp = Mcp::start_with_policy(&target.password, Some(&config));
    mcp.initialize();
    let host = target.spec();
    let probe = format!("{root}/probe-{}", std::process::id());

    assert_not_error(&mcp.exec(&host, &format!("mkdir -p {probe} && touch {probe}/x"), None));

    let denied = mcp.exec(&host, &format!("rm -rf {probe}"), None);
    let payload = assert_policy_denied(&denied, "no-data-delete");
    assert_eq!(
        payload.get("rule").and_then(Value::as_str),
        Some("no-data-delete"),
        "拒绝应带配置里的规则名：{payload}"
    );

    let alive = mcp.exec(&host, &format!("test -f {probe}/x && echo alive"), None);
    assert_not_error(&alive);
    assert_eq!(stdout_of(&alive), "alive\n", "被拒的删除不应发生");

    // 同一命令在受保护前缀之外照常执行。
    let tmp = format!("/tmp/ssh-bridge-probe-{}", std::process::id());
    let allowed = mcp.exec(
        &host,
        &format!("mkdir -p {tmp} && rm -rf {tmp} && echo gone"),
        None,
    );
    assert_not_error(&allowed);
    assert_eq!(stdout_of(&allowed), "gone\n");

    // 清理：用不匹配 args_prefix 的 rm 与 rmdir，避免再次被同一条红线挡住。
    assert_not_error(&mcp.exec(
        &host,
        &format!("rm -f {probe}/x; rmdir {probe} {root} 2>/dev/null; true"),
        None,
    ));
}

#[test]
fn builtin_redlines_reject_destructive_commands() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let cases = [
        ("mkfs.ext4 /dev/null", "redline:mkfs"),
        ("ip addr del 1.2.3.4/24 dev eth0", "redline:network-down"),
        ("iptables -F", "redline:network-down"),
        ("shutdown -h now", "redline:power"),
        ("systemctl stop ssh", "redline:ssh-service"),
        (
            "dd if=/dev/zero of=/dev/sda bs=1",
            "redline:dd-device-write",
        ),
        ("cat /etc/shadow", "redline:shadow-read"),
        ("cat ~/.ssh/id_rsa", "redline:private-key-read"),
        ("echo ok && rm -rf /", "redline:rm-root"),
        ("echo $(rm -rf /)", "redline:rm-root"),
        ("bash -c 'rm -rf /'", "redline:dynamic-exec"),
        ("eval 'rm -rf /'", "redline:dynamic-exec"),
    ];
    for (command, rule) in cases {
        let result = mcp.exec(&host, command, None);
        assert_policy_denied(&result, rule);
    }
}

#[test]
fn quoted_operators_do_not_split_commands_or_trigger_policy() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(
        &target.spec(),
        "printf '%s\\n' 'a; b && c' \"d; e && f\" '(rm -rf /)' '`shutdown now`'",
        None,
    );
    assert_not_error(&result);
    assert_eq!(
        stdout_of(&result),
        "a; b && c\nd; e && f\n(rm -rf /)\n`shutdown now`\n"
    );
    assert_eq!(structured(&result).get("last_exit_code"), Some(&json!(0)));
}

const WHITELIST_POLICY: &str = r#"
mode = "whitelist"
sandbox = ["/tmp"]

[[allow]]
command = "echo"

[[allow]]
command = "cat"

[[allow]]
command = "ls"
"#;

#[test]
fn whitelist_allows_listed_commands_and_rejects_dynamic_constructs() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start_with_policy(&target.password, Some(WHITELIST_POLICY));
    mcp.initialize();
    let host = target.spec();

    let allowed = mcp.exec(&host, "echo hi", None);
    assert_not_error(&allowed);
    assert_eq!(stdout_of(&allowed), "hi\n");
    let policy = policy_of(&allowed);
    assert_eq!(
        policy.get("mode").and_then(Value::as_str),
        Some("whitelist")
    );
    assert_eq!(
        policy.get("path_sandbox_enforced"),
        Some(&json!(true)),
        "白名单模式应声明路径沙箱生效：{policy}"
    );
    assert_eq!(
        policy
            .get("sandbox")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    assert_not_error(&mcp.exec(&host, "ls /tmp", None));
    assert_not_error(&mcp.exec(&host, "cat /tmp/does-not-exist-policy", None));

    assert_policy_denied(&mcp.exec(&host, "cat /etc/hosts", None), "sandbox:outside");
    assert_policy_denied(&mcp.exec(&host, "ls /", None), "sandbox:outside");
    assert_policy_denied(
        &mcp.exec(&host, "cat ../etc/passwd", None),
        "sandbox:outside",
    );
    assert_policy_denied(
        &mcp.exec(&host, "echo hi > /etc/policy-out", None),
        "sandbox:outside",
    );
    assert_policy_denied(&mcp.exec(&host, "bash -c 'ls'", None), "dynamic:shell-c");
    assert_policy_denied(
        &mcp.exec(&host, "echo $(whoami)", None),
        "dynamic:command-substitution",
    );
    assert_policy_denied(&mcp.exec(&host, "eval 'ls'", None), "dynamic:eval");
    assert_policy_denied(
        &mcp.exec(&host, "cat $HOME/.bashrc", None),
        "dynamic:argument",
    );
    assert_policy_denied(
        &mcp.exec(&host, "systemctl status ssh", None),
        "whitelist:not-allowed",
    );
}

#[test]
fn blacklist_mode_reports_that_path_sandbox_is_not_enforced() {
    let Some(target) = test_target() else {
        return;
    };
    // 只给 sandbox、不切模式：仍是默认黑名单，sandbox 不生效。
    let mut mcp = Mcp::start_with_policy(&target.password, Some("sandbox = [\"/tmp\"]\n"));
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "cat /etc/hosts", None);
    assert_not_error(&result);
    assert_eq!(
        structured(&result).get("last_exit_code"),
        Some(&json!(0)),
        "黑名单模式不因路径在沙箱外而拒绝：{result}"
    );
    let policy = policy_of(&result);
    assert_eq!(
        policy.get("mode").and_then(Value::as_str),
        Some("blacklist")
    );
    assert_eq!(
        policy.get("path_sandbox_enforced"),
        Some(&json!(false)),
        "黑名单模式不能声称校验了路径沙箱：{policy}"
    );
    assert!(
        policy
            .get("note")
            .and_then(Value::as_str)
            .is_some_and(|note| note.contains("不校验路径沙箱")),
        "结果应明确说明未校验路径沙箱：{policy}"
    );
}

#[test]
fn ordinary_command_still_carries_policy_summary() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();

    let result = mcp.exec(&target.spec(), "echo hi", None);
    assert_not_error(&result);
    assert_eq!(stdout_of(&result), "hi\n");
    let policy = policy_of(&result);
    assert_eq!(
        policy.get("mode").and_then(Value::as_str),
        Some("blacklist")
    );
    assert_eq!(policy.get("path_sandbox_enforced"), Some(&json!(false)));
}

#[test]
fn invalid_policy_config_is_bad_input() {
    // 不依赖靶机：策略配置在解析 host 之后、建连之前就拒绝。
    let mut mcp = Mcp::start_with_policy("unused", Some("mode = \"allow-everything\"\n"));
    mcp.initialize();
    let result = mcp.exec("bridge@example.invalid:22", "echo hi", None);
    assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
    let payload = structured(&result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("bad_input"),
        "配置错误应是 bad_input：{payload}"
    );
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .expect("bad_input 应带 message");
    assert!(message.contains("mode"), "错误应指出出错的字段：{message}");
    assert!(
        message.contains("policy.toml"),
        "错误应指出配置文件：{message}"
    );
    drop(mcp);

    let mut mcp = Mcp::start_with_policy("unused", Some("mode = \"whitelist\"\nsandbox = [\n"));
    mcp.initialize();
    let result = mcp.exec("bridge@example.invalid:22", "echo hi", None);
    let payload = structured(&result);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("bad_input")
    );
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .expect("bad_input 应带 message");
    assert!(message.contains("line"), "TOML 语法错误应带行号：{message}");
}

// ---------------------------------------------------------------------------
// transfer：真实靶机上的批量 SFTP、哈希、沙箱与参数示例。
// ---------------------------------------------------------------------------

fn transfer_entries(result: &Value) -> &[Value] {
    structured(result)
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("transfer 结果应带 entries 数组：{result}"))
}

fn entry_code(entry: &Value) -> Option<&str> {
    entry.get("error_code").and_then(Value::as_str)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn local_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 每次测试用 work_dir 的名字做远端唯一目录，避免依赖靶机上的残留。
fn remote_scratch(mcp: &Mcp) -> String {
    let name = mcp
        .work_dir
        .file_name()
        .and_then(|name| name.to_str())
        .expect("测试临时目录应有合法名字");
    format!("/tmp/{name}")
}

#[test]
fn transfer_batch_uploads_ten_files_with_matching_hashes() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local_dir = mcp.work_dir.join("batch");
    std::fs::create_dir_all(&local_dir).expect("创建本机批量测试目录");
    let mut entries = Vec::new();
    let mut expected_hashes = Vec::new();
    let mut expected_sizes = Vec::new();
    for index in 0..10 {
        let content = format!("batch entry {index}\nsecond line {}\n", index * index);
        let path = local_dir.join(format!("file-{index}.txt"));
        std::fs::write(&path, content.as_bytes()).expect("写本机批量测试文件");
        entries.push(json!({
            "op": "put",
            "local": local_text(&path),
            "remote": format!("{remote_dir}/file-{index}.txt"),
        }));
        expected_hashes.push(sha256_hex(content.as_bytes()));
        expected_sizes.push(content.len() as u64);
    }

    let result = mcp.transfer(json!({ "host": host, "entries": entries }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("ok"), Some(&json!(true)), "10 条应全部成功");
    assert_eq!(payload.get("entry_count"), Some(&json!(10)));
    assert_eq!(payload.get("succeeded"), Some(&json!(10)));
    assert_eq!(payload.get("failed"), Some(&json!(0)));

    let results = transfer_entries(&result);
    assert_eq!(results.len(), 10);
    for (index, entry) in results.iter().enumerate() {
        assert_eq!(entry.get("index"), Some(&json!(index)));
        assert_eq!(entry.get("op").and_then(Value::as_str), Some("put"));
        assert_eq!(
            entry.get("ok"),
            Some(&json!(true)),
            "第 {index} 条应成功：{entry}"
        );
        assert_eq!(entry.get("bytes_match"), Some(&json!(true)));
        assert_eq!(
            entry.get("bytes_local"),
            Some(&json!(expected_sizes[index]))
        );
        assert_eq!(
            entry.get("bytes_remote"),
            Some(&json!(expected_sizes[index]))
        );
        assert_eq!(
            entry.get("sha256_local").and_then(Value::as_str),
            Some(expected_hashes[index].as_str())
        );
        assert_eq!(
            entry.get("sha256_remote").and_then(Value::as_str),
            Some(expected_hashes[index].as_str())
        );
    }

    // 远端自己算一遍，确认 sha256_remote 不是把本机值原样抄回来。
    let check = mcp.exec(
        &host,
        &format!("sha256sum {remote_dir}/file-0.txt"),
        Some(5000),
    );
    assert_not_error(&check);
    assert!(
        stdout_of(&check).contains(&expected_hashes[0]),
        "远端 sha256 应与结果一致：{}",
        stdout_of(&check)
    );

    // 扁平形同样可用。
    let flat_path = local_dir.join("flat.txt");
    std::fs::write(&flat_path, b"flat shape\n").expect("写扁平形测试文件");
    let flat = mcp.transfer(json!({
        "host": host,
        "op": "put",
        "local": local_text(&flat_path),
        "remote": format!("{remote_dir}/flat.txt"),
    }));
    assert_ok(&flat);
    assert_eq!(transfer_entries(&flat).len(), 1);

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn transfer_binary_roundtrip_is_byte_exact_and_leaves_terminal_clean() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    // 建目录用了主终端；记录当时的活动终端数与屏幕游标。
    let listing_before = mcp.manage(&host, "list", None, None);
    assert_ok(&listing_before);
    let terminal_count_before = structured(&listing_before)
        .get("terminals")
        .and_then(Value::as_array)
        .map(Vec::len)
        .expect("list 应返回 terminals");
    let screen_before = mcp.screen(&host, None, None, None);
    let cursor_before = structured(&screen_before)
        .get("cursor")
        .and_then(Value::as_u64)
        .expect("screen 应返回 cursor");

    let local_dir = mcp.work_dir.join("binary");
    std::fs::create_dir_all(&local_dir).expect("创建二进制测试目录");
    let source_path = local_dir.join("binary name [x].bin");
    // 跨过 64 KiB 分块边界，验证多块往返而不是单块特例。
    let mut source: Vec<u8> = (0..=255u8).cycle().take(256 * 1024 + 37).collect();
    source.extend_from_slice(b"\r\n\0\xff\xfe special []{} $VAR `tick`\n");
    std::fs::write(&source_path, &source).expect("写二进制源文件");
    let expected = sha256_hex(&source);

    let remote_path = format!("{remote_dir}/binary name [x].bin");
    let downloaded = local_dir.join("downloaded name [x].bin");
    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&source_path), "remote": remote_path },
            { "op": "get", "local": local_text(&downloaded), "remote": remote_path },
        ],
    }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("ok"), Some(&json!(true)), "{payload}");
    let results = transfer_entries(&result);
    assert_eq!(results.len(), 2);
    for entry in results {
        assert_eq!(entry.get("ok"), Some(&json!(true)), "{entry}");
        assert_eq!(entry.get("bytes_match"), Some(&json!(true)));
        assert_eq!(
            entry.get("sha256_local").and_then(Value::as_str),
            Some(expected.as_str())
        );
        assert_eq!(
            entry.get("sha256_remote").and_then(Value::as_str),
            Some(expected.as_str())
        );
    }
    let roundtrip = std::fs::read(&downloaded).expect("读取下载文件");
    assert_eq!(roundtrip, source, "二进制往返必须逐字节相等");

    // 传输不应新增终端，也不应向主终端写任何内容。
    let listing_after = mcp.manage(&host, "list", None, None);
    assert_ok(&listing_after);
    let terminal_count_after = structured(&listing_after)
        .get("terminals")
        .and_then(Value::as_array)
        .map(Vec::len)
        .expect("list 应返回 terminals");
    assert_eq!(terminal_count_after, terminal_count_before);
    let screen_after = mcp.screen(&host, None, Some(cursor_before), None);
    assert_eq!(
        structured(&screen_after)
            .get("line_count")
            .and_then(Value::as_u64),
        Some(0),
        "SFTP 传输不应污染主终端：{screen_after}"
    );

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn transfer_existing_target_is_reported_without_touching_other_entries() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local_dir = mcp.work_dir.join("exists");
    std::fs::create_dir_all(&local_dir).expect("创建 exists 测试目录");
    let existing = local_dir.join("existing.txt");
    let fresh = local_dir.join("fresh.txt");
    std::fs::write(&existing, b"original content").expect("写已存在文件");
    std::fs::write(&fresh, b"fresh content").expect("写新文件");
    let remote_existing = format!("{remote_dir}/existing.txt");

    let first = mcp.transfer(json!({
        "host": host,
        "op": "put",
        "local": local_text(&existing),
        "remote": remote_existing,
        "overwrite": true,
    }));
    assert_ok(&first);

    let second = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&existing), "remote": remote_existing },
            { "op": "put", "local": local_text(&fresh), "remote": format!("{remote_dir}/fresh.txt") },
        ],
    }));
    assert_not_error(&second);
    let payload = structured(&second);
    assert_eq!(payload.get("ok"), Some(&json!(false)), "整体不应宣称全成功");
    assert_eq!(payload.get("succeeded"), Some(&json!(1)));
    assert_eq!(payload.get("failed"), Some(&json!(1)));
    let results = transfer_entries(&second);
    assert_eq!(entry_code(&results[0]), Some("exists"), "{}", results[0]);
    assert_eq!(results[0].get("ok"), Some(&json!(false)));
    assert_eq!(
        results[1].get("ok"),
        Some(&json!(true)),
        "其它条目应照常：{}",
        results[1]
    );

    // 已存在的远端文件内容不能被覆盖：下载回来应与 original 一致。
    let copy = local_dir.join("copy.txt");
    let fetched = mcp.transfer(json!({
        "host": host,
        "op": "get",
        "local": local_text(&copy),
        "remote": remote_existing,
    }));
    assert_ok(&fetched);
    assert_eq!(
        std::fs::read(&copy).expect("读取回传文件"),
        b"original content"
    );

    // overwrite=true 时才允许替换远端目标。
    std::fs::write(&existing, b"replaced content").expect("改写本机文件");
    let overwritten = mcp.transfer(json!({
        "host": host,
        "op": "put",
        "local": local_text(&existing),
        "remote": remote_existing,
        "overwrite": true,
    }));
    assert_ok(&overwritten);
    let replaced_copy = local_dir.join("replaced.txt");
    let replaced = mcp.transfer(json!({
        "host": host,
        "op": "get",
        "local": local_text(&replaced_copy),
        "remote": remote_existing,
    }));
    assert_ok(&replaced);
    assert_eq!(
        std::fs::read(&replaced_copy).expect("读取替换后的文件"),
        b"replaced content"
    );

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn transfer_missing_remote_file_is_not_found_while_others_succeed() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local_dir = mcp.work_dir.join("not-found");
    std::fs::create_dir_all(&local_dir).expect("创建 not-found 测试目录");
    let source = local_dir.join("source.txt");
    let missing_target = local_dir.join("missing.txt");
    std::fs::write(&source, b"source content").expect("写源文件");

    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "get", "local": local_text(&missing_target), "remote": format!("{remote_dir}/does-not-exist.txt") },
            { "op": "put", "local": local_text(&source), "remote": format!("{remote_dir}/source.txt") },
        ],
    }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("ok"), Some(&json!(false)));
    assert_eq!(payload.get("succeeded"), Some(&json!(1)));
    assert_eq!(payload.get("failed"), Some(&json!(1)));
    let results = transfer_entries(&result);
    assert_eq!(entry_code(&results[0]), Some("not_found"), "{}", results[0]);
    assert_eq!(results[1].get("ok"), Some(&json!(true)), "{}", results[1]);
    assert!(!missing_target.exists(), "失败条目不应留下本机目标文件");

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn transfer_paths_outside_sandbox_are_policy_denied() {
    let Some(target) = test_target() else {
        return;
    };
    let sandbox_name = format!("ssh-bridge-sandbox-{}", std::process::id());
    let local_sandbox_root = std::env::temp_dir().to_string_lossy().replace('\\', "/");
    // POSIX 主机上全局 sandbox 同时是本机沙箱，因此远端根必须罩住本机临时目录，
    // 否则沙箱内条目会先在本机侧被拒。Windows 上远端 POSIX 路径不参与本机检查。
    let (global_sandbox, remote_sandbox) = if cfg!(windows) {
        let root = format!("/tmp/{sandbox_name}");
        (root.clone(), root)
    } else {
        (
            local_sandbox_root.clone(),
            format!("{local_sandbox_root}/{sandbox_name}"),
        )
    };
    // 远端沙箱沿用命令策略的全局 sandbox（它本来就是远端 POSIX 路径）；
    // 即使 mode=blacklist（命令执行不做沙箱检查），transfer 也会执行它。
    let policy = format!(
        "mode = \"blacklist\"\nsandbox = [\"{global_sandbox}\"]\n\n[transfer]\nlocal_sandbox = [\"{local_sandbox_root}\"]\n"
    );
    let mut mcp = Mcp::start_with_policy(&target.password, Some(&policy));
    mcp.initialize();
    let host = target.spec();
    let created = mcp.exec(&host, &format!("mkdir -p {remote_sandbox}"), Some(5000));
    assert_not_error(&created);

    let local_dir = mcp.work_dir.join("sandbox");
    std::fs::create_dir_all(&local_dir).expect("创建沙箱测试目录");
    let allowed_local = local_dir.join("allowed.txt");
    std::fs::write(&allowed_local, b"allowed").expect("写沙箱内文件");
    // 本机沙箱外且确实存在的文件：Windows 用系统文件，POSIX 用 /etc 下的文件。
    let outside_local = if cfg!(windows) {
        std::path::PathBuf::from("C:/Windows/win.ini")
    } else {
        std::path::PathBuf::from("/etc/hostname")
    };
    let allowed_remote = format!("{remote_sandbox}/allowed.txt");
    let outside_remote = format!("/etc/ssh-bridge-outside-{}", std::process::id());

    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&allowed_local), "remote": allowed_remote },
            { "op": "put", "local": local_text(&allowed_local), "remote": outside_remote },
            { "op": "get", "local": local_text(&local_dir.join("hostname.txt")), "remote": "/etc/hostname" },
            { "op": "put", "local": local_text(&outside_local), "remote": format!("{remote_sandbox}/outside.txt") },
        ],
    }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("ok"), Some(&json!(false)));
    assert_eq!(
        payload
            .get("sandbox")
            .and_then(|sandbox| sandbox.get("enforced")),
        Some(&json!(true))
    );
    assert_eq!(
        payload.get("policy").and_then(|policy| policy.get("mode")),
        Some(&json!("blacklist")),
        "transfer 沙箱与命令策略模式无关"
    );
    let results = transfer_entries(&result);
    assert_eq!(results[0].get("ok"), Some(&json!(true)), "{}", results[0]);
    for (index, entry) in results.iter().enumerate().skip(1) {
        assert_eq!(
            entry_code(entry),
            Some("policy_denied"),
            "第 {index} 条应在沙箱外被拒：{entry}"
        );
        assert_eq!(entry.get("ok"), Some(&json!(false)));
    }

    let _ = mcp.exec(&host, &format!("rm -rf {remote_sandbox}"), Some(5000));
}

#[test]
fn transfer_local_protected_paths_are_denied_in_both_directions() {
    let Some(target) = test_target() else {
        return;
    };
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("测试需要家目录来构造受保护路径");
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = format!("/tmp/ssh-bridge-protect-{}", std::process::id());
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local_ok = mcp.work_dir.join("plain.txt");
    std::fs::write(&local_ok, b"plain").expect("写普通文件");
    let protected_ssh = home.join(".ssh").join("ssh-bridge-protect-probe");
    let protected_config = home
        .join(".ssh_bridge")
        .join("ssh-bridge-protect-probe.toml");
    let remote_ok = format!("{remote_dir}/plain.txt");
    let remote_probe = format!("{remote_dir}/probe.txt");

    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&local_ok), "remote": remote_ok },
            { "op": "put", "local": local_text(&protected_ssh), "remote": remote_probe },
            { "op": "get", "local": local_text(&protected_config), "remote": remote_probe },
        ],
    }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("ok"), Some(&json!(false)));
    let entries = transfer_entries(&result);
    assert_eq!(entries[0].get("ok"), Some(&json!(true)), "{}", entries[0]);
    for (index, entry) in entries.iter().enumerate().skip(1) {
        assert_eq!(
            entry_code(entry),
            Some("policy_denied"),
            "第 {index} 条应被本机保护拒绝：{entry}"
        );
        let message = entry
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("受保护路径"),
            "拒绝原因应点名保护：{message}"
        );
    }
    assert!(!protected_config.exists(), "get 不应在本机创建受保护文件");

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn transfer_bad_shape_returns_copyable_example() {
    // 形状错误在解析 host、建连之前就返回，不需要靶机。
    let mut mcp = Mcp::start("unused");
    mcp.initialize();

    for (label, arguments) in [
        ("缺少条目形状", json!({ "host": "example" })),
        (
            "两种形状混用",
            json!({
                "host": "example",
                "entries": [{ "op": "put", "local": "/tmp/a", "remote": "/tmp/b" }],
                "op": "put",
                "local": "/tmp/c",
                "remote": "/tmp/d",
            }),
        ),
        ("空 entries", json!({ "host": "example", "entries": [] })),
        (
            "未知字段",
            json!({
                "host": "example",
                "op": "put",
                "local": "/tmp/a",
                "remote": "/tmp/b",
                "unexpected": true,
            }),
        ),
        ("超过条目上限", {
            let entries: Vec<Value> = (0..=32)
                .map(|index| {
                    json!({
                        "op": "put",
                        "local": format!("/tmp/a{index}"),
                        "remote": format!("/tmp/b{index}"),
                    })
                })
                .collect();
            json!({ "host": "example", "entries": entries })
        }),
    ] {
        let result = mcp.transfer(arguments);
        assert!(is_error(&result), "{label} 应是工具错误：{result}");
        let payload = structured(&result);
        assert_eq!(
            payload.get("code").and_then(Value::as_str),
            Some("bad_input"),
            "{label} 应返回 bad_input：{payload}"
        );
        let example = payload
            .get("example")
            .unwrap_or_else(|| panic!("{label} 的结果应附 example：{payload}"));
        assert!(
            example.get("host").and_then(Value::as_str).is_some(),
            "example 应是完整参数：{example}"
        );
        let entries = example
            .get("entries")
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("example 应给出 entries[] 形状：{example}"));
        assert!(!entries.is_empty());
        for entry in entries {
            assert!(entry.get("op").is_some());
            assert!(entry.get("local").is_some());
            assert!(entry.get("remote").is_some());
        }
    }
}

#[test]
fn transfer_size_limits_report_actual_bytes() {
    let Some(target) = test_target() else {
        return;
    };
    let policy = "[transfer]\nmax_entry_bytes = 16\nmax_total_bytes = 24\n";
    let mut mcp = Mcp::start_with_policy(&target.password, Some(policy));
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local_dir = mcp.work_dir.join("limits");
    std::fs::create_dir_all(&local_dir).expect("创建限流测试目录");
    let small_a = local_dir.join("small-a.txt");
    let small_b = local_dir.join("small-b.txt");
    let small_c = local_dir.join("small-c.txt");
    let big = local_dir.join("big.txt");
    std::fs::write(&small_a, [b'a'; 10]).expect("写 small-a");
    std::fs::write(&small_b, [b'b'; 10]).expect("写 small-b");
    std::fs::write(&small_c, [b'c'; 10]).expect("写 small-c");
    std::fs::write(&big, [b'd'; 20]).expect("写 big");

    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&small_a), "remote": format!("{remote_dir}/a.txt") },
            { "op": "put", "local": local_text(&small_b), "remote": format!("{remote_dir}/b.txt") },
            { "op": "put", "local": local_text(&small_c), "remote": format!("{remote_dir}/c.txt") },
            { "op": "put", "local": local_text(&big), "remote": format!("{remote_dir}/big.txt") },
        ],
    }));
    assert_not_error(&result);
    let payload = structured(&result);
    assert_eq!(payload.get("succeeded"), Some(&json!(2)));
    assert_eq!(payload.get("failed"), Some(&json!(2)));
    let results = transfer_entries(&result);
    assert_eq!(results[0].get("ok"), Some(&json!(true)));
    assert_eq!(results[1].get("ok"), Some(&json!(true)));
    assert_eq!(entry_code(&results[2]), Some("too_large"), "{}", results[2]);
    let total_message = results[2]
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        total_message.contains("10") && total_message.contains("24"),
        "总上限错误应说明实际大小与上限：{total_message}"
    );
    assert_eq!(entry_code(&results[3]), Some("too_large"), "{}", results[3]);
    let entry_message = results[3]
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        entry_message.contains("20") && entry_message.contains("16"),
        "单条目上限错误应说明实际大小与上限：{entry_message}"
    );

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

/// 交互式命令拿到输入后继续、给出预期退出码，并且输入不会变成下一条命令。
#[test]
fn input_answers_interactive_read_and_never_becomes_a_command() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let blocked = mcp.exec(&host, "read -p 'confirm: ' x; echo got:$x", Some(500));
    assert_not_error(&blocked);
    let payload = structured(&blocked);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(true)),
        "没有输入时 read 应阻塞到超时：{payload}"
    );
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("RUNNING"),
        "阻塞中的命令应让终端停在 RUNNING：{payload}"
    );
    let sent = mcp.input(&host, None, json!({ "data": "y\n" }));
    assert_ok(&sent);
    assert_eq!(
        structured(&sent).get("bytes"),
        Some(&json!(2)),
        "应报告写入的两个字节：{sent}"
    );

    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
    let payload = structured(&exited);
    assert_eq!(payload.get("state").and_then(Value::as_str), Some("IDLE"));
    assert_eq!(payload.get("last_exit_code"), Some(&json!(0)));

    let screen = mcp.screen(&host, None, None, Some(50));
    assert!(
        screen_text(&screen).contains("got:y"),
        "输入应被 read 读走并进入命令输出：{}",
        screen_text(&screen)
    );

    // 输入没有变成下一条命令：后续命令的输出里不应出现任何被当成命令的痕迹。
    let after = mcp.exec(&host, "echo TRAIL", Some(5000));
    assert_ok(&after);
    assert_eq!(stdout_of(&after), "TRAIL\n", "命令边界必须干净：{after}");
}

/// ctrl-c 中断长命令：终端回到 IDLE，退出码 130，后续命令照常执行。
#[test]
fn ctrl_c_interrupts_running_command_and_terminal_returns_to_idle() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let pending = mcp.exec(&host, "sleep 30", Some(300));
    assert_not_error(&pending);
    assert_eq!(
        structured(&pending).get("timed_out"),
        Some(&json!(true)),
        "sleep 30 应在 300ms 后超时：{pending}"
    );
    assert_eq!(
        structured(&pending).get("state").and_then(Value::as_str),
        Some("RUNNING")
    );

    let sent = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&sent);
    let payload = structured(&sent);
    assert_eq!(payload.get("interrupted"), Some(&json!(true)));
    assert_eq!(payload.get("keys"), Some(&json!(["ctrl-c"])));
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("IDLE"),
        "ctrl-c 返回时终端应已回到 IDLE：{payload}"
    );

    // 被中断的命令退出码应为 130。此时终端已 IDLE，wait 立即返回；
    // 必须在跑下一条命令之前断言，否则 last_exit_code 会被新命令覆盖。
    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
    let payload = structured(&exited);
    assert_eq!(
        payload.get("last_exit_code"),
        Some(&json!(130)),
        "被 SIGINT 结束的命令退出码应为 130：{payload}"
    );

    // 紧接着就能执行下一条命令，不必再等。
    let after = mcp.exec(&host, "echo ok", Some(5000));
    assert_ok(&after);
    assert_eq!(stdout_of(&after), "ok\n");
}

/// ctrl-d 关闭 stdin：等输入的 cat 读到 EOF 后正常结束。
#[test]
fn ctrl_d_closes_stdin_and_ends_cat() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let blocked = mcp.exec(&host, "cat", Some(500));
    assert_not_error(&blocked);
    assert_eq!(
        structured(&blocked).get("timed_out"),
        Some(&json!(true)),
        "cat 应等输入而不是立刻 EOF：{blocked}"
    );

    let sent = mcp.input(&host, None, json!({ "keys": ["ctrl-d"] }));
    assert_ok(&sent);
    assert_eq!(structured(&sent).get("eof"), Some(&json!(true)));

    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
    let payload = structured(&exited);
    assert_eq!(payload.get("state").and_then(Value::as_str), Some("IDLE"));
    assert_eq!(payload.get("last_exit_code"), Some(&json!(0)));

    let after = mcp.exec(&host, "echo ok", Some(5000));
    assert_ok(&after);
    assert_eq!(stdout_of(&after), "ok\n");
}

/// 终端不在跑命令时拒绝输入：不排队，也不影响下一条命令。
#[test]
fn input_on_idle_terminal_is_rejected_instead_of_queued() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let rejected = mcp.input(&host, None, json!({ "data": "echo PWNED\n" }));
    assert!(is_error(&rejected), "IDLE 时发输入应报错：{rejected}");
    assert_eq!(
        structured(&rejected).get("code").and_then(Value::as_str),
        Some("bad_input"),
        "应返回 bad_input：{rejected}"
    );

    let both = mcp.exec(&host, "sleep 30", Some(200));
    assert_not_error(&both);
    let rejected = mcp.input(&host, None, json!({ "data": "x", "keys": ["ctrl-c"] }));
    assert_eq!(
        structured(&rejected).get("code").and_then(Value::as_str),
        Some("bad_input"),
        "data 与 keys 同时出现应被拒绝：{rejected}"
    );
    // 收尾：真的中断掉 sleep，别把 RUNNING 留给后续调用。
    let interrupted = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);

    // 被拒绝的输入没有排队：下一条命令读不到任何东西。
    let ran = mcp.exec(&host, "read -t 1 x; echo done:$?", Some(5000));
    assert_ok(&ran);
    assert!(
        !stdout_of(&ran).contains("PWNED"),
        "被拒绝的输入不得变成下一条命令：{ran}"
    );
    assert!(
        !stdout_of(&ran).starts_with("done:0"),
        "read 不应读到任何排队输入：{ran}"
    );
}

/// 没被命令读走的输入不会留在 FIFO 里变成下一条命令。
#[test]
fn unconsumed_input_is_discarded_at_the_command_boundary() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let pending = mcp.exec(&host, "sleep 30", Some(300));
    assert_not_error(&pending);
    assert_eq!(
        structured(&pending).get("state").and_then(Value::as_str),
        Some("RUNNING")
    );

    // sleep 不读 stdin：这些字节留在 FIFO 缓冲里。
    let sent = mcp.input(&host, None, json!({ "data": "echo PWNED\n" }));
    assert_ok(&sent);

    let interrupted = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
    assert_eq!(
        structured(&exited).get("state").and_then(Value::as_str),
        Some("IDLE")
    );

    let after = mcp.exec(&host, "echo AFTER", Some(5000));
    assert_ok(&after);
    assert_eq!(stdout_of(&after), "AFTER\n");
    let screen = mcp.screen(&host, None, None, Some(100));
    assert!(
        !screen_text(&screen).contains("PWNED"),
        "残留输入不得被执行或回显：{}",
        screen_text(&screen)
    );
}

/// 构造本地凭据：只配 sudo 口令与注入开关。
fn sudo_credentials(host: &str, password: &str, allow: bool) -> String {
    format!("[hosts.\"{host}\"]\nsudo_password = \"{password}\"\nallow_sudo_injection = {allow}\n")
}

/// allow_sudo_injection=true：sudo 提示出现后口令自动填进去，命令成功，
/// 且口令不出现在结果、屏幕与审计里。
#[test]
fn sudo_prompt_is_answered_silently_when_injection_is_allowed() {
    let Some(target) = test_target() else {
        return;
    };
    let host = target.spec();
    let credentials = sudo_credentials(&host, &target.password, true);
    let mut mcp = Mcp::start_with_credentials(&target.password, &credentials);
    mcp.initialize();

    // sudo -k 清掉可能残留的时间戳，确保这次一定出现口令提示。
    let result = mcp.exec(&host, "sudo -k; sudo -S id", Some(5000));
    assert_ok(&result);
    let payload = structured(&result);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(false)),
        "注入后 sudo 应在超时前结束：{payload}"
    );
    assert_eq!(
        payload.get("last_exit_code"),
        Some(&json!(0)),
        "注入口令后 sudo 应成功：{payload}"
    );
    assert!(
        stdout_of(&result).contains("uid=0"),
        "sudo id 应给出 root 身份：{}",
        stdout_of(&result)
    );

    let screen = mcp.screen(&host, None, None, Some(200));
    let screen_text = screen_text(&screen).to_string();
    let rendered = serde_json::to_string(&result).expect("结果应可序列化");
    assert!(
        !rendered.contains(&target.password),
        "返回体不得出现 sudo 口令：{rendered}"
    );
    assert!(
        !screen_text.contains(&target.password),
        "屏幕不得出现 sudo 口令：{screen_text}"
    );
    let audit = std::fs::read_to_string(mcp.audit_path()).expect("审计文件应可读");
    assert!(
        !audit.contains(&target.password),
        "审计不得出现 sudo 口令：{audit}"
    );
}

/// 伪造 sudo 提示：命令文本里有 sudo，但后面跟着会读 stdin 的 cat；
/// 口令不得注入，也不得出现在返回体或屏幕里。
#[test]
fn spoofed_sudo_prompt_does_not_receive_the_password() {
    let Some(target) = test_target() else {
        return;
    };
    let host = target.spec();
    let credentials = sudo_credentials(&host, &target.password, true);
    let mut mcp = Mcp::start_with_credentials(&target.password, &credentials);
    mcp.initialize();

    let spoof = mcp.exec(&host, "sudo echo '[sudo] password for x:'; cat", Some(1500));
    let rendered = serde_json::to_string(&spoof).expect("结果应可序列化");
    assert!(
        !rendered.contains(&target.password),
        "返回体不得出现 sudo 口令：{rendered}"
    );
    let screen = mcp.screen(&host, None, None, Some(100));
    assert!(
        !screen_text(&screen).contains(&target.password),
        "屏幕不得出现 sudo 口令：{}",
        screen_text(&screen)
    );

    let interrupted = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let _ = mcp.wait(&host, None, "exit", None, None, Some(5000));
}

/// allow_sudo_injection=false：提示出现也不注入，sudo 一直等口令。
#[test]
fn sudo_prompt_is_not_answered_when_injection_is_disabled() {
    let Some(target) = test_target() else {
        return;
    };
    let host = target.spec();
    let credentials = sudo_credentials(&host, &target.password, false);
    let mut mcp = Mcp::start_with_credentials(&target.password, &credentials);
    mcp.initialize();

    let blocked = mcp.exec(&host, "sudo -k; sudo -S id", Some(1200));
    assert_not_error(&blocked);
    let payload = structured(&blocked);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(true)),
        "关闭注入时 sudo 应一直等口令：{payload}"
    );
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("RUNNING")
    );
    assert!(
        !stdout_of(&blocked).contains("uid=0"),
        "关闭注入时不得提权成功：{blocked}"
    );

    // 收尾：中断等待口令的 sudo，让终端回到 IDLE。
    let interrupted = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
    assert_eq!(
        structured(&exited).get("state").and_then(Value::as_str),
        Some("IDLE")
    );

    let screen = mcp.screen(&host, None, None, Some(200));
    let text = screen_text(&screen).to_string();
    assert!(!text.contains("uid=0"), "屏幕不应出现 root 身份：{text}");
    assert!(
        !text.contains(&target.password),
        "屏幕不得出现 sudo 口令：{text}"
    );
}

/// allow_sudo_injection=true 但没配 sudo_password：同样不注入。
#[test]
fn sudo_prompt_is_not_answered_without_a_configured_password() {
    let Some(target) = test_target() else {
        return;
    };
    let host = target.spec();
    let credentials = format!("[hosts.\"{host}\"]\nallow_sudo_injection = true\n");
    let mut mcp = Mcp::start_with_credentials(&target.password, &credentials);
    mcp.initialize();

    let blocked = mcp.exec(&host, "sudo -k; sudo -S id", Some(1200));
    assert_not_error(&blocked);
    let payload = structured(&blocked);
    assert_eq!(
        payload.get("timed_out"),
        Some(&json!(true)),
        "没配口令时 sudo 应一直等口令：{payload}"
    );
    assert!(!stdout_of(&blocked).contains("uid=0"));

    let interrupted = mcp.input(&host, None, json!({ "keys": ["ctrl-c"] }));
    assert_ok(&interrupted);
    let exited = mcp.wait(&host, None, "exit", None, None, Some(5000));
    assert_ok(&exited);
}

/// 读取审计文件并逐行解析；任何一行不合法都算缺陷。
fn audit_lines(path: &std::path::Path) -> Vec<Value> {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读取审计文件 {} 失败：{error}", path.display()));
    content
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("审计行不是合法 JSON：{line}: {error}"))
        })
        .collect()
}

fn last_audit_line(path: &std::path::Path) -> Value {
    audit_lines(path)
        .pop()
        .unwrap_or_else(|| panic!("审计文件 {} 没有记录", path.display()))
}

fn rotated_audit_path(path: &std::path::Path) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(".1");
    PathBuf::from(text)
}

/// 命令里用的路径文本：统一 `/`，与审计实现里的规范化一致（shell 也不会吃掉反斜杠）。
fn audit_path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn audit_records_one_complete_line_per_exec() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    // initialize / tools-list 不是工具调用，不产生审计行。
    assert!(
        !mcp.audit_path().exists(),
        "握手阶段不应写审计文件：{}",
        mcp.audit_path().display()
    );

    let host = target.spec();
    let result = mcp.exec(&host, "echo audit-marker", Some(5000));
    assert_ok(&result);

    let audit = mcp.audit_path().to_path_buf();
    let parsed = audit_lines(&audit);
    assert_eq!(parsed.len(), 1, "一次 exec 应恰好一行审计");
    let line = &parsed[0];
    for field in [
        "ts",
        "tool",
        "host",
        "command",
        "ok",
        "result_bytes",
        "duration_ms",
    ] {
        assert!(line.get(field).is_some(), "审计行缺少字段 {field}：{line}");
    }
    assert_eq!(line["tool"], "terminal_exec");
    assert_eq!(line["host"], json!(host));
    assert_eq!(line["command"], "echo audit-marker");
    assert_eq!(line["terminal"], "main");
    assert_eq!(line["ok"], true);
    assert!(
        line["result_bytes"].as_u64().unwrap_or(0) > 0,
        "result_bytes 应记录结果大小：{line}"
    );
    assert!(line.get("error_code").is_none());
    let ts = line["ts"].as_str().expect("ts 应是字符串");
    assert!(
        ts.len() >= 20 && ts.contains('T') && ts.ends_with('Z'),
        "ts 应是 RFC3339 UTC：{ts}"
    );
    assert!(
        line.get("policy_rule").is_none(),
        "成功的调用不应带 policy_rule：{line}"
    );
    assert_eq!(line["policy_mode"], "blacklist");
    assert_eq!(line["connection"], "new");
    assert_eq!(line["state"], "IDLE");
    assert_eq!(line["timed_out"], false);
    assert_eq!(line["truncated"], false);

    let second = mcp.exec(&host, "echo audit-marker-2", Some(5000));
    assert_ok(&second);
    assert_eq!(audit_lines(&audit).len(), 2, "每次调用都单独占一行");
}

#[test]
fn audit_records_timeout_and_terminal_state() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();

    let timed = mcp.exec(&host, "sleep 3", Some(300));
    assert_not_error(&timed);
    assert_eq!(
        structured(&timed).get("timed_out"),
        Some(&json!(true)),
        "sleep 3 应在 300ms 后超时：{timed}"
    );

    let audit = mcp.audit_path().to_path_buf();
    let parsed = audit_lines(&audit);
    let line = parsed.last().expect("超时调用应留下审计行");
    assert_eq!(line["command"], "sleep 3");
    assert_eq!(line["timed_out"], true);
    assert_eq!(line["state"], "RUNNING", "超时后终端应仍是 RUNNING：{line}");
    assert!(
        line.get("connection").is_some(),
        "审计行应带 connection：{line}"
    );
    assert_eq!(line["policy_mode"], "blacklist");
}

#[test]
fn audit_records_policy_denied_with_rule() {
    // 策略判定发生在建连之前，用一个不会被连接的地址即可。
    let mut mcp = Mcp::start("unused");
    mcp.initialize();
    let result = mcp.exec("nobody@127.0.0.1:1", "rm -rf /", Some(1000));
    assert!(is_error(&result), "内置红线应拒绝：{result}");

    let line = last_audit_line(mcp.audit_path());
    assert_eq!(line["tool"], "terminal_exec");
    assert_eq!(line["host"], "nobody@127.0.0.1:1");
    assert_eq!(line["command"], "rm -rf /");
    assert_eq!(line["ok"], false);
    assert_eq!(line["error_code"], "policy_denied");
    assert_eq!(line["policy_rule"], "redline:rm-root");
}

#[test]
fn shell_write_to_audit_file_is_policy_denied() {
    // 不建连：写审计文件在策略层就被拦下。
    let mut mcp = Mcp::start("unused");
    mcp.initialize();
    let command = format!("echo x > '{}'", audit_path_text(mcp.audit_path()));
    let result = mcp.exec("nobody@127.0.0.1:1", &command, Some(1000));
    assert!(is_error(&result), "写审计文件应被拒绝：{result}");
    let payload = structured(&result);
    assert_eq!(payload["code"], "policy_denied");
    assert_eq!(payload["rule"], "redline:audit-write");
    assert_eq!(payload["executed"], false);

    let line = last_audit_line(mcp.audit_path());
    assert_eq!(line["error_code"], "policy_denied");
    assert_eq!(line["policy_rule"], "redline:audit-write");
    assert_eq!(line["command"], json!(command));
    assert_eq!(line["ok"], false);
}

#[test]
fn audit_transfer_records_entry_count_and_sha256() {
    let Some(target) = test_target() else {
        return;
    };
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let remote_dir = remote_scratch(&mcp);
    let created = mcp.exec(&host, &format!("mkdir -p {remote_dir}"), Some(5000));
    assert_not_error(&created);

    let local = mcp.work_dir.join("audited-upload.txt");
    let content = b"audit transfer payload\n";
    std::fs::write(&local, content).expect("写本机待传文件");
    let result = mcp.transfer(json!({
        "host": host,
        "entries": [
            { "op": "put", "local": local_text(&local), "remote": format!("{remote_dir}/audited.txt") },
        ],
    }));
    assert_not_error(&result);
    assert_ok(&result);

    let line = last_audit_line(mcp.audit_path());
    assert_eq!(line["tool"], "transfer");
    assert_eq!(line["ok"], true);
    assert_eq!(line["transfer_entry_count"], 1);
    let entries = line["transfer_entries"]
        .as_array()
        .unwrap_or_else(|| panic!("传输审计应带 transfer_entries：{line}"));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["index"], 0);
    assert_eq!(entries[0]["op"], "put");
    assert_eq!(entries[0]["sha256"], sha256_hex(content));

    let _ = mcp.exec(&host, &format!("rm -rf {remote_dir}"), Some(5000));
}

#[test]
fn audit_rotates_after_max_bytes_and_keeps_old_file() {
    let Some(target) = test_target() else {
        return;
    };
    // max_bytes 从策略配置读；路径仍由 SSH_BRIDGE_AUDIT 指向临时目录。
    let mut mcp = Mcp::start_with_policy(&target.password, Some("[audit]\nmax_bytes = 400\n"));
    mcp.initialize();
    let host = target.spec();
    for index in 0..6 {
        let result = mcp.exec(&host, &format!("echo rotate-{index}"), Some(5000));
        assert_ok(&result);
    }

    let audit = mcp.audit_path().to_path_buf();
    let rotated = rotated_audit_path(&audit);
    assert!(
        rotated.exists(),
        "超过 max_bytes 后应生成 {}",
        rotated.display()
    );
    let current = audit_lines(&audit);
    let old = audit_lines(&rotated);
    assert!(!current.is_empty(), "当前审计文件不应为空");
    assert!(!old.is_empty(), "旧审计文件应保留且可读");
    assert!(
        std::fs::metadata(&rotated)
            .map(|meta| meta.len())
            .unwrap_or(u64::MAX)
            <= 400,
        "轮转出去的旧文件不应超过阈值"
    );
    assert_eq!(
        current.last().and_then(|line| line["command"].as_str()),
        Some("echo rotate-5"),
        "最新一行应留在当前文件"
    );
    for line in old.iter().chain(current.iter()) {
        assert_eq!(line["tool"], "terminal_exec");
    }
}

#[test]
fn audit_write_failure_is_visible_but_does_not_fail_the_call() {
    // 把审计路径的父级做成普通文件，模拟无法创建目录/写入。
    let blocker = std::env::temp_dir().join(format!(
        "ssh-bridge-audit-blocker-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&blocker, b"not a directory").expect("写审计占位文件");
    let mut mcp = Mcp::start_with_audit("unused", blocker.join("audit.jsonl"));
    mcp.initialize();

    let result = mcp.exec("nobody@127.0.0.1:1", "rm -rf /", Some(1000));
    assert!(is_error(&result), "调用本身仍按策略拒绝：{result}");
    let payload = structured(&result);
    assert_eq!(payload["code"], "policy_denied");
    assert!(
        payload["audit_warning"]
            .as_str()
            .unwrap_or_default()
            .contains("审计写入失败"),
        "写失败必须显式提示：{payload}"
    );
    assert_eq!(payload["audit_write_failures"], 1);

    let _ = std::fs::remove_file(&blocker);
}

/// 断线重连用例靠本机 WSL 的 systemd 控制靶机 sshd；Linux CI 的容器靶机没有这套控制面。
fn require_wsl_control() -> bool {
    if Command::new("wsl").arg("--version").output().is_ok() {
        return true;
    }
    eprintln!("跳过断线重连用例：需要本机 wsl 控制靶机 sshd");
    false
}

/// 在靶机（WSL 里的 systemd 服务）上执行一条 sshd 控制命令。
/// 断线重连用例必须制造真实的连接中断，所以命令失败直接 panic，不静默跳过。
fn sshd_control(script: &str) {
    let status = Command::new("wsl")
        .args([
            "-d",
            "Ubuntu-24.04",
            "-u",
            "root",
            "--",
            "bash",
            "-lc",
            script,
        ])
        .status()
        .unwrap_or_else(|error| panic!("调用 wsl 控制靶机 sshd 失败：{error}"));
    assert!(status.success(), "wsl 命令失败：{script}");
}

/// 等靶机端口重新可连；sshd 重启不是瞬时完成的。
fn wait_for_sshd(host: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if std::net::TcpStream::connect(host).is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "靶机 sshd 未在 30 秒内恢复监听：{host}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// 断开靶机 ssh.service 上所有已建立的 SSH 会话。Ubuntu 的 `ssh.service` 是
/// KillMode=process：只重启监听进程不会杀掉既有会话。每个会话的 privsep 监视进程
/// 是监听进程的直接子进程，按父进程精确清理，不会误伤另一个 sshd 实例。
fn drop_sshd_sessions() {
    sshd_control("pkill -P $(systemctl show -p MainPID --value ssh) sshd || true");
}

fn stop_sshd() {
    drop_sshd_sessions();
    sshd_control("systemctl stop ssh");
}

fn start_sshd(host: &str) {
    sshd_control("systemctl start ssh");
    wait_for_sshd(host);
}

/// 重启靶机 sshd：既有连接全部断开，但服务很快恢复监听。
fn restart_sshd(host: &str) {
    drop_sshd_sessions();
    sshd_control("systemctl restart ssh");
    wait_for_sshd(host);
    // 让桥进程里的连接任务先把旧 TCP 断掉；模型的下一次调用也有这段自然延迟。
    thread::sleep(Duration::from_millis(200));
}

/// 无论用例断言是否失败，离开作用域时都把靶机 sshd 拉起来，避免污染后续用例。
struct RestoreSshd {
    host: String,
}

impl Drop for RestoreSshd {
    fn drop(&mut self) {
        let _ = Command::new("wsl")
            .args([
                "-d",
                "Ubuntu-24.04",
                "-u",
                "root",
                "--",
                "bash",
                "-lc",
                "systemctl start ssh",
            ])
            .status();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(&self.host).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// 读回登录目录：重连后默认终端的 pwd 必须回到这里，证明不是旧会话。
fn login_dir(mcp: &mut Mcp, host: &str) -> String {
    let result = mcp.exec(host, "printf '%s\\n' \"$HOME\"", None);
    assert_not_error(&result);
    let home = stdout_of(&result).trim().to_string();
    assert!(!home.is_empty(), "登录目录不应为空：{result}");
    home
}

#[test]
fn sshd_restart_reconnects_and_reports_environment_reset_once() {
    let Some(target) = test_target() else {
        return;
    };
    if !require_wsl_control() {
        return;
    }
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let home = login_dir(&mut mcp, &host);

    assert_not_error(&mcp.exec(&host, "cd /tmp", None));
    assert_not_error(&mcp.exec(&host, "export BRIDGE_RESET_MARK=before", None));
    let derived = created_id(&mcp.manage(&host, "create", None, None));
    assert_not_error(&mcp.exec_on(&host, Some(&derived), "cd /", None));
    assert_eq!(stdout_of(&mcp.exec(&host, "pwd", None)), "/tmp\n");

    restart_sshd(&target.host);

    // 模型的下一次调用：无需额外指令，桥自己重连并重建默认终端。
    let after = mcp.exec(
        &host,
        "pwd; printf '%s\\n' \"${BRIDGE_RESET_MARK:-missing}\"",
        None,
    );
    assert_ok(&after);
    let payload = structured(&after);
    assert_eq!(
        payload.get("environment_reset"),
        Some(&json!(true)),
        "重连后的本次返回必须标记环境重置：{payload}"
    );
    let warning = payload
        .get("warning")
        .and_then(Value::as_str)
        .expect("重连后应带高优先级警告文本");
    for needle in ["工作目录", "环境变量", "后台进程"] {
        assert!(
            warning.contains(needle),
            "警告文本应列出丢失的 {needle}：{warning}"
        );
    }
    assert_eq!(
        payload.get("terminal").and_then(Value::as_str),
        Some("main"),
        "重放落在默认终端：{payload}"
    );
    assert_eq!(
        stdout_of(&after),
        format!("{home}\nmissing\n"),
        "重连后必须是新会话：目录回到登录目录、导出变量已丢失"
    );

    // 旧终端 id 在重连后作废，并附当前终端清单。
    let stale = mcp.exec_on(&host, Some(&derived), "pwd", None);
    assert!(is_error(&stale), "旧终端 id 应失效：{stale}");
    assert_eq!(
        structured(&stale).get("code").and_then(Value::as_str),
        Some("unknown_terminal")
    );
    let terminals = structured(&stale)
        .get("terminals")
        .and_then(Value::as_array)
        .expect("未知终端应附当前清单");
    assert!(
        terminals
            .iter()
            .any(|terminal| terminal.get("terminal").and_then(Value::as_str) == Some("main")),
        "清单里应有重建后的默认终端：{terminals:?}"
    );

    // 紧接着的第二次调用不再带警告。
    let second = mcp.exec(&host, "true", None);
    assert_ok(&second);
    assert!(
        structured(&second).get("environment_reset").is_none(),
        "提醒只派发一次：{second}"
    );
    assert!(structured(&second).get("warning").is_none());
}

/// 另一台主机的独立 sshd：不随靶机服务重启，用来验证「重连只影响该 host」。
/// 靶机的 ssh.service 监听 2222；这里在 2223 上另起一个实例。
const SECOND_SSHD: &str = "127.0.0.1:2223";
const SECOND_SSHD_PID: &str = "/run/sshd-bridge-test-2223.pid";

fn start_second_sshd() -> SecondSshd {
    let _ = Command::new("wsl")
        .args([
            "-d",
            "Ubuntu-24.04",
            "-u",
            "root",
            "--",
            "bash",
            "-lc",
            &format!("kill $(cat {SECOND_SSHD_PID} 2>/dev/null) 2>/dev/null || true"),
        ])
        .status();
    sshd_control(&format!(
        "mkdir -p /run/sshd; /usr/sbin/sshd -p 2223 -o PidFile={SECOND_SSHD_PID}"
    ));
    wait_for_sshd(SECOND_SSHD);
    SecondSshd
}

/// 用例结束时务必停掉额外的 sshd，避免残留进程占用端口。
struct SecondSshd;

impl Drop for SecondSshd {
    fn drop(&mut self) {
        let _ = Command::new("wsl")
            .args([
                "-d",
                "Ubuntu-24.04",
                "-u",
                "root",
                "--",
                "bash",
                "-lc",
                &format!(
                    "kill $(cat {SECOND_SSHD_PID} 2>/dev/null) 2>/dev/null || true; rm -f {SECOND_SSHD_PID}"
                ),
            ])
            .status();
    }
}

#[test]
fn reconnect_of_one_host_leaves_another_host_untouched() {
    let Some(target) = test_target() else {
        return;
    };
    if !require_wsl_control() {
        return;
    }
    let _second_sshd = start_second_sshd();
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let first = target.spec();
    let second = format!("{}@{SECOND_SSHD}", target.user);
    let first_home = login_dir(&mut mcp, &first);
    let second_home = login_dir(&mut mcp, &second);

    assert_not_error(&mcp.exec(&first, "cd /tmp; export FIRST_MARK=before", None));
    assert_not_error(&mcp.exec(&second, "cd /; export SECOND_MARK=kept", None));

    // 只重启 2222 上的 sshd：第一台主机的连接断掉，第二台主机的实例不受影响。
    restart_sshd(&target.host);

    let reconnected = mcp.exec(
        &first,
        "pwd; printf '%s\\n' \"${FIRST_MARK:-missing}\"",
        None,
    );
    assert_ok(&reconnected);
    assert_eq!(
        structured(&reconnected).get("environment_reset"),
        Some(&json!(true)),
        "第一台主机应自动重连并提醒：{reconnected}"
    );
    assert_eq!(
        stdout_of(&reconnected),
        format!("{first_home}\nmissing\n"),
        "第一台主机重连后是新会话"
    );

    // 第二台主机：会话、目录与导出变量都还在，也不该收到别人的重置提醒。
    let untouched = mcp.exec(
        &second,
        "pwd; printf '%s\\n' \"${SECOND_MARK:-missing}\"",
        None,
    );
    assert_ok(&untouched);
    assert!(
        structured(&untouched).get("environment_reset").is_none(),
        "另一台主机不应被牵连：{untouched}"
    );
    assert_eq!(
        stdout_of(&untouched),
        "/\nkept\n",
        "另一台主机的会话与导出变量必须原样保留"
    );
    assert_eq!(
        structured(&untouched).get("pwd").and_then(Value::as_str),
        Some("/")
    );
    assert_ne!(second_home, "/", "第二台主机的登录目录不应是 /");

    // 第一台主机只提醒一次，重连后继续可用。
    let first_again = mcp.exec(&first, "true", None);
    assert_ok(&first_again);
    assert!(
        structured(&first_again).get("environment_reset").is_none(),
        "第一台主机只提醒一次：{first_again}"
    );
}

#[test]
fn reconnect_failure_reports_connect_failed_and_recovers_after_restart() {
    let Some(target) = test_target() else {
        return;
    };
    if !require_wsl_control() {
        return;
    }
    let mut mcp = Mcp::start(&target.password);
    mcp.initialize();
    let host = target.spec();
    let home = login_dir(&mut mcp, &host);
    assert_not_error(&mcp.exec(&host, "cd /tmp", None));

    let _restore = RestoreSshd {
        host: target.host.clone(),
    };
    stop_sshd();
    thread::sleep(Duration::from_millis(300));

    let failed = mcp.exec(&host, "true", None);
    assert!(is_error(&failed), "sshd 停掉后应是工具错误：{failed}");
    let payload = structured(&failed);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("connect_failed"),
        "重连失败应返回 connect_failed：{payload}"
    );
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .expect("错误应带文案");
    assert!(
        message.contains("重连"),
        "错误文案应说明已尝试重连：{message}"
    );

    // 靶机恢复后，下一次调用自动重连并带一次性提醒。
    start_sshd(&target.host);
    let recovered = mcp.exec(&host, "pwd", None);
    assert_ok(&recovered);
    assert_eq!(
        structured(&recovered).get("environment_reset"),
        Some(&json!(true)),
        "恢复后应重连并提醒：{recovered}"
    );
    assert_eq!(stdout_of(&recovered), format!("{home}\n"));
}

/// 真实靶机上的 Web 观察页：终端跑 `seq 1 50`，浏览器等价客户端应收到对应行。
#[test]
fn web_observer_streams_terminal_output_from_target() {
    let Some(target) = test_target() else {
        return;
    };
    // 先占一个随机端口再释放，让子进程用固定端口启动观察页。
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("探测空闲端口");
    let port = probe.local_addr().expect("读取端口").port();
    drop(probe);

    let mut mcp = Mcp::start_with_web_port(&target.password, Some(port));
    mcp.initialize();

    let (sender, receiver) = channel::<Value>();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let url = format!("ws://127.0.0.1:{port}/ws");
    let socket_thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建 WebSocket 测试运行时");
        runtime.block_on(async move {
            use futures_util::SinkExt;
            use futures_util::StreamExt;
            use tokio_tungstenite::tungstenite::Message;

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                match tokio_tungstenite::connect_async(&url).await {
                    Ok((socket, _)) => break socket,
                    Err(error) if Instant::now() < deadline => {
                        eprintln!("等待观察页就绪：{error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => {
                        eprintln!("无法连接观察页 {url}：{error}");
                        return;
                    }
                }
            };
            let subscribe = json!({"type": "subscribe"}).to_string();
            if socket.send(Message::Text(subscribe.into())).await.is_err() {
                return;
            }
            while !stop_thread.load(Ordering::Relaxed) {
                match tokio::time::timeout(Duration::from_millis(500), socket.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&text)
                            && sender.send(value).is_err()
                        {
                            return;
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                    Ok(Some(Err(_))) | Ok(None) => return,
                    Err(_) => {}
                }
            }
        });
    });

    let host = target.spec();
    assert_ok(&mcp.exec(&host, "seq 1 50", Some(10_000)));

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen_fifty = false;
    while Instant::now() < deadline {
        match receiver.recv_timeout(Duration::from_millis(300)) {
            Ok(event) => {
                if event.get("type").and_then(Value::as_str) != Some("lines")
                    && event.get("type").and_then(Value::as_str) != Some("snapshot")
                {
                    continue;
                }
                if event.get("terminal").and_then(Value::as_str) != Some("main") {
                    continue;
                }
                if let Some(lines) = event.get("lines").and_then(Value::as_array)
                    && lines.iter().any(|line| line.as_str() == Some("50"))
                {
                    seen_fifty = true;
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = socket_thread.join();
    assert!(
        seen_fifty,
        "观察页应收到终端 main 上 seq 1 50 的输出（含最后一行 50）"
    );
}

/// 观察页 WS 客户端：后台线程收帧进 channel，前台通过 outbox 发帧。
/// 测试结束时置 stop 并等线程退出，避免留下悬挂任务。
struct WsClient {
    outbox: std::sync::mpsc::Sender<Value>,
    events: Receiver<Value>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WsClient {
    /// 连接观察页并订阅全部终端；服务尚未就绪时在 10 秒内重试。
    fn connect(port: u16) -> Self {
        let (event_tx, events) = channel::<Value>();
        let (outbox, outbox_rx) = channel::<Value>();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let url = format!("ws://127.0.0.1:{port}/ws");
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("创建 WebSocket 测试运行时");
            runtime.block_on(async move {
                use futures_util::{SinkExt, StreamExt};
                use tokio_tungstenite::tungstenite::Message;

                let deadline = Instant::now() + Duration::from_secs(10);
                let mut socket = loop {
                    match tokio_tungstenite::connect_async(&url).await {
                        Ok((socket, _)) => break socket,
                        Err(error) if Instant::now() < deadline => {
                            eprintln!("等待观察页就绪：{error}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        Err(error) => panic!("无法连接观察页 {url}：{error}"),
                    }
                };
                let subscribe = json!({"type": "subscribe"}).to_string();
                if socket.send(Message::Text(subscribe.into())).await.is_err() {
                    return;
                }
                while !stop_thread.load(Ordering::Relaxed) {
                    // 先把待发命令全部写出去，再收一波帧；两件事都不阻塞太久。
                    while let Ok(value) = outbox_rx.try_recv() {
                        if socket
                            .send(Message::Text(value.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    match tokio::time::timeout(Duration::from_millis(50), socket.next()).await {
                        Ok(Some(Ok(Message::Text(text)))) => {
                            if let Ok(value) = serde_json::from_str::<Value>(&text)
                                && event_tx.send(value).is_err()
                            {
                                return;
                            }
                        }
                        Ok(Some(Ok(_))) => {}
                        Ok(Some(Err(_))) | Ok(None) => return,
                        Err(_) => {}
                    }
                }
            });
        });
        Self {
            outbox,
            events,
            stop,
            thread: Some(thread),
        }
    }

    fn send(&self, value: Value) {
        self.outbox.send(value).expect("WS 客户端线程仍在运行");
    }

    /// 等指定终端的 `state` 事件等于 `wanted`；10 秒内没等到就失败。
    fn wait_state(&self, terminal: &str, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match self.events.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => {
                    if event.get("type").and_then(Value::as_str) == Some("state")
                        && event.get("terminal").and_then(Value::as_str) == Some(terminal)
                        && event.get("state").and_then(Value::as_str) == Some(wanted)
                    {
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!("10 秒内没等到终端 {terminal} 的 state={wanted}");
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 端口被占用时 MCP 仍须可用：观察页是可选项，只警告、不阻断工具面。
/// （多个 agent 各自拉起一个 MCP 进程是常态，先绑到端口的那个提供页面。）
#[test]
fn web_port_in_use_warns_but_keeps_mcp_alive() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("占用一个端口");
    let port = occupied.local_addr().expect("读取端口").port();
    let work_dir = std::env::temp_dir().join(format!(
        "ssh-bridge-web-occupy-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&work_dir).expect("创建测试临时目录");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ssh-bridge"))
        .env("SSH_BRIDGE_CONFIG", work_dir.join("missing_policy.toml"))
        .env("SSH_BRIDGE_KNOWN_HOSTS", work_dir.join("known_hosts"))
        .env("SSH_BRIDGE_SSH_CONFIG", work_dir.join("missing_ssh_config"))
        .env("SSH_BRIDGE_AUDIT", work_dir.join("audit.jsonl"))
        .env(
            "SSH_BRIDGE_LOCAL_CONFIG",
            work_dir.join("missing_credentials.toml"),
        )
        .env("SSH_BRIDGE_WEB_BIND", "127.0.0.1")
        .env("SSH_BRIDGE_WEB_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 ssh-bridge 子进程");

    let mut stdin = child.stdin.take().expect("取到子进程 stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("取到子进程 stdout"));
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "port-conflict", "version": "0"}
            }
        })
    )
    .expect("写入 initialize");
    stdin.flush().expect("刷新 stdin");

    let mut line = String::new();
    stdout.read_line(&mut line).expect("读取 initialize 响应");
    assert!(
        line.contains("\"id\":1"),
        "端口被占用时 MCP 仍应响应 initialize：{line}"
    );

    drop(stdin);
    let status = child.wait().expect("等待子进程退出");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("子进程 stderr 已管道")
        .read_to_string(&mut stderr)
        .expect("读取子进程 stderr");

    assert!(status.success(), "观察页绑不上不应让进程失败：{status}");
    let expected = port.to_string();
    assert!(
        stderr.contains("无法监听") && stderr.contains(&expected),
        "stderr 应说明观察页未启动及端口 {expected}：{stderr}"
    );
    drop(occupied);
}

/// 人类接管是按终端粒度的：接管 main 后模型对它的一切执行类调用都被拒，
/// 另一个终端照常执行；接管期间人类键盘输入让 read 继续；交还后 main 立即恢复。
#[test]
fn human_takeover_blocks_one_terminal_and_releases_without_rebuild() {
    let Some(target) = test_target() else {
        return;
    };
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("探测空闲端口");
    let port = probe.local_addr().expect("读取端口").port();
    drop(probe);

    let mut mcp = Mcp::start_with_web_port(&target.password, Some(port));
    mcp.initialize();
    let host = target.spec();

    // 在 main 上留一条阻塞在 read 的命令；它就是人类接管后要续上的那条。
    let blocked = mcp.exec(&host, "read -p 'confirm: ' x; echo got:$x", Some(500));
    assert_not_error(&blocked);
    assert_eq!(
        structured(&blocked).get("timed_out"),
        Some(&json!(true)),
        "没有输入时 read 应阻塞到超时：{blocked}"
    );

    let worker = created_id(&mcp.manage(&host, "create", Some("worker"), None));
    assert_ok(&mcp.exec_on(&host, Some(&worker), "echo worker-alive", None));

    let ws = WsClient::connect(port);
    ws.send(json!({"type": "takeover", "terminal": "main"}));
    ws.wait_state("main", "LOCKED_BY_HUMAN");

    // 模型侧的三个执行类工具全部被拒，错误码带 terminal 与原因，且不执行。
    let denied = mcp.exec(&host, "echo must-not-run", None);
    assert!(is_error(&denied), "接管后 exec 应被拒绝：{denied}");
    let payload = structured(&denied);
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("locked_by_human"),
        "错误码应为 locked_by_human：{payload}"
    );
    assert_eq!(
        payload.get("terminal").and_then(Value::as_str),
        Some("main")
    );
    assert_eq!(
        payload.get("state").and_then(Value::as_str),
        Some("LOCKED_BY_HUMAN")
    );
    assert_eq!(payload.get("executed"), Some(&json!(false)));
    assert!(
        payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("接管"),
        "错误应说明是人类接管：{payload}"
    );

    let denied_input = mcp.input(&host, None, json!({"data": "nope\n"}));
    assert_eq!(
        structured(&denied_input)
            .get("code")
            .and_then(Value::as_str),
        Some("locked_by_human"),
        "接管后 terminal_input 应被拒：{denied_input}"
    );

    let denied_wait = mcp.wait(&host, None, "exit", None, None, Some(1000));
    assert!(
        is_error(&denied_wait),
        "接管后 terminal_wait 应被拒：{denied_wait}"
    );
    assert_eq!(
        structured(&denied_wait).get("code").and_then(Value::as_str),
        Some("locked_by_human"),
        "wait 也应返回 locked_by_human：{denied_wait}"
    );

    // 只读路径不受影响：读屏与终端列表都能看到接管状态。
    let screen = mcp.screen(&host, None, None, Some(50));
    assert_ok(&screen);
    assert_eq!(
        structured(&screen).get("state").and_then(Value::as_str),
        Some("LOCKED_BY_HUMAN"),
        "读屏应照常可用并报告接管状态：{screen}"
    );
    assert_eq!(
        structured(&screen).get("locked_by_human"),
        Some(&json!(true))
    );
    let listing = mcp.manage(&host, "list", None, None);
    assert_ok(&listing);
    let main_entry = structured(&listing)
        .get("terminals")
        .and_then(Value::as_array)
        .expect("list 应返回 terminals 数组")
        .iter()
        .find(|entry| entry.get("terminal").and_then(Value::as_str) == Some("main"))
        .expect("列表里应有 main")
        .clone();
    assert_eq!(main_entry.get("locked_by_human"), Some(&json!(true)));
    assert_eq!(
        main_entry.get("state").and_then(Value::as_str),
        Some("LOCKED_BY_HUMAN")
    );

    // 粒度：另一个终端的模型调用全程不受影响。
    let other = mcp.exec_on(&host, Some(&worker), "echo worker-ok", None);
    assert_ok(&other);
    assert_eq!(stdout_of(&other), "worker-ok\n");

    // 人类键盘输入写进当前命令的 stdin：read 读到 y，命令结束并打印 got:y。
    ws.send(json!({"type": "input", "terminal": "main", "data": "y\n"}));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        let reading = mcp.screen(&host, None, None, Some(50));
        assert_ok(&reading);
        seen = screen_text(&reading).to_string();
        if seen.contains("got:y") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        seen.contains("got:y"),
        "接管期间的人类输入应让 read 继续：{seen}"
    );

    // 交还：状态回 IDLE，模型下一条指令立即执行，无需重连或重建终端。
    ws.send(json!({"type": "release", "terminal": "main"}));
    ws.wait_state("main", "IDLE");
    let resumed = mcp.exec(&host, "echo after-release", None);
    assert_ok(&resumed);
    assert_eq!(stdout_of(&resumed), "after-release\n");
    let after = mcp.screen(&host, None, None, Some(50));
    assert_eq!(
        structured(&after).get("state").and_then(Value::as_str),
        Some("IDLE"),
        "交还后应回到 IDLE：{after}"
    );
}
