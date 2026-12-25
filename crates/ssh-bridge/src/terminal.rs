//! 终端池：同一台主机上多条互相隔离的常驻 shell。
//!
//! 每台主机只建一条 SSH 连接，其上为每个终端开一条独立 session 通道；通道里跑
//! `bash --noprofile --norc -s`。不开 PTY 是刻意的：stdout 与 stderr 保持两条独立流，
//! 也不会被回显和提示符污染，命令边界只由哨兵行判定。
//!
//! 命令从通道 stdin 流入，每条命令后追加一行唯一哨兵（nonce + `$?` + `$PWD`）。
//! 每个终端一个常驻读任务负责跨块拼出哨兵、按行累积输出、更新状态；执行侧只用一把
//! tokio Mutex 串行化同一终端的命令，不同终端各走各的通道，互不阻塞。
//!
//! 命令的 stdin 不走命令流：shell 启动时在远端建一个只有本终端知道的 FIFO（权限 600），
//! 每条命令以 `eval '...' < fifo` 执行，stdin 接到该 FIFO 上。daemon 在派发命令前用
//! 另一条 exec 通道跑 `cat > fifo` 作为写端，`terminal_input` 把字节写进这条通道，
//! 于是输入能到达命令，而命令流（shell 的 stdin）永远不含用户输入。命令结束时关掉写端，
//! `ctrl-d` 也复用同一机制（关闭写端 → 远端读到 EOF）。`ctrl-c` 不经过数据通道，
//! 而是另开一条短通道，向远端 shell 所在进程组发 SIGINT；shell 在启动时装了 INT 陷阱，
//! 因此它自己不会被信号杀死，能继续打印哨兵。stdout 与 stderr 仍是两条独立流。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use russh::Channel;
use russh::client::Msg;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::config::Target;
use crate::credentials::Secret;
use crate::error::ToolError;
use crate::screen::{ScreenBuffer, ScreenLines, StreamSource};
use crate::scrollback::{ScrollbackSettings, SpillWriter};
use crate::ssh::{ConnectionGuard, ConnectionKind, SshPool, TerminalChannel};
use crate::web::{
    FeedBlock, FeedDelta, FeedInfo, FeedSnapshot, HumanInputFuture, Observer, SNAPSHOT_MAX_BYTES,
    TerminalFeed,
};

/// 每台主机的默认终端 id；省略 `terminal` 时命令落在这里。
pub const DEFAULT_TERMINAL: &str = "main";
/// 人类接管时的对外状态字符串；真实的 IDLE / RUNNING 仍记在共享状态里，
/// 接管只是盖在它上面的一层，交还后立刻回到真实状态。
pub const LOCKED_BY_HUMAN_STATE: &str = "LOCKED_BY_HUMAN";
/// 单条命令默认也是最大的等待时间。
pub const MAX_TIMEOUT_MS: u64 = 5_000;
/// 单次调用最多回给模型的输出字节数；超出只截断并回报真实总量。
pub const MAX_STREAM_BYTES: usize = 256 * 1024;
/// 观察页保留的已结束命令段数量上限；运行中的段始终保留。
const MAX_RETAINED_BLOCKS: usize = 256;
/// 读屏省略 `lines` 时返回的末尾行数。
pub const DEFAULT_SCREEN_LINES: usize = 100;
/// 读屏单次可请求的行数上限；更大值只截断不拒绝。
pub const MAX_SCREEN_LINES_RETURN: usize = 1_000;
/// `terminal_wait` 默认等待上限；与单条命令的 5 秒执行上限解耦。
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
/// `terminal_wait` 的硬上限；更大的请求只截断并回报。
pub const MAX_WAIT_TIMEOUT_MS: u64 = 120_000;
/// `kind=idle` 默认要求连续无新输出的时长。
pub const DEFAULT_QUIET_MS: u64 = 500;
/// `kind=idle` 的静默窗口硬上限。
pub const MAX_QUIET_MS: u64 = 5_000;
/// 打开远端 shell 并收到首个哨兵的等待上限。
const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 通道读端结束后的判定宽限期：连接整体断开还是只有 shell 自己退出。
/// keepalive 间隔是 30 秒，但 TCP 关闭会立刻反映到连接任务上，250ms 足够区分。
const CONNECTION_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
const SENTINEL_TAG: &[u8] = b"\x01MCPEND\x01";
const SEP: u8 = 0x01;
/// 远端 shell 的启动命令：无 rc、无 profile、从 stdin 读命令。
const SHELL_COMMAND: &str = "bash --noprofile --norc -s";
/// 远端 FIFO 与 pid 文件的目录前缀；实际名字带每终端一个 nonce。
const INPUT_TMP_PREFIX: &str = "/tmp/.ssh-bridge";
/// 一次 `terminal_input` 最多接受的字节数；输入不做截断，超限直接拒绝。
pub const MAX_INPUT_BYTES: usize = 64 * 1024;
/// 一次 `terminal_input` 最多接受的控制键个数。
pub const MAX_INPUT_KEYS: usize = 8;
/// 识别 sudo 口令提示的窗口：只保留输出末尾这么多字节参与匹配。
const PROMPT_TAIL_BYTES: usize = 256;
/// sudo 提示。`(?m)` 让 `^password:` 能匹配到尾串中间的行首。
const SUDO_PROMPT_PATTERN: &str = r"(?im)(\[sudo\] password for|^\s*password\s*:)";
/// 向远端发信号后等待 `kill` 通道回报退出码的上限。
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);
/// SIGINT 发出后等终端回到 IDLE 的上限；命令若忽略信号就如实回报 RUNNING。
const INTERRUPT_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
/// `terminal_input` 写入的上限：远端不读 stdin 时不能把整个调用挂住。
const INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// sudo 注入自己的上限：读任务还要继续消费输出，不能被一次写入拖死。
const INJECT_TIMEOUT: Duration = Duration::from_secs(2);
/// 探测远端 FIFO 是否可用的等待上限。
const FIFO_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// FIFO 探测成功时远端 `printf` 的标记。
const FIFO_PROBE_MARKER: &str = "SSHFIFO_OK";

/// 终端状态。这里只记录真实的执行状态；人类接管是盖在它之上的标志，
/// 对外统一报 `LOCKED_BY_HUMAN`（见 [`LOCKED_BY_HUMAN_STATE`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalState {
    /// 已登记占位、正在建立连接与启动远端 shell；尚不能执行命令或接管。
    Connecting,
    Idle,
    Running,
}

impl TerminalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "CONNECTING",
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
        }
    }
}

/// `terminal_input` 支持的控制键。其它键在 schema 层就被拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKey {
    /// 向当前命令所在进程组发 SIGINT，命令中断后终端回到 IDLE。
    CtrlC,
    /// 关闭当前命令的 stdin 写端，远端读到 EOF。
    CtrlD,
}

impl ControlKey {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CtrlC => "ctrl-c",
            Self::CtrlD => "ctrl-d",
        }
    }
}

/// 一次输入请求：要么是原样写入 stdin 的字节，要么是按顺序执行的控制键。
pub enum InputRequest {
    Data(String),
    Keys(Vec<ControlKey>),
}

/// 一次输入的结果。`bytes` 与 `keys` 只有一个非空。
#[derive(Debug)]
pub struct InputOutcome {
    pub terminal: String,
    pub state: &'static str,
    /// 写入 stdin 的字节数；`keys` 请求为 0。
    pub bytes: usize,
    /// 实际执行的控制键，按执行顺序。
    pub keys: Vec<&'static str>,
    /// 是否向远端 shell 的进程组发过 SIGINT。
    pub interrupted: bool,
    /// 是否关闭了输入通道（`ctrl-d`）。
    pub eof: bool,
}

/// 一个远端终端的输入相关临时路径；两个文件共用同一个随机前缀。
#[derive(Debug, Clone)]
struct FifoPaths {
    base: String,
}

impl FifoPaths {
    fn new(nonce: &str) -> Self {
        Self {
            base: format!("{INPUT_TMP_PREFIX}-{nonce}"),
        }
    }

    /// 命令 stdin 接到的 FIFO。
    fn fifo(&self) -> String {
        format!("{}.in", self.base)
    }

    /// 远端 shell 的 pid 文件，`ctrl-c` 用它定位进程组。
    fn pid(&self) -> String {
        format!("{}.pid", self.base)
    }
}

/// 单个输出流的结果。
#[derive(Debug)]
pub struct StreamOutput {
    pub text: String,
    /// 远端真实产生的字节数（截断前）。
    pub bytes: usize,
    pub truncated: bool,
}

/// 一条命令的完整结果。退出码、超时、截断都是数据。
#[derive(Debug)]
pub struct ExecOutcome {
    pub terminal: String,
    pub stdout: StreamOutput,
    pub stderr: StreamOutput,
    /// 状态头里的 `last_exit_code`：本次命令的退出码，超时则是上一次已知值。
    pub exit_code: Option<i32>,
    pub pwd: Option<String>,
    pub state: TerminalState,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub connection: ConnectionKind,
    pub alive: bool,
    /// 回看落盘的累计失败次数；非零时 `spill_warning` 说明原因。
    pub spill_write_failures: u64,
    /// 落盘失败的非致命提示；写入失败不影响命令结果。
    pub spill_warning: Option<String>,
}

/// 一个终端的可观察信息，也是 `terminal list` 的条目。
#[derive(Debug, Clone)]
pub struct TerminalInfo {
    pub terminal: String,
    pub label: Option<String>,
    pub state: &'static str,
    pub pwd: Option<String>,
    pub last_exit_code: Option<i32>,
    pub is_default: bool,
    pub alive: bool,
    /// 是否被人类接管。接管在后续票实现，当前恒为 false。
    pub locked_by_human: bool,
}

impl TerminalInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "terminal": self.terminal,
            "label": self.label,
            "state": self.state,
            "pwd": self.pwd,
            "last_exit_code": self.last_exit_code,
            "is_default": self.is_default,
            "alive": self.alive,
            "locked_by_human": self.locked_by_human,
        })
    }
}

/// 一台主机的终端清单快照。
#[derive(Debug)]
pub struct HostListing {
    pub host: String,
    pub default_terminal: String,
    pub terminals: Vec<TerminalInfo>,
}

/// 一次读屏的结果：可见屏幕的末尾或增量视图。
#[derive(Debug)]
pub struct ScreenReading {
    pub terminal: String,
    pub state: &'static str,
    /// 是否被人类接管；接管期间 `state` 是 `LOCKED_BY_HUMAN`，读屏本身不受影响。
    pub locked_by_human: bool,
    /// 本次返回的最后一行序号；没有新行时是当前游标位置。
    pub cursor: u64,
    /// 屏幕累计行数（含尚未换行结束的当前行）。
    pub total_lines: u64,
    pub text: String,
    pub line_count: usize,
    /// 回看落盘的累计失败次数。
    pub spill_write_failures: u64,
    /// 落盘失败的非致命提示。
    pub spill_warning: Option<String>,
}

/// `terminal_wait` 的等待条件。正则已由调用方编译好，避免每次等待重复编译。
pub enum WaitCondition {
    /// 调用之后新增的屏幕行命中该正则。
    Pattern(Regex),
    /// 当前 RUNNING 的命令结束，终端回到 IDLE。
    Exit,
    /// 终端处于 IDLE，且连续 `quiet` 无新输出。
    Idle,
}

impl WaitCondition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pattern(_) => "pattern",
            Self::Exit => "exit",
            Self::Idle => "idle",
        }
    }
}

/// 一次等待的完整请求；时长已由工具层按上限截断。
pub struct WaitRequest {
    pub condition: WaitCondition,
    /// 仅 `Idle` 使用：要求连续静默的时长。
    pub quiet: Duration,
    pub timeout: Duration,
}

/// 命中的屏幕行：行号与当时的可见文本。
#[derive(Debug)]
pub struct WaitMatch {
    pub line: u64,
    pub text: String,
}

/// 一次等待的结果。超时不是错误，而是 `timed_out=true`。
#[derive(Debug)]
pub struct WaitResult {
    pub terminal: String,
    pub kind: &'static str,
    pub timed_out: bool,
    /// `pattern` 命中时是命中行的序号；其它情况是返回时刻的屏幕游标。
    pub cursor: u64,
    pub total_lines: u64,
    pub state: &'static str,
    pub last_exit_code: Option<i32>,
    pub elapsed_ms: u128,
    /// `pattern` 的命中行；超时则为空。
    pub matches: Vec<WaitMatch>,
}

/// 终端池：`(host, terminal_id)` 两级键。
#[derive(Clone)]
pub struct TerminalPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    ssh: SshPool,
    /// 每终端每流的回看上限与落盘目录；进程启动时固定。
    scrollback: ScrollbackSettings,
    /// Web 观察页的终端注册表；终端建立时登记、销毁时注销。
    observer: Observer,
    hosts: Mutex<HashMap<String, Arc<HostTerminals>>>,
}

struct HostTerminals {
    state: Mutex<HostState>,
}

struct HostState {
    terminals: BTreeMap<String, Arc<Terminal>>,
    next_index: u32,
}

impl HostState {
    fn infos(&self) -> Vec<TerminalInfo> {
        self.terminals
            .values()
            .map(|terminal| terminal.info())
            .collect()
    }

    /// 摘除满足条件的终端并返回，调用方在释放池锁后注销与收尾。
    fn remove_where(&mut self, predicate: impl Fn(&Terminal) -> bool) -> Vec<Arc<Terminal>> {
        let ids: Vec<String> = self
            .terminals
            .iter()
            .filter(|(_, terminal)| predicate(terminal))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.terminals.remove(&id))
            .collect()
    }
}

impl TerminalPool {
    pub fn new(ssh: SshPool, scrollback: ScrollbackSettings) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                ssh,
                scrollback,
                observer: Observer::new(),
                hosts: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 观察页共享的终端注册表；与终端池是同一个实例。
    pub fn observer(&self) -> Observer {
        self.inner.observer.clone()
    }

    /// 在当前主机上执行一条命令；省略终端（或显式点名 `main`）时落到默认终端，
    /// 默认终端首次用到才惰性创建。
    pub async fn exec(
        &self,
        target: &Target,
        terminal: Option<&str>,
        command: &str,
        timeout: std::time::Duration,
    ) -> Result<ExecOutcome, ToolError> {
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let (handle, created_via) = self.acquire(&host, target, terminal).await?;

        match handle.execute(command, timeout).await {
            Ok(outcome) => Ok(with_connection(outcome, created_via)),
            Err(ExecError::Tool(error)) => Err(error),
            // 命令还没发出去：重连后在新终端上安全重放一次。
            Err(ExecError::NotSent(error)) => {
                self.recover(&host, target, error.to_string(), handle.epoch())
                    .await?;
                let (rebuilt, created_via) = self.acquire(&host, target, terminal).await?;
                rebuilt
                    .execute(command, timeout)
                    .await
                    .map(|outcome| with_connection(outcome, created_via))
                    .map_err(ExecError::into_tool)
            }
            // 命令已经发出：只重连、不重放，否则可能重复副作用。
            Err(ExecError::InFlight(error)) => {
                self.recover(&host, target, error.to_string(), handle.epoch())
                    .await?;
                Err(error)
            }
        }
    }

