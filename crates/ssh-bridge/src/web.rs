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
//! host_status = true  # 默认 true；false 时不采集机器状态、不显示浮窗
//! host_status_interval_ms = 2000  # 默认 2000，合法范围 500..=60000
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
//!   要求终端 id 全局唯一。尚在 `CONNECTING` 的终端拒绝接管并回 `error`。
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
//!   当前登记的全部终端。连接建立时、订阅全部时、终端登记（开始连接）与注销
//!   （关闭/启动失败/断线换代）时推送；连接中的终端 `state` 为 `CONNECTING`，
//!   就绪后的状态变化走 `state` 帧。
//! - `{"type":"snapshot","host","terminal","cursor","lines":[...],"partial"?}`：
//!   订阅时先给的历史视图。`lines` 是屏幕缓冲里最近至多 10000 行（受字节预算限制时
//!   少给）；`cursor` 是最后一条**已换行结束**行的序号；`partial=true` 表示 `lines`
//!   的最后一条是尚未结束的当前行，后续增量会重复下发它以便覆盖。
//!   可选增量字段：`runs`（与 `lines` 等长平行数组，`null` 表示整行 stdout 默认样式；
//!   每项是顺序的样式段，`len` 以 UTF-16 码元计、与行文本长度一致，段字段 `len`、
//!   `src`（`"err"` 表示 stderr，stdout 省略）、`fg`/`bg`/`underline_color`（0..15 为
//!   16 色索引、16..255 为 xterm 256 索引、真彩为 `"#rrggbb"`）、`attrs`（`bold` /
//!   `dim` / `italic` / `underline` / `inverse` / `hidden` / `strike` / `overline`）、
//!   `link`（仅 http/https）；每行最多 128 段，超出后余下字符沿用当前段属性）、
//!   `line_blocks`（与 `lines` 等长平行数组，元素为命令段 id 或 `null`）、`blocks`
//!   （可见命令段数组）、`blocks_cursor`（命令段修订游标）。
//! - `{"type":"lines","host","terminal","cursor","lines":[...],"partial"?}`：
//!   增量。`lines` 只包含 `cursor` 之后新结束的行；若当前行仍在增长，最后一条以
//!   `partial=true` 标出，客户端应覆盖自己的尾部而不是追加新行。`cursor` 随事件
//!   单调前进或保持不变（只更新当前行时不变）。推荐沿用事件里的 `cursor` 作为下一次
//!   重连/校验的起点。同样可带 `runs`、`line_blocks`；命令段有新建或状态更新时带
//!   `blocks`（只含新建/更新的段）与 `blocks_cursor`，并允许 `lines: []` 的纯元数据
//!   更新帧。命令段字段：`id`、`command`、`pwd?`、`start_seq`、`end_seq?`、
//!   `started_ms`、`duration_ms?`、`exit_code?`、`status`（`running` / `ok` /
//!   `failed` / `incomplete`）、`revision`。
//! - `{"type":"state","host","terminal","state"}`：终端状态变化（`CONNECTING` /
//!   `IDLE` / `RUNNING` / `LOCKED_BY_HUMAN`）。接管与交还都会向所有订阅者广播一帧。
//! - `{"type":"host_status","host","state","sampled_ms"?,"stale_ms"?,"metrics"?,"error"?}`：
//!   主机机器状态。`host` 与终端共用连接键；`state` 为 `connecting` / `live` / `stale` /
//!   `unavailable`。只为当前 WS 连接订阅了终端的主机按需轮询；主机至少有一个非
//!   `CONNECTING` 终端时才探测。`metrics` 字段：`cpu_percent`、`load1/5/15`、`mem_total_bytes`、
//!   `mem_used_bytes`、`swap_total_bytes`、`swap_used_bytes`、`disk_total_bytes`、
//!   `disk_used_bytes`、`net_rx_bps`、`net_tx_bps`（字节/秒）、`uptime_seconds`；首次采样
//!   CPU 与网络为 `null`。`stale` 保留上次成功指标与 `sampled_ms`，带 `stale_ms` 与 `error`；
//!   `unavailable` 尚未成功过且带 `error`。旧客户端忽略未知帧类型。
//! - `{"type":"error","message"}`：订阅参数不成立等请求错误。
//!
//! 新增字段全部是可选的：旧客户端只读 `lines`/`cursor`/`partial` 仍可正常工作。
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

