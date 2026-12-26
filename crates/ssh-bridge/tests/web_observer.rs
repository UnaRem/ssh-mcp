//! Web 观察页的协议集成测试：不依赖 SSH 靶机。
//!
//! 用内存里的假终端注册到 [`Observer`]，在随机端口起真服务，再用
//! tokio-tungstenite 充当浏览器验证：多客户端一致、终端隔离、晚加入快照衔接、
//! `enabled=false` 不监听、端口占用启动失败。

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use ssh_bridge::host_status::{HostProbe, HostSample};
use ssh_bridge::web::{
    Color, FeedBlock, FeedDelta, FeedInfo, FeedSnapshot, HumanInputFuture, Observer, StreamSource,
    StyleRun, TerminalFeed, WebConfig, WebServer, start,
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

/// 内存终端：按提交行号提供 snapshot / delta，与真实实现的 cursor 语义一致。
struct FakeFeed {
    info: FeedInfo,
    inner: Mutex<FakeInner>,
    revision: watch::Sender<u64>,
    /// 人类键盘输入的去向；用来验证 input 帧确实到达终端数据源。
    inputs: Mutex<Vec<String>>,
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
            inputs: Mutex::new(Vec::new()),
        }
    }

    fn inputs(&self) -> Vec<String> {
        lock(&self.inputs).clone()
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

    fn clear_partial(&self) {
        lock(&self.inner).partial = None;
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
        lock(&self.inputs).push(data.to_string());
        Box::pin(async move { Ok(data.len()) })
    }
}

fn config() -> WebConfig {
    WebConfig {
        enabled: true,
        bind: "127.0.0.1".to_string(),
        port: 0,
        cdp: false,
        host_status: false,
        host_status_interval_ms: 2_000,
    }
}

async fn start_server(observer: &Observer) -> WebServer {
    start(&config(), observer.clone(), None)
        .await
        .expect("测试服务应能绑定随机端口")
        .expect("enabled=true 时应返回服务句柄")
}

async fn connect(server: &WebServer) -> Client {
    let url = format!("ws://{}/ws", server.addr());
    let (client, _response) = connect_async(url).await.expect("WebSocket 连接应成功");
    client
}

async fn send(client: &mut Client, value: Value) {
    client
        .send(Message::Text(value.to_string().into()))
        .await
        .expect("发送订阅命令");
}

/// 读到指定类型的事件；返回原始文本帧与解析后的 JSON。
async fn next_event(client: &mut Client, wanted: &str) -> (String, Value) {
    for _ in 0..32 {
        let message = tokio::time::timeout(std::time::Duration::from_secs(3), client.next())
            .await
            .unwrap_or_else(|_| panic!("等待 {wanted} 事件超时"))
            .expect("连接不应提前结束")
            .expect("读取 WebSocket 帧");
        let text = match message {
            Message::Text(text) => text.to_string(),
            Message::Close(_) => panic!("等待 {wanted} 时连接被关闭"),
            _ => continue,
        };
        let value: Value = serde_json::from_str(&text).expect("服务端帧必须是 JSON");
        if value.get("type").and_then(Value::as_str) == Some(wanted) {
            return (text, value);
        }
    }
    panic!("连续 32 帧内没有等到 {wanted} 事件");
}

async fn subscribe(client: &mut Client, terminal: Option<&str>) {
    let mut command = json!({"type": "subscribe"});
    if let Some(terminal) = terminal {
        command["terminal"] = json!(terminal);
        command["host"] = json!("u@h:1");
    }
    send(client, command).await;
}

struct FakeProbe {
    calls: AtomicUsize,
    reply: Mutex<Result<HostSample, String>>,
    hosts: Mutex<Vec<String>>,
}

impl FakeProbe {
    fn new(sample: HostSample) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            reply: Mutex::new(Ok(sample)),
            hosts: Mutex::new(Vec::new()),
        }
    }

    fn set_sample(&self, sample: HostSample) {
        *lock(&self.reply) = Ok(sample);
    }

    fn set_error(&self, message: &str) {
        *lock(&self.reply) = Err(message.to_string());
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn called_hosts(&self) -> Vec<String> {
        lock(&self.hosts).clone()
    }
}

