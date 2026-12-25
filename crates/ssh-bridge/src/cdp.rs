//! CDP 北向：同一份终端事件源上的 JSON-RPC 2.0 over WebSocket。
//!
//! 只有 [`WebConfig::cdp`](crate::web::WebConfig) 为 `true` 时才在观察页所用的
//! axum 服务上挂载 `GET /cdp`；为 `false` 时不注册该路由，请求由 axum 返回 404。
//! MCP 工具面与观察页 `/ws` 的行为与开关无关。
//!
//! 终端由 `(host, terminal)` 唯一标识，`host` 是 `user@host:port` 形式的连接键。
//! 每个连接独立维护自己的 cursor，但历史与增量都来自与观察页相同的
//! [`TerminalFeed`]，因此 cursor 语义、行内容与推进规则完全一致。
//!
//! # 信封
//!
//! 所有帧都是 UTF-8 JSON 文本帧。
//!
//! 请求（客户端 → 服务端）：
//!
//! ```json
//! {"jsonrpc":"2.0","id":1,"method":"terminal.subscribe",
//!  "params":{"host":"u@h:22","terminal":"main"}}
//! ```
//!
//! 成功响应（服务端 → 客户端）：
//!
//! ```json
//! {"jsonrpc":"2.0","id":1,"result":{"cursor":12,"terminals":[
//!   {"host":"u@h:22","terminal":"main","cursor":12,"state":"IDLE"}]}}
//! ```
//!
//! `result.cursor` 是本次订阅涉及的终端里最大的 cursor（没有终端时为 0）；
//! `result.terminals` 逐项给出各终端的身份、cursor 与当前状态。响应之后（同一
//! 连接、同一顺序）立即推送每台终端的 `terminal.snapshot`，再推当前
//! `terminal.state`；处于人类接管的终端还会收到 `terminal.takeover`
//! `{"locked":true}`。
//!
//! 错误响应：
//!
//! ```json
//! {"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"..."}}
//! ```
//!
//! 服务端推送的通知没有 `id`：
//!
//! - `terminal.snapshot`：参数 `{"host","terminal","cursor","lines":[...],"partial"?}`。
//!   订阅时先给历史视图；`cursor` 是最后一条**已换行结束**行的序号，
//!   `partial=true` 表示 `lines` 的最后一条是尚未结束的当前行。
//! - `terminal.output`：参数与 snapshot 相同，表示 cursor 之后的新增量。只包含新
//!   结束的行；当前行仍在增长时最后一条以 `partial=true` 标出，客户端应覆盖自己
//!   的尾部。cursor 单调前进或保持不变（只有当前行变化时不变）。
//! - `terminal.state`：参数 `{"host","terminal","state"}`，状态为 `CONNECTING` /
//!   `IDLE` / `RUNNING` / `LOCKED_BY_HUMAN`。
//! - `terminal.takeover`：参数 `{"host","terminal","locked":true|false}`，接管
//!   状态翻转时推送。
//!
//! # 方法
//!
//! - `terminal.subscribe`：`params` 可省略（订阅全部终端），也可给
//!   `{"terminal":"main"}` 或 `{"host":"u@h:22","terminal":"main"}`。`host` 省略时
//!   要求该终端 id 在全部主机上唯一，否则返回 `-32602`。省略 `terminal` 时
//!   `host` 也必须省略；之后新登记的终端会自动补发 snapshot/state。
//! - `terminal.list`：返回 `{"terminals":[{host,terminal,label,is_default,state}]}`
//!   的当前终端清单，`params` 被忽略。
//!
//! 没有 `id` 的请求按 JSON-RPC 通知处理：照常执行（订阅仍会推送事件），但不回
//! 响应帧，也不回错误帧。
//!
//! # 错误码
//!
//! - `-32700`：帧不是合法 JSON（`id` 为 `null`）。
//! - `-32600`：不是合法请求（非对象、`jsonrpc` 不是 `"2.0"`、缺少 `method`）。
//! - `-32601`：未知方法。
//! - `-32602`：非法参数，包括 `params` 不是对象、未知参数键、`host` 缺少
//!   `terminal`、终端不存在或同名终端不唯一。
//!
//! # 顺序与一致性
//!
//! 同一终端的 snapshot/state/takeover/output 按事件产生的顺序写入同一连接；
//! 不同终端之间不保证全局顺序（各自独立）。cursor 只前进不回退：`terminal.output`
//! 只包含当前 cursor 之后的行，落后到已被有界屏幕缓冲淘汰的客户端会看到 cursor
//! 跳过已淘汰的序号。多个客户端（包括观察页 `/ws`）各自持有 cursor，因此互不
//! 影响，但同一时刻同一终端收到的行内容与 cursor 相同。
//!
//! # 已知限制
//!
//! 没有鉴权，默认只绑回环地址；只实现订阅类方法（没有 `terminal.takeover` 等
//! 写操作，接管仍走观察页）。策略拦截在终端层没有单独的事件源，因此不在本通道
//! 单独发事件，只体现为模型侧工具调用的错误结果与终端状态。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use futures_util::stream::{FuturesUnordered, SplitSink};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::web::{FeedInfo, FeedSnapshot, Observer, SNAPSHOT_MAX_LINES, TerminalFeed};