    /// 在服务端等待一个条件成立；等待期间不占模型轮次，也不阻塞其它终端。
    /// 与执行一样，首次用到默认终端时惰性创建它，这样等待期间新增的行也能被观察到。
    pub async fn wait(
        &self,
        target: &Target,
        terminal: Option<&str>,
        request: WaitRequest,
    ) -> Result<WaitResult, ToolError> {
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let (terminal, _) = self.acquire(&host, target, terminal).await?;
        terminal.wait(request).await
    }

    /// 向运行中的命令发输入或控制键。终端不存在、命令已结束或远端没有输入 FIFO 时
    /// 明确报错：输入绝不排队、也绝不落到下一条命令。
    pub async fn input(
        &self,
        target: &Target,
        terminal: Option<&str>,
        request: InputRequest,
    ) -> Result<InputOutcome, ToolError> {
        let host = self.host(target).await;
        let id = terminal.unwrap_or(DEFAULT_TERMINAL).to_string();
        let terminal = {
            let state = host.state.lock().await;
            match state.terminals.get(&id) {
                Some(terminal) => terminal.clone(),
                None => {
                    return Err(ToolError::BadInput(format!(
                        "终端 {id} 尚未创建；terminal_input 只向运行中的命令发送输入，不会为新终端排队"
                    )));
                }
            }
        };
        match request {
            InputRequest::Data(data) => {
                let bytes = terminal.write_input(&data).await?;
                Ok(InputOutcome {
                    terminal: id,
                    state: terminal.state(),
                    bytes,
                    keys: Vec::new(),
                    interrupted: false,
                    eof: false,
                })
            }
            InputRequest::Keys(keys) => {
                let mut applied = Vec::with_capacity(keys.len());
                let mut interrupted = false;
                let mut eof = false;
                for key in keys {
                    match key {
                        ControlKey::CtrlC => {
                            terminal.interrupt().await?;
                            interrupted = true;
                        }
                        ControlKey::CtrlD => {
                            terminal.send_eof().await?;
                            eof = true;
                        }
                    }
                    applied.push(key.as_str());
                }
                Ok(InputOutcome {
                    terminal: id,
                    state: terminal.state(),
                    bytes: 0,
                    keys: applied,
                    interrupted,
                    eof,
                })
            }
        }
    }

    /// 连接层已断开时先恢复该主机：作废旧一代终端并在预算内重连；
    /// 从未建连或连接仍健康时什么也不做。
    async fn ensure_healthy(
        &self,
        host: &Arc<HostTerminals>,
        target: &Target,
    ) -> Result<(), ToolError> {
        if !self.inner.ssh.connection_lost(target).await {
            // 连接可能已由其它路径（终端创建或文件传输）换代：旧终端立即失效。
            if let Some(current) = self.inner.ssh.current_epoch(target).await {
                self.drop_terminals_before(host, current).await;
            }
            return Ok(());
        }
        let epoch = self.inner.ssh.current_epoch(target).await.unwrap_or(0);
        self.recover(host, target, "SSH 连接已断开".to_string(), epoch)
            .await
    }

    /// 让终端池与当前连接代次对齐；文件传输改走新连接后由调用方触发。
    pub(crate) async fn reconcile(&self, target: &Target) {
        let Some(host) = self.inner.hosts.lock().await.get(&target.key()).cloned() else {
            return;
        };
        let Some(current) = self.inner.ssh.current_epoch(target).await else {
            return;
        };
        self.drop_terminals_before(&host, current).await;
    }

    /// 丢弃早于 `epoch` 的终端；只按 `<` 比较，避免误删并发重连后更新的终端。
    async fn drop_terminals_before(&self, host: &Arc<HostTerminals>, epoch: u64) {
        let stale = Self::remove_terminals_where(host, |terminal| terminal.epoch() < epoch).await;
        Self::retire_terminals(stale).await;
    }

    /// 断线恢复：标记这一代连接、丢弃旧一代终端、重连。
    /// 另一路调用若已完成重连，这里只会清掉旧终端，不会重复重连。
    async fn recover(
        &self,
        host: &Arc<HostTerminals>,
        target: &Target,
        reason: String,
        epoch: u64,
    ) -> Result<(), ToolError> {
        self.inner.ssh.mark_broken(target, reason, epoch).await;
        // 断线后旧一代终端已不可用：先从池与观察页同步移除，不让旧标签停在重连期间。
        let broken = Self::remove_terminals_where(host, |terminal| terminal.epoch() <= epoch).await;
        Self::unregister_terminals(&broken);
        let connected = self.inner.ssh.ensure_connected(target).await;
        Self::shutdown_terminals(broken).await;
        let connection = connected?;
        let current = connection.epoch();
        let stale = Self::remove_terminals_where(host, |terminal| terminal.epoch() < current).await;
        Self::retire_terminals(stale).await;
        Ok(())
    }

    /// 从主机池摘除满足条件的终端并返回，调用方负责注销与收尾。
    async fn remove_terminals_where(
        host: &Arc<HostTerminals>,
        predicate: impl Fn(&Terminal) -> bool,
    ) -> Vec<Arc<Terminal>> {
        let mut state = host.state.lock().await;
        state.remove_where(predicate)
    }

    /// 先从观察页同步撤掉标签，再等待可能走网络的终端收尾。
    async fn retire_terminals(terminals: Vec<Arc<Terminal>>) {
        Self::unregister_terminals(&terminals);
        Self::shutdown_terminals(terminals).await;
    }

    fn unregister_terminals(terminals: &[Arc<Terminal>]) {
        for terminal in terminals {
            terminal.unregister_observer();
        }
    }

    async fn shutdown_terminals(terminals: Vec<Arc<Terminal>>) {
        for terminal in terminals {
            terminal.shutdown().await;
        }
    }

    /// 取一个终端；默认终端不存在时惰性创建。返回新建时使用的连接种类。
    async fn acquire(
        &self,
        host: &Arc<HostTerminals>,
        target: &Target,
        terminal: Option<&str>,
    ) -> Result<(Arc<Terminal>, Option<ConnectionKind>), ToolError> {
        let mut state = host.state.lock().await;
        let id = terminal.unwrap_or(DEFAULT_TERMINAL);
        if let Some(existing) = state.terminals.get(id).cloned() {
            return Ok((existing, None));
        }
        if id != DEFAULT_TERMINAL {
            return Err(ToolError::UnknownTerminal {
                host: target.key(),
                terminal: id.to_string(),
                terminals: state.infos().iter().map(TerminalInfo::to_json).collect(),
            });
        }
        let spawned = Terminal::spawn(
            DEFAULT_TERMINAL.to_string(),
            None,
            target.clone(),
            &self.inner.ssh,
            &self.inner.scrollback,
            &self.inner.observer,
        )
        .await?;
        let kind = spawned.created_via;
        let epoch = spawned.epoch();
        // 建连过程中若内部换了连接代次，旧一代终端已经从连接层失效。
        let stale = state.remove_where(|terminal| terminal.epoch() < epoch);
        state
            .terminals
            .insert(DEFAULT_TERMINAL.to_string(), spawned.clone());
        drop(state);
        Self::retire_terminals(stale).await;
        Ok((spawned, Some(kind)))
    }

    /// 派生一个新终端；`terminal` 可显式指定 id，否则按 `term_02`、`term_03`… 递增。
    pub async fn create(
        &self,
        target: &Target,
        label: Option<String>,
        terminal: Option<String>,
    ) -> Result<TerminalInfo, ToolError> {
        let label = normalize_label(label)?;
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let mut state = host.state.lock().await;
        let id = match terminal {
            Some(raw) => {
                let id = validate_terminal_id(&raw)?;
                if id == DEFAULT_TERMINAL {
                    return Err(ToolError::BadInput(format!(
                        "{DEFAULT_TERMINAL} 是每台主机的默认终端，不能另行创建"
                    )));
                }
                if state.terminals.contains_key(&id) {
                    return Err(ToolError::BadInput(format!("终端 {id} 已存在")));
                }
                id
            }
            None => loop {
                let candidate = format!("term_{:02}", state.next_index);
                state.next_index += 1;
                if !state.terminals.contains_key(&candidate) {
                    break candidate;
                }
            },
        };

        let terminal = Terminal::spawn(
            id.clone(),
            label,
            target.clone(),
            &self.inner.ssh,
            &self.inner.scrollback,
            &self.inner.observer,
        )
        .await?;
        let info = terminal.info();
        let epoch = terminal.epoch();
        let stale = state.remove_where(|existing| existing.epoch() < epoch);
        state.terminals.insert(id, terminal);
        drop(state);
        Self::retire_terminals(stale).await;
        Ok(info)
    }

    /// 列出该主机上的活动终端。
    pub async fn list(&self, target: &Target) -> Result<HostListing, ToolError> {
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let state = host.state.lock().await;
        Ok(HostListing {
            host: target.key(),
            default_terminal: DEFAULT_TERMINAL.to_string(),
            terminals: state.infos(),
        })
    }

    /// 读取一个终端的可见屏幕。默认终端尚未使用时返回空屏，不为此建立连接；
    /// 点名一个不存在的终端则是 `unknown_terminal`。
    pub async fn screen(
        &self,
        target: &Target,
        terminal: Option<&str>,
        since: Option<u64>,
        lines: usize,
    ) -> Result<ScreenReading, ToolError> {
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let state = host.state.lock().await;
        let id = terminal.unwrap_or(DEFAULT_TERMINAL);
        match state.terminals.get(id) {
            Some(terminal) => Ok(terminal.screen(since, lines)),
            None if id == DEFAULT_TERMINAL => Ok(ScreenReading {
                terminal: DEFAULT_TERMINAL.to_string(),
                state: TerminalState::Idle.as_str(),
                locked_by_human: false,
                cursor: 0,
                total_lines: 0,
                text: String::new(),
                line_count: 0,
                spill_write_failures: 0,
                spill_warning: None,
            }),
            None => Err(ToolError::UnknownTerminal {
                host: target.key(),
                terminal: id.to_string(),
                terminals: state.infos().iter().map(TerminalInfo::to_json).collect(),
            }),
        }
    }

    /// 关闭一个派生终端。默认终端不可关闭。
    pub async fn close(&self, target: &Target, id: &str) -> Result<(), ToolError> {
        let host = self.host(target).await;
        self.ensure_healthy(&host, target).await?;
        let terminal = {
            let mut state = host.state.lock().await;
            if id == DEFAULT_TERMINAL {
                return Err(ToolError::BadInput(format!(
                    "默认终端 {id} 不可关闭；它是省略 terminal 参数时的落点"
                )));
            }
            match state.terminals.remove(id) {
                Some(terminal) => terminal,
                None => {
                    return Err(ToolError::UnknownTerminal {
                        host: target.key(),
                        terminal: id.to_string(),
                        terminals: state.infos().iter().map(TerminalInfo::to_json).collect(),
                    });
                }
            }
        };
        terminal.close().await;
        Ok(())
    }

    async fn host(&self, target: &Target) -> Arc<HostTerminals> {
        let key = target.key();
        let mut hosts = self.inner.hosts.lock().await;
        if let Some(host) = hosts.get(&key) {
            return host.clone();
        }
        let host = Arc::new(HostTerminals {
            state: Mutex::new(HostState {
                terminals: BTreeMap::new(),
                next_index: 2,
            }),
        });
        hosts.insert(key, host.clone());
        host
    }
}

/// 把新建终端时用的连接种类写进结果；沿用已有终端时按复用上报。
fn with_connection(mut outcome: ExecOutcome, created_via: Option<ConnectionKind>) -> ExecOutcome {
    outcome.connection = created_via.unwrap_or(ConnectionKind::Reused);
    outcome
}

fn validate_terminal_id(raw: &str) -> Result<String, ToolError> {
    let id = raw.trim();
    let valid = !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if !valid {
        return Err(ToolError::BadInput(format!(
            "终端 id {raw:?} 不合法：只允许 1-32 个 ASCII 字母、数字、下划线或短横线"
        )));
    }
    Ok(id.to_string())
}