impl HostProbe for FakeProbe {
    fn probe<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<HostSample, String>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.hosts).push(host.to_string());
            lock(&self.reply).clone()
        })
    }
}

fn sample(cpu_total: u64, cpu_idle: u64, net_rx: u64, net_tx: u64) -> HostSample {
    HostSample {
        cpu_total,
        cpu_idle,
        load1: 0.42,
        load5: 0.31,
        load15: 0.28,
        mem_total_bytes: 4096,
        mem_used_bytes: 1024,
        swap_total_bytes: 1024,
        swap_used_bytes: 512,
        disk_total_bytes: 8192,
        disk_used_bytes: 2048,
        net_rx_bytes: net_rx,
        net_tx_bytes: net_tx,
        uptime_seconds: 3600,
    }
}

fn host_config(interval_ms: u64) -> WebConfig {
    WebConfig {
        enabled: true,
        bind: "127.0.0.1".to_string(),
        port: 0,
        cdp: false,
        host_status: true,
        host_status_interval_ms: interval_ms,
    }
}

async fn start_host_server(
    observer: &Observer,
    probe: Arc<FakeProbe>,
    interval_ms: u64,
) -> WebServer {
    start(
        &host_config(interval_ms),
        observer.clone(),
        Some(probe as Arc<dyn HostProbe>),
    )
    .await
    .expect("测试服务应能绑定随机端口")
    .expect("enabled=true 时应返回服务句柄")
}

async fn wait_host_status(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..120 {
        let (_text, event) = next_event(client, "host_status").await;
        if predicate(&event) {
            return event;
        }
    }
    panic!("没有等到期望的 host_status 帧");
}

#[tokio::test]
async fn two_clients_see_identical_snapshot_and_increments() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(FakeFeed::new("u@h:1", "main"));
    feed.push_line("one");
    feed.push_line("two");
    observer.register(feed.clone());
    let server = start_server(&observer).await;

    let mut a = connect(&server).await;
    let mut b = connect(&server).await;
    next_event(&mut a, "terminals").await;
    next_event(&mut b, "terminals").await;
    subscribe(&mut a, Some("main")).await;
    subscribe(&mut b, Some("main")).await;

    let (snapshot_a_text, snapshot_a) = next_event(&mut a, "snapshot").await;
    let (snapshot_b_text, snapshot_b) = next_event(&mut b, "snapshot").await;
    assert_eq!(
        snapshot_a_text, snapshot_b_text,
        "两个客户端的 snapshot 字节一致"
    );
    assert_eq!(snapshot_a["cursor"], json!(2));
    assert_eq!(snapshot_a["lines"], json!(["one", "two"]));
    assert_eq!(snapshot_b["cursor"], snapshot_a["cursor"]);
    assert_eq!(snapshot_b["lines"], snapshot_a["lines"]);
    // 订阅时服务端在 snapshot 之后会先推一帧初始状态，先取走它。
    assert_eq!(next_event(&mut a, "state").await.1["state"], json!("IDLE"));
    assert_eq!(next_event(&mut b, "state").await.1["state"], json!("IDLE"));

    feed.set_state("RUNNING");
    let (_text, state_a) = next_event(&mut a, "state").await;
    let (_text, state_b) = next_event(&mut b, "state").await;
    assert_eq!(state_a, state_b);
    assert_eq!(state_a["state"], json!("RUNNING"));

    feed.push_line("three");
    feed.set_partial("tail");
    let (lines_a_text, lines_a) = next_event(&mut a, "lines").await;
    let (lines_b_text, lines_b) = next_event(&mut b, "lines").await;
    assert_eq!(lines_a_text, lines_b_text, "两个客户端的增量字节一致");
    assert_eq!(lines_b, lines_a);
    assert_eq!(lines_a["cursor"], json!(3));
    assert_eq!(lines_a["lines"], json!(["three", "tail"]));
    assert_eq!(lines_a["partial"], json!(true));

    drop(a);
    drop(b);
    server.shutdown().await;
}

