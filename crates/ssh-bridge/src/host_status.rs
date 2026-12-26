//! 远端主机实时状态：固定只读探测、Linux `/proc` 解析、按需轮询与状态存储。
//!
//! 探测经独立 SSH session 通道执行编译期固定脚本，不经过终端池、模型命令策略、
//! 红线或审计。观察页只为活动终端所属主机建立观察关系；没有观察者时任务停止。

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::ssh::SshPool;

/// `[web] host_status_interval_ms` 的默认值、上下界。
pub const DEFAULT_INTERVAL_MS: u64 = 2_000;
pub const MIN_INTERVAL_MS: u64 = 500;
pub const MAX_INTERVAL_MS: u64 = 60_000;
/// 单次探测超时；探测跑在独立 SSH 通道上。
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 仓库调度任务比探测内部超时多留的清理时间，用于显式关闭残留通道。
const HUB_TIMEOUT_GRACE: Duration = Duration::from_millis(500);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_PROBE_OUTPUT_BYTES: usize = 256 * 1024;

/// 固定只读采样脚本；输出按 `@@` 标记分段，解析在本地完成。
const SAMPLE_SCRIPT: &str = r#"if [ ! -r /proc/stat ] || [ ! -r /proc/meminfo ] || [ ! -r /proc/loadavg ] || [ ! -r /proc/net/dev ] || [ ! -r /proc/uptime ]; then printf '@@UNSUPPORTED\n'; exit 0; fi
printf '@@STAT\n'; cat /proc/stat
printf '@@LOAD\n'; cat /proc/loadavg
printf '@@MEM\n'; cat /proc/meminfo
printf '@@UPTIME\n'; cat /proc/uptime
printf '@@NET\n'; cat /proc/net/dev
printf '@@DF\n'; LC_ALL=C df -Pk / 2>/dev/null
"#;

/// 一次成功探测返回的原始计数与静态指标。
#[derive(Debug, Clone, PartialEq)]
pub struct HostSample {
    pub cpu_total: u64,
    pub cpu_idle: u64,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
    pub mem_total_bytes: u64,
    pub mem_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    pub uptime_seconds: u64,
}

/// 探测源端口；测试注入假实现，生产实现经 SSH 执行固定脚本。
pub trait HostProbe: Send + Sync {
    fn probe<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<HostSample, String>> + Send + 'a>>;
}

/// 下发给观察页的机器状态指标。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HostMetrics {
    pub cpu_percent: Option<f64>,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
    pub mem_total_bytes: u64,
    pub mem_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub disk_used_bytes: u64,
    /// 字节每秒；首次采样没有基线时为 `None`。
    pub net_rx_bps: Option<u64>,
    pub net_tx_bps: Option<u64>,
    pub uptime_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostStatusState {
    Connecting,
    Live,
    Stale,
    Unavailable,
}

impl HostStatusState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

/// 一台主机的当前对外状态。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HostStatus {
    host: String,
    state: HostStatusState,
    sampled_ms: Option<u64>,
    stale_ms: Option<u64>,
    metrics: Option<HostMetrics>,
    error: Option<String>,
}

impl HostStatus {
    fn connecting(host: &str) -> Self {
        Self {
            host: host.to_string(),
            state: HostStatusState::Connecting,
            sampled_ms: None,
            stale_ms: None,
            metrics: None,
            error: None,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut value = json!({
            "type": "host_status",
            "host": self.host,
            "state": self.state.as_str(),
        });
        if let Some(sampled_ms) = self.sampled_ms {
            value["sampled_ms"] = json!(sampled_ms);
        }
        if let Some(stale_ms) = self.stale_ms {
            value["stale_ms"] = json!(stale_ms);
        }
        if let Some(metrics) = &self.metrics {
            value["metrics"] = serde_json::to_value(metrics).unwrap_or(Value::Null);
        }
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }
}

/// 生产探测实现：只在终端的现有健康连接上开独立 session 通道，不复用终端 shell，
/// 不重连、不改变连接代次；探测超时或失败会显式关闭通道，不影响终端。
pub(crate) struct SshHostProbe {
    ssh: SshPool,
}

impl SshHostProbe {
    pub(crate) fn new(ssh: SshPool) -> Self {
        Self { ssh }
    }