/// JSON 解析失败。
pub const PARSE_ERROR: i64 = -32700;
/// 请求信封非法。
pub const INVALID_REQUEST: i64 = -32600;
/// 未知方法。
pub const METHOD_NOT_FOUND: i64 = -32601;
/// 参数非法。
pub const INVALID_PARAMS: i64 = -32602;

/// 挂载 `/cdp` 的路由；状态类型与观察页相同，由调用方 `with_state`。
pub fn router() -> Router<Observer> {
    Router::new().route("/cdp", get(cdp_handler))
}

async fn cdp_handler(ws: WebSocketUpgrade, State(observer): State<Observer>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| run_client(socket, observer))
}

/// 一个连接上的 JSON-RPC 请求。字段缺失/类型不符时反序列化失败，由调用方回
/// `-32600`；`params` 保留原始 JSON，交给具体方法校验。
#[derive(Debug, Deserialize)]
struct RpcRequest {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

/// `terminal.subscribe` 的参数。未知键属于非法参数。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscribeParams {
    host: Option<String>,
    terminal: Option<String>,
}

/// 已经取好快照、准备下发的一台终端。
struct Prepared {
    feed: Arc<dyn TerminalFeed>,
    info: FeedInfo,
    changes: watch::Receiver<u64>,
    snapshot: FeedSnapshot,
    state: String,
    locked: bool,
}

/// 一个连接内某台终端的订阅状态。
struct Subscription {
    feed: Arc<dyn TerminalFeed>,
    changes: watch::Receiver<u64>,
    /// 最后一条已结束行的序号；增量从这里继续。
    cursor: u64,
    state: String,
    locked: bool,
}

type TerminalKey = (String, String);

type WsSink = SplitSink<WebSocket, Message>;

