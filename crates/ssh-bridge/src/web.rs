//! 本地 Web 观察页：浏览器按终端分 Tab 实时查看输出，只读，不接收任何键盘输入。
//!
//! # 启动
//!
//! 默认监听 `127.0.0.1:9527`。配置在 `~/.ssh_bridge/config.toml`（或
//! `SSH_BRIDGE_CONFIG` 指向的文件）的 `[web]` 段：
//!
//! ```toml
//! [web]
//! enabled = true      # 默认 true；false 时完全不监听
//! bind = "127.0.0.1"  # 默认回环地址；非回环绑定需 SSH_BRIDGE_WEB_ALLOW_REMOTE=1
//! port = 9527         # 默认 9527
//! cdp = false         # 默认 false；true 时在同一服务上开 /cdp（JSON-RPC 2.0）
//! ```
//!
//! 环境变量 `SSH_BRIDGE_WEB_BIND` / `SSH_BRIDGE_WEB_PORT` 覆盖对应字段（空值忽略）。
//! 端口被占用时 [`start`] 返回错误，错误信息包含 `bind:port` 与系统原因，调用方据此
//! 以非零退出码结束进程，不做静默降级。
//!
//! # HTTP 面
//!
//! - `GET /`：内联 HTML + JS 的单页观察界面（不引入前端构建链）。
//! - `GET /ws`：WebSocket，JSON 文本帧。
//! - `GET /cdp`：仅 `[web] cdp = true` 时存在，JSON-RPC 2.0 over WebSocket；
//!   关闭时该路径返回 404。协议细节见 [`crate::cdp`]。
//!
//! # WS 协议
//!
//! 所有帧都是 UTF-8 JSON 对象。终端以 `(host, terminal)` 唯一标识；`host` 是
//! `user@host:port` 形式的连接键，`terminal` 是终端 id（如 `main`）。
//!
//! 客户端 → 服务端：
//!
//! - `{"type":"subscribe"}`：订阅全部终端。服务端随后推 `terminals`，并为每个现有
//!   终端各推一条 `snapshot` + `state`；之后新出现的终端自动补发同样两帧。
//! - `{"type":"subscribe","terminal":"main"}`：只订阅该 id 的终端；若多个主机的终端
//!   同名，必须再加 `"host":"user@host:port"` 消歧。
//! - `{"type":"takeover","terminal":"main","host":"user@host:port"}`：人类接管该终端，
//!   它进入 `LOCKED_BY_HUMAN`：模型侧的 `terminal_exec` / `terminal_input` /
//!   `terminal_wait` 一律返回 `locked_by_human` 且不执行，只读操作照旧。`host` 省略时
//!   要求终端 id 全局唯一。
//! - `{"type":"release","terminal":"main","host":"..."}`：交还该终端，状态回到真实的
//!   `IDLE` / `RUNNING`，模型下一条指令立即恢复，不需要重建终端。
//! - `{"type":"input","terminal":"main","host":"...","data":"y\n"}`：人类键盘输入，原样
//!   写入该终端当前命令的 stdin（复用与 `terminal_input` 相同的 FIFO 通道）。只有被
//!   接管的终端接受输入；未被接管时回 error 且不转发。终端 IDLE（没有运行中的命令）时
//!   同样拒绝，输入不排队、不会变成下一条命令。
//! - 其它帧被忽略并回一帧 `{"type":"error","message":"..."}`。
//! - 默认仍是只读观察器：在 takeover 之前，任何输入类帧都不会被转发到远端。
//!
//! 服务端 → 客户端：
//!
//! - `{"type":"terminals","list":[{"host","terminal","label","is_default","state"}]}`：
//!   当前登记的全部终端。连接建立时、订阅全部时、终端创建/关闭时推送。
//! - `{"type":"snapshot","host","terminal","cursor","lines":[...],"partial"?}`：
//!   订阅时先给的历史视图。`lines` 是屏幕缓冲里最近至多 10000 行（受字节预算限制时
//!   少给）；`cursor` 是最后一条**已换行结束**行的序号；`partial=true` 表示 `lines`
//!   的最后一条是尚未结束的当前行，后续增量会重复下发它以便覆盖。
//! - `{"type":"lines","host","terminal","cursor","lines":[...],"partial"?}`：
//!   增量。`lines` 只包含 `cursor` 之后新结束的行；若当前行仍在增长，最后一条以
//!   `partial=true` 标出，客户端应覆盖自己的尾部而不是追加新行。`cursor` 随事件
//!   单调前进或保持不变（只更新当前行时不变）。推荐沿用事件里的 `cursor` 作为下一次
//!   重连/校验的起点。
//! - `{"type":"state","host","terminal","state"}`：终端状态变化（`IDLE` / `RUNNING` /
//!   `LOCKED_BY_HUMAN`）。接管与交还都会向所有订阅者广播一帧。
//! - `{"type":"error","message"}`：订阅参数不成立等请求错误。
//!
//! # 一致性
//!
//! 每个 WS 连接独立维护自己的 cursor，从共享屏幕缓冲按行读取；同一终端的历史与增量
//! 对所有客户端来自同一份不可变的行数据，因此多个客户端收到的字节序列一致。不同
//! 终端的行只由各自的订阅推送，不会串台。屏幕缓冲有界（最多 10000 行）：落后太多的
//! 客户端只会收到仍在缓冲里的行，`cursor` 会跳过已淘汰的序号，这是有界内存的代价。
//!
//! # 已知限制
//!
//! 没有鉴权；默认只绑回环地址，改成非回环地址等于把内容（以及接管后的键盘输入）
//! 暴露给该网段。接管是终端级的：只管被点名的那一个终端，其它终端照旧由模型操作。
//! 人类输入写的是当前命令的 stdin，没有 PTY，因此 `Ctrl+C` 只是一段字节而不是信号；
//! 需要中断时请用模型侧的 `terminal_input` `keys=["ctrl-c"]`。终端 IDLE 时没有输入
//! 通道，人类输入会被拒绝；接管状态随着终端销毁（连接换代、关闭）一起消失。页面也
//! 不模拟全屏 TUI，只展示 [`crate::screen`] 归约后的行。

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Html;
use axum::routing::get;
use futures_util::stream::{FuturesUnordered, SplitSink};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// 默认绑定地址：只监听本机回环。
pub const DEFAULT_BIND: &str = "127.0.0.1";
/// 默认端口。
pub const DEFAULT_PORT: u16 = 9527;
/// 覆盖绑定地址的环境变量。
pub const BIND_ENV: &str = "SSH_BRIDGE_WEB_BIND";
/// 覆盖端口的环境变量。
pub const PORT_ENV: &str = "SSH_BRIDGE_WEB_PORT";
/// 单次 snapshot 最多回放的行数；与屏幕缓冲上限一致。
pub const SNAPSHOT_MAX_LINES: usize = 10_000;
/// 单次 snapshot 的字节预算。超出时只给能放下的部分，避免一次性推 320MB。
pub const SNAPSHOT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// `[web]` 配置段解析与运行时覆盖后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    /// 是否启动 Web 观察页。默认开启；false 时完全不绑定端口。
    pub enabled: bool,
    /// 监听地址；默认 `127.0.0.1`。
    pub bind: String,
    /// 监听端口；默认 9527。0 表示由系统分配（测试用）。
    pub port: u16,
    /// 是否在同一服务上挂载 `/cdp`（JSON-RPC 2.0 北向）。默认关闭。
    pub cdp: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: DEFAULT_BIND.to_string(),
            port: DEFAULT_PORT,
            cdp: false,
        }
    }
}