    async fn collect(channel: &mut Channel<Msg>) -> Result<HostSample, String> {
        channel
            .exec(true, SAMPLE_SCRIPT.to_string())
            .await
            .map_err(|error| format!("启动采样脚本失败：{error}"))?;

        let mut output = Vec::new();
        let mut exit_status = None;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    let bytes = data.as_ref();
                    if output.len().saturating_add(bytes.len()) > MAX_PROBE_OUTPUT_BYTES {
                        return Err("采样输出超过上限".to_string());
                    }
                    output.extend_from_slice(bytes);
                }
                Some(ChannelMsg::ExtendedData { .. }) => {}
                Some(ChannelMsg::ExitStatus {
                    exit_status: status,
                }) => {
                    exit_status = Some(status);
                }
                Some(ChannelMsg::Failure) => {
                    return Err("远端拒绝 exec 请求（可能缺少 shell）".to_string());
                }
                Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
        if let Some(status) = exit_status
            && status != 0
        {
            return Err(format!("采样脚本退出码 {status}"));
        }
        let text = String::from_utf8(output).map_err(|_| "采样输出不是 UTF-8".to_string())?;
        parse_linux_probe(&text)
    }
}

fn probe_timeout_error() -> String {
    format!("探测超时（{} ms）", PROBE_TIMEOUT.as_millis())
}

impl HostProbe for SshHostProbe {
    fn probe<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<HostSample, String>> + Send + 'a>> {
        Box::pin(async move {
            let started = Instant::now();
            let mut channel =
                match tokio::time::timeout(PROBE_TIMEOUT, self.ssh.open_channel_on_existing(host))
                    .await
                {
                    Ok(Ok(channel)) => channel,
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err(probe_timeout_error()),
                };
            let remaining = PROBE_TIMEOUT.saturating_sub(started.elapsed());
            let result = if remaining.is_zero() {
                Err(probe_timeout_error())
            } else {
                match tokio::time::timeout(remaining, Self::collect(&mut channel)).await {
                    Ok(result) => result,
                    Err(_) => Err(probe_timeout_error()),
                }
            };
            // 无论成功、超时还是错误都显式关闭通道，避免远端 session 泄漏。
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, channel.close()).await;
            result
        })
    }
}

fn section<'a>(
    sections: &'a BTreeMap<&'static str, Vec<&'a str>>,
    name: &'static str,
) -> Result<&'a [&'a str], String> {
    sections
        .get(name)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("采样输出缺少 {name} 段"))
}

/// 解析固定脚本输出；纯函数便于用夹具测试。
fn parse_linux_probe(raw: &str) -> Result<HostSample, String> {
    if raw.lines().any(|line| line.trim() == "@@UNSUPPORTED") {
        return Err("远端不是 Linux 或缺少 /proc".to_string());
    }
    let mut sections: BTreeMap<&'static str, Vec<&str>> = BTreeMap::new();
    let mut current: Option<&'static str> = None;
    for line in raw.lines() {
        match line.trim() {
            "@@STAT" => current = Some("STAT"),
            "@@LOAD" => current = Some("LOAD"),
            "@@MEM" => current = Some("MEM"),
            "@@UPTIME" => current = Some("UPTIME"),
            "@@NET" => current = Some("NET"),
            "@@DF" => current = Some("DF"),
            _ => {
                if let Some(name) = current {
                    sections.entry(name).or_default().push(line);
                }
            }
        }
        if current.is_some() && !sections.contains_key(current.unwrap_or_default()) {
            sections.insert(current.unwrap_or_default(), Vec::new());
        }
    }

    let (cpu_total, cpu_idle) = parse_stat(section(&sections, "STAT")?)?;
    let (load1, load5, load15) = parse_load(section(&sections, "LOAD")?)?;
    let (mem_total_bytes, mem_used_bytes, swap_total_bytes, swap_used_bytes) =
        parse_meminfo(section(&sections, "MEM")?)?;
    let uptime_seconds = parse_uptime(section(&sections, "UPTIME")?)?;
    let (net_rx_bytes, net_tx_bytes) = parse_net_dev(section(&sections, "NET")?)?;
    let (disk_total_bytes, disk_used_bytes) = parse_df_root(section(&sections, "DF")?)?;

    Ok(HostSample {
        cpu_total,
        cpu_idle,
        load1,
        load5,
        load15,
        mem_total_bytes,
        mem_used_bytes,
        swap_total_bytes,
        swap_used_bytes,
        disk_total_bytes,
        disk_used_bytes,
        net_rx_bytes,
        net_tx_bytes,
        uptime_seconds,
    })
}

