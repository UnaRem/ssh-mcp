//! `/cdp` 的协议集成测试：不依赖 SSH 靶机。
//!
//! 用内存终端注册到 [`Observer`]，在随机端口起真服务，用 tokio-tungstenite
//! 同时扮演 CDP 客户端与观察页浏览器，验证开关、握手、订阅顺序、错误码、
//! 终端清单与两个北向的事件一致性。

use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use ssh_bridge::cdp;
use ssh_bridge::web::{
    FeedDelta, FeedInfo, FeedSnapshot, HumanInputFuture, Observer, TerminalFeed, WebConfig,
    WebServer, start,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct FakeInner {
    lines: Vec<String>,
    partial: Option<String>,
    state: String,
}

/// 内存终端：cursor 语义与真实实现一致（最后一条已结束行的序号）。
struct FakeFeed {
    info: FeedInfo,
    inner: Mutex<FakeInner>,
    revision: watch::Sender<u64>,
}

impl FakeFeed {
    fn new(host: &str, terminal: &str) -> Self {
        let (revision, _receiver) = watch::channel(0u64);
        Self {
            info: FeedInfo {
                host: host.to_string(),
                terminal: terminal.to_string(),
                label: None,
                is_default: terminal == "main",
            },
            inner: Mutex::new(FakeInner {
                state: "IDLE".to_string(),
                ..FakeInner::default()
            }),
            revision,
        }
    }

    fn arc(host: &str, terminal: &str) -> Arc<Self> {
        Arc::new(Self::new(host, terminal))
    }

    fn bump(&self) {
        let next = *self.revision.borrow() + 1;
        let _ = self.revision.send(next);
    }

    fn push_line(&self, text: &str) {
        lock(&self.inner).lines.push(text.to_string());
        self.bump();
    }

    fn set_partial(&self, text: &str) {
        lock(&self.inner).partial = Some(text.to_string());
        self.bump();
    }

    fn set_state(&self, state: &str) {
        lock(&self.inner).state = state.to_string();
        self.bump();
    }
}

impl TerminalFeed for FakeFeed {
    fn info(&self) -> FeedInfo {
        self.info.clone()
    }

    fn state(&self) -> String {
        lock(&self.inner).state.clone()
    }

    fn snapshot(&self, max_lines: usize) -> FeedSnapshot {
        let inner = lock(&self.inner);
        let committed = inner.lines.len();
        let start = committed.saturating_sub(max_lines);
        let mut lines: Vec<String> = inner.lines[start..].to_vec();
        let partial = inner.partial.is_some();
        if let Some(text) = &inner.partial {
            lines.push(text.clone());
        }
        FeedSnapshot {
            cursor: committed as u64,
            total_lines: (committed + usize::from(partial)) as u64,
            lines,
            partial,
            runs: Vec::new(),
            line_blocks: Vec::new(),
            blocks: Vec::new(),
            blocks_cursor: 0,
        }
    }

    fn delta_since(&self, cursor: u64, _blocks_cursor: u64) -> FeedDelta {
        let inner = lock(&self.inner);
        let committed = inner.lines.len();
        let start = (cursor as usize).min(committed);
        let mut lines: Vec<String> = inner.lines[start..].to_vec();
        let partial = inner.partial.is_some();
        if let Some(text) = &inner.partial {
            lines.push(text.clone());
        }
        FeedDelta {
            cursor: committed as u64,
            total_lines: (committed + usize::from(partial)) as u64,
            lines,
            partial,
            runs: Vec::new(),
            line_blocks: Vec::new(),
            blocks: Vec::new(),
            blocks_cursor: 0,
        }
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    fn takeover(&self) -> Result<(), String> {
        self.set_state("LOCKED_BY_HUMAN");
        Ok(())
    }

    fn release(&self) -> Result<(), String> {
        self.set_state("IDLE");
        Ok(())
    }

    fn locked_by_human(&self) -> bool {
        lock(&self.inner).state == "LOCKED_BY_HUMAN"
    }

    fn human_input<'a>(&'a self, data: &'a str) -> HumanInputFuture<'a> {
        Box::pin(async move { Ok(data.len()) })
    }
}

fn config(cdp_enabled: bool) -> WebConfig {
    WebConfig {
        enabled: true,
        bind: "127.0.0.1".to_string(),
        port: 0,
        cdp: cdp_enabled,
        host_status: false,
        host_status_interval_ms: 2_000,
    }
}

async fn start_server(observer: &Observer, cdp_enabled: bool) -> WebServer {
    start(&config(cdp_enabled), observer.clone(), None)
        .await
        .expect("测试服务应能绑定随机端口")
        .expect("enabled=true 时应返回服务句柄")
}

async fn connect(server: &WebServer, path: &str) -> Client {
    let url = format!("ws://{}{path}", server.addr());
    let (client, _response) = connect_async(url).await.expect("WebSocket 连接应成功");
    client
}

async fn send_json(client: &mut Client, value: Value) {
    client
        .send(Message::Text(value.to_string().into()))
        .await
        .expect("发送帧");
}

async fn next_json(client: &mut Client) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .expect("读取 WebSocket 帧超时")
            .expect("连接不应提前结束")
            .expect("读取 WebSocket 帧");
        match message {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("服务端帧必须是 JSON");
            }
            Message::Close(_) => panic!("连接被关闭"),
            _ => continue,
        }
    }
}