#[tokio::test]
async fn terminals_are_isolated() {
    let observer = Observer::new();
    let main = std::sync::Arc::new(FakeFeed::new("u@h:1", "main"));
    let worker = std::sync::Arc::new(FakeFeed::new("u@h:1", "worker"));
    observer.register(main.clone());
    observer.register(worker.clone());
    let server = start_server(&observer).await;

    let mut main_client = connect(&server).await;
    let mut worker_client = connect(&server).await;
    next_event(&mut main_client, "terminals").await;
    next_event(&mut worker_client, "terminals").await;
    subscribe(&mut main_client, Some("main")).await;
    subscribe(&mut worker_client, Some("worker")).await;
    next_event(&mut main_client, "snapshot").await;
    next_event(&mut worker_client, "snapshot").await;

    main.push_line("main-only");
    let (_text, event) = next_event(&mut main_client, "lines").await;
    assert_eq!(event["terminal"], json!("main"));
    assert_eq!(event["lines"], json!(["main-only"]));
    // 订阅 worker 的客户端不应收到 main 的行。
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            next_event(&mut worker_client, "lines")
        )
        .await
        .is_err(),
        "另一个终端的行不能串台"
    );

    worker.push_line("worker-only");
    let (_text, event) = next_event(&mut worker_client, "lines").await;
    assert_eq!(event["terminal"], json!("worker"));
    assert_eq!(event["lines"], json!(["worker-only"]));

    drop(main_client);
    drop(worker_client);
    server.shutdown().await;
}

#[tokio::test]
async fn late_join_snapshot_then_cursor_continues() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(FakeFeed::new("u@h:1", "main"));
    feed.push_line("a");
    feed.push_line("b");
    observer.register(feed.clone());
    let server = start_server(&observer).await;

    let mut early = connect(&server).await;
    next_event(&mut early, "terminals").await;
    subscribe(&mut early, Some("main")).await;
    let (_text, snapshot) = next_event(&mut early, "snapshot").await;
    assert_eq!(snapshot["cursor"], json!(2));

    feed.push_line("c");
    let (_text, increment) = next_event(&mut early, "lines").await;
    assert_eq!(increment["cursor"], json!(3));
    assert_eq!(increment["lines"], json!(["c"]));

    // 晚加入：先拿完整历史，cursor 正好接在最后一行之后。
    let mut late = connect(&server).await;
    next_event(&mut late, "terminals").await;
    subscribe(&mut late, Some("main")).await;
    let (_text, late_snapshot) = next_event(&mut late, "snapshot").await;
    assert_eq!(late_snapshot["cursor"], json!(3));
    assert_eq!(late_snapshot["lines"], json!(["a", "b", "c"]));

    feed.push_line("d");
    let (_text, early_next) = next_event(&mut early, "lines").await;
    let (_text, late_next) = next_event(&mut late, "lines").await;
    assert_eq!(early_next, late_next);
    assert_eq!(late_next["cursor"], json!(4));
    assert_eq!(late_next["lines"], json!(["d"]));

    drop(early);
    drop(late);
    server.shutdown().await;
}