fn parse_stat(lines: &[&str]) -> Result<(u64, u64), String> {
    let line = lines
        .iter()
        .find(|line| line.starts_with("cpu "))
        .ok_or_else(|| "采样输出缺少 cpu 行".to_string())?;
    let fields: Vec<&str> = line.split_whitespace().skip(1).collect();
    if fields.len() < 4 {
        return Err("cpu 行字段不足".to_string());
    }
    let mut total = 0u64;
    let mut idle = 0u64;
    for (index, field) in fields.iter().take(8).enumerate() {
        let value: u64 = field
            .parse()
            .map_err(|_| format!("cpu 计数不是整数：{field:?}"))?;
        total = total.saturating_add(value);
        if index == 3 || index == 4 {
            idle = idle.saturating_add(value);
        }
    }
    Ok((total, idle))
}

fn parse_load(lines: &[&str]) -> Result<(f64, f64, f64), String> {
    let line = lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "采样输出缺少 loadavg".to_string())?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 3 {
        return Err("loadavg 字段不足".to_string());
    }
    let parse = |text: &str| -> Result<f64, String> {
        let value: f64 = text
            .parse()
            .map_err(|_| format!("loadavg 不是数字：{text:?}"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(format!("loadavg 数值非法：{text:?}"));
        }
        Ok(value)
    };
    Ok((parse(fields[0])?, parse(fields[1])?, parse(fields[2])?))
}

fn parse_meminfo(lines: &[&str]) -> Result<(u64, u64, u64, u64), String> {
    let mut total = None;
    let mut available = None;
    let mut free = None;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;
    for line in lines {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(value) = rest.split_whitespace().next() else {
            continue;
        };
        let kib: u64 = value
            .parse()
            .map_err(|_| format!("meminfo 数值非法：{key}={value:?}"))?;
        let bytes = kib
            .checked_mul(1024)
            .ok_or_else(|| format!("meminfo 数值溢出：{key}"))?;
        match key.trim() {
            "MemTotal" => total = Some(bytes),
            "MemAvailable" => available = Some(bytes),
            "MemFree" => free = Some(bytes),
            "SwapTotal" => swap_total = bytes,
            "SwapFree" => swap_free = bytes,
            _ => {}
        }
    }
    let total = total
        .filter(|value| *value > 0)
        .ok_or_else(|| "meminfo 缺少有效的 MemTotal".to_string())?;
    let available = available
        .or(free)
        .ok_or_else(|| "meminfo 缺少 MemAvailable/MemFree".to_string())?;
    Ok((
        total,
        total.saturating_sub(available),
        swap_total,
        swap_total.saturating_sub(swap_free),
    ))
}

fn parse_uptime(lines: &[&str]) -> Result<u64, String> {
    let line = lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "采样输出缺少 uptime".to_string())?;
    let token = line
        .split_whitespace()
        .next()
        .ok_or_else(|| "uptime 为空".to_string())?;
    let value: f64 = token
        .parse()
        .map_err(|_| format!("uptime 不是数字：{token:?}"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("uptime 数值非法：{token:?}"));
    }
    Ok(value as u64)
}