pub use crate::screen::{Color, StreamSource, StyleRun};

use crate::host_status::{
    DEFAULT_INTERVAL_MS, HostProbe, HostStatus, HostStatusHub, MAX_INTERVAL_MS, MIN_INTERVAL_MS,
};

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
    /// 是否采集并推送机器状态。默认开启。
    pub host_status: bool,
    /// 机器状态轮询间隔（毫秒）；默认 2000，合法范围 500..=60000。
    pub host_status_interval_ms: u64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: DEFAULT_BIND.to_string(),
            port: DEFAULT_PORT,
            cdp: false,
            host_status: true,
            host_status_interval_ms: DEFAULT_INTERVAL_MS,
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
        host_status: Option<bool>,
        host_status_interval_ms: Option<u64>,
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
        let interval = match host_status_interval_ms {
            None => defaults.host_status_interval_ms,
            Some(value) if (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&value) => value,
            Some(value) => {
                return Err(format!(
                    "web.host_status_interval_ms 必须在 {MIN_INTERVAL_MS}..={MAX_INTERVAL_MS} 之间，收到 {value}"
                ));
            }
        };
        Ok(Self {
            enabled: enabled.unwrap_or(defaults.enabled),
            bind,
            port: port.unwrap_or(defaults.port),
            cdp: cdp.unwrap_or(defaults.cdp),
            host_status: host_status.unwrap_or(defaults.host_status),
            host_status_interval_ms: interval,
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

/// 一次 `terminal_exec` 命令及其输出在观察页里的命令段元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedBlock {
    /// 命令段 id，单调递增。
    pub id: u64,
    /// 命令原文。
    pub command: String,
    /// 执行开始时已知的工作目录。
    pub pwd: Option<String>,
    /// 开始时屏幕 `total_lines`；本段输出行的序号大于它。
    pub start_seq: u64,
    /// 结束时屏幕 `total_lines`；运行中为 None。
    pub end_seq: Option<u64>,
    /// 开始时刻（Unix 纪元毫秒）。
    pub started_ms: u64,
    /// 耗时（毫秒）；运行中为 None。
    pub duration_ms: Option<u64>,
    /// 退出码；失败但不知道退出码、运行中或未完成时为 None。
    pub exit_code: Option<i32>,
    /// `running` / `ok` / `failed` / `incomplete`。
    pub status: &'static str,
    /// 单调修订号，用于按游标增量下发新建或状态更新的段。
    pub revision: u64,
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
    /// 与 `lines` 平行的样式段；整行默认（stdout 且无 SGR）时为 None。
    pub runs: Vec<Option<Vec<StyleRun>>>,
    /// 与 `lines` 平行的命令段归属 id；不属于任何保留段时为 None。
    pub line_blocks: Vec<Option<u64>>,
    /// 当前可见的命令段（与保留行相交的已结束段 + 运行中的段）。
    pub blocks: Vec<FeedBlock>,
    /// 命令段修订游标；下次增量从此之后取新建或更新的段。
    pub blocks_cursor: u64,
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
    /// 与 `lines` 平行的样式段。
    pub runs: Vec<Option<Vec<StyleRun>>>,
    /// 与 `lines` 平行的命令段归属 id。
    pub line_blocks: Vec<Option<u64>>,
    /// 修订号大于请求游标的命令段（新建或状态更新）。
    pub blocks: Vec<FeedBlock>,
    /// 当前命令段修订号。
    pub blocks_cursor: u64,
}

/// 人类输入返回的将来；trait 对象需要装箱的 future。
pub type HumanInputFuture<'a> = Pin<Box<dyn Future<Output = Result<usize, String>> + Send + 'a>>;

/// 观察页从一个终端读取数据的接口。终端池为每个终端注册一份实现；
/// 测试可以注册自己的实现，从而不依赖 SSH 靶机。
pub trait TerminalFeed: Send + Sync {
    /// 终端身份。
    fn info(&self) -> FeedInfo;
    /// 当前对外状态（`CONNECTING` / `IDLE` / `RUNNING` / `LOCKED_BY_HUMAN`）。
    fn state(&self) -> String;
    /// 取最近 `max_lines` 行的历史视图。
    fn snapshot(&self, max_lines: usize) -> FeedSnapshot;
    /// 取行游标 `cursor` 之后的行增量，以及命令段游标 `blocks_cursor` 之后的段更新。
    fn delta_since(&self, cursor: u64, blocks_cursor: u64) -> FeedDelta;
    /// 订阅变化通知；每次屏幕或状态变化都会推进该 watch 的版本号。
    fn changes(&self) -> watch::Receiver<u64>;
    /// 人类接管该终端；成功后 `state()` 应开始返回 `LOCKED_BY_HUMAN` 并推进版本号。
    /// 默认实现表示该数据源不支持接管。
    fn takeover(&self) -> Result<(), String> {
        Err(format!("终端 {} 不支持人类接管", self.info().terminal))
    }
    /// 人类交还该终端；成功后 `state()` 回到真实的 CONNECTING / IDLE / RUNNING。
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
/// `host_probe` 只在 `[web] host_status = true` 时用于按需采集机器状态；
/// 测试可注入假探测源。绑定失败返回带 `bind:port` 的可读错误。
pub async fn start(
    config: &WebConfig,
    observer: Observer,
    host_probe: Option<Arc<dyn HostProbe>>,
) -> Result<Option<WebServer>, String> {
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

    let host_status = if config.host_status {
        host_probe.map(|probe| HostStatusHub::new(probe, config.host_status_interval_ms))
    } else {
        None
    };
    let state = AppState {
        observer: observer.clone(),
        host_status,
    };
    let mut app = Router::new()
        .route("/", get(index))
        .route("/ws", get(ws_handler))
        .with_state(state);
    // 关闭时根本不注册路由，/cdp 由 axum 统一返回 404；MCP 与观察页不受影响。
    // CDP 只需要终端注册表，独立提供自己的 Observer 状态。
    if config.cdp {
        app = app.merge(crate::cdp::router().with_state(observer));
    }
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

#[derive(Clone)]
struct AppState {
    observer: Observer,
    host_status: Option<HostStatusHub>,
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl axum::response::IntoResponse {
    ws.on_upgrade(move |socket| run_client(socket, state.observer, state.host_status))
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
    /// 已下发命令段的修订号；增量从这里取新建或更新的命令段。
    blocks_cursor: u64,
    state: String,
}

/// 驱动一个 WebSocket 连接；连接结束时释放该客户端观察的主机。
async fn run_client(socket: WebSocket, observer: Observer, host_status: Option<HostStatusHub>) {
    let client_id = host_status.as_ref().map(HostStatusHub::next_client_id);
    run_client_loop(socket, observer, host_status.clone(), client_id).await;
    if let (Some(hub), Some(client_id)) = (host_status, client_id) {
        hub.remove_client(client_id);
    }
}

async fn run_client_loop(
    socket: WebSocket,
    observer: Observer,
    host_status: Option<HostStatusHub>,
    client_id: Option<u64>,
) {
    let (mut sink, mut stream) = socket.split();
    let mut subscriptions: BTreeMap<TerminalKey, Subscription> = BTreeMap::new();
    let mut hub = observer.changes();
    let mut host_revision = host_status.as_ref().map(HostStatusHub::changes);
    let mut host_sent: BTreeMap<String, HostStatus> = BTreeMap::new();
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
                        if sync_host_status_if_enabled(
                            &mut sink,
                            &observer,
                            &host_status,
                            client_id,
                            &subscriptions,
                            &mut host_sent,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    // 只读观察页：Binary / Pong 等输入不转发、不处理。
                    Some(Ok(_)) => {}
                }
            }
            Some((key, receiver, result)) = changed.next() => {
                let state_changed = if let Some(subscription) = subscriptions.get_mut(&key) {
                    // 终端被注销导致 watch 关闭：连接继续保留，等注册表更新移除订阅。
                    if result.is_err() {
                        continue;
                    }
                    subscription.changes = receiver;
                    match send_delta(&mut sink, subscription).await {
                        Ok(changed) => changed,
                        Err(_) => break,
                    }
                } else {
                    false
                };
                if state_changed
                    && sync_host_status_if_enabled(
                        &mut sink,
                        &observer,
                        &host_status,
                        client_id,
                        &subscriptions,
                        &mut host_sent,
                    )
                    .await
                    .is_err()
                {
                    break;
                }
            }
            result = wait_host_revision(&mut host_revision), if !host_sent.is_empty() => {
                if !result {
                    break;
                }
                if let Some(receiver) = host_revision.as_mut() {
                    let _ = receiver.borrow_and_update();
                }
                if sync_host_status_if_enabled(
                    &mut sink,
                    &observer,
                    &host_status,
                    client_id,
                    &subscriptions,
                    &mut host_sent,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            result = hub.changed() => {
                if result.is_err() {
                    break;
                }
                if subscribe_all {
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
                if sync_host_status_if_enabled(
                    &mut sink,
                    &observer,
                    &host_status,
                    client_id,
                    &subscriptions,
                    &mut host_sent,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
        }
    }
}

async fn wait_host_revision(receiver: &mut Option<watch::Receiver<u64>>) -> bool {
    match receiver {
        Some(receiver) => receiver.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn sync_host_status_if_enabled(
    sink: &mut WsSink,
    observer: &Observer,
    host_status: &Option<HostStatusHub>,
    client_id: Option<u64>,
    subscriptions: &BTreeMap<TerminalKey, Subscription>,
    sent: &mut BTreeMap<String, HostStatus>,
) -> Result<(), ()> {
    if let (Some(hub), Some(client_id)) = (host_status, client_id) {
        sync_host_status(sink, observer, hub, client_id, subscriptions, sent).await
    } else {
        Ok(())
    }
}

async fn sync_host_status(
    sink: &mut WsSink,
    observer: &Observer,
    hub: &HostStatusHub,
    client_id: u64,
    subscriptions: &BTreeMap<TerminalKey, Subscription>,
    sent: &mut BTreeMap<String, HostStatus>,
) -> Result<(), ()> {
    let feeds = observer.list();
    let current: BTreeSet<TerminalKey> = feeds
        .iter()
        .map(|feed| {
            let info = feed.info();
            (info.host, info.terminal)
        })
        .collect();
    let mut desired = BTreeMap::new();
    for key in subscriptions.keys() {
        if !current.contains(key) {
            continue;
        }
        let host = &key.0;
        if desired.contains_key(host) {
            continue;
        }
        let ready = feeds.iter().any(|feed| {
            let info = feed.info();
            info.host == *host && feed.state() != "CONNECTING"
        });
        desired.insert(host.clone(), ready);
    }
    hub.sync_client(client_id, &desired);
    sent.retain(|host, _| desired.contains_key(host));
    for host in desired.keys() {
        if let Some(latest) = hub.current(host)
            && sent.get(host) != Some(&latest)
        {
            send_value(sink, latest.to_json()).await?;
            sent.insert(host.clone(), latest);
        }
    }
    Ok(())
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
    attach_line_metadata(&mut event, &snapshot.runs, &snapshot.line_blocks);
    if !snapshot.blocks.is_empty() || snapshot.blocks_cursor > 0 {
        event["blocks_cursor"] = json!(snapshot.blocks_cursor);
        if !snapshot.blocks.is_empty() {
            event["blocks"] = Value::Array(snapshot.blocks.iter().map(block_json).collect());
        }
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
            blocks_cursor: snapshot.blocks_cursor,
            state,
        },
    );
    Ok(())
}

/// 把与行平行的可选元数据挂到帧上；全为默认/空时整个字段省略，旧客户端无感。
fn attach_line_metadata(
    event: &mut Value,
    runs: &[Option<Vec<StyleRun>>],
    line_blocks: &[Option<u64>],
) {
    if runs.iter().any(Option::is_some) {
        event["runs"] = Value::Array(
            runs.iter()
                .map(|runs| match runs {
                    Some(runs) => serde_json::to_value(runs).unwrap_or(Value::Null),
                    None => Value::Null,
                })
                .collect(),
        );
    }
    if line_blocks.iter().any(Option::is_some) {
        event["line_blocks"] = json!(line_blocks);
    }
}

fn block_json(block: &FeedBlock) -> Value {
    let mut value = json!({
        "id": block.id,
        "command": block.command,
        "start_seq": block.start_seq,
        "started_ms": block.started_ms,
        "status": block.status,
        "revision": block.revision,
    });
    if let Some(pwd) = &block.pwd {
        value["pwd"] = json!(pwd);
    }
    if let Some(end_seq) = block.end_seq {
        value["end_seq"] = json!(end_seq);
    }
    if let Some(duration_ms) = block.duration_ms {
        value["duration_ms"] = json!(duration_ms);
    }
    if let Some(exit_code) = block.exit_code {
        value["exit_code"] = json!(exit_code);
    }
    value
}

/// 读取并下发一个终端自上次以来的增量。
async fn send_delta(sink: &mut WsSink, subscription: &mut Subscription) -> Result<bool, ()> {
    let info = subscription.feed.info();
    let delta = subscription
        .feed
        .delta_since(subscription.cursor, subscription.blocks_cursor);
    let state = subscription.feed.state();
    let mut state_changed = false;
    if state != subscription.state {
        send_state(sink, &info, &state).await?;
        subscription.state = state;
        state_changed = true;
    }
    if delta.lines.is_empty() && delta.blocks.is_empty() {
        subscription.blocks_cursor = delta.blocks_cursor;
        return Ok(state_changed);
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
    attach_line_metadata(&mut event, &delta.runs, &delta.line_blocks);
    if !delta.blocks.is_empty() {
        event["blocks"] = Value::Array(delta.blocks.iter().map(block_json).collect());
        event["blocks_cursor"] = json!(delta.blocks_cursor);
    }
    send_value(sink, event).await?;
    subscription.cursor = delta.cursor;
    subscription.blocks_cursor = delta.blocks_cursor;
    Ok(state_changed)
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

/// 内联观察页：无外部资源、无构建链；HTML/CSS/JS 编译进二进制，随 `GET /` 返回。
const INDEX_HTML: &str = include_str!("web_page.html");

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
        assert!(config.host_status, "机器状态默认开启");
        assert_eq!(config.host_status_interval_ms, DEFAULT_INTERVAL_MS);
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
        let config = WebConfig::from_section(
            Some(false),
            Some("192.168.10.2"),
            Some(9000),
            Some(true),
            Some(false),
            Some(2500),
        )
        .expect("合法 [web] 段");
        assert!(!config.enabled);
        assert_eq!(config.bind, "192.168.10.2");
        assert_eq!(config.port, 9000);
        assert!(config.cdp);
        assert!(!config.host_status);
        assert_eq!(config.host_status_interval_ms, 2500);

        let defaults =
            WebConfig::from_section(None, None, None, None, None, None).expect("全部省略取默认值");
        assert_eq!(defaults, WebConfig::default());

        let error = WebConfig::from_section(None, Some("  "), None, None, None, None)
            .expect_err("空白 bind 非法");
        assert!(error.contains("web.bind"), "{error}");

        for bad in [0, 499, 60001] {
            let error = WebConfig::from_section(None, None, None, None, None, Some(bad))
                .expect_err("越界间隔必须被拒绝");
            assert!(error.contains("web.host_status_interval_ms"), "{error}");
        }
        assert!(
            WebConfig::from_section(None, None, None, None, Some(true), Some(500)).is_ok(),
            "下界应合法"
        );
        assert!(
            WebConfig::from_section(None, None, None, None, Some(true), Some(60_000)).is_ok(),
            "上界应合法"
        );
    }
}