/// 读到指定 JSON-RPC 方法（通知）或观察页事件类型；跳过其它帧。
async fn next_frame(client: &mut Client, wanted: &str) -> Value {
    for _ in 0..32 {
        let value = next_json(client).await;
        let matched = value.get("method").and_then(Value::as_str) == Some(wanted)
            || value.get("type").and_then(Value::as_str) == Some(wanted);
        if matched {
            return value;
        }
    }
    panic!("连续 32 帧内没有等到 {wanted}");
}

async fn call(client: &mut Client, id: u64, method: &str, params: Value) -> Value {
    let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if !params.is_null() {
        request["params"] = params;
    }
    send_json(client, request).await;
    loop {
        let value = next_json(client).await;
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return value;
        }
    }
}

#[tokio::test]
async fn cdp_disabled_returns_404() {
    let observer = Observer::new();
    let server = start_server(&observer, false).await;
    let mut stream = tokio::net::TcpStream::connect(server.addr())
        .await
        .expect("连接 HTTP 端口");
    stream
        .write_all(b"GET /cdp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("发送 HTTP 请求");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("读取 HTTP 响应");
    assert!(
        response.starts_with("HTTP/1.1 404"),
        "关闭 CDP 时 /cdp 必须 404，实际：{response}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn cdp_enabled_handshake_and_list() {
    let observer = Observer::new();
    observer.register(FakeFeed::arc("u@h:1", "main"));
    observer.register(FakeFeed::arc("u@h:1", "worker"));
    let server = start_server(&observer, true).await;

    let mut client = connect(&server, "/cdp").await;
    let response = call(&mut client, 1, "terminal.list", Value::Null).await;
    assert_eq!(response["jsonrpc"], json!("2.0"));
    assert_eq!(response["id"], json!(1));
    let terminals = response["result"]["terminals"]
        .as_array()
        .expect("terminal.list 返回数组");
    assert_eq!(terminals.len(), 2);
    assert_eq!(terminals[0]["host"], json!("u@h:1"));
    assert_eq!(terminals[0]["terminal"], json!("main"));
    assert_eq!(terminals[1]["terminal"], json!("worker"));

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn subscribe_snapshot_then_outputs_in_order() {
    let observer = Observer::new();
    let feed = FakeFeed::arc("u@h:1", "main");
    feed.push_line("one");
    feed.push_line("two");
    observer.register(feed.clone());
    let server = start_server(&observer, true).await;

    let mut client = connect(&server, "/cdp").await;
    let response = call(
        &mut client,
        1,
        "terminal.subscribe",
        json!({"host": "u@h:1", "terminal": "main"}),
    )
    .await;
    let result = &response["result"];
    assert_eq!(result["cursor"], json!(2));
    assert_eq!(result["terminals"][0]["terminal"], json!("main"));
    assert_eq!(result["terminals"][0]["cursor"], json!(2));

    let snapshot = next_frame(&mut client, "terminal.snapshot").await;
    assert_eq!(snapshot["params"]["cursor"], json!(2));
    assert_eq!(snapshot["params"]["lines"], json!(["one", "two"]));
    let state = next_frame(&mut client, "terminal.state").await;
    assert_eq!(state["params"]["state"], json!("IDLE"));

    feed.push_line("three");
    let output = next_frame(&mut client, "terminal.output").await;
    assert_eq!(output["params"]["cursor"], json!(3));
    assert_eq!(output["params"]["lines"], json!(["three"]));

    feed.push_line("four");
    let output = next_frame(&mut client, "terminal.output").await;
    assert_eq!(output["params"]["cursor"], json!(4));
    assert_eq!(output["params"]["lines"], json!(["four"]));

    feed.set_partial("tail");
    let output = next_frame(&mut client, "terminal.output").await;
    assert_eq!(
        output["params"]["cursor"],
        json!(4),
        "当前行变化 cursor 不前进"
    );
    assert_eq!(output["params"]["lines"], json!(["tail"]));
    assert_eq!(output["params"]["partial"], json!(true));

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn unknown_method_and_invalid_params_use_documented_codes() {
    let observer = Observer::new();
    observer.register(FakeFeed::arc("u@h:1", "main"));
    let server = start_server(&observer, true).await;

    let mut client = connect(&server, "/cdp").await;
    let response = call(&mut client, 1, "terminal.nope", Value::Null).await;
    assert_eq!(response["error"]["code"], json!(cdp::METHOD_NOT_FOUND));

    let response = call(
        &mut client,
        2,
        "terminal.subscribe",
        json!({"host": "u@h:1", "terminal": 42}),
    )
    .await;
    assert_eq!(response["error"]["code"], json!(cdp::INVALID_PARAMS));

    let response = call(
        &mut client,
        3,
        "terminal.subscribe",
        json!({"host": "u@h:1"}),
    )
    .await;
    assert_eq!(response["error"]["code"], json!(cdp::INVALID_PARAMS));

    let response = call(
        &mut client,
        4,
        "terminal.subscribe",
        json!({"terminal": "missing"}),
    )
    .await;
    assert_eq!(response["error"]["code"], json!(cdp::INVALID_PARAMS));

    send_json(
        &mut client,
        json!({"jsonrpc": "2.0", "id": 5, "method": null}),
    )
    .await;
    let response = next_json(&mut client).await;
    assert_eq!(response["error"]["code"], json!(cdp::INVALID_REQUEST));

    client
        .send(Message::Text("{not json".into()))
        .await
        .expect("发送非法 JSON");
    let response = next_json(&mut client).await;
    assert_eq!(response["error"]["code"], json!(cdp::PARSE_ERROR));

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn subscribe_all_tracks_new_terminals_and_takeover_events() {
    let observer = Observer::new();
    let feed = FakeFeed::arc("u@h:1", "main");
    observer.register(feed.clone());
    let server = start_server(&observer, true).await;

    let mut client = connect(&server, "/cdp").await;
    let response = call(&mut client, 1, "terminal.subscribe", Value::Null).await;
    assert_eq!(response["result"]["cursor"], json!(0));
    assert_eq!(
        response["result"]["terminals"][0]["terminal"],
        json!("main")
    );
    next_frame(&mut client, "terminal.snapshot").await;
    next_frame(&mut client, "terminal.state").await;

    let worker = FakeFeed::arc("u@h:1", "worker");
    observer.register(worker.clone());
    let snapshot = next_frame(&mut client, "terminal.snapshot").await;
    assert_eq!(snapshot["params"]["terminal"], json!("worker"));
    next_frame(&mut client, "terminal.state").await;

    feed.takeover().expect("接管应成功");
    let state = next_frame(&mut client, "terminal.state").await;
    assert_eq!(state["params"]["state"], json!("LOCKED_BY_HUMAN"));
    let takeover = next_frame(&mut client, "terminal.takeover").await;
    assert_eq!(takeover["params"]["locked"], json!(true));

    feed.release().expect("交还应成功");
    let state = next_frame(&mut client, "terminal.state").await;
    assert_eq!(state["params"]["state"], json!("IDLE"));
    let takeover = next_frame(&mut client, "terminal.takeover").await;
    assert_eq!(takeover["params"]["locked"], json!(false));

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn web_page_and_cdp_see_the_same_lines_and_cursors() {
    let observer = Observer::new();
    let feed = FakeFeed::arc("u@h:1", "main");
    feed.push_line("zero");
    observer.register(feed.clone());
    let server = start_server(&observer, true).await;

    let mut web = connect(&server, "/ws").await;
    next_frame(&mut web, "terminals").await;
    send_json(
        &mut web,
        json!({"type": "subscribe", "terminal": "main", "host": "u@h:1"}),
    )
    .await;
    let web_snapshot = next_frame(&mut web, "snapshot").await;
    next_frame(&mut web, "state").await;

    let mut client = connect(&server, "/cdp").await;
    call(
        &mut client,
        1,
        "terminal.subscribe",
        json!({"host": "u@h:1", "terminal": "main"}),
    )
    .await;
    let cdp_snapshot = next_frame(&mut client, "terminal.snapshot").await;
    next_frame(&mut client, "terminal.state").await;

    assert_eq!(web_snapshot["cursor"], cdp_snapshot["params"]["cursor"]);
    assert_eq!(web_snapshot["lines"], cdp_snapshot["params"]["lines"]);

    for (index, text) in ["one", "two", "three"].iter().enumerate() {
        feed.push_line(text);
        let expected_cursor = json!(index + 2);
        let web_output = next_frame(&mut web, "lines").await;
        let cdp_output = next_frame(&mut client, "terminal.output").await;
        assert_eq!(web_output["cursor"], expected_cursor);
        assert_eq!(cdp_output["params"]["cursor"], expected_cursor);
        assert_eq!(web_output["lines"], cdp_output["params"]["lines"]);
        assert_eq!(cdp_output["params"]["lines"], json!([text]));
    }

    drop(web);
    drop(client);
    server.shutdown().await;
}