impl WebConfig {
    /// 从 `[web]` 段构造；字段省略时取默认值。`bind` 不能是空白字符串。
    pub fn from_section(
        enabled: Option<bool>,
        bind: Option<&str>,
        port: Option<u16>,
        cdp: Option<bool>,
    ) -> Result<Self, String> {
        let defaults = Self::default();
        let bind = match bind {
            None => defaults.bind,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("web.bind 不能是空字符串；省略时默认 127.0.0.1".to_string());
                }
                trimmed.to_string()
            }
        };
        Ok(Self {
            enabled: enabled.unwrap_or(defaults.enabled),
            bind,
            port: port.unwrap_or(defaults.port),
            cdp: cdp.unwrap_or(defaults.cdp),
        })
    }

    /// 应用 `SSH_BRIDGE_WEB_BIND` / `SSH_BRIDGE_WEB_PORT` 覆盖（空值忽略）。
    /// 端口不是合法数字时返回错误，而不是静默退回默认端口。
    pub fn with_env(self) -> Result<Self, String> {
        let mut config = self;
        if let Ok(raw) = std::env::var(BIND_ENV) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                config.bind = trimmed.to_string();
            }
        }
        if let Ok(raw) = std::env::var(PORT_ENV) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                config.port = trimmed.parse::<u16>().map_err(|_| {
                    format!("{PORT_ENV} 不是合法端口（0..=65535）：收到 {trimmed:?}")
                })?;
            }
        }
        Ok(config)
    }
}

/// 一个终端在观察页里的身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedInfo {
    /// 连接键 `user@host:port`。
    pub host: String,
    /// 终端 id。
    pub terminal: String,
    /// 业务标签。
    pub label: Option<String>,
    /// 是否为该主机的默认终端。
    pub is_default: bool,
}

/// 订阅时下发的历史视图。
#[derive(Debug)]
pub struct FeedSnapshot {
    /// 最后一条已结束行的序号；只有未结束的当前行时为 0。
    pub cursor: u64,
    /// 屏幕累计行数（含未结束的当前行）。
    pub total_lines: u64,
    /// 不带换行符的行文本。
    pub lines: Vec<String>,
    /// `lines` 的最后一条是否尚未结束。
    pub partial: bool,
}