fn parse_net_dev(lines: &[&str]) -> Result<(u64, u64), String> {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in lines {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name == "lo" {
            continue;
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 9 {
            return Err(format!("net/dev 接口 {name} 字段不足"));
        }
        let iface_rx: u64 = fields[0]
            .parse()
            .map_err(|_| format!("net/dev 接口 {name} rx 计数非法"))?;
        let iface_tx: u64 = fields[8]
            .parse()
            .map_err(|_| format!("net/dev 接口 {name} tx 计数非法"))?;
        rx = rx.saturating_add(iface_rx);
        tx = tx.saturating_add(iface_tx);
    }
    Ok((rx, tx))
}

fn parse_df_root(lines: &[&str]) -> Result<(u64, u64), String> {
    let line = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .find(|line| line.split_whitespace().last() == Some("/"))
        .ok_or_else(|| "df 输出缺少根分区 /".to_string())?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 6 {
        return Err("df 根分区字段不足".to_string());
    }
    let blocks: u64 = fields[1]
        .parse()
        .map_err(|_| format!("df 总块数非法：{:?}", fields[1]))?;
    let used: u64 = fields[2]
        .parse()
        .map_err(|_| format!("df 已用块数非法：{:?}", fields[2]))?;
    let total = blocks
        .checked_mul(1024)
        .ok_or_else(|| "df 总容量溢出".to_string())?;
    let used = used
        .checked_mul(1024)
        .ok_or_else(|| "df 已用容量溢出".to_string())?;
    Ok((total, used))
}

fn round_percent(value: f64) -> f64 {
    let clamped = value.clamp(0.0, 100.0);
    (clamped * 10.0).round() / 10.0
}

fn metrics_from_sample(
    sample: &HostSample,
    previous: Option<(Instant, &HostSample)>,
    sampled_at: Instant,
) -> HostMetrics {
    let (cpu_percent, net_rx_bps, net_tx_bps) = match previous {
        Some((previous_at, previous_sample)) => {
            let total_delta = sample.cpu_total.saturating_sub(previous_sample.cpu_total);
            let idle_delta = sample.cpu_idle.saturating_sub(previous_sample.cpu_idle);
            let cpu = if total_delta > 0 {
                let busy = total_delta.saturating_sub(idle_delta) as f64;
                Some(round_percent(busy / total_delta as f64 * 100.0))
            } else {
                None
            };
            let elapsed = sampled_at
                .saturating_duration_since(previous_at)
                .as_secs_f64();
            let (rx, tx) = if elapsed > 0.0 {
                (
                    Some(
                        ((sample
                            .net_rx_bytes
                            .saturating_sub(previous_sample.net_rx_bytes))
                            as f64
                            / elapsed)
                            .round() as u64,
                    ),
                    Some(
                        ((sample
                            .net_tx_bytes
                            .saturating_sub(previous_sample.net_tx_bytes))
                            as f64
                            / elapsed)
                            .round() as u64,
                    ),
                )
            } else {
                (None, None)
            };
            (cpu, rx, tx)
        }
        None => (None, None, None),
    };
    HostMetrics {
        cpu_percent,
        load1: sample.load1,
        load5: sample.load5,
        load15: sample.load15,
        mem_total_bytes: sample.mem_total_bytes,
        mem_used_bytes: sample.mem_used_bytes,
        swap_total_bytes: sample.swap_total_bytes,
        swap_used_bytes: sample.swap_used_bytes,
        disk_total_bytes: sample.disk_total_bytes,
        disk_used_bytes: sample.disk_used_bytes,
        net_rx_bps,
        net_tx_bps,
        uptime_seconds: sample.uptime_seconds,
    }
}

struct PreviousSample {
    at: Instant,
    sample: HostSample,
    sampled_ms: u64,
    metrics: HostMetrics,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn failure_status(
    host: &str,
    previous: Option<&PreviousSample>,
    error: String,
    now: Instant,
) -> HostStatus {
    match previous {
        Some(previous) => HostStatus {
            host: host.to_string(),
            state: HostStatusState::Stale,
            sampled_ms: Some(previous.sampled_ms),
            stale_ms: Some(
                now.saturating_duration_since(previous.at)
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX),
            ),
            metrics: Some(previous.metrics.clone()),
            error: Some(error),
        },
        None => HostStatus {
            host: host.to_string(),
            state: HostStatusState::Unavailable,
            sampled_ms: None,
            stale_ms: None,
            metrics: None,
            error: Some(error),
        },
    }
}

/// 按主机共享的机器状态仓库：按需启停轮询任务，并广播状态变化。
#[derive(Clone)]
pub(crate) struct HostStatusHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    probe: Arc<dyn HostProbe>,
    interval: Duration,
    timeout: Duration,
    next_client_id: AtomicU64,
    state: StdMutex<HubState>,
    revision: watch::Sender<u64>,
}