#[tokio::test]
async fn partial_line_updates_reuse_cursor() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(FakeFeed::new("u@h:1", "main"));
    feed.push_line("done");
    feed.set_partial("10%");
    observer.register(feed.clone());
    let server = start_server(&observer).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    subscribe(&mut client, Some("main")).await;
    let (_text, snapshot) = next_event(&mut client, "snapshot").await;
    assert_eq!(snapshot["cursor"], json!(1));
    assert_eq!(snapshot["lines"], json!(["done", "10%"]));
    assert_eq!(snapshot["partial"], json!(true));

    feed.set_partial("100%");
    let (_text, event) = next_event(&mut client, "lines").await;
    assert_eq!(event["cursor"], json!(1), "只有当前行更新时 cursor 不前进");
    assert_eq!(event["lines"], json!(["100%"]));
    assert_eq!(event["partial"], json!(true));

    feed.clear_partial();
    feed.push_line("next");
    let (_text, event) = next_event(&mut client, "lines").await;
    assert_eq!(event["cursor"], json!(2));
    assert_eq!(event["lines"], json!(["next"]));

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn disabled_config_does_not_listen() {
    let observer = Observer::new();
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("占用一个端口");
    let port = occupied.local_addr().expect("读取端口").port();

    let config = WebConfig {
        enabled: false,
        bind: "127.0.0.1".to_string(),
        port,
        cdp: false,
        host_status: false,
        host_status_interval_ms: 2_000,
    };
    let server = start(&config, observer, None)
        .await
        .expect("enabled=false 不应报错");
    assert!(server.is_none(), "enabled=false 时不应启动服务");
    drop(occupied);
}

#[tokio::test]
async fn occupied_port_fails_startup_with_readable_error() {
    let observer = Observer::new();
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("占用一个端口");
    let port = occupied.local_addr().expect("读取端口").port();

    let config = WebConfig {
        enabled: true,
        bind: "127.0.0.1".to_string(),
        port,
        cdp: false,
        host_status: false,
        host_status_interval_ms: 2_000,
    };
    let error = match start(&config, observer, None).await {
        Ok(_) => panic!("端口被占用时必须启动失败"),
        Err(error) => error,
    };
    let expected = format!("127.0.0.1:{port}");
    assert!(
        error.contains(&expected),
        "错误应指明监听地址与端口 {expected}，实际：{error}"
    );
    drop(occupied);
}

#[tokio::test]
async fn index_page_is_served_inline() {
    let observer = Observer::new();
    let server = start_server(&observer).await;
    let mut stream = tokio::net::TcpStream::connect(server.addr())
        .await
        .expect("连接 HTTP 端口");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("发送 HTTP 请求");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("读取 HTTP 响应");
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "首页应返回 200：{text}");
    assert!(text.contains("ssh-bridge 观察页"));
    assert!(text.contains("/ws"), "首页脚本应连接 /ws");
    server.shutdown().await;
}