fn normalize_label(label: Option<String>) -> Result<Option<String>, ToolError> {
    match label {
        None => Ok(None),
        Some(label) => {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                return Err(ToolError::BadInput(
                    "label 不能为空字符串；不需要标签时请省略".to_string(),
                ));
            }
            if trimmed.chars().count() > 64 {
                return Err(ToolError::BadInput("label 最长 64 个字符".to_string()));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

/// 常驻 shell 的一个逻辑终端。
struct Terminal {
    id: String,
    label: Option<String>,
    target: Target,
    /// 这个终端所属的连接；用来判断连接是否已经换代或断开。
    connection: ConnectionGuard,
    shared: Arc<StdMutex<Shared>>,
    /// 一把锁串行化同一终端的命令；不同终端各持一把，互不阻塞。
    core: Mutex<Core>,
    /// 同一终端同一时刻只允许一个 `terminal_wait`。
    waiting: Arc<AtomicBool>,
    /// 这个终端的通道建立时，SSH 连接是新建还是复用。
    created_via: ConnectionKind,
    /// Web 观察页的注册表；Drop 时注销该终端。
    observer: Option<Observer>,
    /// 本终端在注册表里的那一份 feed；Drop 时按身份注销，避免误删同名后继。
    feed: StdMutex<Option<Arc<dyn TerminalFeed>>>,
    /// 远端 FIFO 与 pid 文件路径；命令 stdin 与 `ctrl-c` 都靠它。
    fifo: FifoPaths,
    /// 远端 FIFO 是否可用（`mkfifo` 成功）；不可用时命令退回 `< /dev/null`。
    /// shell 启动后探测一次再置位，因此用原子量而不是普通字段。
    fifo_ready: AtomicBool,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.unregister_observer();
    }
}

/// 建连阶段的临时登记：任何提前返回或 future 被取消都同步注销占位终端。
struct FeedRegistration {
    observer: Option<Observer>,
    feed: Arc<dyn TerminalFeed>,
}

impl FeedRegistration {
    fn disarm(&mut self) {
        self.observer = None;
    }
}

impl Drop for FeedRegistration {
    fn drop(&mut self) {
        if let Some(observer) = self.observer.take() {
            observer.unregister_feed(&self.feed);
        }
    }
}

/// 一次执行失败的来源，决定终端池能否安全地重放命令。
enum ExecError {
    /// 纯参数或终端状态问题，与连接无关。
    Tool(ToolError),
    /// 连接在命令发出前就断了：重连后可以安全重放。
    NotSent(ToolError),
    /// 命令已发出但连接断开，结果不可判定：只重连、不重放。
    InFlight(ToolError),
}

impl ExecError {
    fn into_tool(self) -> ToolError {
        match self {
            Self::Tool(error) | Self::NotSent(error) | Self::InFlight(error) => error,
        }
    }
}

/// 只有单飞命令才需要的东西：写半通道与读任务的事件队列。
struct Core {
    writer: Option<ChannelWriteHalf<Msg>>,
    events: UnboundedReceiver<ReaderEvent>,
    reader: Option<JoinHandle<()>>,
}

/// 一条命令的 stdin 写端：一条独立 exec 通道上跑的 `cat > fifo`。
/// 写进去的字节从远端 FIFO 到达命令；`finish` 关掉写端，命令读到 EOF。
struct InputSink {
    channel: Channel<Msg>,
}

impl InputSink {
    async fn write(&self, data: &[u8]) -> Result<(), String> {
        self.channel
            .data_bytes(data.to_vec())
            .await
            .map_err(|error| error.to_string())
    }

    /// 顺序关掉写端与通道；远端 `cat` 收到 EOF 后退出，FIFO 的写端随之全部关闭。
    async fn finish(&self) {
        let _ = self.channel.eof().await;
        let _ = self.channel.close().await;
    }
}

/// 在输出末尾保留一小段字节，用来识别跨块的 sudo 提示。只有配置了口令才启用。
struct PromptScanner {
    regex: Option<Regex>,
    tail: Vec<u8>,
}

impl PromptScanner {
    fn new(enabled: bool) -> Self {
        let regex =
            enabled.then(|| Regex::new(SUDO_PROMPT_PATTERN).expect("内置 sudo 提示正则必须可编译"));
        Self {
            regex,
            tail: Vec::new(),
        }
    }

    /// 追加一块远端输出；只保留末尾 `PROMPT_TAIL_BYTES` 字节。
    fn push(&mut self, bytes: &[u8]) {
        if self.regex.is_none() {
            return;
        }
        self.tail.extend_from_slice(bytes);
        let excess = self.tail.len().saturating_sub(PROMPT_TAIL_BYTES);
        if excess > 0 {
            self.tail.drain(..excess);
        }
    }

    fn matches(&self) -> bool {
        match &self.regex {
            Some(regex) => regex.is_match(&String::from_utf8_lossy(&self.tail)),
            None => false,
        }
    }

    /// 命令边界到了：上一行输出不再属于新命令，避免旧提示触发新命令的注入。
    fn clear(&mut self) {
        self.tail.clear();
    }
}

/// 命令段状态（对应观察协议里的 `status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockStatus {
    Running,
    Ok,
    Failed,
    Incomplete,
}

impl BlockStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
        }
    }
}

/// 一次命令执行在观察页里的元数据；与屏幕行分开保存，最多保留最近 256 个已结束段。
#[derive(Debug, Clone)]
struct CommandBlock {
    id: u64,
    command: String,
    pwd: Option<String>,
    start_seq: u64,
    end_seq: Option<u64>,
    started_ms: u64,
    started_at: std::time::Instant,
    duration_ms: Option<u64>,
    exit_code: Option<i32>,
    status: BlockStatus,
    /// 全局单调修订号；观察页按游标增量取新建或更新的段。
    revision: u64,
    /// 命令真正写入远端通道后才对外可见；发送失败不留下幽灵段。
    visible: bool,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 读任务自然结束时用来注销观察页登记的凭据；只持弱引用，避免与 feed 成环。
struct ObserverCleanup {
    observer: Observer,
    feed: std::sync::Weak<ObserverFeed>,
}

/// 读任务共享给执行侧的状态。
struct Shared {
    stdout: OutputBuffer,
    stderr: OutputBuffer,
    /// 可见屏幕：与上面两份字节日志分开，stdout 与 stderr 按到达顺序写入同一份。
    screen: ScreenBuffer,
    state: TerminalState,
    /// 人类是否在观察页接管了这个终端。它盖在 `state` 之上：对外状态变成
    /// `LOCKED_BY_HUMAN`，模型侧的 exec / input / wait 一律被拒，只读操作照旧。
    locked_by_human: bool,
    /// 当前命令的 stdin 写端；模型的 `terminal_input` 与人类键盘共用这一条 FIFO 通道。
    input: Arc<Mutex<Option<Arc<InputSink>>>>,
    pwd: Option<String>,
    last_exit_code: Option<i32>,
    alive: bool,
    death_reason: Option<String>,
    /// 当前在飞命令的 nonce；只有匹配它的哨兵才算帧。
    active_nonce: Option<String>,
    /// 当前在飞命令的原文；sudo 注入只对它含 `sudo` 的命令生效，
    /// 避免命令自己的输出碰巧打印提示时被写入口令。
    current_command: Option<String>,
    /// 观察页的命令段表（按 id 升序）与当前运行中的段 id。
    blocks: VecDeque<CommandBlock>,
    next_block_id: u64,
    block_revision: u64,
    active_block: Option<u64>,
    /// 最近一次收到远端输出的时刻；`kind=idle` 用它判定静默窗口。
    last_activity: Option<std::time::Instant>,
    /// 新增屏幕行或状态变化时唤醒等待者；单等待者，`notify_one` 足够。
    notify: Arc<Notify>,
    /// Web 观察页的变化版本号；每次屏幕或状态变化都推进，多个观察者各持一个订阅。
    revision: watch::Sender<u64>,
    /// 读任务自然退出时通知观察页移除本终端；终端销毁或失败收尾时也会同步注销。
    observer_cleanup: Option<ObserverCleanup>,
}

impl Shared {
    /// 测试用：默认上限与主机/终端名，不会触发落盘。
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with("", "", &ScrollbackSettings::default())
    }

    /// 按终端与配置建立两个流的缓冲；每流各自独立落盘。
    fn new_with(host: &str, terminal: &str, scrollback: &ScrollbackSettings) -> Self {
        let (revision, _receiver) = watch::channel(0u64);
        Self {
            stdout: OutputBuffer::new(
                scrollback.max_lines,
                SpillWriter::new(&scrollback.spill_dir, host, terminal, "stdout"),
            ),
            stderr: OutputBuffer::new(
                scrollback.max_lines,
                SpillWriter::new(&scrollback.spill_dir, host, terminal, "stderr"),
            ),
            screen: ScreenBuffer::new(),
            state: TerminalState::Idle,
            locked_by_human: false,
            input: Arc::new(Mutex::new(None)),
            pwd: None,
            last_exit_code: None,
            alive: true,
            death_reason: None,
            active_nonce: None,
            current_command: None,
            blocks: VecDeque::new(),
            next_block_id: 0,
            block_revision: 0,
            active_block: None,
            last_activity: None,
            notify: Arc::new(Notify::new()),
            revision,
            observer_cleanup: None,
        }
    }

    /// 预登记一个命令段（尚不可见，防止读任务在写入返回前先收到哨兵）。
    fn prepare_block(&mut self, command: &str, start_seq: u64, pwd: Option<String>) -> u64 {
        self.next_block_id += 1;
        let id = self.next_block_id;
        self.blocks.push_back(CommandBlock {
            id,
            command: command.to_string(),
            pwd,
            start_seq,
            end_seq: None,
            started_ms: now_epoch_ms(),
            started_at: std::time::Instant::now(),
            duration_ms: None,
            exit_code: None,
            status: BlockStatus::Running,
            revision: 0,
            visible: false,
        });
        self.active_block = Some(id);
        id
    }

    /// 命令已写入远端通道：命令段对外可见并推进修订号。
    fn commit_block(&mut self, id: u64) {
        self.block_revision += 1;
        let revision = self.block_revision;
        if let Some(block) = self.blocks.iter_mut().rev().find(|block| block.id == id) {
            block.visible = true;
            block.revision = revision;
        }
        self.bump();
    }

    /// 命令没发出去：丢弃尚未可见的命令段。
    fn abort_block(&mut self, id: u64) {
        if self.active_block == Some(id) {
            self.active_block = None;
        }
        self.blocks
            .retain(|block| !(block.id == id && !block.visible));
    }

    /// 哨兵帧到达：命令结束，记录退出码、耗时与结束行号。
    fn finish_block(&mut self, exit_code: Option<i32>) {
        let Some(id) = self.active_block.take() else {
            return;
        };
        let end_seq = self.screen.total_lines();
        self.block_revision += 1;
        let revision = self.block_revision;
        if let Some(block) = self.blocks.iter_mut().rev().find(|block| block.id == id) {
            block.end_seq = Some(end_seq);
            block.exit_code = exit_code;
            block.duration_ms = Some(block.started_at.elapsed().as_millis() as u64);
            block.status = if exit_code == Some(0) {
                BlockStatus::Ok
            } else {
                BlockStatus::Failed
            };
            block.revision = revision;
        }
        self.evict_blocks();
    }

    /// 终端关闭或断线时命令仍未结束：标为未完成，不再等退出码。
    fn incomplete_block(&mut self) {
        let Some(id) = self.active_block.take() else {
            return;
        };
        let end_seq = self.screen.total_lines();
        self.block_revision += 1;
        let revision = self.block_revision;
        if let Some(block) = self.blocks.iter_mut().rev().find(|block| block.id == id) {
            block.end_seq = Some(end_seq);
            block.duration_ms = Some(block.started_at.elapsed().as_millis() as u64);
            block.status = BlockStatus::Incomplete;
            block.revision = revision;
        }
        self.evict_blocks();
    }

    fn evict_blocks(&mut self) {
        let finished = self
            .blocks
            .iter()
            .filter(|block| block.status != BlockStatus::Running)
            .count();
        if finished <= MAX_RETAINED_BLOCKS {
            return;
        }
        let mut excess = finished - MAX_RETAINED_BLOCKS;
        self.blocks.retain(|block| {
            if excess > 0 && block.status != BlockStatus::Running {
                excess -= 1;
                false
            } else {
                true
            }
        });
    }

    /// 某一行序号归属的可见命令段；没有对应命令段时为 None。
    fn block_for_seq(&self, seq: u64) -> Option<u64> {
        self.blocks
            .iter()
            .rev()
            .find(|block| {
                block.visible && seq > block.start_seq && block.end_seq.is_none_or(|end| seq <= end)
            })
            .map(|block| block.id)
    }

    /// 快照可见命令段：运行中的段，以及仍有行落在本次快照窗口里的已结束段。
    ///
    /// `first_seq` 是快照实际返回的最旧行号；屏幕没有任何行时为 None，此时只保留
    /// 位于屏幕末尾的零输出已结束段（清屏后不把整屏旧段头带回）。
    fn visible_blocks(&self, first_seq: Option<u64>, total_lines: u64) -> Vec<CommandBlock> {
        self.blocks
            .iter()
            .filter(|block| {
                if !block.visible {
                    return false;
                }
                if block.status == BlockStatus::Running {
                    return true;
                }
                let end = block.end_seq.unwrap_or(block.start_seq);
                match first_seq {
                    Some(first) if end > block.start_seq => end >= first,
                    Some(first) => block.start_seq >= first.saturating_sub(1),
                    None => end == block.start_seq && block.start_seq == total_lines,
                }
            })
            .cloned()
            .collect()
    }

    /// 存在尚未对外可见的命令段（写入握手期间）时返回它的起始行号。
    fn pending_block_limit(&self) -> Option<u64> {
        self.blocks
            .iter()
            .find(|block| !block.visible)
            .map(|block| block.start_seq)
    }

    /// 修订号大于 `cursor` 的可见命令段（新建或状态更新），按 id 升序。
    fn blocks_since(&self, cursor: u64) -> Vec<CommandBlock> {
        self.blocks
            .iter()
            .filter(|block| block.visible && block.revision > cursor)
            .cloned()
            .collect()
    }

    /// 两个流合计的落盘失败次数。
    fn spill_failures(&self) -> u64 {
        self.stdout
            .spill_failures()
            .saturating_add(self.stderr.spill_failures())
    }

    /// 落盘失败的非致命提示；没有失败时为 None。
    fn spill_warning(&self) -> Option<String> {
        let failures = self.spill_failures();
        if failures == 0 {
            return None;
        }
        let detail = self
            .stdout
            .spill_error()
            .or_else(|| self.stderr.spill_error())
            .unwrap_or("未知错误");
        Some(format!(
            "回看落盘写入失败 {failures} 次（最后错误：{detail}）；内存仍保留最近行，命令执行不受影响"
        ))
    }

    /// 记录一次远端活动并唤醒等待者。读任务在每次交付数据后调用。
    fn touch(&mut self) {
        self.last_activity = Some(std::time::Instant::now());
        self.notify.notify_one();
        self.bump();
    }

    /// 推进观察页的版本号，让所有 WS 观察者各取所需。
    /// 没有观察者时 `send` 会失败，这是正常情况，忽略即可。
    fn bump(&mut self) {
        let next = *self.revision.borrow() + 1;
        let _ = self.revision.send(next);
    }

    /// 对外状态：被人类接管时统一报 `LOCKED_BY_HUMAN`，否则是真实的 IDLE / RUNNING。
    /// 内部判定（能否执行、能否写输入）仍用 `state`，接管只影响对外呈现与模型入口。
    fn reported_state(&self) -> &'static str {
        if self.locked_by_human {
            LOCKED_BY_HUMAN_STATE
        } else {
            self.state.as_str()
        }
    }
}

fn lock_shared(shared: &Arc<StdMutex<Shared>>) -> MutexGuard<'_, Shared> {
    // 读任务只做短临界区的内存更新；中毒时继续用里面的数据，而不是把整个终端判死。
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 读任务交给执行侧的事件。
enum ReaderEvent {
    /// 一条命令的哨兵到齐；携带该时刻两个输出流的行号上界。
    Frame { nonce: String },
    /// 远端通道结束（`exit`、shell 崩溃或连接断开）。
    Closed,
}

enum WaitOutcome {
    Frame,
    Closed,
    TimedOut,
}