struct HubState {
    hosts: BTreeMap<String, HostEntry>,
    next_generation: u64,
}

struct HostEntry {
    watchers: BTreeMap<u64, bool>,
    status: HostStatus,
    poller: Option<JoinHandle<()>>,
    generation: u64,
}

impl Drop for HubInner {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in state.hosts.values_mut() {
            if let Some(handle) = entry.poller.take() {
                handle.abort();
            }
        }
    }
}

impl HostStatusHub {
    pub(crate) fn new(probe: Arc<dyn HostProbe>, interval_ms: u64) -> Self {
        Self::with_timeout(probe, interval_ms, PROBE_TIMEOUT + HUB_TIMEOUT_GRACE)
    }

    fn with_timeout(probe: Arc<dyn HostProbe>, interval_ms: u64, timeout: Duration) -> Self {
        let (revision, _receiver) = watch::channel(0u64);
        Self {
            inner: Arc::new(HubInner {
                probe,
                interval: Duration::from_millis(interval_ms.max(1)),
                timeout,
                next_client_id: AtomicU64::new(1),
                state: StdMutex::new(HubState {
                    hosts: BTreeMap::new(),
                    next_generation: 0,
                }),
                revision,
            }),
        }
    }

    pub(crate) fn next_client_id(&self) -> u64 {
        self.inner.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.inner.revision.subscribe()
    }

    pub(crate) fn current(&self, host: &str) -> Option<HostStatus> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.hosts.get(host).map(|entry| entry.status.clone())
    }

    pub(crate) fn remove_client(&self, client_id: u64) {
        self.sync_client(client_id, &BTreeMap::new());
    }

    /// 把某客户端应观察的主机集合同步到共享仓库；`ready` 表示该主机是否有就绪终端。
    pub(crate) fn sync_client(&self, client_id: u64, desired: &BTreeMap<String, bool>) {
        let mut changed = false;
        let mut affected = std::collections::BTreeSet::new();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let mut removed_hosts = Vec::new();
            for (host, entry) in &mut state.hosts {
                if !desired.contains_key(host) && entry.watchers.remove(&client_id).is_some() {
                    affected.insert(host.clone());
                    if entry.watchers.is_empty() {
                        if let Some(handle) = entry.poller.take() {
                            handle.abort();
                        }
                        removed_hosts.push(host.clone());
                    }
                }
            }
            for host in removed_hosts {
                state.hosts.remove(&host);
                affected.remove(&host);
            }

            for (host, ready) in desired {
                let entry = state
                    .hosts
                    .entry(host.clone())
                    .or_insert_with(|| HostEntry {
                        watchers: BTreeMap::new(),
                        status: HostStatus::connecting(host),
                        poller: None,
                        generation: 0,
                    });
                if entry.watchers.insert(client_id, *ready) != Some(*ready) {
                    affected.insert(host.clone());
                }
            }

            for host in affected {
                let (should_run, has_poller) = {
                    let Some(entry) = state.hosts.get(&host) else {
                        continue;
                    };
                    (
                        entry.watchers.values().any(|ready| *ready),
                        entry.poller.is_some(),
                    )
                };
                if should_run {
                    if !has_poller {
                        state.next_generation = state.next_generation.wrapping_add(1).max(1);
                        let generation = state.next_generation;
                        let entry = state
                            .hosts
                            .get_mut(&host)
                            .expect("host entry existed before reconcile");
                        entry.generation = generation;
                        let weak = Arc::downgrade(&self.inner);
                        let interval = self.inner.interval;
                        entry.poller = Some(tokio::spawn(poll_loop(
                            weak,
                            host.clone(),
                            generation,
                            interval,
                        )));
                    }
                } else if let Some(entry) = state.hosts.get_mut(&host) {
                    let was_running = entry.poller.is_some();
                    if let Some(handle) = entry.poller.take() {
                        handle.abort();
                    }
                    entry.generation = 0;
                    let was_connecting = entry.status.state == HostStatusState::Connecting;
                    if was_running || !was_connecting {
                        entry.status = HostStatus::connecting(&host);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.inner.bump();
        }
    }
}

impl HubInner {
    fn bump(&self) {
        let next = *self.revision.borrow() + 1;
        let _ = self.revision.send(next);
    }

    fn publish_status(&self, host: &str, generation: u64, status: HostStatus) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = state.hosts.get_mut(host) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let changed = entry.status != status;
        entry.status = status;
        drop(state);
        if changed {
            self.bump();
        }
        true
    }
}