#[tokio::test]
async fn host_status_streams_metrics_and_first_delta_is_empty() {
    let observer = Observer::new();
    let feed = Arc::new(FakeFeed::new("u@h:1", "main"));
    observer.register(feed.clone());
    let probe = Arc::new(FakeProbe::new(sample(100, 80, 0, 0)));
    let server = start_host_server(&observer, probe.clone(), 100).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    send(&mut client, json!({"type": "subscribe"})).await;
    next_event(&mut client, "snapshot").await;
    next_event(&mut client, "state").await;

    let first = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1"
            && event["state"] == "live"
            && event["metrics"]["cpu_percent"].is_null()
            && event["metrics"]["net_rx_bps"].is_null()
    })
    .await;
    assert!(first["sampled_ms"].is_number());
    assert_eq!(first["metrics"]["load1"], json!(0.42));
    assert_eq!(first["metrics"]["mem_total_bytes"], json!(4096));
    assert_eq!(first["metrics"]["uptime_seconds"], json!(3600));

    probe.set_sample(sample(200, 140, 1000, 2000));
    let second = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1"
            && event["state"] == "live"
            && event["metrics"]["cpu_percent"] == json!(40.0)
    })
    .await;
    assert!(second["metrics"]["net_rx_bps"].is_number());
    assert!(second["metrics"]["net_tx_bps"].is_number());
    assert!(second.get("error").is_none());

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn host_status_waits_for_connecting_then_marks_unavailable_stale_and_recovers() {
    let observer = Observer::new();
    let feed = Arc::new(FakeFeed::new("u@h:1", "main"));
    feed.set_state("CONNECTING");
    observer.register(feed.clone());
    let probe = Arc::new(FakeProbe::new(sample(100, 80, 0, 0)));
    probe.set_error("远端不是 Linux");
    let server = start_host_server(&observer, probe.clone(), 30).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    send(&mut client, json!({"type": "subscribe"})).await;
    let connecting = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1" && event["state"] == "connecting"
    })
    .await;
    assert!(connecting.get("metrics").is_none());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(probe.calls(), 0, "CONNECTING 时不应探测");

    feed.set_state("IDLE");
    let unavailable = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1" && event["state"] == "unavailable"
    })
    .await;
    assert_eq!(unavailable["error"], "远端不是 Linux");
    assert!(unavailable.get("metrics").is_none());
    assert!(unavailable.get("sampled_ms").is_none());

    probe.set_sample(sample(100, 80, 0, 0));
    let live = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1"
            && event["state"] == "live"
            && event["metrics"]["cpu_percent"].is_null()
    })
    .await;
    let sampled_ms = live["sampled_ms"]
        .as_u64()
        .expect("成功采样应带 sampled_ms");

    probe.set_error("连接超时");
    let stale = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1" && event["state"] == "stale"
    })
    .await;
    assert_eq!(stale["error"], "连接超时");
    assert_eq!(stale["sampled_ms"], json!(sampled_ms));
    assert!(stale["stale_ms"].is_number());
    assert_eq!(stale["metrics"]["load1"], json!(0.42));

    probe.set_sample(sample(200, 140, 1000, 2000));
    let recovered = wait_host_status(&mut client, |event| {
        event["host"] == "u@h:1"
            && event["state"] == "live"
            && event["metrics"]["cpu_percent"] == json!(40.0)
    })
    .await;
    assert!(recovered.get("error").is_none());

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn host_status_is_shared_and_stops_when_no_client_remains() {
    let observer = Observer::new();
    observer.register(Arc::new(FakeFeed::new("u@h:1", "main")));
    let probe = Arc::new(FakeProbe::new(sample(100, 80, 0, 0)));
    let server = start_host_server(&observer, probe.clone(), 1_000).await;

    let mut a = connect(&server).await;
    next_event(&mut a, "terminals").await;
    send(&mut a, json!({"type": "subscribe"})).await;
    wait_host_status(&mut a, |event| event["state"] == "live").await;
    assert_eq!(probe.calls(), 1);

    let mut b = connect(&server).await;
    next_event(&mut b, "terminals").await;
    send(&mut b, json!({"type": "subscribe"})).await;
    wait_host_status(&mut b, |event| event["host"] == "u@h:1").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(probe.calls(), 1, "第二个观察者应共享同一轮询任务");

    drop(a);
    drop(b);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let stopped = probe.calls();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(probe.calls(), stopped, "无观察者后应停止轮询");
    server.shutdown().await;
}