impl Terminal {
    async fn spawn(
        id: String,
        label: Option<String>,
        target: Target,
        ssh: &SshPool,
        scrollback: &ScrollbackSettings,
        observer: &Observer,
    ) -> Result<Arc<Terminal>, ToolError> {
        // 先登记连接中的占位终端，再等待远端握手：建连期间观察页就有它。
        let shared = Arc::new(StdMutex::new(Shared::new_with(
            &target.key(),
            &id,
            scrollback,
        )));
        let feed: Arc<dyn TerminalFeed> = {
            let feed_arc = Arc::new(ObserverFeed {
                host: target.key(),
                terminal: id.clone(),
                label: label.clone(),
                is_default: id == DEFAULT_TERMINAL,
                shared: shared.clone(),
            });
            let mut state = lock_shared(&shared);
            state.state = TerminalState::Connecting;
            state.observer_cleanup = Some(ObserverCleanup {
                observer: observer.clone(),
                feed: Arc::downgrade(&feed_arc),
            });
            feed_arc
        };
        observer.register(feed.clone());
        let mut registration = FeedRegistration {
            observer: Some(observer.clone()),
            feed: feed.clone(),
        };

        let TerminalChannel {
            channel,
            kind: connection,
            connection: guard,
        } = ssh.open_terminal_channel(&target).await?;
        let (read_half, write_half) = channel.split();
        write_half
            .exec(true, SHELL_COMMAND.to_string())
            .await
            .map_err(|error| ToolError::ConnectFailed {
                target: target.key(),
                message: format!("在远端启动 {SHELL_COMMAND} 失败：{error}"),
            })?;
        // 提权口令只在开关打开时进入内存；读不到凭据文件按「不注入」处理，
        // 不让凭据问题妨碍普通命令。
        let sudo_password = ssh
            .sudo_credentials(&target)
            .ok()
            .filter(|credentials| credentials.allow_sudo_injection)
            .and_then(|credentials| credentials.sudo_password)
            .map(Arc::new);
        let fifo = FifoPaths::new(&new_nonce());
        let input = lock_shared(&shared).input.clone();
        let (sender, receiver) = unbounded_channel();
        let reader = tokio::spawn(reader_loop(
            read_half,
            shared.clone(),
            sender,
            input.clone(),
            sudo_password.clone(),
        ));
        let terminal = Arc::new(Terminal {
            id,
            label,
            target,
            connection: guard,
            shared,
            core: Mutex::new(Core {
                writer: Some(write_half),
                events: receiver,
                reader: Some(reader),
            }),
            waiting: Arc::new(AtomicBool::new(false)),
            created_via: connection,
            observer: Some(observer.clone()),
            feed: StdMutex::new(None),
            fifo,
            fifo_ready: AtomicBool::new(false),
        });
        // 交给终端持有；此后 start_shell 失败、close、Drop 都由终端同步注销观察页。
        *terminal
            .feed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(feed);
        registration.disarm();
        if let Err(error) = terminal.start_shell().await {
            terminal.shutdown().await;
            return Err(error);
        }
        // 远端可能没有 mkfifo：探测一次，失败时命令退回 `< /dev/null`，
        // `terminal_input` 也会明确拒绝，而不是假装写成功。
        if terminal.probe_fifo().await {
            terminal.fifo_ready.store(true, Ordering::Release);
        }
        Ok(terminal)
    }

    /// 这个终端所属的连接代次；连接换代后旧终端不再算数。
    fn epoch(&self) -> u64 {
        self.connection.epoch()
    }

    /// 从观察页立即注销本终端；重复调用安全，不会误删同名的后继终端。
    fn unregister_observer(&self) {
        let feed = self
            .feed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let (Some(observer), Some(feed)) = (&self.observer, feed) {
            observer.unregister_feed(&feed);
        }
    }

    /// 连接层失效时给出的错误：调用方据此决定重连与是否重放。
    fn lost_error(&self, reason: String) -> ToolError {
        ToolError::ConnectFailed {
            target: self.target.key(),
            message: format!(
                "终端 {} 所属的 SSH 连接不可用（{reason}）；桥将重连该主机",
                self.id
            ),
        }
    }