async fn poll_loop(weak: Weak<HubInner>, host: String, generation: u64, interval: Duration) {
    let mut previous: Option<PreviousSample> = None;
    loop {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        let result = tokio::time::timeout(inner.timeout, inner.probe.probe(&host)).await;
        let sampled_at = Instant::now();
        let status = match result {
            Ok(Ok(sample)) => {
                let sampled_ms = now_epoch_ms();
                let metrics = metrics_from_sample(
                    &sample,
                    previous.as_ref().map(|item| (item.at, &item.sample)),
                    sampled_at,
                );
                previous = Some(PreviousSample {
                    at: sampled_at,
                    sample,
                    sampled_ms,
                    metrics: metrics.clone(),
                });
                HostStatus {
                    host: host.clone(),
                    state: HostStatusState::Live,
                    sampled_ms: Some(sampled_ms),
                    stale_ms: None,
                    metrics: Some(metrics),
                    error: None,
                }
            }
            Ok(Err(error)) => failure_status(&host, previous.as_ref(), error, sampled_at),
            Err(_) => failure_status(
                &host,
                previous.as_ref(),
                format!("探测超时（{} ms）", inner.timeout.as_millis()),
                sampled_at,
            ),
        };
        if !inner.publish_status(&host, generation, status) {
            break;
        }
        drop(inner);
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "@@STAT
cpu  100 20 30 850 50 0 10 0 0 0
cpu0 50 10 15 425 25 0 5 0 0 0
@@LOAD
0.42 0.31 0.28 1/234 5678
@@MEM
MemTotal:       16384000 kB
MemFree:        2000000 kB
MemAvailable:   8192000 kB
SwapTotal:      2048000 kB
SwapFree:       1024000 kB
@@UPTIME
314159.67 200000.00
@@NET
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 999999 0 0 0 0 0 0 0 999999 0 0 0 0 0 0 0
  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0
  eth1: 500 5 0 0 0 0 0 0 100 1 0 0 0 0 0 0
@@DF
Filesystem     1024-blocks     Used Available Capacity Mounted on
/dev/sda1         10485760  3145728   7340032      30% /
";

    #[test]
    fn parses_fixture_and_sums_counters() {
        let sample = parse_linux_probe(SAMPLE).expect("夹具应可解析");
        assert_eq!(sample.cpu_total, 1060);
        assert_eq!(sample.cpu_idle, 900);
        assert_eq!(sample.load1, 0.42);
        assert_eq!(sample.load5, 0.31);
        assert_eq!(sample.load15, 0.28);
        assert_eq!(sample.mem_total_bytes, 16384000 * 1024);
        assert_eq!(sample.mem_used_bytes, (16384000 - 8192000) * 1024);
        assert_eq!(sample.swap_total_bytes, 2048000 * 1024);
        assert_eq!(sample.swap_used_bytes, 1024000 * 1024);
        assert_eq!(sample.disk_total_bytes, 10485760 * 1024);
        assert_eq!(sample.disk_used_bytes, 3145728 * 1024);
        assert_eq!(sample.net_rx_bytes, 1500);
        assert_eq!(sample.net_tx_bytes, 2100);
        assert_eq!(sample.uptime_seconds, 314159);
    }

    #[test]
    fn first_metrics_leave_delta_values_empty_then_compute() {
        let first = parse_linux_probe(SAMPLE).expect("夹具应可解析");
        let at = Instant::now();
        let metrics = metrics_from_sample(&first, None, at);
        assert_eq!(metrics.cpu_percent, None);
        assert_eq!(metrics.net_rx_bps, None);
        assert_eq!(metrics.net_tx_bps, None);

        let mut second = first.clone();
        second.cpu_total += 400;
        second.cpu_idle += 300;
        second.net_rx_bytes += 1000;
        second.net_tx_bytes += 500;
        let metrics = metrics_from_sample(&second, Some((at, &first)), at + Duration::from_secs(2));
        assert_eq!(metrics.cpu_percent, Some(25.0));
        assert_eq!(metrics.net_rx_bps, Some(500));
        assert_eq!(metrics.net_tx_bps, Some(250));
    }

    #[test]
    fn unsupported_and_malformed_output_are_readable_errors() {
        let error = parse_linux_probe("@@UNSUPPORTED\n").expect_err("非 Linux 应报不可用");
        assert!(error.contains("不是 Linux"), "{error}");

        let error = parse_linux_probe("@@STAT\ncpu 1 2\n").expect_err("缺字段应报错");
        assert!(error.contains("cpu 行字段不足"), "{error}");
    }

    struct HangingProbe;

    impl HostProbe for HangingProbe {
        fn probe<'a>(
            &'a self,
            _host: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<HostSample, String>> + Send + 'a>> {
            Box::pin(async { std::future::pending().await })
        }
    }

    #[tokio::test]
    async fn hub_probe_timeout_marks_unavailable() {
        let hub =
            HostStatusHub::with_timeout(Arc::new(HangingProbe), 20, Duration::from_millis(40));
        let client_id = hub.next_client_id();
        let mut desired = BTreeMap::new();
        desired.insert("u@h:22".to_string(), true);
        let mut changes = hub.changes();
        hub.sync_client(client_id, &desired);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = hub.current("u@h:22")
                && status.to_json()["state"] == "unavailable"
            {
                let json = status.to_json();
                let error = json["error"].as_str().unwrap_or_default();
                assert!(error.contains("超时"), "{error}");
                assert!(json.get("metrics").is_none());
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "等待探测超时状态失败");
            let _ = tokio::time::timeout(remaining, changes.changed()).await;
        }
        hub.remove_client(client_id);
    }

    #[test]
    fn failure_after_success_keeps_last_metrics_and_marks_stale() {
        let first = parse_linux_probe(SAMPLE).expect("夹具应可解析");
        let at = Instant::now();
        let metrics = metrics_from_sample(&first, None, at);
        let previous = PreviousSample {
            at,
            sample: first,
            sampled_ms: 1234,
            metrics,
        };
        let status = failure_status(
            "u@h:22",
            Some(&previous),
            "连接超时".to_string(),
            at + Duration::from_secs(2),
        );
        let json = status.to_json();
        assert_eq!(json["state"], "stale");
        assert_eq!(json["sampled_ms"], 1234);
        assert_eq!(json["stale_ms"], 2000);
        assert_eq!(json["error"], "连接超时");
        assert!(json["metrics"].is_object());

        let status = failure_status("u@h:22", None, "不是 Linux".to_string(), at);
        let json = status.to_json();
        assert_eq!(json["state"], "unavailable");
        assert!(json.get("metrics").is_none());
        assert!(json.get("sampled_ms").is_none());
        assert_eq!(json["error"], "不是 Linux");
    }
}