#[tokio::test]
async fn host_status_only_polls_subscribed_host_and_old_client_keeps_reading() {
    let observer = Observer::new();
    let feed_a = Arc::new(FakeFeed::new("u@a:1", "main"));
    let feed_b = Arc::new(FakeFeed::new("u@b:1", "main"));
    observer.register(feed_a.clone());
    observer.register(feed_b);
    let probe = Arc::new(FakeProbe::new(sample(100, 80, 0, 0)));
    let server = start_host_server(&observer, probe.clone(), 1_000).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    send(
        &mut client,
        json!({"type": "subscribe", "terminal": "main", "host": "u@a:1"}),
    )
    .await;
    wait_host_status(&mut client, |event| {
        event["host"] == "u@a:1" && event["state"] == "live"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        probe.called_hosts().iter().all(|host| host == "u@a:1"),
        "未订阅主机不应被探测：{:?}",
        probe.called_hosts()
    );

    // 模拟不认识 host_status 的旧客户端：跳过未知帧后仍能收到终端 lines。
    feed_a.push_line("after-host-status");
    let mut got_line = false;
    for _ in 0..16 {
        let message = tokio::time::timeout(Duration::from_secs(2), client.next())
            .await
            .expect("旧客户端等待帧超时")
            .expect("连接不应结束")
            .expect("读取帧");
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text).expect("服务端帧必须是 JSON");
        if value["type"] == "lines"
            && value["lines"]
                .as_array()
                .is_some_and(|lines| lines.iter().any(|line| line == "after-host-status"))
        {
            got_line = true;
            break;
        }
    }
    assert!(got_line, "旧客户端应忽略 host_status 并继续收到 lines");

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn host_status_disabled_sends_no_status_and_does_not_probe() {
    let observer = Observer::new();
    observer.register(Arc::new(FakeFeed::new("u@h:1", "main")));
    let probe = Arc::new(FakeProbe::new(sample(100, 80, 0, 0)));
    let mut config = host_config(30);
    config.host_status = false;
    let server = start(&config, observer, Some(probe.clone() as Arc<dyn HostProbe>))
        .await
        .expect("启动测试服务")
        .expect("服务句柄");

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    send(&mut client, json!({"type": "subscribe"})).await;
    next_event(&mut client, "snapshot").await;
    next_event(&mut client, "state").await;
    let extra = tokio::time::timeout(Duration::from_millis(150), client.next()).await;
    assert!(extra.is_err(), "关闭时应没有额外帧");
    assert_eq!(probe.calls(), 0);

    drop(client);
    server.shutdown().await;
}

/// 注册表变化（新终端、CONNECTING 状态、移除）应即时推给订阅者。
#[tokio::test]
async fn registry_changes_push_connecting_and_removal() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(FakeFeed::new("u@h:1", "term_02"));
    feed.set_state("CONNECTING");
    let registered: std::sync::Arc<dyn TerminalFeed> = feed.clone();
    observer.register(registered.clone());
    let server = start_server(&observer).await;

    let mut client = connect(&server).await;
    let (_text, initial) = next_event(&mut client, "terminals").await;
    assert_eq!(
        initial["list"][0]["state"],
        json!("CONNECTING"),
        "终端列表应直接带上 CONNECTING 状态"
    );
    send(&mut client, json!({"type": "subscribe"})).await;
    next_event(&mut client, "terminals").await;
    next_event(&mut client, "snapshot").await;
    assert_eq!(
        next_event(&mut client, "state").await.1["state"],
        json!("CONNECTING")
    );

    feed.set_state("IDLE");
    assert_eq!(
        next_event(&mut client, "state").await.1["state"],
        json!("IDLE")
    );

    observer.unregister_feed(&registered);
    let (_text, removed) = next_event(&mut client, "terminals").await;
    assert_eq!(removed["list"], json!([]), "注销后应立即推送空列表");

    drop(client);
    server.shutdown().await;
}

#[tokio::test]
async fn subscribe_all_receives_new_terminal_snapshot() {
    let observer = Observer::new();
    observer.register(std::sync::Arc::new(FakeFeed::new("u@h:1", "main")));
    let server = start_server(&observer).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    send(&mut client, json!({"type": "subscribe"})).await;
    let (_text, snapshot) = next_event(&mut client, "snapshot").await;
    assert_eq!(snapshot["terminal"], json!("main"));

    let worker = std::sync::Arc::new(FakeFeed::new("u@h:1", "worker"));
    worker.push_line("hello");
    observer.register(worker);
    let (_text, notice) = next_event(&mut client, "terminals").await;
    let terminals = notice["list"].as_array().expect("terminals.list 应是数组");
    assert_eq!(terminals.len(), 2, "注册新终端后应推送更新列表");
    let (_text, snapshot) = next_event(&mut client, "snapshot").await;
    assert_eq!(snapshot["terminal"], json!("worker"));
    assert_eq!(snapshot["lines"], json!(["hello"]));

    drop(client);
    server.shutdown().await;
}