/// 一次增量视图。
#[derive(Debug)]
pub struct FeedDelta {
    /// 最后一条已结束行的序号。
    pub cursor: u64,
    /// 屏幕累计行数。
    pub total_lines: u64,
    /// 新结束的行；若有未结束的当前行，它是最后一条。
    pub lines: Vec<String>,
    /// `lines` 的最后一条是否尚未结束。
    pub partial: bool,
}

/// 人类输入返回的将来；trait 对象需要装箱的 future。
pub type HumanInputFuture<'a> = Pin<Box<dyn Future<Output = Result<usize, String>> + Send + 'a>>;

/// 观察页从一个终端读取数据的接口。终端池为每个终端注册一份实现；
/// 测试可以注册自己的实现，从而不依赖 SSH 靶机。
pub trait TerminalFeed: Send + Sync {
    /// 终端身份。
    fn info(&self) -> FeedInfo;
    /// 当前对外状态（`IDLE` / `RUNNING` / `LOCKED_BY_HUMAN`）。
    fn state(&self) -> String;
    /// 取最近 `max_lines` 行的历史视图。
    fn snapshot(&self, max_lines: usize) -> FeedSnapshot;
    /// 取 `cursor`（最后一条已结束行的序号）之后的增量。
    fn delta_since(&self, cursor: u64) -> FeedDelta;
    /// 订阅变化通知；每次屏幕或状态变化都会推进该 watch 的版本号。
    fn changes(&self) -> watch::Receiver<u64>;
    /// 人类接管该终端；成功后 `state()` 应开始返回 `LOCKED_BY_HUMAN` 并推进版本号。
    /// 默认实现表示该数据源不支持接管。
    fn takeover(&self) -> Result<(), String> {
        Err(format!("终端 {} 不支持人类接管", self.info().terminal))
    }
    /// 人类交还该终端；成功后 `state()` 回到真实的 IDLE / RUNNING。
    fn release(&self) -> Result<(), String> {
        Err(format!(
            "终端 {} 不支持人类接管，因此也无从交还",
            self.info().terminal
        ))
    }
    /// 当前是否处于人类接管状态。
    fn locked_by_human(&self) -> bool {
        false
    }
    /// 人类键盘输入：写入该终端当前命令的 stdin。默认实现表示不支持。
    fn human_input<'a>(&'a self, _data: &'a str) -> HumanInputFuture<'a> {
        let message = format!("终端 {} 不支持人类输入", self.info().terminal);
        Box::pin(async move { Err(message) })
    }
}

type TerminalKey = (String, String);
type FeedMap = BTreeMap<TerminalKey, Arc<dyn TerminalFeed>>;

/// 终端注册表与变更通知。终端池持有一份，Web 服务共享同一份。
#[derive(Clone)]
pub struct Observer {
    inner: Arc<ObserverInner>,
}

struct ObserverInner {
    feeds: StdMutex<FeedMap>,
    revision: watch::Sender<u64>,
}

impl Default for Observer {
    fn default() -> Self {
        Self::new()
    }
}

impl Observer {
    pub fn new() -> Self {
        let (revision, _receiver) = watch::channel(0u64);
        Self {
            inner: Arc::new(ObserverInner {
                feeds: StdMutex::new(BTreeMap::new()),
                revision,
            }),
        }
    }

    /// 登记一个终端。同一 `(host, terminal)` 覆盖旧登记（重连换代时会发生）。
    pub fn register(&self, feed: Arc<dyn TerminalFeed>) {
        let info = feed.info();
        let key = (info.host, info.terminal);
        let mut feeds = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        feeds.insert(key, feed);
        drop(feeds);
        self.bump();
    }