    /// 通道读端结束后确认连接层是否也断了：shell 自己退出时连接仍然可用。
    async fn confirm_connection_lost(&self) -> bool {
        if self.connection.is_closed() {
            return true;
        }
        let deadline = tokio::time::Instant::now() + CONNECTION_CLOSE_GRACE;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let step = deadline
                .saturating_duration_since(now)
                .min(std::time::Duration::from_millis(20));
            tokio::time::sleep(step).await;
            if self.connection.is_closed() {
                return true;
            }
        }
    }

    /// 探测远端 FIFO 是否真的建好了：`mkfifo` 不可用时命令退回 `< /dev/null`。
    async fn probe_fifo(&self) -> bool {
        let Ok(mut channel) = self.connection.open_session().await else {
            return false;
        };
        let command = format!(
            "test -p {} && printf {}",
            shell_quote(&self.fifo.fifo()),
            FIFO_PROBE_MARKER
        );
        if channel.exec(true, command).await.is_err() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + FIFO_PROBE_TIMEOUT;
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match tokio::time::timeout(remaining, channel.wait()).await {
                Ok(Some(ChannelMsg::Data { data })) => output.extend_from_slice(data.as_ref()),
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(_) => return false,
            }
        }
        output.starts_with(FIFO_PROBE_MARKER.as_bytes())
    }

    /// 打开当前命令的 stdin 写端：一条独立 exec 通道上跑 `cat > fifo`。
    async fn open_input_pump(&self) -> Result<InputSink, ToolError> {
        let channel =
            self.connection
                .open_session()
                .await
                .map_err(|error| ToolError::ConnectFailed {
                    target: self.target.key(),
                    message: format!("打开终端 {} 的输入通道失败：{error}", self.id),
                })?;
        let command = format!("exec cat > {}", shell_quote(&self.fifo.fifo()));
        channel
            .exec(true, command)
            .await
            .map_err(|error| ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!("在远端启动终端 {} 的输入转发失败：{error}", self.id),
            })?;
        Ok(InputSink { channel })
    }

    /// 关掉当前命令的 stdin 写端；没打开过时什么也不做。
    async fn close_input(&self) {
        let sink = self.input_slot().lock().await.take();
        if let Some(sink) = sink {
            sink.finish().await;
        }
    }

    /// 共享状态里的输入通道；模型输入、ctrl-c 之外的 EOF 与人类键盘共用这一条。
    fn input_slot(&self) -> Arc<Mutex<Option<Arc<InputSink>>>> {
        lock_shared(&self.shared).input.clone()
    }

    /// 人类接管期间拒绝模型侧的指令。只读操作（列表、读屏）不经这里，照常可用。
    fn require_unlocked(&self, action: &str) -> Result<(), ToolError> {
        if lock_shared(&self.shared).locked_by_human {
            return Err(ToolError::LockedByHuman {
                host: self.target.key(),
                terminal: self.id.clone(),
                reason: format!(
                    "人类已在观察页接管这个终端；{action}没有发往远端，交还（release）后再试"
                ),
            });
        }
        Ok(())
    }

    /// 取出当前命令的写端；调用方在锁外完成可能阻塞的写入。
    async fn current_input(&self) -> Option<Arc<InputSink>> {
        self.input_slot().lock().await.clone()
    }

    /// 命令没发出去时的回滚：状态退回 IDLE，并释放输入通道，便于重连后重放。
    async fn reset_after_unsent(&self) {
        {
            let mut shared = lock_shared(&self.shared);
            shared.state = TerminalState::Idle;
            shared.active_nonce = None;
            shared.current_command = None;
            shared.active_block = None;
            shared.blocks.retain(|block| block.visible);
            shared.bump();
        }
        self.close_input().await;
    }

    /// 只允许对 RUNNING 的命令发输入：没有排队机制，输入绝不会留给下一条命令。
    fn require_running(&self, action: &str) -> Result<(), ToolError> {
        let (alive, state) = {
            let shared = lock_shared(&self.shared);
            (shared.alive, shared.state)
        };
        if !alive {
            return Err(ToolError::Internal(format!(
                "终端 {} 不可用：远端 shell 已退出",
                self.id
            )));
        }
        if state != TerminalState::Running {
            return Err(ToolError::BadInput(format!(
                "终端 {} 当前没有运行中的命令（state={}）；{action}不排队，输入不会留给下一条命令",
                self.id,
                state.as_str()
            )));
        }
        Ok(())
    }

    /// 把字节原样写进当前命令的 stdin（不追加换行）。
    async fn write_input(&self, data: &str) -> Result<usize, ToolError> {
        self.require_unlocked("terminal_input")?;
        self.require_running("发送输入")?;
        let Some(sink) = self.current_input().await else {
            return Err(ToolError::BadInput(format!(
                "终端 {} 当前命令没有可写的输入通道（可能已 ctrl-d，或远端不支持 mkfifo）",
                self.id
            )));
        };
        // 远端命令不读 stdin 时 FIFO 会写满：超时是数据，绝不能把调用挂死。
        match tokio::time::timeout(INPUT_WRITE_TIMEOUT, sink.write(data.as_bytes())).await {
            Ok(Ok(())) => Ok(data.len()),
            Ok(Err(error)) => Err(ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!("向终端 {} 的命令写入输入失败：{error}", self.id),
            }),
            Err(_) => Err(ToolError::BadInput(format!(
                "终端 {} 的命令在 {}ms 内没有取走输入；输入未排队，也不会留给下一条命令",
                self.id,
                INPUT_WRITE_TIMEOUT.as_millis()
            ))),
        }
    }

    /// 关闭当前命令的 stdin 写端，让远端读到 EOF（`ctrl-d`）。
    async fn send_eof(&self) -> Result<(), ToolError> {
        self.require_unlocked("terminal_input")?;
        self.require_running("关闭输入")?;
        let sink = self.input_slot().lock().await.take();
        let Some(sink) = sink else {
            return Err(ToolError::BadInput(format!(
                "终端 {} 当前命令已经没有可关闭的输入通道",
                self.id
            )));
        };
        sink.finish().await;
        Ok(())
    }

    /// 向远端 shell 所在进程组发 SIGINT。shell 启动时装了 INT 陷阱，
    /// 自身不会被信号带走，能继续读命令并打印哨兵。
    async fn interrupt(&self) -> Result<(), ToolError> {
        self.require_unlocked("terminal_input")?;
        self.require_running("中断命令")?;
        if self.connection.is_closed() {
            return Err(self.lost_error("连接已被对端关闭".to_string()));
        }
        let mut channel =
            self.connection
                .open_session()
                .await
                .map_err(|error| ToolError::ConnectFailed {
                    target: self.target.key(),
                    message: format!("打开终端 {} 的中断通道失败：{error}", self.id),
                })?;
        // pgid 从远端查：shell 未必是进程组组长，不能假设 pid == pgid。
        let command = format!(
            "p=$(cat {pid} 2>/dev/null); [ -n \"$p\" ] || exit 3; \
g=$(ps -o pgid= -p \"$p\" 2>/dev/null | tr -d ' '); [ -n \"$g\" ] || g=$p; \
kill -INT -- -\"$g\"",
            pid = shell_quote(&self.fifo.pid())
        );
        channel
            .exec(true, command)
            .await
            .map_err(|error| ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!("向终端 {} 发送 SIGINT 失败：{error}", self.id),
            })?;
        let deadline = tokio::time::Instant::now() + INTERRUPT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, channel.wait()).await {
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) if exit_status != 0 => {
                    return Err(ToolError::Internal(format!(
                        "向终端 {} 的进程组发送 SIGINT 失败（kill 退出码 {exit_status}）；远端 shell 可能已退出",
                        self.id
                    )));
                }
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(_) => {
                    return Err(ToolError::Internal(format!(
                        "等待终端 {} 的信号通道回报超时；SIGINT 可能已经发出",
                        self.id
                    )));
                }
            }
        }
        // 等哨兵把状态带回 IDLE，保证调用方拿到结果后就能发下一条命令。
        // 命令若自己忽略 SIGINT，这里只等到上限，结果里的 state 会如实是 RUNNING。
        self.wait_until_idle(INTERRUPT_SETTLE_TIMEOUT).await;
        Ok(())
    }

    /// 等终端回到 IDLE（或远端 shell 已退出）；超时返回 false，不报错。
    async fn wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (settled, notify) = {
                let shared = lock_shared(&self.shared);
                (
                    !shared.alive || shared.state == TerminalState::Idle,
                    shared.notify.clone(),
                )
            };
            if settled {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ =
                tokio::time::timeout(deadline.saturating_duration_since(now), notify.notified())
                    .await;
        }
    }

    /// 当前对外状态（IDLE / RUNNING / LOCKED_BY_HUMAN）。
    fn state(&self) -> &'static str {
        lock_shared(&self.shared).reported_state()
    }

    fn info(&self) -> TerminalInfo {
        let shared = lock_shared(&self.shared);
        TerminalInfo {
            terminal: self.id.clone(),
            label: self.label.clone(),
            state: shared.reported_state(),
            pwd: shared.pwd.clone(),
            last_exit_code: shared.last_exit_code,
            is_default: self.id == DEFAULT_TERMINAL,
            alive: shared.alive,
            locked_by_human: shared.locked_by_human,
        }
    }

    /// 打开远端 shell 后，先发一条只有哨兵的初始化命令，拿到初始目录与退出码。
    async fn start_shell(&self) -> Result<(), ToolError> {
        let mut core = self.core.lock().await;
        let nonce = new_nonce();
        {
            let mut shared = lock_shared(&self.shared);
            shared.active_nonce = Some(nonce.clone());
            // 启动握手仍属于连接过程，保持 CONNECTING；首个哨兵帧到达时才转 IDLE。
        }
        let Some(writer) = core.writer.as_ref() else {
            return Err(ToolError::Internal(format!(
                "终端 {} 的通道在启动时已关闭",
                self.id
            )));
        };
        writer
            .data_bytes(init_payload(&nonce, &self.fifo))
            .await
            .map_err(|error| ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!("启动终端 {} 的 shell 失败：{error}", self.id),
            })?;

        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        match wait_for_frame(&mut core, &nonce, deadline).await? {
            WaitOutcome::Frame => Ok(()),
            WaitOutcome::TimedOut => Err(ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!(
                    "终端 {} 的 shell 在 {}ms 内没有回应；远端可能没有 bash",
                    self.id,
                    STARTUP_TIMEOUT.as_millis()
                ),
            }),
            WaitOutcome::Closed => Err(ToolError::ConnectFailed {
                target: self.target.key(),
                message: format!(
                    "终端 {} 的 shell 启动后立即退出（远端可能没有 bash）",
                    self.id
                ),
            }),
        }
    }

    /// 执行一条命令：同一终端串行，等待自己的哨兵帧或超时。
    /// 连接在发送前失效归 `NotSent`（可安全重放），发送后失效归 `InFlight`（不可重放）。
    async fn execute(
        &self,
        command: &str,
        timeout: std::time::Duration,
    ) -> Result<ExecOutcome, ExecError> {
        let started = std::time::Instant::now();
        // 人类接管优先于一切：不建连、不发送、不重放。
        if let Err(error) = self.require_unlocked("terminal_exec") {
            return Err(ExecError::Tool(error));
        }
        if self.connection.is_closed() {
            return Err(ExecError::NotSent(
                self.lost_error("连接已被对端关闭".to_string()),
            ));
        }
        let mut core = self.core.lock().await;
        let nonce = new_nonce();
        let (alive, death_reason, running) = {
            let shared = lock_shared(&self.shared);
            (
                shared.alive,
                shared.death_reason.clone(),
                shared.state == TerminalState::Running,
            )
        };
        if !alive {
            let reason = death_reason.unwrap_or_else(|| "远端 shell 已退出".to_string());
            // 读任务结束可能是 shell 自己退出，也可能是整条连接断开；后者要重连。
            if self.confirm_connection_lost().await {
                return Err(ExecError::NotSent(self.lost_error(reason)));
            }
            return Err(ExecError::Tool(ToolError::Internal(format!(
                "终端 {} 不可用：{reason}；请新建终端",
                self.id
            ))));
        }
        if running {
            return Err(ExecError::Tool(ToolError::BadInput(format!(
                "终端 {} 仍在上一条命令中运行；等它结束、关闭该终端，用 timeout 包住长命令，或用 terminal_input keys=[\"ctrl-c\"] 中断它",
                self.id
            ))));
        }
        // 命令的 stdin 要在派发前接好：shell 执行 `< fifo` 时会在 open 上等写端。
        let sink = if self.fifo_ready.load(Ordering::Acquire) {
            match self.open_input_pump().await {
                Ok(sink) => Some(sink),
                Err(error) => return Err(ExecError::NotSent(error)),
            }
        } else {
            None
        };
        let fifo_path = self.fifo.fifo();
        let fifo = sink.is_some().then_some(fifo_path.as_str());
        let payload = command_payload(command, &nonce, fifo);
        let (start_out, start_err, start_seq, start_pwd) = {
            let mut shared = lock_shared(&self.shared);
            shared.state = TerminalState::Running;
            shared.active_nonce = Some(nonce.clone());
            shared.current_command = Some(command.to_string());
            shared.bump();
            (
                shared.stdout.next_seq(),
                shared.stderr.next_seq(),
                shared.screen.total_lines(),
                shared.pwd.clone(),
            )
        };
        *self.input_slot().lock().await = sink.map(Arc::new);

        let Some(writer) = core.writer.as_ref() else {
            self.reset_after_unsent().await;
            return Err(ExecError::Tool(ToolError::Internal(format!(
                "终端 {} 的通道已关闭",
                self.id
            ))));
        };
        // 命令段在写入前预登记（对外不可见），避免读任务抢在写入返回前收到哨兵。
        let block_id = {
            let mut shared = lock_shared(&self.shared);
            shared.prepare_block(command, start_seq, start_pwd)
        };
        if let Err(error) = writer.data_bytes(payload).await {
            // 写失败说明命令没有进入连接，重连后重放不会造成重复副作用；丢掉未可见的段。
            lock_shared(&self.shared).abort_block(block_id);
            self.reset_after_unsent().await;
            return Err(ExecError::NotSent(
                self.lost_error(format!("向终端 {} 写入命令失败：{error}", self.id)),
            ));
        }
        lock_shared(&self.shared).commit_block(block_id);

        let deadline = tokio::time::Instant::now() + timeout;
        let waited = wait_for_frame(&mut core, &nonce, deadline)
            .await
            .map_err(ExecError::Tool)?;
        let (mut outcome, alive) = {
            let shared = lock_shared(&self.shared);
            let (end_out, end_err) = (shared.stdout.next_seq(), shared.stderr.next_seq());
            (
                self.outcome(&shared, start_out, start_err, end_out, end_err, started),
                shared.alive,
            )
        };
        match waited {
            WaitOutcome::Frame | WaitOutcome::TimedOut => {
                outcome.timed_out = matches!(waited, WaitOutcome::TimedOut);
                if matches!(waited, WaitOutcome::Frame) {
                    // 命令已结束：关掉 stdin 写端，别把残留输入留给下一条命令。
                    self.close_input().await;
                }
                Ok(outcome)
            }
            WaitOutcome::Closed => {
                self.close_input().await;
                if self.confirm_connection_lost().await {
                    Err(ExecError::InFlight(self.lost_error(format!(
                        "终端 {} 的命令发出后连接断开（alive={alive}），结果不可判定",
                        self.id
                    ))))
                } else {
                    // shell 自己退出而不是连接断开：保持旧语义，结果仍可返回。
                    Ok(outcome)
                }
            }
        }
    }

    fn outcome(
        &self,
        shared: &Shared,
        start_out: u64,
        start_err: u64,
        end_out: u64,
        end_err: u64,
        started: std::time::Instant,
    ) -> ExecOutcome {
        ExecOutcome {
            terminal: self.id.clone(),
            stdout: shared.stdout.collect(start_out, end_out),
            stderr: shared.stderr.collect(start_err, end_err),
            exit_code: shared.last_exit_code,
            pwd: shared.pwd.clone(),
            state: shared.state,
            timed_out: false,
            duration_ms: started.elapsed().as_millis(),
            connection: ConnectionKind::Reused,
            alive: shared.alive,
            spill_write_failures: shared.spill_failures(),
            spill_warning: shared.spill_warning(),
        }
    }

    /// 在服务端等待条件成立：不占模型轮次，也不阻塞同一连接上的其它终端。
    /// 超时是数据；终端在等待中关闭或消失则返回工具错误，不会挂死。
    async fn wait(&self, request: WaitRequest) -> Result<WaitResult, ToolError> {
        self.require_unlocked("terminal_wait")?;
        // 单飞：第二个并发 wait 立即被拒，避免两个等待者抢同一条通知。
        if self
            .waiting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(ToolError::BadInput(format!(
                "终端 {} 已有一个 terminal_wait 在等待；同一终端同一时刻只允许一个 wait，请先取走它的结果或换一个终端",
                self.id
            )));
        }
        let _guard = WaitGuard(self.waiting.clone());

        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + request.timeout;
        let kind = request.condition.as_str();
        let WaitRequest {
            condition,
            quiet,
            timeout: _,
        } = request;
        let start_cursor = lock_shared(&self.shared).screen.total_lines();
        // 已结束行不可变，记录扫描位置后每条新行只检查一次；当前未结束行每次重查。
        let mut scanned = start_cursor;

        loop {
            let (wake, quiet_remaining) = {
                let shared = lock_shared(&self.shared);
                if !shared.alive {
                    let reason = shared
                        .death_reason
                        .clone()
                        .unwrap_or_else(|| "远端 shell 已退出".to_string());
                    return Err(ToolError::Internal(format!(
                        "终端 {} 在等待期间已关闭（{reason}）；wait 已中止",
                        self.id
                    )));
                }
                match &condition {
                    WaitCondition::Pattern(regex) => {
                        if let Some(found) =
                            find_match(&shared.screen, &mut scanned, start_cursor, regex)
                        {
                            return Ok(WaitResult {
                                terminal: self.id.clone(),
                                kind,
                                timed_out: false,
                                cursor: found.line,
                                total_lines: shared.screen.total_lines(),
                                state: shared.reported_state(),
                                last_exit_code: shared.last_exit_code,
                                elapsed_ms: started.elapsed().as_millis(),
                                matches: vec![found],
                            });
                        }
                    }
                    WaitCondition::Exit if shared.state == TerminalState::Idle => {
                        return Ok(self.wait_result(&shared, kind, false, started, Vec::new()));
                    }
                    WaitCondition::Idle if shared.state == TerminalState::Idle => {
                        let elapsed = shared
                            .last_activity
                            .map(|last| last.elapsed())
                            .unwrap_or(quiet);
                        if elapsed >= quiet {
                            return Ok(self.wait_result(&shared, kind, false, started, Vec::new()));
                        }
                    }
                    _ => {}
                }
                // 静默窗口到点也要自己醒来复查，不能只依赖新通知。
                let quiet_remaining = match (&condition, shared.state, shared.last_activity) {
                    (WaitCondition::Idle, TerminalState::Idle, Some(last)) => {
                        Some(quiet.saturating_sub(last.elapsed()))
                    }
                    _ => None,
                };
                (shared.notify.clone(), quiet_remaining)
            };

            let now = tokio::time::Instant::now();
            if now >= deadline {
                let shared = lock_shared(&self.shared);
                return Ok(self.wait_result(&shared, kind, true, started, Vec::new()));
            }
            let mut remaining = deadline.saturating_duration_since(now);
            if let Some(quiet_left) = quiet_remaining {
                remaining = remaining.min(quiet_left);
            }
            // 有新增行、状态变化或静默窗口到点任一发生即返回，再循环复查。
            let _ = tokio::time::timeout(remaining, wake.notified()).await;
        }
    }

    /// 以当前共享状态组装一次等待结果；`pattern` 命中时另行走带匹配的分支。
    fn wait_result(
        &self,
        shared: &Shared,
        kind: &'static str,
        timed_out: bool,
        started: std::time::Instant,
        matches: Vec<WaitMatch>,
    ) -> WaitResult {
        let total_lines = shared.screen.total_lines();
        WaitResult {
            terminal: self.id.clone(),
            kind,
            timed_out,
            cursor: total_lines,
            total_lines,
            state: shared.reported_state(),
            last_exit_code: shared.last_exit_code,
            elapsed_ms: started.elapsed().as_millis(),
            matches,
        }
    }

    /// 读取可见屏幕的末尾或增量视图。
    fn screen(&self, since: Option<u64>, lines: usize) -> ScreenReading {
        let shared = lock_shared(&self.shared);
        let page = shared.screen.snapshot(since, lines, MAX_STREAM_BYTES);
        ScreenReading {
            terminal: self.id.clone(),
            state: shared.reported_state(),
            locked_by_human: shared.locked_by_human,
            cursor: page.cursor,
            total_lines: page.total_lines,
            text: page.text,
            line_count: page.line_count,
            spill_write_failures: shared.spill_failures(),
            spill_warning: shared.spill_warning(),
        }
    }

    /// 让远端 shell 正常退出，并停掉读任务。
    async fn close(&self) {
        // 先同步撤掉观察页标签，再等待网络关闭；不让关闭过程拖住界面更新。
        self.unregister_observer();
        self.close_input().await;
        // 先让可能在等待的 `terminal_wait` 看到终止并退出，而不是等到自己的超时。
        {
            let mut shared = lock_shared(&self.shared);
            shared.incomplete_block();
            shared.alive = false;
            shared.death_reason = Some("终端已关闭".to_string());
            shared.notify.notify_one();
            shared.bump();
        }
        let mut core = self.core.lock().await;
        if let Some(writer) = core.writer.as_ref() {
            let _ = writer.data_bytes(b"exit\n".to_vec()).await;
            let _ = writer.eof().await;
            let _ = writer.close().await;
        }
        core.writer = None;
        if let Some(reader) = core.reader.take() {
            reader.abort();
            let _ = reader.await;
        }
    }

    /// 启动失败或被连接换代淘汰时的收尾：只关通道与读任务，不额外发 `exit`。
    /// 同时把终端标记为不可用，让可能存在的等待者立刻退出而不是等到自己的超时。
    async fn shutdown(&self) {
        self.unregister_observer();
        self.close_input().await;
        {
            let mut shared = lock_shared(&self.shared);
            shared.incomplete_block();
            shared.alive = false;
            shared.death_reason = Some("终端已停止".to_string());
            shared.state = TerminalState::Idle;
            shared.notify.notify_one();
            shared.bump();
        }
        let mut core = self.core.lock().await;
        if let Some(writer) = core.writer.take() {
            let _ = writer.eof().await;
            let _ = writer.close().await;
        }
        if let Some(reader) = core.reader.take() {
            reader.abort();
            let _ = reader.await;
        }
    }
}

/// 一个终端在 Web 观察页里的数据源：直接读共享屏幕缓冲，不额外复制输出。
struct ObserverFeed {
    host: String,
    terminal: String,
    label: Option<String>,
    is_default: bool,
    shared: Arc<StdMutex<Shared>>,
}

impl TerminalFeed for ObserverFeed {
    fn info(&self) -> FeedInfo {
        FeedInfo {
            host: self.host.clone(),
            terminal: self.terminal.clone(),
            label: self.label.clone(),
            is_default: self.is_default,
        }
    }

    fn state(&self) -> String {
        lock_shared(&self.shared).reported_state().to_string()
    }

    /// 接管只是共享状态上的一个标志：模型的 exec / input / wait 在入口处检查它，
    /// 观察页的状态帧则由版本号推进自动广播，不需要另建锁表。
    fn takeover(&self) -> Result<(), String> {
        let mut shared = lock_shared(&self.shared);
        if shared.state == TerminalState::Connecting {
            return Err(format!(
                "终端 {}（主机 {}）仍在连接中，尚不能接管",
                self.terminal, self.host
            ));
        }
        if !shared.alive {
            return Err(format!(
                "终端 {}（主机 {}）不可用：远端 shell 已退出，无法接管",
                self.terminal, self.host
            ));
        }
        if !shared.locked_by_human {
            shared.locked_by_human = true;
            shared.bump();
        }
        Ok(())
    }

    fn release(&self) -> Result<(), String> {
        let mut shared = lock_shared(&self.shared);
        if shared.locked_by_human {
            shared.locked_by_human = false;
            shared.bump();
        }
        Ok(())
    }

    fn locked_by_human(&self) -> bool {
        lock_shared(&self.shared).locked_by_human
    }

    fn human_input<'a>(&'a self, data: &'a str) -> HumanInputFuture<'a> {
        Box::pin(human_input(&self.host, &self.terminal, &self.shared, data))
    }

    fn snapshot(&self, max_lines: usize) -> FeedSnapshot {
        let shared = lock_shared(&self.shared);
        let mut page = shared
            .screen
            .snapshot_lines(None, max_lines, SNAPSHOT_MAX_BYTES);
        if let Some(limit) = shared.pending_block_limit() {
            clip_lines_to_limit(&mut page, limit, limit);
        }
        // 观察协议里的 cursor 只数「已结束的行」；未结束的当前行靠 partial 标记覆盖。
        let cursor = if page.partial {
            page.cursor.saturating_sub(1)
        } else {
            page.cursor
        };
        let line_blocks = page
            .seqs
            .iter()
            .map(|seq| shared.block_for_seq(*seq))
            .collect();
        let blocks = shared
            .visible_blocks(page.seqs.first().copied(), page.total_lines)
            .into_iter()
            .map(feed_block)
            .collect();
        FeedSnapshot {
            cursor,
            total_lines: page.total_lines,
            lines: page.lines,
            partial: page.partial,
            runs: page.runs,
            line_blocks,
            blocks,
            blocks_cursor: shared.block_revision,
        }
    }