/// 接管 / 交还：状态广播给所有订阅者；只读默认态拒绝 input，接管后 input 到达终端；
/// 未知终端与非法的 input 帧回 error 而不是断开连接。
#[tokio::test]
async fn takeover_and_release_are_broadcast_and_route_human_input() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(FakeFeed::new("u@h:1", "main"));
    observer.register(feed.clone());
    let server = start_server(&observer).await;

    let mut a = connect(&server).await;
    let mut b = connect(&server).await;
    next_event(&mut a, "terminals").await;
    next_event(&mut b, "terminals").await;
    subscribe(&mut a, Some("main")).await;
    subscribe(&mut b, Some("main")).await;
    next_event(&mut a, "snapshot").await;
    next_event(&mut b, "snapshot").await;
    assert_eq!(next_event(&mut a, "state").await.1["state"], json!("IDLE"));
    assert_eq!(next_event(&mut b, "state").await.1["state"], json!("IDLE"));

    // 只读默认态：input 被拒，数据源不会收到任何字节。
    send(
        &mut a,
        json!({"type": "input", "terminal": "main", "host": "u@h:1", "data": "y\n"}),
    )
    .await;
    let (_text, error) = next_event(&mut a, "error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("未被人类接管"),
        "未接管时的 input 应被拒绝：{error}"
    );
    assert!(feed.inputs().is_empty(), "只读态不得转发任何输入");

    // 接管：两个订阅者都收到 LOCKED_BY_HUMAN。
    send(
        &mut a,
        json!({"type": "takeover", "terminal": "main", "host": "u@h:1"}),
    )
    .await;
    assert_eq!(
        next_event(&mut a, "state").await.1["state"],
        json!("LOCKED_BY_HUMAN")
    );
    assert_eq!(
        next_event(&mut b, "state").await.1["state"],
        json!("LOCKED_BY_HUMAN")
    );

    // 接管后的人类输入到达终端数据源。
    send(
        &mut a,
        json!({"type": "input", "terminal": "main", "host": "u@h:1", "data": "y\n"}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while feed.inputs().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        feed.inputs(),
        vec!["y\n".to_string()],
        "input 应原样到达终端"
    );

    // 交还：两个订阅者状态回到 IDLE。
    send(
        &mut a,
        json!({"type": "release", "terminal": "main", "host": "u@h:1"}),
    )
    .await;
    assert_eq!(next_event(&mut a, "state").await.1["state"], json!("IDLE"));
    assert_eq!(next_event(&mut b, "state").await.1["state"], json!("IDLE"));

    // 未知终端上的接管回 error，连接继续可用。
    send(
        &mut a,
        json!({"type": "takeover", "terminal": "missing", "host": "u@h:1"}),
    )
    .await;
    let (_text, error) = next_event(&mut a, "error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("没有终端"),
        "未知终端应回 error：{error}"
    );
    send(&mut a, json!({"type": "subscribe"})).await;
    next_event(&mut a, "terminals").await;

    drop(a);
    drop(b);
    server.shutdown().await;
}

/// 带样式段与命令段元数据的内存终端：验证观察协议的新可选字段与纯元数据更新帧。
struct RichFeed {
    info: FeedInfo,
    updated: Mutex<bool>,
    revision: watch::Sender<u64>,
}

impl RichFeed {
    fn new() -> Self {
        let (revision, _receiver) = watch::channel(0u64);
        Self {
            info: FeedInfo {
                host: "u@h:1".to_string(),
                terminal: "main".to_string(),
                label: None,
                is_default: true,
            },
            updated: Mutex::new(false),
            revision,
        }
    }

    fn mark_failed(&self) {
        *lock(&self.updated) = true;
        let next = *self.revision.borrow() + 1;
        let _ = self.revision.send(next);
    }

    fn block(
        status: &'static str,
        exit_code: Option<i32>,
        duration_ms: u64,
        revision: u64,
    ) -> FeedBlock {
        FeedBlock {
            id: 1,
            command: "cargo test".to_string(),
            pwd: Some("/work".to_string()),
            start_seq: 0,
            end_seq: Some(1),
            started_ms: 1_000,
            duration_ms: Some(duration_ms),
            exit_code,
            status,
            revision,
        }
    }
}