    /// 只在当前登记项仍是这份 feed 时注销。终端换代时旧实例可能晚于新实例
    /// 才 Drop，按身份检查可避免把同名的后继登记误删。
    pub fn unregister_feed(&self, feed: &Arc<dyn TerminalFeed>) {
        let info = feed.info();
        let key = (info.host, info.terminal);
        let mut feeds = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let same = feeds
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, feed));
        let removed = same && feeds.remove(&key).is_some();
        drop(feeds);
        if removed {
            self.bump();
        }
    }

    /// 注销一个终端；不存在时什么也不做。
    pub fn unregister(&self, host: &str, terminal: &str) {
        let key = (host.to_string(), terminal.to_string());
        let mut feeds = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = feeds.remove(&key).is_some();
        drop(feeds);
        if removed {
            self.bump();
        }
    }

    /// 全部登记项，按 `(host, terminal)` 稳定排序。
    pub fn list(&self) -> Vec<Arc<dyn TerminalFeed>> {
        let feeds = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        feeds.values().cloned().collect()
    }

    /// 按订阅参数查找终端：给出 `host` 时精确匹配；否则要求该 `terminal` id 唯一。
    pub fn lookup(
        &self,
        terminal: &str,
        host: Option<&str>,
    ) -> Result<Arc<dyn TerminalFeed>, String> {
        let feeds = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(host) = host {
            return feeds
                .get(&(host.to_string(), terminal.to_string()))
                .cloned()
                .ok_or_else(|| format!("没有终端 {host}/{terminal}"));
        }
        let matches: Vec<Arc<dyn TerminalFeed>> = feeds
            .values()
            .filter(|feed| feed.info().terminal == terminal)
            .cloned()
            .collect();
        match matches.len() {
            0 => Err(format!("没有终端 {terminal}；可先订阅全部终端查看列表")),
            1 => Ok(matches.into_iter().next().expect("长度已确认")),
            _ => {
                let hosts: Vec<String> = matches.iter().map(|feed| feed.info().host).collect();
                Err(format!(
                    "终端 id {terminal} 在多台主机上存在（{}），订阅时请附带 host",
                    hosts.join("、")
                ))
            }
        }
    }

    /// 订阅注册表变更。
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.revision.subscribe()
    }

    fn bump(&self) {
        let next = *self.inner.revision.borrow() + 1;
        let _ = self.inner.revision.send(next);
    }
}