    fn delta_since(&self, cursor: u64, blocks_cursor: u64) -> FeedDelta {
        let shared = lock_shared(&self.shared);
        let mut page = shared.screen.delta_lines(cursor);
        if let Some(limit) = shared.pending_block_limit() {
            clip_lines_to_limit(&mut page, limit, cursor);
        }
        let line_blocks = page
            .seqs
            .iter()
            .map(|seq| shared.block_for_seq(*seq))
            .collect();
        let blocks = shared
            .blocks_since(blocks_cursor)
            .into_iter()
            .map(feed_block)
            .collect();
        FeedDelta {
            cursor: page.cursor,
            total_lines: page.total_lines,
            lines: page.lines,
            partial: page.partial,
            runs: page.runs,
            line_blocks,
            blocks,
            blocks_cursor: shared.block_revision,
        }
    }

    fn changes(&self) -> watch::Receiver<u64> {
        lock_shared(&self.shared).revision.subscribe()
    }
}

/// 写入握手期间扣住尚未可见命令段产生的行；commit_block 的 bump 会触发补发。
fn clip_lines_to_limit(page: &mut ScreenLines, limit: u64, fallback_cursor: u64) {
    let keep = page.seqs.iter().take_while(|seq| **seq <= limit).count();
    if keep == page.seqs.len() {
        return;
    }
    page.seqs.truncate(keep);
    page.lines.truncate(keep);
    page.runs.truncate(keep);
    page.partial = false;
    page.cursor = page.seqs.last().copied().unwrap_or(fallback_cursor);
}

fn feed_block(block: CommandBlock) -> FeedBlock {
    FeedBlock {
        id: block.id,
        command: block.command,
        pwd: block.pwd,
        start_seq: block.start_seq,
        end_seq: block.end_seq,
        started_ms: block.started_ms,
        duration_ms: block.duration_ms,
        exit_code: block.exit_code,
        status: block.status.as_str(),
        revision: block.revision,
    }
}

/// 人类键盘输入：只在终端被接管时接受，且只写当前 RUNNING 命令的 stdin。
/// 与 `terminal_input` 共用同一条 FIFO 通道；没有 PTY，字节原样到达命令。
async fn human_input(
    host: &str,
    terminal: &str,
    shared: &Arc<StdMutex<Shared>>,
    data: &str,
) -> Result<usize, String> {
    if data.is_empty() {
        return Err("input 的 data 不能为空；要发送换行请显式传 \"\\n\"".to_string());
    }
    if data.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "input 的 data 最长 {MAX_INPUT_BYTES} 字节，收到 {} 字节；输入不做截断",
            data.len()
        ));
    }
    let (locked, alive, state, sink) = {
        let shared = lock_shared(shared);
        (
            shared.locked_by_human,
            shared.alive,
            shared.state,
            shared.input.clone(),
        )
    };
    if !locked {
        return Err(format!(
            "终端 {terminal} 未被人类接管；观察页默认只读，键盘输入不会转发"
        ));
    }
    if !alive {
        return Err(format!(
            "终端 {terminal}（主机 {host}）不可用：远端 shell 已退出"
        ));
    }
    if state != TerminalState::Running {
        return Err(format!(
            "终端 {terminal} 当前没有运行中的命令（state={}）；人类输入不排队，也不会留给下一条命令",
            state.as_str()
        ));
    }
    let Some(sink) = sink.lock().await.clone() else {
        return Err(format!(
            "终端 {terminal} 当前命令没有可写的输入通道（可能已 ctrl-d，或远端不支持 mkfifo）"
        ));
    };
    match tokio::time::timeout(INPUT_WRITE_TIMEOUT, sink.write(data.as_bytes())).await {
        Ok(Ok(())) => Ok(data.len()),
        Ok(Err(error)) => Err(format!("向终端 {terminal} 的命令写入输入失败：{error}")),
        Err(_) => Err(format!(
            "终端 {terminal} 的命令在 {}ms 内没有取走输入；输入未排队，也不会留给下一条命令",
            INPUT_WRITE_TIMEOUT.as_millis()
        )),
    }
}

/// 释放「该终端正在等待」的标记；正常返回、超时与错误路径都会经过 Drop。
struct WaitGuard(Arc<AtomicBool>);

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 在调用之后新增的行里找第一处匹配。`scanned` 记住已检查的已结束行，避免重复扫描。
fn find_match(
    screen: &ScreenBuffer,
    scanned: &mut u64,
    start_cursor: u64,
    regex: &Regex,
) -> Option<WaitMatch> {
    for (seq, chars) in screen.committed_since(*scanned) {
        *scanned = seq;
        let text: String = chars.iter().collect();
        if regex.is_match(&text) {
            return Some(WaitMatch { line: seq, text });
        }
    }
    let (seq, chars) = screen.current_line()?;
    if seq <= start_cursor {
        return None;
    }
    let text: String = chars.iter().collect();
    regex
        .is_match(&text)
        .then_some(WaitMatch { line: seq, text })
}

/// 等待当前 nonce 的哨兵帧。旧帧（超时后被放弃的命令）直接跳过。
async fn wait_for_frame(
    core: &mut Core,
    nonce: &str,
    deadline: tokio::time::Instant,
) -> Result<WaitOutcome, ToolError> {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(WaitOutcome::TimedOut);
        }
        match tokio::time::timeout(remaining, core.events.recv()).await {
            Err(_) => return Ok(WaitOutcome::TimedOut),
            Ok(None) => {
                return Err(ToolError::Internal(
                    "终端读取任务意外结束，命令结果不可判定".to_string(),
                ));
            }
            Ok(Some(ReaderEvent::Frame {
                nonce: frame_nonce, ..
            })) => {
                if frame_nonce == nonce {
                    return Ok(WaitOutcome::Frame);
                }
            }
            Ok(Some(ReaderEvent::Closed)) => return Ok(WaitOutcome::Closed),
        }
    }
}

/// 每个终端一个的读任务：跨块拼哨兵、按行累积输出、维护状态，并在看到 sudo 提示时
/// 把该 host 的口令注入当前命令的 stdin。口令只写进输入通道，不进入任何缓冲。
async fn reader_loop(
    mut read: ChannelReadHalf,
    shared: Arc<StdMutex<Shared>>,
    events: UnboundedSender<ReaderEvent>,
    input: Arc<Mutex<Option<Arc<InputSink>>>>,
    sudo_password: Option<Arc<Secret>>,
) {
    let mut pending: Vec<u8> = Vec::new();
    let mut buffered: Vec<ReaderEvent> = Vec::new();
    let mut exit_status: Option<i32> = None;
    let mut reason = "远端 shell 通道已关闭".to_string();
    let mut scanner = PromptScanner::new(sudo_password.is_some());
    let mut sudo_injected = false;

    loop {
        let Some(message) = read.wait().await else {
            reason = "远端 shell 通道已结束".to_string();
            break;
        };
        match message {
            ChannelMsg::Data { data } => {
                let (framed, sudo_command) = {
                    let mut shared = lock_shared(&shared);
                    feed_stdout(&mut shared, &mut pending, data.as_ref(), &mut buffered);
                    if !data.is_empty() {
                        shared.touch();
                    }
                    // 只有命令原文里真的出现 sudo 才允许注入：命令自己的输出碰巧
                    // 打印出类似提示时，不能把口令喂给它。
                    let sudo_command = shared
                        .current_command
                        .as_deref()
                        .is_some_and(sudo_only_command);
                    (!buffered.is_empty(), sudo_command)
                };
                for event in buffered.drain(..) {
                    let _ = events.send(event);
                }
                if framed {
                    // 命令边界：关掉该命令的输入通道，并清掉上一轮的提示残留。
                    sudo_injected = false;
                    scanner.clear();
                    close_input(&input).await;
                    continue;
                }
                scanner.push(data.as_ref());
                if !sudo_injected && sudo_command && scanner.matches() {
                    sudo_injected = true;
                    inject_sudo(&input, sudo_password.as_deref()).await;
                }
            }
            ChannelMsg::ExtendedData { data, .. } => {
                let sudo_command = {
                    let mut shared = lock_shared(&shared);
                    if !data.is_empty() {
                        shared.stderr.push_bytes(data.as_ref());
                        shared
                            .screen
                            .push_bytes_from(data.as_ref(), StreamSource::Stderr);
                        shared.touch();
                    }
                    shared
                        .current_command
                        .as_deref()
                        .is_some_and(sudo_only_command)
                };
                scanner.push(data.as_ref());
                if !sudo_injected && sudo_command && scanner.matches() {
                    sudo_injected = true;
                    inject_sudo(&input, sudo_password.as_deref()).await;
                }
            }
            ChannelMsg::ExitStatus {
                exit_status: status,
            } => exit_status = Some(status as i32),
            ChannelMsg::Failure => {
                reason = "远端拒绝 exec 请求（shell 可能不存在）".to_string();
                break;
            }
            // EOF 只说明不会再有新数据；退出码与 Close 可能随后到达。
            ChannelMsg::Eof => {}
            ChannelMsg::Close => break,
            _ => {}
        }
    }

    let cleanup = {
        let mut shared = lock_shared(&shared);
        if !pending.is_empty() {
            shared.stdout.push_bytes(&pending);
            shared.screen.push_bytes(&pending);
            pending.clear();
        }
        shared.incomplete_block();
        shared.alive = false;
        shared.state = TerminalState::Idle;
        if let Some(status) = exit_status {
            shared.last_exit_code = Some(status);
        }
        shared.death_reason = Some(reason);
        // 终止也是状态变化：唤醒正在等待 exit / idle / pattern 的调用方与观察页。
        shared.notify.notify_one();
        shared.bump();
        shared.observer_cleanup.take()
    };
    // 远端 shell 自己退出或断线：先同步撤掉观察页标签，再关闭输入泵等网络收尾。
    if let Some(cleanup) = cleanup
        && let Some(feed) = cleanup.feed.upgrade()
    {
        let feed: Arc<dyn TerminalFeed> = feed;
        cleanup.observer.unregister_feed(&feed);
    }
    close_input(&input).await;
    let _ = events.send(ReaderEvent::Closed);
}

/// 关掉输入通道；`stdin` 写端关闭后远端 `cat` 退出，FIFO 上的读者读到 EOF。
async fn close_input(input: &Mutex<Option<Arc<InputSink>>>) {
    let sink = input.lock().await.take();
    if let Some(sink) = sink {
        sink.finish().await;
    }
}

/// 把 sudo 口令写进当前命令的 stdin。没有口令或没有输入通道时什么也不做。
/// 写入有上限：读任务不能因为一次慢写停止消费输出。
async fn inject_sudo(input: &Mutex<Option<Arc<InputSink>>>, password: Option<&Secret>) {
    let Some(password) = password else {
        return;
    };
    let sink = input.lock().await.clone();
    let Some(sink) = sink else {
        return;
    };
    // 口令只在这一次写入里存在；`Zeroizing` 在离开作用域时清零。
    let line = Zeroizing::new(format!("{}\n", password.expose()));
    let _ = tokio::time::timeout(INJECT_TIMEOUT, sink.write(line.as_bytes())).await;
}