impl TerminalFeed for RichFeed {
    fn info(&self) -> FeedInfo {
        self.info.clone()
    }

    fn state(&self) -> String {
        "RUNNING".to_string()
    }

    fn snapshot(&self, _max_lines: usize) -> FeedSnapshot {
        FeedSnapshot {
            cursor: 1,
            total_lines: 1,
            lines: vec!["PASS ok".to_string()],
            partial: false,
            runs: vec![Some(vec![
                StyleRun {
                    len: 4,
                    src: StreamSource::Stdout,
                    fg: Some(Color::Index(2)),
                    bg: None,
                    underline_color: None,
                    attrs: vec!["bold"],
                    link: None,
                },
                StyleRun {
                    len: 1,
                    src: StreamSource::Stdout,
                    fg: None,
                    bg: None,
                    underline_color: None,
                    attrs: Vec::new(),
                    link: None,
                },
                StyleRun {
                    len: 2,
                    src: StreamSource::Stderr,
                    fg: None,
                    bg: None,
                    underline_color: None,
                    attrs: Vec::new(),
                    link: None,
                },
            ])],
            line_blocks: vec![Some(1)],
            blocks: vec![Self::block("ok", Some(0), 42, 2)],
            blocks_cursor: 2,
        }
    }

    fn delta_since(&self, cursor: u64, blocks_cursor: u64) -> FeedDelta {
        let updated = *lock(&self.updated);
        let mut blocks = Vec::new();
        if updated && blocks_cursor < 3 {
            blocks.push(Self::block("failed", Some(1), 99, 3));
        }
        FeedDelta {
            cursor,
            total_lines: 1,
            lines: Vec::new(),
            partial: false,
            runs: Vec::new(),
            line_blocks: Vec::new(),
            blocks,
            blocks_cursor: if updated { 3 } else { 2 },
        }
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }
}

#[tokio::test]
async fn rich_snapshot_and_block_only_updates_are_forwarded() {
    let observer = Observer::new();
    let feed = std::sync::Arc::new(RichFeed::new());
    observer.register(feed.clone());
    let server = start_server(&observer).await;

    let mut client = connect(&server).await;
    next_event(&mut client, "terminals").await;
    subscribe(&mut client, Some("main")).await;
    let (_text, snapshot) = next_event(&mut client, "snapshot").await;
    assert_eq!(snapshot["lines"], json!(["PASS ok"]));
    assert_eq!(snapshot["runs"][0][0]["len"], json!(4));
    assert_eq!(snapshot["runs"][0][0]["fg"], json!(2));
    assert_eq!(snapshot["runs"][0][0]["attrs"], json!(["bold"]));
    assert_eq!(snapshot["runs"][0][2]["src"], json!("err"));
    assert_eq!(snapshot["line_blocks"], json!([1]));
    assert_eq!(snapshot["blocks_cursor"], json!(2));
    assert_eq!(snapshot["blocks"][0]["command"], json!("cargo test"));
    assert_eq!(snapshot["blocks"][0]["pwd"], json!("/work"));
    assert_eq!(snapshot["blocks"][0]["status"], json!("ok"));
    assert_eq!(snapshot["blocks"][0]["exit_code"], json!(0));
    next_event(&mut client, "state").await;

    // 无新行的纯命令段状态更新也要推一帧，且不含与行平行的可选字段。
    feed.mark_failed();
    let (_text, update) = next_event(&mut client, "lines").await;
    assert_eq!(update["lines"], json!([]));
    assert_eq!(update["blocks_cursor"], json!(3));
    assert_eq!(update["blocks"][0]["status"], json!("failed"));
    assert_eq!(update["blocks"][0]["exit_code"], json!(1));
    assert_eq!(update["blocks"][0]["duration_ms"], json!(99));
    assert!(update.get("runs").is_none(), "没有样式段时省略 runs");
    assert!(update.get("line_blocks").is_none());

    drop(client);
    server.shutdown().await;
}