/// 运行中的 Web 服务。`addr()` 在端口配成 0 时给出实际分配的地址。
pub struct WebServer {
    addr: std::net::SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl WebServer {
    /// 实际监听地址。
    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// 通知服务退出并等待任务结束。还有浏览器连着时最多等 2 秒，随后强制中止，
    /// 避免测试或调用方因为一条长连接永远挂着。
    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

/// 观察页没有鉴权：默认只允许回环地址。显式放行非回环绑定需设置
/// `SSH_BRIDGE_WEB_ALLOW_REMOTE=1`，启动时会打一条警告。
pub fn ensure_safe_bind(config: &WebConfig) -> Result<(), String> {
    if !config.enabled || is_loopback_bind(&config.bind) {
        return Ok(());
    }
    if remote_bind_allowed() {
        eprintln!(
            "警告：Web 观察页监听非回环地址 {}，且没有鉴权；同网段可读取终端输出并注入输入",
            config.bind
        );
        return Ok(());
    }
    Err(format!(
        "Web 观察页 bind={} 不是回环地址，且没有鉴权；请改用 127.0.0.1，或设置 SSH_BRIDGE_WEB_ALLOW_REMOTE=1 显式放行",
        config.bind
    ))
}

fn remote_bind_allowed() -> bool {
    std::env::var("SSH_BRIDGE_WEB_ALLOW_REMOTE").ok().as_deref() == Some("1")
}

fn is_loopback_bind(bind: &str) -> bool {
    let trimmed = bind.trim();
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// 按配置启动 Web 观察页。`enabled=false` 返回 `Ok(None)` 且不绑定端口。
///
/// 绑定失败（例如端口被占用）返回带 `bind:port` 的可读错误；调用方应把它当作
/// 启动失败，而不是继续在没有观察页的情况下运行。
pub async fn start(config: &WebConfig, observer: Observer) -> Result<Option<WebServer>, String> {
    if !config.enabled {
        return Ok(None);
    }
    ensure_safe_bind(config)?;
    let listener = TcpListener::bind((config.bind.as_str(), config.port))
        .await
        .map_err(|error| {
            format!(
                "Web 观察页无法监听 {}:{}：{error}",
                config.bind, config.port
            )
        })?;
    let addr = listener.local_addr().map_err(|error| {
        format!(
            "Web 观察页无法读取监听地址 {}:{}：{error}",
            config.bind, config.port
        )
    })?;

    let mut app = Router::new()
        .route("/", get(index))
        .route("/ws", get(ws_handler));
    // 关闭时根本不注册路由，/cdp 由 axum 统一返回 404；MCP 与观察页不受影响。
    if config.cdp {
        app = app.merge(crate::cdp::router());
    }
    let app = app.with_state(observer);
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        if let Err(error) = served {
            eprintln!("Web 观察页在 {addr} 上停止：{error}");
        }
    });
    Ok(Some(WebServer {
        addr,
        shutdown: Some(shutdown),
        task,
    }))
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(observer): State<Observer>,
) -> impl axum::response::IntoResponse {
    ws.on_upgrade(move |socket| run_client(socket, observer))
}

/// 客户端命令。除 `subscribe` 外还有 `takeover` / `release` / `input`；
/// `data` 只对 `input` 有意义。
#[derive(Debug, Deserialize)]
struct ClientCommand {
    #[serde(rename = "type")]
    kind: String,
    terminal: Option<String>,
    host: Option<String>,
    data: Option<String>,
}

/// 一个 WS 连接内的单终端订阅状态。
struct Subscription {
    feed: Arc<dyn TerminalFeed>,
    changes: watch::Receiver<u64>,
    /// 最后一条已结束行的序号；增量从这里继续。
    cursor: u64,
    state: String,
}

/// 驱动一个 WebSocket 连接：读订阅命令、推注册表变化、推每个终端的变化。
async fn run_client(socket: WebSocket, observer: Observer) {
    let (mut sink, mut stream) = socket.split();
    let mut subscriptions: BTreeMap<TerminalKey, Subscription> = BTreeMap::new();
    let mut hub = observer.changes();
    let mut subscribe_all = false;

    if send_terminals(&mut sink, &observer).await.is_err() {
        return;
    }

    loop {
        // 每个订阅一个独立的 watch 等待；已经发生的变化会立即就绪，不会漏掉。
        let mut changed = FuturesUnordered::new();
        for (key, subscription) in &subscriptions {
            let mut receiver = subscription.changes.clone();
            let key = key.clone();
            changed.push(async move {
                let result = receiver.changed().await;
                // 把这份 clone 的已读位置推进到最新，随后写回订阅，避免下一轮
                // 从旧的已读位置重新触发同一个版本。
                let _ = receiver.borrow_and_update();
                (key, receiver, result)
            });
        }

        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Ping(data))) => {
                        if sink.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let command = match serde_json::from_str::<ClientCommand>(&text) {
                            Ok(command) => command,
                            Err(error) => {
                                if send_error(&mut sink, format!("无法解析命令：{error}")).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        };
                        if command.kind != "subscribe" {
                            if let Err(message) = run_command(&observer, &command).await
                                && send_error(&mut sink, message).await.is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        match command.terminal {
                            None => {
                                subscribe_all = true;
                                if send_terminals(&mut sink, &observer).await.is_err() {
                                    break;
                                }
                                let feeds = observer.list();
                                for feed in feeds {
                                    let info = feed.info();
                                    let key = (info.host.clone(), info.terminal.clone());
                                    if subscriptions.contains_key(&key) {
                                        continue;
                                    }
                                    if subscribe_one(&mut sink, feed, key, &mut subscriptions).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Some(terminal) => {
                                match observer.lookup(&terminal, command.host.as_deref()) {
                                    Ok(feed) => {
                                        let info = feed.info();
                                        let key = (info.host, info.terminal);
                                        if subscribe_one(&mut sink, feed, key, &mut subscriptions).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(message) => {
                                        if send_error(&mut sink, message).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // 只读观察页：Binary / Pong 等输入不转发、不处理。
                    Some(Ok(_)) => {}
                }
            }
            Some((key, receiver, result)) = changed.next() => {
                if let Some(subscription) = subscriptions.get_mut(&key) {
                    // 终端被注销导致 watch 关闭：连接继续保留，等注册表更新移除订阅。
                    if result.is_err() {
                        continue;
                    }
                    subscription.changes = receiver;
                    if send_delta(&mut sink, subscription).await.is_err() {
                        break;
                    }
                }
            }
            result = hub.changed(), if subscribe_all => {
                if result.is_err() {
                    break;
                }
                let current: BTreeSet<TerminalKey> = observer
                    .list()
                    .into_iter()
                    .map(|feed| {
                        let info = feed.info();
                        (info.host, info.terminal)
                    })
                    .collect();
                subscriptions.retain(|key, _| current.contains(key));
                if send_terminals(&mut sink, &observer).await.is_err() {
                    break;
                }
                for feed in observer.list() {
                    let info = feed.info();
                    let key = (info.host, info.terminal);
                    if subscriptions.contains_key(&key) {
                        continue;
                    }
                    if subscribe_one(&mut sink, feed, key, &mut subscriptions).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

type WsSink = SplitSink<WebSocket, Message>;

/// 处理订阅之外的命令：接管 / 交还 / 人类输入。错误以可读文案返回给该连接，
/// 不影响其它连接；成功时不额外回帧，状态变化经由 `state` 事件广播。
async fn run_command(observer: &Observer, command: &ClientCommand) -> Result<(), String> {
    match command.kind.as_str() {
        "takeover" | "release" => {
            let terminal = command
                .terminal
                .as_deref()
                .ok_or_else(|| format!("{} 需要 terminal 参数", command.kind))?;
            let feed = observer.lookup(terminal, command.host.as_deref())?;
            if command.kind == "takeover" {
                feed.takeover()
            } else {
                feed.release()
            }
        }
        "input" => {
            let terminal = command
                .terminal
                .as_deref()
                .ok_or_else(|| "input 需要 terminal 参数".to_string())?;
            let data = command
                .data
                .as_deref()
                .ok_or_else(|| "input 需要 data 字段".to_string())?;
            if data.is_empty() {
                return Err("input 的 data 不能为空；要发送换行请显式传 \"\\n\"".to_string());
            }
            let feed = observer.lookup(terminal, command.host.as_deref())?;
            if !feed.locked_by_human() {
                return Err(format!(
                    "终端 {terminal} 未被人类接管；观察页默认只读，键盘输入不会转发"
                ));
            }
            feed.human_input(data).await.map(|_| ())
        }
        other => Err(format!("不支持的命令：{other}")),
    }
}

/// 下发 snapshot 与当前状态，并登记订阅。
async fn subscribe_one(
    sink: &mut WsSink,
    feed: Arc<dyn TerminalFeed>,
    key: TerminalKey,
    subscriptions: &mut BTreeMap<TerminalKey, Subscription>,
) -> Result<(), ()> {
    let info = feed.info();
    // 先订阅变化再读快照：快照发送期间新增的行会让 watch 立即就绪，
    // 之后按 cursor 补增量时不会漏掉这一段。
    let changes = feed.changes();
    let snapshot = feed.snapshot(SNAPSHOT_MAX_LINES);
    let mut event = json!({
        "type": "snapshot",
        "host": info.host,
        "terminal": info.terminal,
        "cursor": snapshot.cursor,
        "lines": snapshot.lines,
        "total_lines": snapshot.total_lines,
    });
    if snapshot.partial {
        event["partial"] = Value::Bool(true);
    }
    send_value(sink, event).await?;

    let state = feed.state();
    send_state(sink, &info, &state).await?;

    subscriptions.insert(
        key,
        Subscription {
            changes,
            feed,
            cursor: snapshot.cursor,
            state,
        },
    );
    Ok(())
}

/// 读取并下发一个终端自上次以来的增量。
async fn send_delta(sink: &mut WsSink, subscription: &mut Subscription) -> Result<(), ()> {
    let info = subscription.feed.info();
    let delta = subscription.feed.delta_since(subscription.cursor);
    let state = subscription.feed.state();
    if state != subscription.state {
        send_state(sink, &info, &state).await?;
        subscription.state = state;
    }
    if delta.lines.is_empty() {
        return Ok(());
    }
    let mut event = json!({
        "type": "lines",
        "host": info.host,
        "terminal": info.terminal,
        "cursor": delta.cursor,
        "lines": delta.lines,
        "total_lines": delta.total_lines,
    });
    if delta.partial {
        event["partial"] = Value::Bool(true);
    }
    send_value(sink, event).await?;
    subscription.cursor = delta.cursor;
    Ok(())
}

async fn send_terminals(sink: &mut WsSink, observer: &Observer) -> Result<(), ()> {
    let list: Vec<Value> = observer
        .list()
        .into_iter()
        .map(|feed| {
            let info = feed.info();
            json!({
                "host": info.host,
                "terminal": info.terminal,
                "label": info.label,
                "is_default": info.is_default,
                "state": feed.state(),
            })
        })
        .collect();
    send_value(sink, json!({"type": "terminals", "list": list})).await
}

async fn send_state(sink: &mut WsSink, info: &FeedInfo, state: &str) -> Result<(), ()> {
    send_value(
        sink,
        json!({
            "type": "state",
            "host": info.host,
            "terminal": info.terminal,
            "state": state,
        }),
    )
    .await
}

async fn send_error(sink: &mut WsSink, message: String) -> Result<(), ()> {
    send_value(sink, json!({"type": "error", "message": message})).await
}

async fn send_value(sink: &mut WsSink, value: Value) -> Result<(), ()> {
    sink.send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| ())
}

/// 内联观察页：无外部资源、无构建链。只渲染文本，不接受输入。
const INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>ssh-bridge 观察页</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body { margin: 0; font: 13px/1.45 ui-monospace, SFMono-Regular, Consolas, monospace;
         background: #111318; color: #d7dae0; height: 100vh; display: flex; flex-direction: column; }
  header { padding: 8px 12px; border-bottom: 1px solid #2a2e37; display: flex; gap: 12px;
           align-items: center; font-family: system-ui, sans-serif; }
  header h1 { font-size: 14px; margin: 0; font-weight: 600; }
  #status { color: #8d93a1; font-size: 12px; }
  #status.online { color: #57c98a; }
  #tabs { display: flex; gap: 2px; padding: 6px 8px 0; overflow-x: auto; flex-wrap: wrap;
          border-bottom: 1px solid #2a2e37; }
  .tab { padding: 5px 10px; border: 1px solid #2a2e37; border-bottom: none; border-radius: 5px 5px 0 0;
         background: #181b22; color: #aeb4c0; cursor: pointer; white-space: nowrap; }
  .tab.active { background: #222733; color: #fff; }
  .tab .dot { display: inline-block; width: 7px; height: 7px; border-radius: 50%;
              background: #57c98a; margin-right: 6px; vertical-align: 1px; }
  .tab.running .dot { background: #e3b341; }
  .tabwrap { display: inline-flex; align-items: stretch; }
  .tabwrap .tab { border-radius: 5px 0 0 0; }
  .tabwrap .lock { padding: 5px 8px; border: 1px solid #2a2e37; border-bottom: none; border-left: none;
                   border-radius: 0 5px 0 0; background: #181b22; color: #8d93a1;
                   cursor: pointer; font-size: 11px; white-space: nowrap; }
  .tabwrap .lock:hover { color: #d7dae0; }
  .tabwrap.locked .tab { color: #ffb86b; border-color: #6b4a1f; }
  .tabwrap.locked .lock { color: #111318; background: #ffb86b; border-color: #6b4a1f; }
  .tabwrap.locked .dot { background: #ffb86b; }
  #hint { margin-left: auto; color: #8d93a1; font-size: 12px; font-family: system-ui, sans-serif; }
  #empty { padding: 20px; color: #8d93a1; font-family: system-ui, sans-serif; }
  main { flex: 1; min-height: 0; }
  pre { margin: 0; padding: 10px 12px; white-space: pre-wrap; word-break: break-word;
        overflow: auto; height: 100%; }
</style>
</head>
<body>
<header>
  <h1>ssh-bridge 观察页</h1>
  <span id="status">连接中…</span>
  <span id="hint"></span>
</header>
<nav id="tabs"></nav>
<div id="empty">等待终端…</div>
<main><pre id="screen" hidden></pre></main>
<script>
(() => {
  "use strict";
  const tabsEl = document.getElementById("tabs");
  const screenEl = document.getElementById("screen");
  const emptyEl = document.getElementById("empty");
  const statusEl = document.getElementById("status");
  const hintEl = document.getElementById("hint");
  const terminals = new Map(); // key -> {info, lines, partial, tab, lock, wrap}
  let active = null;
  let socket = null;

  const keyOf = (t) => `${t.host}\u0000${t.terminal}`;
  const labelOf = (t) => (t.label ? `${t.label} (${t.terminal})` : t.terminal) + " · " + t.host;
  const stateOf = (terminal) => terminal.info.state || "IDLE";
  const isLocked = (terminal) => stateOf(terminal) === "LOCKED_BY_HUMAN";

  function send(command) {
    if (socket && socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(command));
  }

  function toggleTakeover(terminal) {
    send({
      type: isLocked(terminal) ? "release" : "takeover",
      host: terminal.info.host,
      terminal: terminal.info.terminal,
    });
  }

  function sendInput(terminal, data) {
    if (!isLocked(terminal) || !data) return;
    send({
      type: "input",
      host: terminal.info.host,
      terminal: terminal.info.terminal,
      data,
    });
  }

  function ensureTerminal(info) {
    const key = keyOf(info);
    let terminal = terminals.get(key);
    if (!terminal) {
      const wrap = document.createElement("span");
      wrap.className = "tabwrap";
      const tab = document.createElement("button");
      tab.className = "tab";
      tab.addEventListener("click", () => { active = key; render(); });
      const lock = document.createElement("button");
      lock.className = "lock";
      lock.title = "接管该终端：接管后模型的指令会被拒绝，键盘输入直通";
      lock.addEventListener("click", (event) => {
        event.stopPropagation();
        active = key;
        toggleTakeover(terminal);
      });
      wrap.appendChild(tab);
      wrap.appendChild(lock);
      terminal = { info, lines: [], partial: null, tab, lock, wrap };
      terminals.set(key, terminal);
      tabsEl.appendChild(wrap);
      if (active === null) active = key;
    } else {
      terminal.info = Object.assign(terminal.info, info);
    }
    terminal.tab.textContent = "";
    const dot = document.createElement("span");
    dot.className = "dot";
    terminal.tab.appendChild(dot);
    terminal.tab.appendChild(document.createTextNode(labelOf(terminal.info)));
    return terminal;
  }

  function render() {
    for (const [key, terminal] of terminals) {
      const locked = isLocked(terminal);
      terminal.tab.classList.toggle("active", key === active);
      terminal.tab.classList.toggle("running", !locked && terminal.info.state === "RUNNING");
      terminal.wrap.classList.toggle("locked", locked);
      terminal.lock.textContent = locked ? "交还" : "接管";
    }
    const terminal = active === null ? null : terminals.get(active);
    hintEl.textContent = terminal && isLocked(terminal) ? "已接管：键盘输入直通该终端" : "";
    if (!terminal) {
      screenEl.hidden = true;
      emptyEl.hidden = false;
      if (terminals.size > 0) emptyEl.textContent = "选择一个终端";
      else emptyEl.textContent = "等待终端…";
      return;
    }
    emptyEl.hidden = true;
    screenEl.hidden = false;
    const nearBottom = screenEl.scrollHeight - screenEl.scrollTop - screenEl.clientHeight < 40;
    let text = terminal.lines.join("\n");
    if (terminal.partial !== null) text += (text.length ? "\n" : "") + terminal.partial;
    screenEl.textContent = text;
    if (nearBottom) screenEl.scrollTop = screenEl.scrollHeight;
  }

  // 只有被接管的终端接受键盘：可打印字符、Enter / Tab / Backspace / Escape 与 Ctrl+C。
  // 输入原样写入当前命令的 stdin（没有 PTY，Ctrl+C 只是一段字节）。
  document.addEventListener("keydown", (event) => {
    const terminal = active === null ? null : terminals.get(active);
    if (!terminal || !isLocked(terminal) || event.isComposing) return;
    const special = { Enter: "\n", Tab: "\t", Backspace: "\u007f", Escape: "\u001b" };
    let data = null;
    if (event.ctrlKey && !event.altKey && !event.metaKey && event.key.toLowerCase() === "c") {
      data = "\u0003";
    } else if (!event.ctrlKey && !event.altKey && !event.metaKey) {
      if (Object.prototype.hasOwnProperty.call(special, event.key)) data = special[event.key];
      else if (event.key.length === 1) data = event.key;
    }
    if (data === null) return;
    event.preventDefault();
    sendInput(terminal, data);
  });

  function applySnapshot(event) {
    const terminal = ensureTerminal({ host: event.host, terminal: event.terminal });
    terminal.lines = Array.isArray(event.lines) ? event.lines.slice() : [];
    terminal.partial = event.partial ? (terminal.lines.pop() ?? "") : null;
    render();
  }

  function applyLines(event) {
    const terminal = ensureTerminal({ host: event.host, terminal: event.terminal });
    const lines = Array.isArray(event.lines) ? event.lines : [];
    for (let i = 0; i < lines.length; i += 1) {
      const isPartial = event.partial === true && i === lines.length - 1;
      if (isPartial) {
        terminal.partial = lines[i];
      } else {
        terminal.lines.push(lines[i]);
        terminal.partial = null;
      }
    }
    render();
  }

  function connect() {
    const protocol = location.protocol === "https:" ? "wss" : "ws";
    socket = new WebSocket(`${protocol}://${location.host}/ws`);
    socket.addEventListener("open", () => {
      statusEl.textContent = "已连接";
      statusEl.classList.add("online");
      socket.send(JSON.stringify({ type: "subscribe" }));
    });
    socket.addEventListener("message", (message) => {
      let event;
      try { event = JSON.parse(message.data); } catch { return; }
      if (!event || typeof event.type !== "string") return;
      if (event.type === "terminals") {
        for (const info of event.list || []) {
          const terminal = ensureTerminal(info);
          terminal.info.state = info.state;
        }
        render();
      } else if (event.type === "snapshot") {
        applySnapshot(event);
      } else if (event.type === "lines") {
        applyLines(event);
      } else if (event.type === "state") {
        const terminal = ensureTerminal({ host: event.host, terminal: event.terminal, state: event.state });
        terminal.info.state = event.state;
        render();
      } else if (event.type === "error") {
        statusEl.textContent = `错误：${event.message}`;
      }
    });
    socket.addEventListener("close", () => {
      statusEl.textContent = "连接断开，2 秒后重连…";
      statusEl.classList.remove("online");
      setTimeout(connect, 2000);
    });
    socket.addEventListener("error", () => socket.close());
  }

  connect();
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_match_the_documented_listener() {
        let config = WebConfig::default();
        assert!(config.enabled);
        assert_eq!(config.bind, "127.0.0.1");
        assert_eq!(config.port, 9527);
        assert!(!config.cdp, "CDP 默认关闭");
    }

    #[test]
    fn loopback_bind_is_recognized_but_public_bind_is_not() {
        assert!(is_loopback_bind("127.0.0.1"));
        assert!(is_loopback_bind("127.0.0.2"));
        assert!(is_loopback_bind("::1"));
        assert!(is_loopback_bind("localhost"));
        assert!(is_loopback_bind(" LocalHost "));
        assert!(!is_loopback_bind("0.0.0.0"));
        assert!(!is_loopback_bind("192.168.1.10"));
        assert!(!is_loopback_bind("example.com"));
    }

    #[test]
    fn config_section_accepts_disabled_and_custom_bind() {
        let config =
            WebConfig::from_section(Some(false), Some("192.168.10.2"), Some(9000), Some(true))
                .expect("合法 [web] 段");
        assert!(!config.enabled);
        assert_eq!(config.bind, "192.168.10.2");
        assert_eq!(config.port, 9000);
        assert!(config.cdp);

        let defaults = WebConfig::from_section(None, None, None, None).expect("全部省略取默认值");
        assert_eq!(defaults, WebConfig::default());

        let error =
            WebConfig::from_section(None, Some("  "), None, None).expect_err("空白 bind 非法");
        assert!(error.contains("web.bind"), "{error}");
    }
}