/// 驱动一个 `/cdp` 连接：读 JSON-RPC 请求、推每个订阅终端的变化。
async fn run_client(socket: WebSocket, observer: Observer) {
    let (mut sink, mut stream) = socket.split();
    let mut subscriptions: BTreeMap<TerminalKey, Subscription> = BTreeMap::new();
    let mut hub = observer.changes();
    let mut subscribe_all = false;

    loop {
        // 每个订阅一个独立的 watch 等待；已经发生的变化会立即就绪，不会漏掉。
        let mut changed = FuturesUnordered::new();
        for (key, subscription) in &subscriptions {
            let mut receiver = subscription.changes.clone();
            let key = key.clone();
            changed.push(async move {
                let result = receiver.changed().await;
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
                        if handle_request(
                            &mut sink,
                            &observer,
                            &mut subscriptions,
                            &mut subscribe_all,
                            &text,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    // Binary / Pong 等帧不属于 JSON-RPC 文本协议，忽略。
                    Some(Ok(_)) => {}
                }
            }
            Some((key, receiver, result)) = changed.next() => {
                if let Some(subscription) = subscriptions.get_mut(&key) {
                    // 终端被注销导致 watch 关闭：连接保留，等注册表更新移除订阅。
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
                let feeds = observer.list();
                let current: BTreeSet<TerminalKey> = feeds
                    .iter()
                    .map(|feed| {
                        let info = feed.info();
                        (info.host, info.terminal)
                    })
                    .collect();
                subscriptions.retain(|key, _| current.contains(key));
                for feed in feeds {
                    let info = feed.info();
                    let key = (info.host, info.terminal);
                    if subscriptions.contains_key(&key) {
                        continue;
                    }
                    let prepared = prepare(feed);
                    if send_prepared(&mut sink, prepared, &mut subscriptions)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

/// 解析并执行一帧请求。返回 `Err(())` 表示连接已不可用。
async fn handle_request(
    sink: &mut WsSink,
    observer: &Observer,
    subscriptions: &mut BTreeMap<TerminalKey, Subscription>,
    subscribe_all: &mut bool,
    text: &str,
) -> Result<(), ()> {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            return send_error_value(
                sink,
                Value::Null,
                PARSE_ERROR,
                format!("无法解析 JSON：{error}"),
            )
            .await;
        }
    };
    let request: RpcRequest = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => {
            return send_error_value(
                sink,
                Value::Null,
                INVALID_REQUEST,
                format!("请求不是 JSON-RPC 2.0 对象：{error}"),
            )
            .await;
        }
    };
    let id = request.id;
    if let Some(id) = &id
        && !(id.is_string() || id.is_number() || id.is_null())
    {
        return send_error_value(
            sink,
            Value::Null,
            INVALID_REQUEST,
            "id 必须是字符串、数字或 null",
        )
        .await;
    }
    if request.jsonrpc.as_deref() != Some("2.0") {
        return send_request_error(sink, id.as_ref(), INVALID_REQUEST, "jsonrpc 必须是 \"2.0\"")
            .await;
    }
    let Some(method) = request.method else {
        return send_request_error(sink, id.as_ref(), INVALID_REQUEST, "缺少 method").await;
    };
    if method.is_empty() {
        return send_request_error(sink, id.as_ref(), INVALID_REQUEST, "method 不能为空").await;
    }

    match method.as_str() {
        "terminal.subscribe" => {
            let params = match request.params {
                None => SubscribeParams::default(),
                Some(Value::Object(map)) => {
                    match serde_json::from_value::<SubscribeParams>(Value::Object(map)) {
                        Ok(params) => params,
                        Err(error) => {
                            return send_request_error(
                                sink,
                                id.as_ref(),
                                INVALID_PARAMS,
                                format!("terminal.subscribe 的参数非法：{error}"),
                            )
                            .await;
                        }
                    }
                }
                Some(_) => {
                    return send_request_error(
                        sink,
                        id.as_ref(),
                        INVALID_PARAMS,
                        "terminal.subscribe 的 params 必须是对象",
                    )
                    .await;
                }
            };
            run_subscribe(sink, observer, subscriptions, subscribe_all, id, params).await
        }
        "terminal.list" => {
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
            match id {
                Some(id) => send_result(sink, id, json!({"terminals": list})).await,
                None => Ok(()),
            }
        }
        other => {
            send_request_error(
                sink,
                id.as_ref(),
                METHOD_NOT_FOUND,
                format!("不支持的方法：{other}"),
            )
            .await
        }
    }
}

/// 执行 `terminal.subscribe`：先回 result，再按同一顺序下发 snapshot/state/takeover。
async fn run_subscribe(
    sink: &mut WsSink,
    observer: &Observer,
    subscriptions: &mut BTreeMap<TerminalKey, Subscription>,
    subscribe_all: &mut bool,
    id: Option<Value>,
    params: SubscribeParams,
) -> Result<(), ()> {
    let mut feeds: Vec<Arc<dyn TerminalFeed>> = Vec::new();
    match params.terminal.as_deref() {
        Some(terminal) => match observer.lookup(terminal, params.host.as_deref()) {
            Ok(feed) => feeds.push(feed),
            Err(message) => {
                return send_request_error(sink, id.as_ref(), INVALID_PARAMS, message).await;
            }
        },
        None => {
            if params.host.is_some() {
                return send_request_error(
                    sink,
                    id.as_ref(),
                    INVALID_PARAMS,
                    "订阅全部终端时不要给 host；要限定主机请一并给出 terminal",
                )
                .await;
            }
            *subscribe_all = true;
            feeds = observer.list();
        }
    }

    // 先为所有目标取快照，再回 result，最后逐个下发：result 里的 cursor 与
    // 随后的 snapshot 使用同一份快照，不会因为两步之间新增输出而错位。
    let mut prepared = Vec::with_capacity(feeds.len());
    for feed in feeds {
        let info = feed.info();
        let key = (info.host.clone(), info.terminal.clone());
        // 显式重复订阅等价于重新订阅：替换旧状态并重新下发完整快照。
        // 订阅全部时已订阅的终端跳过，避免重复帧。
        if params.terminal.is_none() && subscriptions.contains_key(&key) {
            continue;
        }
        prepared.push(prepare(feed));
    }

    let cursor = prepared
        .iter()
        .map(|item| item.snapshot.cursor)
        .max()
        .unwrap_or(0);
    let terminals: Vec<Value> = prepared
        .iter()
        .map(|item| {
            json!({
                "host": item.info.host,
                "terminal": item.info.terminal,
                "cursor": item.snapshot.cursor,
                "state": item.state,
            })
        })
        .collect();
    if let Some(id) = id {
        send_result(sink, id, json!({"cursor": cursor, "terminals": terminals})).await?;
    }

    for item in prepared {
        send_prepared(sink, item, subscriptions).await?;
    }
    Ok(())
}

/// 订阅前先挂上变化通知再取快照：快照发送期间新增的行会让 watch 立即就绪，
/// 之后按 cursor 补增量时不会漏掉这一段。
fn prepare(feed: Arc<dyn TerminalFeed>) -> Prepared {
    let info = feed.info();
    let changes = feed.changes();
    let snapshot = feed.snapshot(SNAPSHOT_MAX_LINES);
    let state = feed.state();
    let locked = feed.locked_by_human();
    Prepared {
        feed,
        info,
        changes,
        snapshot,
        state,
        locked,
    }
}

/// 下发一份已准备好的 snapshot、当前状态与接管标志，并登记订阅。
async fn send_prepared(
    sink: &mut WsSink,
    prepared: Prepared,
    subscriptions: &mut BTreeMap<TerminalKey, Subscription>,
) -> Result<(), ()> {
    let mut params = json!({
        "host": prepared.info.host,
        "terminal": prepared.info.terminal,
        "cursor": prepared.snapshot.cursor,
        "lines": prepared.snapshot.lines,
    });
    if prepared.snapshot.partial {
        params["partial"] = Value::Bool(true);
    }
    send_notification(sink, "terminal.snapshot", params).await?;
    send_notification(
        sink,
        "terminal.state",
        json!({
            "host": prepared.info.host,
            "terminal": prepared.info.terminal,
            "state": prepared.state,
        }),
    )
    .await?;
    if prepared.locked {
        send_notification(
            sink,
            "terminal.takeover",
            json!({
                "host": prepared.info.host,
                "terminal": prepared.info.terminal,
                "locked": true,
            }),
        )
        .await?;
    }

    let key = (prepared.info.host, prepared.info.terminal);
    subscriptions.insert(
        key,
        Subscription {
            feed: prepared.feed,
            changes: prepared.changes,
            cursor: prepared.snapshot.cursor,
            state: prepared.state,
            locked: prepared.locked,
        },
    );
    Ok(())
}

/// 读取并下发一个终端自上次以来的变化。状态与接管状态先于输出，与观察页顺序一致。
async fn send_delta(sink: &mut WsSink, subscription: &mut Subscription) -> Result<(), ()> {
    let info = subscription.feed.info();
    // CDP 输出保持纯文本，不消费命令段元数据；传入最大游标避免无谓复制。
    let delta = subscription.feed.delta_since(subscription.cursor, u64::MAX);
    let state = subscription.feed.state();
    let locked = subscription.feed.locked_by_human();
    if state != subscription.state {
        send_notification(
            sink,
            "terminal.state",
            json!({
                "host": info.host,
                "terminal": info.terminal,
                "state": state,
            }),
        )
        .await?;
        subscription.state = state;
    }
    if locked != subscription.locked {
        send_notification(
            sink,
            "terminal.takeover",
            json!({
                "host": info.host,
                "terminal": info.terminal,
                "locked": locked,
            }),
        )
        .await?;
        subscription.locked = locked;
    }
    if delta.lines.is_empty() {
        return Ok(());
    }
    let mut params = json!({
        "host": info.host,
        "terminal": info.terminal,
        "cursor": delta.cursor,
        "lines": delta.lines,
    });
    if delta.partial {
        params["partial"] = Value::Bool(true);
    }
    send_notification(sink, "terminal.output", params).await?;
    // cursor 语义与观察页一致：只前进不回退。
    if delta.cursor > subscription.cursor {
        subscription.cursor = delta.cursor;
    }
    Ok(())
}

async fn send_result(sink: &mut WsSink, id: Value, result: Value) -> Result<(), ()> {
    send_value(sink, json!({"jsonrpc": "2.0", "id": id, "result": result})).await
}

/// 给带 `id` 的请求回错误；无 `id` 的通知按 JSON-RPC 规范不回帧。
async fn send_request_error(
    sink: &mut WsSink,
    id: Option<&Value>,
    code: i64,
    message: impl Into<String>,
) -> Result<(), ()> {
    match id {
        Some(id) => send_error_value(sink, id.clone(), code, message).await,
        None => Ok(()),
    }
}

async fn send_error_value(
    sink: &mut WsSink,
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> Result<(), ()> {
    send_value(
        sink,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message.into()},
        }),
    )
    .await
}

async fn send_notification(sink: &mut WsSink, method: &str, params: Value) -> Result<(), ()> {
    send_value(
        sink,
        json!({"jsonrpc": "2.0", "method": method, "params": params}),
    )
    .await
}

async fn send_value(sink: &mut WsSink, value: Value) -> Result<(), ()> {
    sink.send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| ())
}