/// 命令是否只由 sudo 段组成：按 `;`、`&&`、`||`、`|`、单个 `&` 与换行切分后，
/// 每一段都以 sudo 开头，且没有命令替换。`sudo -k; sudo -S id` 仍会注入；
/// `sudo echo '[sudo] password for x:'; cat` 因为第二段是 cat 而被拒绝，
/// 避免口令被其它命令从 stdin 读走。
fn sudo_only_command(command: &str) -> bool {
    if command.contains("$(") || command.contains('`') {
        return false;
    }
    // 先把 `2>&1` 这类 fd 重定向里的 `&` 去掉，避免被当成后台分隔符。
    let chars: Vec<char> = command.chars().collect();
    let mut cleaned = String::with_capacity(command.len());
    for (index, ch) in chars.iter().enumerate() {
        if *ch == '&' && index > 0 && matches!(chars[index - 1], '>' | '<') {
            continue;
        }
        cleaned.push(*ch);
    }
    let segments: Vec<&str> = cleaned
        .split([';', '&', '|', '\n'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    !segments.is_empty()
        && segments.iter().all(|segment| {
            segment
                .split_whitespace()
                .find(|word| !word.contains('=') && !word.is_empty())
                .is_some_and(|word| word == "sudo" || word.ends_with("/sudo"))
        })
}

/// 向 stdout 喂数据：把「恰好是哨兵前缀」的尾巴留在 pending 里等下一块。
fn feed_stdout(
    shared: &mut Shared,
    pending: &mut Vec<u8>,
    data: &[u8],
    events: &mut Vec<ReaderEvent>,
) {
    pending.extend_from_slice(data);
    loop {
        let Some(index) = find_subslice(pending, SENTINEL_TAG) else {
            // 只扣下「确实是哨兵前缀」的尾巴；其余字节立即交付，
            // 否则超时结果会吞掉最后不足一个哨兵长度的输出。
            let safe = pending.len().saturating_sub(incomplete_tag_suffix(pending));
            if safe > 0 {
                let chunk: Vec<u8> = pending.drain(..safe).collect();
                shared.stdout.push_bytes(&chunk);
                shared.screen.push_bytes(&chunk);
            }
            return;
        };
        if index > 0 {
            let chunk: Vec<u8> = pending.drain(..index).collect();
            shared.stdout.push_bytes(&chunk);
            shared.screen.push_bytes(&chunk);
        }
        let Some(frame) = parse_frame(pending) else {
            // 哨兵还没收全：从哨兵起点留着，等下一块。
            return;
        };
        if shared.active_nonce.as_deref() != Some(frame.nonce.as_str()) {
            // 只是输出里恰好出现了同样的字节序列：当普通数据，继续往后找。
            shared.stdout.push_bytes(SENTINEL_TAG);
            shared.screen.push_bytes(SENTINEL_TAG);
            pending.drain(..SENTINEL_TAG.len());
            continue;
        }
        pending.drain(..frame.end);
        shared.active_nonce = None;
        shared.current_command = None;
        shared.stdout.flush_partial();
        shared.stderr.flush_partial();
        shared.pwd = Some(frame.pwd);
        shared.last_exit_code = frame.exit_code;
        shared.finish_block(frame.exit_code);
        shared.state = TerminalState::Idle;
        shared.bump();
        events.push(ReaderEvent::Frame { nonce: frame.nonce });
    }
}

struct Frame {
    nonce: String,
    exit_code: Option<i32>,
    pwd: String,
    /// 帧在 pending 里的结束位置（含结尾换行）。
    end: usize,
}

/// 解析以哨兵标签开头的帧；字段没收全时返回 None。
fn parse_frame(bytes: &[u8]) -> Option<Frame> {
    if !bytes.starts_with(SENTINEL_TAG) {
        return None;
    }
    let mut cursor = SENTINEL_TAG.len();
    let nonce_end = bytes.get(cursor..)?.iter().position(|b| *b == SEP)? + cursor;
    let nonce = std::str::from_utf8(&bytes[cursor..nonce_end])
        .ok()?
        .to_string();
    cursor = nonce_end + 1;
    let exit_end = bytes.get(cursor..)?.iter().position(|b| *b == SEP)? + cursor;
    let exit_code = std::str::from_utf8(&bytes[cursor..exit_end])
        .ok()
        .and_then(|raw| raw.trim().parse::<i32>().ok());
    cursor = exit_end + 1;
    let pwd_end = bytes.get(cursor..)?.iter().position(|b| *b == SEP)? + cursor;
    let pwd = String::from_utf8_lossy(&bytes[cursor..pwd_end]).into_owned();
    cursor = pwd_end + 1;
    if bytes.get(cursor) != Some(&b'\n') {
        return None;
    }
    Some(Frame {
        nonce,
        exit_code,
        pwd,
        end: cursor + 1,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 数据末尾恰好是哨兵前缀的最长长度；只有这一段需要留给下一块拼接。
fn incomplete_tag_suffix(bytes: &[u8]) -> usize {
    let max = SENTINEL_TAG.len().saturating_sub(1).min(bytes.len());
    (1..=max)
        .rev()
        .find(|length| bytes.ends_with(&SENTINEL_TAG[..*length]))
        .unwrap_or(0)
}

fn new_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 命令 + 哨兵。命令用 `eval` 包住：写错引号或语法不完整时只让 eval 报错，
/// 后面的哨兵仍然会打印，桥不会因此永远等不到边界。
///
/// stdin 在 `eval` 这一层接到 FIFO（远端不支持 mkfifo 时退回 `/dev/null`），
/// 因此整条命令都拿得到输入通道，而 shell 自己的命令流不受影响；命令内部自己的
/// 重定向（`< file`、heredoc、管道）照旧优先。
fn command_payload(command: &str, nonce: &str, fifo: Option<&str>) -> String {
    let redirect = match fifo {
        Some(path) => format!(" < {}", shell_quote(path)),
        None => " < /dev/null".to_string(),
    };
    format!(
        "eval {quoted}{redirect}\n{sentinel}",
        quoted = shell_quote(command.trim_end()),
        sentinel = sentinel_line(nonce)
    )
}

/// 初始化命令：建输入 FIFO 与 pid 文件、装 INT/EXIT 陷阱，最后打印哨兵拿初始目录与退出码。
/// 所有失败都静默（信息留给 FIFO 探测与工具错误），不能污染屏幕。
fn init_payload(nonce: &str, fifo: &FifoPaths) -> String {
    let base = shell_quote(&fifo.base);
    format!(
        "__MCP_TMP={base}\n\
rm -f \"$__MCP_TMP.in\" \"$__MCP_TMP.pid\" 2>/dev/null\n\
echo $$ > \"$__MCP_TMP.pid\" 2>/dev/null\n\
mkfifo -m 600 \"$__MCP_TMP.in\" 2>/dev/null\n\
trap ':' INT\n\
trap 'rm -f \"$__MCP_TMP.in\" \"$__MCP_TMP.pid\"' EXIT\n\
{sentinel}",
        sentinel = sentinel_line(nonce)
    )
}

/// 结束哨兵行：`\x01MCPEND\x01<nonce>\x01<exit>\x01<pwd>\x01\n`。
/// 参数必须用双引号，单引号会让远端 shell 不展开 `$?` 与 `$PWD`。
fn sentinel_line(nonce: &str) -> String {
    format!("printf '\\001MCPEND\\001{nonce}\\001%s\\001%s\\001\\n' \"$?\" \"$PWD\"\n")
}

/// 单引号包裹并按 POSIX shell 规则转义内部的单引号。
fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// 有界行缓冲：每个流只保留最近 `max_lines` 行，同时给出单调递增的行号。
/// 溢出的最旧行在移除内存之前追加到落盘文件，顺序与远端输出一致。
struct OutputBuffer {
    lines: VecDeque<Line>,
    next_seq: u64,
    partial: Vec<u8>,
    max_lines: usize,
    spill: SpillWriter,
}

struct Line {
    seq: u64,
    text: String,
}

impl OutputBuffer {
    fn new(max_lines: usize, spill: SpillWriter) -> Self {
        Self {
            lines: VecDeque::new(),
            next_seq: 0,
            partial: Vec::new(),
            // 配置层保证 >= 1；这里再兜底一次，避免异常值让内存无界增长。
            max_lines: max_lines.max(1),
            spill,
        }
    }

    /// 落盘累计失败次数。
    fn spill_failures(&self) -> u64 {
        self.spill.failures()
    }

    /// 落盘最后一次失败说明。
    fn spill_error(&self) -> Option<&str> {
        self.spill.last_error()
    }

    /// 落盘文件路径（测试与排查用）。
    #[cfg(test)]
    fn spill_path(&self) -> &std::path::Path {
        self.spill.path()
    }

    /// 当前内存里的行数（测试用）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.lines.len()
    }

    fn next_seq(&self) -> u64 {
        self.next_seq
    }

    fn push_bytes(&mut self, data: &[u8]) {
        let mut start = 0;
        for index in 0..data.len() {
            if data[index] != b'\n' {
                continue;
            }
            self.partial.extend_from_slice(&data[start..=index]);
            let line = std::mem::take(&mut self.partial);
            self.commit(&line);
            start = index + 1;
        }
        self.partial.extend_from_slice(&data[start..]);
    }

    /// 把没有换行结尾的尾巴也当成一行交付（命令帧到达时用）。
    fn flush_partial(&mut self) {
        if self.partial.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.partial);
        self.commit(&line);
    }

    fn commit(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.lines.push_back(Line {
            seq: self.next_seq,
            text,
        });
        self.next_seq += 1;
        while self.lines.len() > self.max_lines {
            let Some(oldest) = self.lines.pop_front() else {
                break;
            };
            crate::scrollback::write_line_blocking(&mut self.spill, oldest.seq, &oldest.text);
        }
    }

    /// 取出 `[since, until)` 行区间，附上尚未成行的尾巴；超限只截断并回报真实字节数。
    fn collect(&self, since: u64, until: u64) -> StreamOutput {
        let mut text = String::new();
        let mut bytes = 0usize;
        let mut truncated = self
            .lines
            .front()
            .map(|line| line.seq > since)
            .unwrap_or(false);
        for line in self
            .lines
            .iter()
            .filter(|line| line.seq >= since && line.seq < until)
        {
            bytes = bytes.saturating_add(line.text.len());
            append_limited(&mut text, &line.text, &mut truncated);
        }
        if !self.partial.is_empty() {
            bytes = bytes.saturating_add(self.partial.len());
            let tail = String::from_utf8_lossy(&self.partial);
            append_limited(&mut text, &tail, &mut truncated);
        }
        StreamOutput {
            text,
            bytes,
            truncated,
        }
    }
}

fn append_limited(text: &mut String, piece: &str, truncated: &mut bool) {
    if text.len() >= MAX_STREAM_BYTES {
        *truncated = true;
        return;
    }
    let room = MAX_STREAM_BYTES - text.len();
    if piece.len() <= room {
        text.push_str(piece);
        return;
    }
    let mut end = room;
    while end > 0 && !piece.is_char_boundary(end) {
        end -= 1;
    }
    text.push_str(&piece[..end]);
    *truncated = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_is_recognized_across_chunks_with_exit_and_pwd() {
        let nonce = "abc123";
        let mut shared = Shared::new();
        shared.active_nonce = Some(nonce.to_string());
        let frame = format!("\x01MCPEND\x01{nonce}\x017\x01/home/user\x01\n");
        let bytes = format!("hello\n{frame}");
        let split = bytes.len() - 4;
        let mut pending = Vec::new();
        let mut events = Vec::new();

        feed_stdout(
            &mut shared,
            &mut pending,
            &bytes.as_bytes()[..split],
            &mut events,
        );
        assert!(events.is_empty());
        feed_stdout(
            &mut shared,
            &mut pending,
            &bytes.as_bytes()[split..],
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(shared.pwd.as_deref(), Some("/home/user"));
        assert_eq!(shared.last_exit_code, Some(7));
        assert_eq!(shared.state, TerminalState::Idle);
        let output = shared.stdout.collect(0, shared.stdout.next_seq());
        assert_eq!(output.text, "hello\n");
        assert_eq!(output.bytes, 6);
    }

    #[test]
    fn foreign_sentinel_like_output_is_kept_as_data() {
        let mut shared = Shared::new();
        shared.active_nonce = Some("expected".to_string());
        let mut pending = Vec::new();
        let mut events = Vec::new();
        // 输出的下一行恰好长得像哨兵，但 nonce 不匹配：必须当普通数据。
        feed_stdout(
            &mut shared,
            &mut pending,
            b"x\x01MCPEND\x01other\x010\x01/tmp\x01\nafter\n",
            &mut events,
        );
        assert!(events.is_empty());
        assert_eq!(shared.pwd, None);
        let output = shared.stdout.collect(0, shared.stdout.next_seq());
        assert!(output.text.contains("other"));
        assert!(output.text.contains("/tmp"));
    }

    #[test]
    fn partial_marker_stays_out_of_delivered_output() {
        let mut shared = Shared::new();
        let mut pending = Vec::new();
        let mut events = Vec::new();
        feed_stdout(
            &mut shared,
            &mut pending,
            b"before\n\x01MCPEND\x01ab",
            &mut events,
        );
        let output = shared.stdout.collect(0, shared.stdout.next_seq());
        assert_eq!(output.text, "before\n");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("echo 'hi'"), "'echo '\\''hi'\\'''");
    }

    #[test]
    fn payload_wraps_command_and_appends_sentinel() {
        let payload = command_payload("cd /tmp && pwd", "n0nce", Some("/tmp/x.in"));
        assert!(payload.starts_with("eval 'cd /tmp && pwd' < '/tmp/x.in'\n"));
        assert!(payload.contains("\\001MCPEND\\001n0nce\\001"));
        assert!(payload.ends_with("\n"));
    }

    #[test]
    fn payload_without_fifo_falls_back_to_dev_null() {
        // 远端没有 mkfifo 时命令仍然不能碰命令流（shell 的 stdin）。
        let payload = command_payload("cat", "n0nce", None);
        assert!(payload.starts_with("eval 'cat' < /dev/null\n"));
    }

    #[test]
    fn init_payload_creates_fifo_and_pid_file() {
        let fifo = FifoPaths::new("abc");
        let payload = init_payload("n0nce", &fifo);
        assert!(payload.contains("mkfifo -m 600 \"$__MCP_TMP.in\""));
        assert!(payload.contains("echo $$ > \"$__MCP_TMP.pid\""));
        assert!(payload.contains("trap ':' INT"));
        assert!(payload.ends_with(&sentinel_line("n0nce")));
    }

    #[test]
    fn sudo_prompt_is_detected_across_chunks_without_false_positives() {
        let mut scanner = PromptScanner::new(true);
        scanner.push(b"[sudo] passw");
        assert!(!scanner.matches(), "提示被拆开时不能提前匹配");
        scanner.push(b"ord for bridge: ");
        assert!(scanner.matches());

        let mut scanner = PromptScanner::new(true);
        scanner.push(b"normal output\nPassword: ");
        assert!(scanner.matches());

        let mut disabled = PromptScanner::new(false);
        disabled.push(b"[sudo] password for bridge: ");
        assert!(!disabled.matches(), "没配口令时不做匹配");
    }

    #[test]
    fn sudo_injection_only_targets_sudo_only_commands() {
        assert!(sudo_only_command("sudo -S id"));
        assert!(sudo_only_command("sudo -k; sudo -S id"));
        assert!(sudo_only_command("/usr/bin/sudo -S id"));
        assert!(sudo_only_command("sudo id 2>&1"));
        assert!(!sudo_only_command("echo '[sudo] password for x'"));
        assert!(!sudo_only_command("printf 'password:'"));
        assert!(!sudo_only_command("grep -n sudo /var/log/auth.log"));
        assert!(!sudo_only_command("cd /tmp && sudo -S id"));
        assert!(!sudo_only_command(
            "sudo echo '[sudo] password for x:'; cat"
        ));
        assert!(!sudo_only_command("echo $(sudo id)"));
        assert!(!sudo_only_command("sudo id; cat"));
    }

    fn test_buffer(max_lines: usize) -> OutputBuffer {
        let dir = std::env::temp_dir().join("ssh-bridge-terminal-unit-unused");
        OutputBuffer::new(
            max_lines,
            SpillWriter::new(&dir, "unit-host", "main", "stdout"),
        )
    }

    #[test]
    fn buffer_truncates_but_reports_real_total() {
        let mut buffer = test_buffer(10_000);
        buffer.push_bytes(b"abcdefgh\n");
        let collected = buffer.collect(0, buffer.next_seq());
        assert_eq!(collected.text, "abcdefgh\n");
        assert_eq!(collected.bytes, 9);
        assert!(!collected.truncated);

        let mut limited = test_buffer(10_000);
        limited.push_bytes(&vec![b'x'; MAX_STREAM_BYTES + 10]);
        limited.push_bytes(b"\n");
        let collected = limited.collect(0, limited.next_seq());
        assert!(collected.truncated);
        assert_eq!(collected.bytes, MAX_STREAM_BYTES + 11);
    }

    #[test]
    fn ring_spills_oldest_lines_in_order_and_bounds_memory() {
        let dir =
            std::env::temp_dir().join(format!("ssh-bridge-ring-{}", uuid::Uuid::new_v4().simple()));
        let mut buffer =
            OutputBuffer::new(5, SpillWriter::new(&dir, "unit-host", "main", "stdout"));
        for index in 0..8 {
            let line = format!("line{index}\n");
            buffer.push_bytes(line.as_bytes());
        }
        assert_eq!(buffer.len(), 5, "内存行数不得超过上限");
        assert_eq!(buffer.spill_failures(), 0);
        let spilled = std::fs::read_to_string(buffer.spill_path()).expect("落盘文件应可读");
        assert_eq!(
            spilled, "0\tline0\n1\tline1\n2\tline2\n",
            "最旧的三行按序先落盘"
        );
        // 内存里剩下的行 seq 连续，内容与落盘顺序吻合。
        let collected = buffer.collect(3, buffer.next_seq());
        assert_eq!(collected.text, "line3\nline4\nline5\nline6\nline7\n");
        assert!(!collected.truncated);
        assert_eq!(buffer.next_seq(), 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_pattern_only_scans_lines_after_start_cursor() {
        let mut screen = ScreenBuffer::new();
        screen.push_bytes(b"OLD READY\n");
        let start = screen.total_lines();
        screen.push_bytes(b"NEW READY\n");
        let regex = Regex::new("READY").expect("regex 可编译");
        let mut scanned = start;
        let hit = find_match(&screen, &mut scanned, start, &regex).expect("新增行应命中");
        assert_eq!(hit.line, 2);
        assert_eq!(hit.text, "NEW READY");
        assert_eq!(scanned, 2);
    }

    #[test]
    fn wait_pattern_rechecks_growing_current_line_but_not_old_lines() {
        let mut screen = ScreenBuffer::new();
        screen.push_bytes(b"READY\n");
        let start = screen.total_lines();
        let regex = Regex::new("READY").expect("regex 可编译");
        let mut scanned = start;
        assert!(
            find_match(&screen, &mut scanned, start, &regex).is_none(),
            "调用前已有的行不算命中"
        );
        screen.push_bytes(b"partial...");
        assert!(
            find_match(&screen, &mut scanned, start, &regex).is_none(),
            "尚未完成的当前行不命中也不推进扫描位置"
        );
        screen.push_bytes(b"READY");
        let hit = find_match(&screen, &mut scanned, start, &regex).expect("当前行增长后应命中");
        assert_eq!(hit.line, 2);
        assert_eq!(hit.text, "partial...READY");
    }

    #[test]
    fn terminal_id_validation_rejects_path_characters() {
        assert!(validate_terminal_id("term_02").is_ok());
        assert!(validate_terminal_id("build-1").is_ok());
        assert!(validate_terminal_id("../etc").is_err());
        assert!(validate_terminal_id("").is_err());
        assert!(validate_terminal_id(&"a".repeat(33)).is_err());
    }

    #[test]
    fn observer_feed_cursor_only_counts_committed_lines() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        lock_shared(&shared).screen.push_bytes(b"a\nb\nc");
        let feed = ObserverFeed {
            host: "u@h:1".to_string(),
            terminal: "main".to_string(),
            label: None,
            is_default: true,
            shared: shared.clone(),
        };

        let snapshot = feed.snapshot(100);
        assert_eq!(snapshot.cursor, 2, "c 尚未换行，cursor 只到 b");
        assert_eq!(snapshot.lines, ["a", "b", "c"]);
        assert!(snapshot.partial);

        let delta = feed.delta_since(2, 0);
        assert_eq!(delta.cursor, 2, "只有未结束的当前行时 cursor 不前进");
        assert_eq!(delta.lines, ["c"]);
        assert!(delta.partial);

        lock_shared(&shared).screen.push_bytes(b"\nd\n");
        let delta = feed.delta_since(2, 0);
        assert_eq!(delta.cursor, 4);
        assert_eq!(delta.lines, ["c", "d"], "补发完成后的 c 与新的 d");
        assert!(!delta.partial);
    }

    fn test_feed(shared: &Arc<StdMutex<Shared>>) -> ObserverFeed {
        ObserverFeed {
            host: "u@h:1".to_string(),
            terminal: "main".to_string(),
            label: None,
            is_default: true,
            shared: shared.clone(),
        }
    }

    #[test]
    fn takeover_reports_locked_state_and_release_restores_real_state() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        assert_eq!(feed.state(), "IDLE");
        assert!(!feed.locked_by_human());

        feed.takeover().expect("接管空闲终端");
        assert!(feed.locked_by_human());
        assert_eq!(feed.state(), LOCKED_BY_HUMAN_STATE);

        // 接管期间底层命令结束（RUNNING → IDLE），对外状态仍是 LOCKED_BY_HUMAN。
        {
            let mut shared = lock_shared(&shared);
            shared.state = TerminalState::Running;
            shared.bump();
        }
        assert_eq!(feed.state(), LOCKED_BY_HUMAN_STATE);
        {
            let mut shared = lock_shared(&shared);
            shared.state = TerminalState::Idle;
            shared.bump();
        }
        assert_eq!(feed.state(), LOCKED_BY_HUMAN_STATE);

        feed.release().expect("交还");
        assert!(!feed.locked_by_human());
        assert_eq!(feed.state(), "IDLE");
    }

    #[test]
    fn human_input_requires_takeover_and_a_running_command() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("创建测试运行时");

        let error = runtime
            .block_on(feed.human_input("y\n"))
            .expect_err("未接管时必须拒绝人类输入");
        assert!(error.contains("未被人类接管"), "{error}");

        feed.takeover().expect("接管空闲终端");
        let error = runtime
            .block_on(feed.human_input("y\n"))
            .expect_err("IDLE 终端没有输入通道");
        assert!(error.contains("没有运行中的命令"), "{error}");
        assert!(error.contains("main"), "{error}");

        lock_shared(&shared).alive = false;
        let error = feed.takeover().expect_err("远端 shell 已退出时不能接管");
        assert!(error.contains("不可用"), "{error}");
    }

    #[test]
    fn command_blocks_track_lifecycle_and_line_membership() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("echo hi", start, Some("/tmp".to_string()));
            assert!(state.blocks_since(0).is_empty(), "写入成功前不可见");
            state.commit_block(id);
            state.screen.push_bytes(b"hi\n");
        }
        let snapshot = feed.snapshot(100);
        assert_eq!(snapshot.blocks.len(), 1);
        assert_eq!(snapshot.blocks[0].status, "running");
        assert_eq!(snapshot.blocks[0].command, "echo hi");
        assert_eq!(snapshot.blocks[0].pwd.as_deref(), Some("/tmp"));
        assert_eq!(snapshot.line_blocks, vec![Some(1)]);
        assert!(snapshot.blocks_cursor > 0);

        {
            let mut state = lock_shared(&shared);
            state.finish_block(Some(7));
        }
        let delta = feed.delta_since(snapshot.cursor, snapshot.blocks_cursor);
        assert_eq!(delta.blocks.len(), 1);
        assert_eq!(delta.blocks[0].status, "failed");
        assert_eq!(delta.blocks[0].exit_code, Some(7));
        assert_eq!(delta.blocks[0].end_seq, Some(1));
        assert!(delta.blocks[0].duration_ms.is_some());
        assert!(delta.lines.is_empty(), "哨兵帧不产生可见行");

        let repeat = feed.delta_since(snapshot.cursor, delta.blocks_cursor);
        assert!(repeat.blocks.is_empty(), "同一段游标不重复下发");
    }

    #[test]
    fn incomplete_block_marks_terminal_close_and_timeout_keeps_running() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("sleep 10", start, None);
            state.commit_block(id);
        }
        // 模型侧超时只是不再等待，不调用 finish_block：段仍是 running。
        let snapshot = feed.snapshot(100);
        assert_eq!(snapshot.blocks[0].status, "running");
        {
            let mut state = lock_shared(&shared);
            state.incomplete_block();
        }
        let delta = feed.delta_since(snapshot.cursor, snapshot.blocks_cursor);
        let updated = delta.blocks.last().expect("应下发更新后的命令段");
        assert_eq!(updated.status, "incomplete");
        assert!(updated.exit_code.is_none());
    }

    #[test]
    fn aborted_block_leaves_no_ghost_and_blocks_are_bounded() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        {
            let mut state = lock_shared(&shared);
            let id = state.prepare_block("never sent", 0, None);
            state.abort_block(id);
            assert!(state.blocks.is_empty());
            assert!(state.blocks_since(0).is_empty());
        }
        for index in 0..(MAX_RETAINED_BLOCKS + 5) {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block(&format!("cmd {index}"), start, None);
            state.commit_block(id);
            state.finish_block(Some(0));
        }
        let feed = test_feed(&shared);
        let snapshot = feed.snapshot(100);
        assert_eq!(snapshot.blocks.len(), MAX_RETAINED_BLOCKS);
        assert_eq!(snapshot.blocks[0].command, "cmd 5");
    }

    #[test]
    fn hidden_block_withholds_its_lines_until_commit() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        lock_shared(&shared).screen.push_bytes(b"before\n");
        let id = {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("echo race", start, None);
            // 模拟读任务抢在 commit_block 前收到输出与哨兵。
            state.screen.push_bytes(b"early\n");
            state.finish_block(Some(0));
            id
        };
        let before = feed.snapshot(100);
        assert_eq!(before.lines, ["before"], "不可见段产生的行必须扣住");
        assert_eq!(before.line_blocks, vec![None]);
        assert!(before.blocks.is_empty());
        assert_eq!(before.cursor, 1);
        lock_shared(&shared).commit_block(id);
        // 已订阅客户端从提交前的游标继续取增量：被扣住的行与命令段一起补发。
        let delta = feed.delta_since(before.cursor, before.blocks_cursor);
        assert_eq!(delta.lines, ["early"]);
        assert_eq!(delta.line_blocks, vec![Some(1)]);
        assert_eq!(delta.blocks.len(), 1);
        assert_eq!(delta.blocks[0].status, "ok");
        // 提交后的新快照能看到完整行。
        let after = feed.snapshot(100);
        assert_eq!(after.lines, ["before", "early"]);
        assert_eq!(after.line_blocks, vec![None, Some(1)]);
    }

    #[test]
    fn delta_carries_lines_runs_and_blocks_aligned() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        let initial = feed.snapshot(100);
        let id = {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("echo style", start, None);
            state.commit_block(id);
            id
        };
        assert_eq!(id, 1);
        {
            let mut state = lock_shared(&shared);
            state.screen.push_bytes(b"ok ");
            state.screen.push_bytes_from(b"bad\n", StreamSource::Stderr);
            state.finish_block(Some(0));
        }
        let delta = feed.delta_since(initial.cursor, initial.blocks_cursor);
        assert_eq!(delta.lines, ["ok bad"]);
        assert_eq!(delta.line_blocks, vec![Some(1)]);
        assert_eq!(delta.blocks.len(), 1);
        assert_eq!(delta.blocks[0].status, "ok");
        let runs = delta.runs[0].as_ref().expect("stderr 行必须带 runs");
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 6);
        assert!(runs.iter().any(|run| run.src == StreamSource::Stderr));
    }

    #[test]
    fn timeout_keeps_running_until_a_late_sentinel_updates_the_block() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        let id = {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("sleep 10", start, None);
            state.commit_block(id);
            id
        };
        // 模型侧超时只返回 timed_out，不调用 finish_block，段仍是 running。
        let running = feed.snapshot(100);
        assert_eq!(running.blocks[0].status, "running");
        // 哨兵晚到：段在同一修订游标之后更新为成功。
        lock_shared(&shared).finish_block(Some(0));
        let delta = feed.delta_since(running.cursor, running.blocks_cursor);
        let updated = delta
            .blocks
            .iter()
            .find(|block| block.id == id)
            .expect("应下发更新后的命令段");
        assert_eq!(updated.status, "ok");
        assert_eq!(updated.exit_code, Some(0));
    }

    #[test]
    fn snapshot_blocks_exclude_finished_blocks_without_visible_lines() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        // 块 1 只有一行（seq=1）；随后再输出到满缓冲，快照窗口从 seq=2 开始。
        {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("echo old", start, None);
            state.commit_block(id);
            state.screen.push_bytes(b"old\n");
            state.finish_block(Some(0));
        }
        {
            let mut state = lock_shared(&shared);
            for index in 2..=(crate::screen::MAX_SCREEN_LINES + 100) {
                state
                    .screen
                    .push_bytes(format!("line {index}\n").as_bytes());
            }
        }
        let snapshot = feed.snapshot(crate::screen::MAX_SCREEN_LINES);
        assert_eq!(
            snapshot.blocks.len(),
            0,
            "已无任何保留行的已结束段不应出现在快照里"
        );
        assert!(snapshot.line_blocks.iter().all(Option::is_none));
    }

    #[test]
    fn clear_screen_drops_finished_blocks_from_snapshot_but_keeps_running() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let a = state.prepare_block("echo old", start, None);
            state.commit_block(a);
            state.screen.push_bytes(b"old\n");
            state.finish_block(Some(0));
            let start = state.screen.total_lines();
            let b = state.prepare_block("sleep 5", start, None);
            state.commit_block(b);
            state.screen.push_bytes(b"\x1b[2J");
        }
        let snapshot = feed.snapshot(100);
        assert!(snapshot.lines.is_empty());
        assert_eq!(snapshot.blocks.len(), 1);
        assert_eq!(snapshot.blocks[0].status, "running");
    }

    #[test]
    fn lines_before_the_first_block_have_no_block_id() {
        let shared = Arc::new(StdMutex::new(Shared::new()));
        let feed = test_feed(&shared);
        lock_shared(&shared).screen.push_bytes(b"before\n");
        {
            let mut state = lock_shared(&shared);
            let start = state.screen.total_lines();
            let id = state.prepare_block("echo after", start, None);
            state.commit_block(id);
            state.screen.push_bytes(b"after\n");
            state.finish_block(Some(0));
        }
        let snapshot = feed.snapshot(100);
        assert_eq!(snapshot.lines, ["before", "after"]);
        assert_eq!(snapshot.line_blocks, vec![None, Some(1)]);
    }

    #[tokio::test]
    async fn spawn_registers_connecting_terminal_immediately_and_cleans_up_on_cancel() {
        use crate::known_hosts::HostKeyPolicy;

        // 一个接受 TCP 连接但不发 SSH banner 的本地端口，让建连停在等待握手处。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地端口");
        let port = listener.local_addr().expect("读取本地端口").port();
        let hold = tokio::spawn(async move {
            let Ok((_stream, _)) = listener.accept().await else {
                return;
            };
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let target = Target {
            user: "tester".to_string(),
            host: "127.0.0.1".to_string(),
            port,
            identity_files: Vec::new(),
            alias: "loopback".to_string(),
        };
        let temp = std::env::temp_dir();
        let pool = TerminalPool::new(
            SshPool::new(
                HostKeyPolicy::Tofu,
                temp.join(format!("ssh-bridge-known-hosts-{}", new_nonce())),
            ),
            ScrollbackSettings {
                max_lines: 10,
                spill_dir: temp.join(format!("ssh-bridge-spill-{}", new_nonce())),
            },
        );
        let observer = pool.observer();
        let create = {
            let pool = pool.clone();
            let target = target.clone();
            tokio::spawn(async move {
                pool.create(
                    &target,
                    Some("builder".to_string()),
                    Some("term_02".to_string()),
                )
                .await
            })
        };

        let feed = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(feed) = observer
                    .list()
                    .into_iter()
                    .find(|feed| feed.info().terminal == "term_02")
                {
                    break feed;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "建连尚未完成时观察页就应已登记 CONNECTING 终端"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        assert_eq!(feed.info().label.as_deref(), Some("builder"));
        assert_eq!(feed.state(), "CONNECTING");
        let error = feed.takeover().expect_err("连接中的终端不允许接管");
        assert!(
            error.contains("连接中"),
            "拒绝文案应说明终端仍在连接：{error}"
        );

        create.abort();
        let _ = create.await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !observer.list().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "创建任务被取消后观察页应移除占位终端"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        hold.abort();
        let _ = hold.await;
    }
}
