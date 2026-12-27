//! MCP 工具面：标准输入输出上的 JSON-RPC 服务。
//!
//! 当前暴露六个工具：`terminal_exec`（执行）、`terminal`（创建 / 列出 / 关闭终端）、
//! `terminal_screen`（读取可见屏幕）、`terminal_wait`（在服务端等待条件成立）、
//! `terminal_input`（向运行中的命令发输入或控制键）与 `transfer`
//! （经 SFTP 批量上传 / 下载并核对两端 sha256）。
//! 命令失败、超时与截断都以结果字段表达，只有请求本身不成立时才返回工具错误。
//!
//! 每次工具调用结束后追加一行 JSON 审计（位置见 [`crate::audit`]）；被策略拒绝的
//! 调用同样留痕。审计写入失败不会改变工具结果，只在结果里附加 `audit_warning` 与
//! `audit_write_failures`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::transport::stdio;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::audit::{AuditLog, AuditRecord, TransferAuditEntry};
use crate::config::{SshConfigStore, default_config_path};
use crate::error::ToolError;
use crate::known_hosts::{HostKeyPolicy, default_path};
use crate::policy::{self, Decision, PolicyConfig, PolicyMode};
use crate::scrollback::ScrollbackSettings;
use crate::ssh::SshPool;
use crate::terminal::{
    ControlKey, DEFAULT_QUIET_MS, DEFAULT_SCREEN_LINES, DEFAULT_WAIT_TIMEOUT_MS, InputRequest,
    MAX_INPUT_BYTES, MAX_INPUT_KEYS, MAX_QUIET_MS, MAX_SCREEN_LINES_RETURN, MAX_TIMEOUT_MS,
    MAX_WAIT_TIMEOUT_MS, TerminalInfo, TerminalPool, WaitCondition, WaitRequest,
};
use crate::transfer::TransferParams;
use crate::web::{self, WebConfig};

/// `terminal_exec` 的参数。`deny_unknown_fields` 让未知字段在进入 handler 前就被拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("additionalProperties" = false))]
struct TerminalExecParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 目标终端 id；省略时落到该主机的默认终端 `main`。
    terminal: Option<String>,
    /// 原样交给远端 bash 的命令。
    command: String,
    /// 等待上限（毫秒）。默认 5000，传更大值会被截断并在结果里回报。
    #[schemars(range(min = 1))]
    timeout_ms: Option<u64>,
}

/// `terminal` 的操作类型；其它值在反序列化阶段就被拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum TerminalOp {
    /// 派生一个新终端。
    Create,
    /// 列出该主机的活动终端。
    List,
    /// 关闭一个派生终端（默认终端不可关闭）。
    Close,
}

/// `terminal` 的参数。`terminal` 在 create 时是可选的自定义 id，在 close 时必填。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("additionalProperties" = false))]
struct TerminalParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 操作：create | list | close。
    op: TerminalOp,
    /// 业务标签，仅 create 接受。
    label: Option<String>,
    /// 终端 id：create 时可指定，close 时必填。
    terminal: Option<String>,
}

/// `terminal_screen` 的参数：读取可见屏幕的末尾或增量。
/// 严格的 `deny_unknown_fields` 让未知字段在进入 handler 前就被拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("additionalProperties" = false))]
struct TerminalScreenParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 目标终端 id；省略时读该主机的默认终端 `main`。
    terminal: Option<String>,
    /// 只返回序号大于该值的行；省略时返回末尾 `lines` 行。
    #[schemars(range(min = 0))]
    since_cursor: Option<u64>,
    /// 末尾返回的行数，默认 100，上限 1000；给 since_cursor 时忽略。
    #[schemars(range(min = 1, max = 1000))]
    lines: Option<usize>,
}

/// `terminal_wait` 的等待条件；其它值在反序列化阶段就被拒绝。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum WaitKind {
    /// 调用之后新增的屏幕行命中 `arg`（Rust regex）。
    Pattern,
    /// 当前 RUNNING 的命令结束，终端回到 IDLE。
    Exit,
    /// 终端 IDLE，且连续 `quiet_ms` 无新输出。
    Idle,
}

/// `terminal_wait` 的参数：在服务端等待，不占模型轮次。
/// 严格的 `deny_unknown_fields` 让未知字段在进入 handler 前就被拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("additionalProperties" = false))]
struct TerminalWaitParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 目标终端 id；省略时落到该主机的默认终端 `main`。
    terminal: Option<String>,
    /// 等待条件：pattern | exit | idle。
    kind: WaitKind,
    /// `kind=pattern` 的匹配表达式（Rust regex 语法），必填；exit / idle 不接受。
    arg: Option<String>,
    /// `kind=idle` 的静默窗口（毫秒），默认 500，上限 5000；超出只截断并回报。
    #[schemars(range(min = 0, max = 5000))]
    quiet_ms: Option<u64>,
    /// 等待上限（毫秒），默认 30000，上限 120000；超出只截断并回报。
    #[schemars(range(min = 1))]
    timeout_ms: Option<u64>,
}

/// `terminal_input` 支持的控制键；其它值在反序列化阶段就被拒绝。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(inline)]
enum InputKey {
    /// 向当前命令的进程组发 SIGINT，命令中断后终端回到 IDLE。
    CtrlC,
    /// 关闭当前命令的 stdin，让远端读到 EOF。
    CtrlD,
}

impl InputKey {
    fn to_control(self) -> ControlKey {
        match self {
            Self::CtrlC => ControlKey::CtrlC,
            Self::CtrlD => ControlKey::CtrlD,
        }
    }
}

/// `terminal_input` 的参数：`data` 与 `keys` 严格互斥（schema 用 oneOf 表达）。
/// 输入只写给正在运行的命令，不排队、也不会变成下一条命令。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend(
    "additionalProperties" = false,
    "oneOf" = [{ "required": ["data"] }, { "required": ["keys"] }]
))]
struct TerminalInputParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 目标终端 id；省略时落到该主机的默认终端 `main`。
    terminal: Option<String>,
    /// 原样写入当前命令 stdin 的文本（不追加换行），上限 65536 字节；与 keys 互斥。
    data: Option<String>,
    /// 按顺序执行的控制键：ctrl-c | ctrl-d，最多 8 个；与 data 互斥。
    #[schemars(length(min = 1, max = 8))]
    keys: Option<Vec<InputKey>>,
}

#[derive(Clone)]
struct SshBridge {
    terminals: TerminalPool,
    /// 与终端池共享同一个连接池；`transfer` 在池化连接上另开一条 SFTP 通道。
    ssh: SshPool,
    /// `~/.ssh/config` 带变更检测：文件改了，下一次解析自动重读，不需要重启。
    config: Arc<SshConfigStore>,
    /// 策略配置在启动时加载一次；加载失败会保存错误，让每次 `terminal_exec`
    /// 返回 `bad_input`，而不是悄悄退回默认策略。
    policy: Arc<Result<PolicyConfig, String>>,
    /// 每次工具调用追加一行的审计日志。模型没有任何写入通道，只能间接触发追加。
    audit: Arc<AuditLog>,
}

/// 一次工具调用里与审计有关的入参快照（与连接、策略无关）。
struct AuditCall {
    tool: &'static str,
    host: Option<String>,
    terminal: Option<String>,
    command: Option<String>,
}

#[tool_router]
impl SshBridge {
    #[tool(
        name = "terminal_exec",
        description = "在一台主机的常驻终端上执行一条命令。host 可为别名或 user@host:port；terminal 省略时落到默认终端 main；command 原样交给远端 bash；timeout_ms 默认与上限均为 5000，超出只截断并回报。命令在发往远端前会按 shell 结构（; && || |、子 shell、命令替换）拆成原子命令做策略校验：命中内置红线或配置的黑/白名单时返回 policy_denied（带 rule 与命中的原子命令），请求不建连、不建终端、不执行；白名单模式还会校验路径沙箱，黑名单模式不做路径沙箱检查并在结果里写明。cwd、环境变量与退出码跨调用保留；stdout 与 stderr 分开，退出码、超时、截断都是数据而非工具错误。超时只表示桥停止等待，不表示命令已终止，此时 state 为 RUNNING。该主机连接被对端关闭（sshd 重启、网络中断、keepalive 超限）时，桥会在同一次调用内按 100/300/900ms 退避重连（最多 4 次尝试、5 秒总预算），并丢弃该主机旧终端：命令尚未发出时在重建的默认终端上重放一次，已经发出则返回 connect_failed 而不重放。重连成功后的本次返回带 environment_reset=true 与 warning（工作目录、导出变量、后台进程已丢失），只出现一次；重连失败返回 connect_failed 并说明已尝试重连。Keywords: ssh, exec, terminal, host, cwd, timeout, policy, reconnect, environment_reset。人类在观察页接管该终端期间（状态 LOCKED_BY_HUMAN），exec 返回 locked_by_human 且不执行；交还后下一条指令立即恢复，其他终端不受影响。"
    )]
    async fn terminal_exec(
        &self,
        Parameters(params): Parameters<TerminalExecParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host.clone();
        let call = AuditCall {
            tool: "terminal_exec",
            host: Some(host.clone()),
            terminal: params.terminal.clone(),
            command: Some(params.command.clone()),
        };
        let outcome = self.execute(params).await;
        let notice = self.reset_notice(&host).await;
        self.finish(call, started, outcome, notice).await
    }

    #[tool(
        name = "terminal",
        description = "管理一台主机上的终端池。op=create 派生新终端（可带 label 或自定义 terminal id）；op=list 列出活动终端的状态、目录、上次退出码与是否默认；op=close 关闭派生终端，默认终端 main 不可关闭。未知终端返回 unknown_terminal 并附当前活动终端清单。该主机的 SSH 连接断开并自动重连后，旧终端（含派生终端）一律作废，用旧 id 调用同样返回 unknown_terminal 与当前清单，默认终端 main 按需重建。Keywords: ssh, terminal, pool, label, list, close, reconnect"
    )]
    async fn terminal(
        &self,
        Parameters(params): Parameters<TerminalParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host.clone();
        let call = AuditCall {
            tool: "terminal",
            host: Some(host.clone()),
            terminal: params.terminal.clone(),
            command: None,
        };
        let outcome = self.manage_terminal(params).await;
        let notice = self.reset_notice(&host).await;
        self.finish(call, started, outcome, notice).await
    }

    #[tool(
        name = "terminal_screen",
        description = "读取终端可见屏幕（不是原始字节日志）：\\r 覆写、CSI/OSC 控制序列与颜色已剥离，stdout 与 stderr 按到达顺序合并。省略 since_cursor 时返回末尾 lines 行（默认 100，上限 1000），cursor 为最后返回行的序号；给 since_cursor 只返回序号更大的新增行，此时 lines 被忽略。cursor 跨调用单调递增、不重置；total_lines 是屏幕累计行数，环形缓冲溢出也不回退。已知限制：全屏 TUI 的行级光标移动未完整模拟。Keywords: ssh, terminal, screen, cursor, tail, incremental。state 也可能是 LOCKED_BY_HUMAN，另有 locked_by_human 布尔字段；人类接管期间读屏照常可用。"
    )]
    async fn terminal_screen(
        &self,
        Parameters(params): Parameters<TerminalScreenParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host.clone();
        let call = AuditCall {
            tool: "terminal_screen",
            host: Some(host.clone()),
            terminal: params.terminal.clone(),
            command: None,
        };
        let outcome = self.read_screen(params).await;
        let notice = self.reset_notice(&host).await;
        self.finish(call, started, outcome, notice).await
    }

    #[tool(
        name = "transfer",
        description = "经一条独立 SFTP 通道在本机与远端之间批量搬文件，不占用、不污染终端。参数二选一：数组形 {host, entries:[{op,local,remote,overwrite?}], overwrite?}，或扁平形 {host, op, local, remote, overwrite?}；entries 最多 32 条。op=put 本机→远端，op=get 远端→本机。local 必须是本机绝对路径，remote 必须是远端 POSIX 绝对路径。每条结果带 index/op/local_path/remote_path/ok/bytes_local/bytes_remote/bytes_match/sha256_local/sha256_remote，失败另有 error_code（not_found、exists、too_large、hash_mismatch、policy_denied、invalid_path、permission_denied、local_io、remote_io、timeout）。单条失败不影响其他条目；overall ok=true 表示所有条目都成功。overwrite 默认 false，目标已存在时该条返回 exists。上传时本机边读边算 sha256，远端再经 SFTP 读一遍计算 sha256；下载时先经 SFTP 读远端算 sha256，再落盘并算本机 sha256；两端字节数或 sha256 不一致时该条 hash_mismatch。路径沙箱来自策略配置 [transfer] 的 local_sandbox / remote_sandbox，remote_sandbox 还会并入该 host 生效的全局 sandbox；沙箱与命令策略模式无关，写了就生效，越界条目 policy_denied。大小上限来自 [transfer] 的 max_entry_bytes / max_total_bytes（默认 64 MiB / 256 MiB），超限条目 too_large 并回报实际字节数。两种形状都不匹配或混用时返回 bad_input，错误体附一条可直接复制的完整 example。Keywords: ssh, sftp, transfer, upload, download, put, get, sha256, sandbox, batch"
    )]
    async fn transfer(
        &self,
        Parameters(params): Parameters<TransferParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host().map(str::to_string);
        let call = AuditCall {
            tool: "transfer",
            host: host.clone(),
            terminal: None,
            command: None,
        };
        let outcome = self.transfer_entries(params).await;
        let notice = match &host {
            Some(host) => self.reset_notice(host).await,
            None => None,
        };
        self.finish(call, started, outcome, notice).await
    }

    #[tool(
        name = "terminal_wait",
        description = "在服务端等待一个条件成立，命中即返回，等待期间不占模型轮次。host 可为别名或 user@host:port；terminal 省略时落到默认终端 main（首次用到时惰性创建）。kind=pattern：arg 是 Rust regex，只在调用之后新增的屏幕可见行里匹配，命中返回该行的行号与文本，cursor 为命中行号；kind=exit：等当前 RUNNING 命令结束、终端回到 IDLE（本就 IDLE 时立即返回），返回 last_exit_code；kind=idle：等终端 IDLE 且连续 quiet_ms（默认 500，上限 5000）无新输出，返回当前 cursor。timeout_ms 默认 30000、上限 120000，超出只截断并通过 timeout_ms / timeout_ms_requested / timeout_capped 回报。超时是数据：timed_out=true 并返回截至当时的 cursor 与已产生的匹配情况，不是工具错误。等待不阻塞同一连接上的其他终端；同一终端同一时刻只允许一个 wait，第二个返回 bad_input。终端在等待中被关闭返回结构化错误。已知限制：Rust regex 无回溯、时间线性，但按行匹配大输出的成本随行数和行长增长；pattern 只能匹配仍留在屏幕环形缓冲（1 万行）内的新增行。Keywords: ssh, terminal, wait, pattern, exit, idle, timeout, poll。终端被人类接管期间返回 locked_by_human，不进入等待。"
    )]
    async fn terminal_wait(
        &self,
        Parameters(params): Parameters<TerminalWaitParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host.clone();
        let call = AuditCall {
            tool: "terminal_wait",
            host: Some(host.clone()),
            terminal: params.terminal.clone(),
            command: None,
        };
        let outcome = self.wait_for(params).await;
        let notice = self.reset_notice(&host).await;
        self.finish(call, started, outcome, notice).await
    }

    #[tool(
        name = "terminal_input",
        description = "向终端上正在运行的命令发送输入，用来从交互式阻塞里脱身。host 可为别名或 user@host:port；terminal 省略时落到默认终端 main。参数二选一：data 原样写入该命令的 stdin（不追加换行，可写 \"y\\n\" 这类确认），上限 65536 字节；keys 是控制键数组（ctrl-c：向命令所在进程组发 SIGINT，命令中断、终端回到 IDLE，退出码通常是 130；ctrl-d：关闭 stdin 让命令读到 EOF），按数组顺序执行，最多 8 个。输入只写给当前 RUNNING 的命令：终端 IDLE 或没有输入通道时返回 bad_input，绝不排队、也不会变成下一条命令。准备工作把该 host 的 sudo 口令经 stdin 送进命令（不进入屏幕、结果或审计）。Keywords: ssh, terminal, input, stdin, ctrl-c, interrupt, sudo。终端被人类接管期间返回 locked_by_human：人类键盘输入走观察页 WS，不经过此工具。"
    )]
    async fn terminal_input(
        &self,
        Parameters(params): Parameters<TerminalInputParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        let started = Instant::now();
        let host = params.host.clone();
        let call = AuditCall {
            tool: "terminal_input",
            host: Some(host.clone()),
            terminal: params.terminal.clone(),
            command: None,
        };
        let outcome = self.send_input(params).await;
        let notice = self.reset_notice(&host).await;
        self.finish(call, started, outcome, notice).await
    }
}

impl SshBridge {
    fn new(host_key_policy: HostKeyPolicy) -> Self {
        let config = SshConfigStore::new(default_config_path());
        let policy_path = policy::default_config_path();
        let policy = match PolicyConfig::load(&policy_path) {
            Ok(policy) => Ok(policy),
            Err(error) => {
                eprintln!("{error}；terminal_exec 将返回 bad_input");
                Err(error)
            }
        };
        let ssh = SshPool::new(host_key_policy, default_path());
        // 策略加载失败也要留下审计：此时退回默认路径 + SSH_BRIDGE_AUDIT 覆盖。
        let audit_settings = match &policy {
            Ok(policy) => policy.audit().clone(),
            Err(_) => crate::audit::AuditSettings::default().with_env(),
        };
        // 策略配置无法加载时不能退回默认保留规则去删旧审计：跳过迁移与保留清理，
        // 只保留后续审计写入的默认路径；生命周期错误已在上方输出。
        match &policy {
            Ok(policy) => {
                let report = crate::maintenance::startup_for_current(policy.audit());
                for warning in report.startup_warnings() {
                    eprintln!("维护警告：{warning}");
                }
            }
            Err(_) => {
                eprintln!("维护警告：策略配置无法加载，跳过启动迁移与审计保留清理");
            }
        }
        let scrollback = match &policy {
            Ok(policy) => policy.scrollback().clone(),
            Err(_) => ScrollbackSettings::default(),
        }
        .with_env();
        Self {
            terminals: TerminalPool::new(ssh.clone(), scrollback),
            ssh,
            config: Arc::new(config),
            policy: Arc::new(policy),
            audit: Arc::new(AuditLog::new(audit_settings)),
        }
    }

    /// 收尾：把结果/错误体按需附加重置提醒，追加一行审计，再转成 MCP 返回。
    /// 审计写入失败只往结果里加 `audit_warning` 与累计计数，不改变成功/失败。
    async fn finish(
        &self,
        call: AuditCall,
        started: Instant,
        outcome: Result<Value, ToolError>,
        notice: Option<String>,
    ) -> Result<CallToolResult, CallToolResult> {
        let duration_ms = started.elapsed().as_millis() as u64;
        let failed = outcome.is_err();
        let payload = match outcome {
            Ok(value) => attach_notice(value, notice),
            Err(error) => attach_notice(error.payload(), notice),
        };
        let result_bytes = serde_json::to_vec(&payload)
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0);

        let mut record = AuditRecord::new(call.tool);
        record.host = call.host;
        record.terminal = call.terminal.or_else(|| payload_str(&payload, "terminal"));
        record.command = call.command;
        record.ok = payload
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(!failed);
        record.error_code = if failed {
            payload_str(&payload, "code")
        } else {
            None
        };
        record.policy_rule = policy_rule_of(&payload);
        record.policy_mode = payload
            .get("policy")
            .and_then(|policy| policy.get("mode"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| match self.policy.as_ref() {
                Ok(policy) => Some(policy.summary().mode.as_str().to_string()),
                Err(_) => None,
            });
        record.timed_out = payload.get("timed_out").and_then(Value::as_bool);
        record.truncated = payload.get("truncated").and_then(Value::as_bool);
        record.connection = payload_str(&payload, "connection");
        record.state = payload_str(&payload, "state");
        record.result_bytes = result_bytes;
        record.duration_ms = duration_ms;
        if call.tool == "transfer" {
            let (count, entries) = transfer_audit(&payload);
            record.transfer_entry_count = count;
            record.transfer_entries = entries;
        }

        // 审计写入是同步文件 IO：放到阻塞线程池，慢磁盘不占住异步工作线程。
        let audit_for_write = Arc::clone(&self.audit);
        let payload =
            match tokio::task::spawn_blocking(move || audit_for_write.record(&record)).await {
                Ok(Ok(())) => payload,
                Ok(Err(error)) => with_audit_warning(payload, &error, self.audit.failures()),
                Err(error) => with_audit_warning(
                    payload,
                    &format!("审计写入任务失败：{error}"),
                    self.audit.failures(),
                ),
            };
        if failed {
            Err(CallToolResult::structured_error(payload))
        } else {
            Ok(structured_ok(payload))
        }
    }

    async fn execute(&self, params: TerminalExecParams) -> Result<Value, ToolError> {
        if params.command.trim().is_empty() {
            return Err(ToolError::BadInput("command 不能为空".to_string()));
        }
        let requested = params.timeout_ms.unwrap_or(MAX_TIMEOUT_MS);
        if requested == 0 {
            return Err(ToolError::BadInput(
                "timeout_ms 必须大于 0；默认与上限均为 5000".to_string(),
            ));
        }
        let effective = requested.min(MAX_TIMEOUT_MS);
        let timeout_capped = requested > MAX_TIMEOUT_MS;

        let target = self.config.resolve(&params.host)?;
        let policy = self
            .policy
            .as_ref()
            .as_ref()
            .map_err(|message| ToolError::BadInput(format!("{message}；拒绝执行命令")))?;
        let connection_key = target.key();
        let user_host = format!("{}@{}", target.user, target.host);
        let candidates: [&str; 4] = [
            params.host.as_str(),
            connection_key.as_str(),
            target.host.as_str(),
            user_host.as_str(),
        ];
        let checked = policy::check(policy, &candidates, &params.command);
        let policy_info = match checked.decision {
            Decision::Allow => policy_result(&checked.policy),
            Decision::Deny(denial) => {
                return Err(ToolError::PolicyDenied {
                    host: connection_key,
                    rule: denial.rule,
                    command: denial.command,
                    detail: denial.detail,
                    mode: checked.policy.mode.as_str().to_string(),
                });
            }
        };

        let outcome = self
            .terminals
            .exec(
                &target,
                params.terminal.as_deref(),
                &params.command,
                Duration::from_millis(effective),
            )
            .await?;

        let truncated = outcome.stdout.truncated || outcome.stderr.truncated;
        Ok(json!({
            "ok": true,
            "terminal": outcome.terminal,
            "state": outcome.state.as_str(),
            "pwd": outcome.pwd,
            "last_exit_code": outcome.exit_code,
            "stdout": outcome.stdout.text,
            "stderr": outcome.stderr.text,
            "stdout_bytes": outcome.stdout.bytes,
            "stderr_bytes": outcome.stderr.bytes,
            "truncated": truncated,
            "spill_write_failures": outcome.spill_write_failures,
            "spill_warning": outcome.spill_warning,
            "timed_out": outcome.timed_out,
            "timeout_ms": effective,
            "timeout_ms_requested": requested,
            "timeout_capped": timeout_capped,
            "connection": outcome.connection.as_str(),
            "terminal_alive": outcome.alive,
            "duration_ms": outcome.duration_ms as u64,
            "policy": policy_info,
        }))
    }

    async fn manage_terminal(&self, params: TerminalParams) -> Result<Value, ToolError> {
        let target = self.config.resolve(&params.host)?;
        match params.op {
            TerminalOp::Create => {
                let info = self
                    .terminals
                    .create(&target, params.label, params.terminal)
                    .await?;
                Ok(terminal_created(&info, &target.key()))
            }
            TerminalOp::List => {
                if params.label.is_some() || params.terminal.is_some() {
                    return Err(ToolError::BadInput(
                        "op=list 不接受 label 或 terminal；列出全部终端".to_string(),
                    ));
                }
                let listing = self.terminals.list(&target).await?;
                Ok(json!({
                    "ok": true,
                    "host": listing.host,
                    "op": "list",
                    "default_terminal": listing.default_terminal,
                    "terminals": listing
                        .terminals
                        .iter()
                        .map(TerminalInfo::to_json)
                        .collect::<Vec<_>>(),
                }))
            }
            TerminalOp::Close => {
                if params.label.is_some() {
                    return Err(ToolError::BadInput("op=close 不接受 label".to_string()));
                }
                let id = params.terminal.ok_or_else(|| {
                    ToolError::BadInput("op=close 需要 terminal 参数".to_string())
                })?;
                self.terminals.close(&target, &id).await?;
                Ok(json!({
                    "ok": true,
                    "host": target.key(),
                    "op": "close",
                    "terminal": id,
                    "closed": true,
                }))
            }
        }
    }

    /// 读取可见屏幕。`since_cursor` 决定增量还是末尾；`lines` 只在末尾模式生效。
    async fn read_screen(&self, params: TerminalScreenParams) -> Result<Value, ToolError> {
        let lines = match params.lines {
            None => DEFAULT_SCREEN_LINES,
            Some(0) => {
                return Err(ToolError::BadInput(
                    "lines 必须大于 0；省略时默认 100".to_string(),
                ));
            }
            Some(requested) => requested.min(MAX_SCREEN_LINES_RETURN),
        };
        let target = self.config.resolve(&params.host)?;
        let reading = self
            .terminals
            .screen(
                &target,
                params.terminal.as_deref(),
                params.since_cursor,
                lines,
            )
            .await?;
        Ok(json!({
            "ok": true,
            "terminal": reading.terminal,
            "state": reading.state,
            "locked_by_human": reading.locked_by_human,
            "cursor": reading.cursor,
            "total_lines": reading.total_lines,
            "text": reading.text,
            "line_count": reading.line_count,
            "spill_write_failures": reading.spill_write_failures,
            "spill_warning": reading.spill_warning,
        }))
    }

    /// 服务端等待：解析条件与上限，真正的等待在终端池里完成。
    async fn wait_for(&self, params: TerminalWaitParams) -> Result<Value, ToolError> {
        let requested = params.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
        if requested == 0 {
            return Err(ToolError::BadInput(
                "timeout_ms 必须大于 0；默认 30000，上限 120000".to_string(),
            ));
        }
        let timeout_ms = requested.min(MAX_WAIT_TIMEOUT_MS);
        let timeout_capped = requested > MAX_WAIT_TIMEOUT_MS;

        let (condition, quiet_ms, quiet_requested, quiet_capped) = match params.kind {
            WaitKind::Pattern => {
                if params.quiet_ms.is_some() {
                    return Err(ToolError::BadInput(
                        "quiet_ms 只对 kind=idle 有意义".to_string(),
                    ));
                }
                let arg = params.arg.ok_or_else(|| {
                    ToolError::BadInput(
                        "kind=pattern 需要 arg（Rust regex 语法），例如 \"READY\" 或 \"(?i)error\""
                            .to_string(),
                    )
                })?;
                if arg.is_empty() {
                    return Err(ToolError::BadInput(
                        "kind=pattern 的 arg 不能为空；空表达式会匹配一切".to_string(),
                    ));
                }
                let regex = Regex::new(&arg).map_err(|error| {
                    ToolError::BadInput(format!("arg 不是合法的 Rust regex：{error}"))
                })?;
                (
                    WaitCondition::Pattern(regex),
                    DEFAULT_QUIET_MS,
                    DEFAULT_QUIET_MS,
                    false,
                )
            }
            WaitKind::Exit => {
                if params.arg.is_some() {
                    return Err(ToolError::BadInput(
                        "kind=exit 不接受 arg；它等当前命令结束".to_string(),
                    ));
                }
                if params.quiet_ms.is_some() {
                    return Err(ToolError::BadInput(
                        "quiet_ms 只对 kind=idle 有意义".to_string(),
                    ));
                }
                (
                    WaitCondition::Exit,
                    DEFAULT_QUIET_MS,
                    DEFAULT_QUIET_MS,
                    false,
                )
            }
            WaitKind::Idle => {
                if params.arg.is_some() {
                    return Err(ToolError::BadInput(
                        "kind=idle 不接受 arg；静默窗口用 quiet_ms 指定".to_string(),
                    ));
                }
                let quiet_requested = params.quiet_ms.unwrap_or(DEFAULT_QUIET_MS);
                let quiet = quiet_requested.min(MAX_QUIET_MS);
                (
                    WaitCondition::Idle,
                    quiet,
                    quiet_requested,
                    quiet_requested > MAX_QUIET_MS,
                )
            }
        };

        let target = self.config.resolve(&params.host)?;
        let outcome = self
            .terminals
            .wait(
                &target,
                params.terminal.as_deref(),
                WaitRequest {
                    condition,
                    quiet: Duration::from_millis(quiet_ms),
                    timeout: Duration::from_millis(timeout_ms),
                },
            )
            .await?;

        let mut payload = json!({
            "ok": true,
            "terminal": outcome.terminal,
            "kind": outcome.kind,
            "timed_out": outcome.timed_out,
            "cursor": outcome.cursor,
            "total_lines": outcome.total_lines,
            "state": outcome.state,
            "last_exit_code": outcome.last_exit_code,
            "matches": outcome
                .matches
                .iter()
                .map(|hit| json!({ "line": hit.line, "text": hit.text }))
                .collect::<Vec<_>>(),
            "timeout_ms": timeout_ms,
            "timeout_ms_requested": requested,
            "timeout_capped": timeout_capped,
            "elapsed_ms": outcome.elapsed_ms as u64,
        });
        if matches!(params.kind, WaitKind::Idle)
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("quiet_ms".to_string(), json!(quiet_ms));
            object.insert("quiet_ms_requested".to_string(), json!(quiet_requested));
            object.insert("quiet_capped".to_string(), json!(quiet_capped));
        }
        Ok(payload)
    }

    /// 向运行中的命令发送输入：data 与 keys 严格二选一，其余情况在派发前拒绝。
    async fn send_input(&self, params: TerminalInputParams) -> Result<Value, ToolError> {
        let request = match (params.data, params.keys) {
            (Some(data), None) => {
                if data.is_empty() {
                    return Err(ToolError::BadInput(
                        "data 不能为空；要发送换行请显式传 \"\\n\"".to_string(),
                    ));
                }
                if data.len() > MAX_INPUT_BYTES {
                    return Err(ToolError::BadInput(format!(
                        "data 最长 {MAX_INPUT_BYTES} 字节，收到 {} 字节；输入不做截断",
                        data.len()
                    )));
                }
                InputRequest::Data(data)
            }
            (None, Some(keys)) => {
                if keys.is_empty() {
                    return Err(ToolError::BadInput(
                        "keys 不能为空数组；至少给一个 ctrl-c 或 ctrl-d".to_string(),
                    ));
                }
                if keys.len() > MAX_INPUT_KEYS {
                    return Err(ToolError::BadInput(format!(
                        "keys 最多 {MAX_INPUT_KEYS} 个，收到 {} 个",
                        keys.len()
                    )));
                }
                InputRequest::Keys(keys.into_iter().map(InputKey::to_control).collect())
            }
            (Some(_), Some(_)) => {
                return Err(ToolError::BadInput(
                    "data 与 keys 互斥：一次调用只能发数据或控制键".to_string(),
                ));
            }
            (None, None) => {
                return Err(ToolError::BadInput(
                    "需要 data 或 keys 之一：data 原样写入命令 stdin，keys 发送 ctrl-c / ctrl-d"
                        .to_string(),
                ));
            }
        };

        let target = self.config.resolve(&params.host)?;
        let outcome = self
            .terminals
            .input(&target, params.terminal.as_deref(), request)
            .await?;
        Ok(json!({
            "ok": true,
            "host": target.key(),
            "terminal": outcome.terminal,
            "state": outcome.state,
            "bytes": outcome.bytes,
            "keys": outcome.keys,
            "interrupted": outcome.interrupted,
            "eof": outcome.eof,
        }))
    }

    /// 传输入口：先解析两种参数形状，再按 host 解析生效策略与沙箱。
    async fn transfer_entries(&self, params: TransferParams) -> Result<Value, ToolError> {
        let request = params.into_request()?;
        let target = self.config.resolve(&request.host)?;
        let policy = self
            .policy
            .as_ref()
            .as_ref()
            .map_err(|message| ToolError::BadInput(format!("{message}；transfer 拒绝执行")))?;
        let connection_key = target.key();
        let user_host = format!("{}@{}", target.user, target.host);
        let candidates: [&str; 4] = [
            request.host.as_str(),
            connection_key.as_str(),
            target.host.as_str(),
            user_host.as_str(),
        ];
        let outcome =
            crate::transfer::execute(&self.ssh, &target, policy, &candidates, request.entries)
                .await;
        // 传输在连接不可用时可能自行重连换代；让终端池立即丢掉旧一代终端。
        self.terminals.reconcile(&target).await;
        outcome
    }

    /// 取该主机待派发的「环境已重置」提醒。必须在工具逻辑执行之后调用：
    /// 本次调用触发重连时，提醒随本次返回派发，随后清除。
    async fn reset_notice(&self, host: &str) -> Option<String> {
        let target = self.config.resolve(host).ok()?;
        self.ssh.take_reset_notice(&target).await
    }
}

/// 放行时随结果返回的生效策略说明。黑名单模式明确标注「未校验路径沙箱」，
/// 避免调用方把「放行」误解成「路径已在沙箱内」。
fn policy_result(policy: &crate::policy::EffectivePolicy) -> Value {
    let enforced = policy.mode == PolicyMode::Whitelist;
    let mut info = json!({
        "mode": policy.mode.as_str(),
        "host_override": policy.host.clone(),
        "path_sandbox_enforced": enforced,
    });
    if let Some(object) = info.as_object_mut() {
        if enforced {
            object.insert("sandbox".to_string(), json!(&policy.sandbox));
        } else {
            object.insert(
                "note".to_string(),
                json!("黑名单模式不校验路径沙箱；静态分析不能代替沙箱隔离"),
            );
        }
    }
    info
}

fn terminal_created(info: &TerminalInfo, host: &str) -> Value {
    json!({
        "ok": true,
        "host": host,
        "op": "create",
        "terminal": info.terminal,
        "label": info.label,
        "state": info.state,
        "pwd": info.pwd,
        "last_exit_code": info.last_exit_code,
        "is_default": info.is_default,
        "alive": info.alive,
    })
}

#[tool_handler(
    name = "ssh-bridge",
    instructions = "在 ~/.ssh/config 的主机上维护常驻终端、执行命令，并经独立 SFTP 通道批量传输文件；命令失败、超时、截断与单条传输失败都以结果字段表达。连接断开时桥按指数退避自动重连该主机并重建默认终端，重连成功后的下一次返回带 environment_reset=true 与 warning，提示工作目录、导出变量与后台进程已丢失。"
)]
impl ServerHandler for SshBridge {}

/// 工具错误的返回体已并入 [`SshBridge::finish`]；这里只保留结果构造的基本函数。
fn structured_ok(value: Value) -> CallToolResult {
    CallToolResult::structured(value)
}

/// 只有在「刚重连成功、还没提醒过」时才给结果加上两个字段。
fn attach_notice(mut payload: Value, notice: Option<String>) -> Value {
    if let (Some(notice), Some(object)) = (notice, payload.as_object_mut()) {
        object.insert("environment_reset".to_string(), json!(true));
        object.insert("warning".to_string(), json!(notice));
    }
    payload
}

/// 审计写入失败时的非致命提示：保留原结果，附加原因与累计失败次数。
fn with_audit_warning(mut payload: Value, error: &str, failures: u64) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "audit_warning".to_string(),
            json!(format!("审计写入失败（本次调用结果不受影响）：{error}")),
        );
        object.insert("audit_write_failures".to_string(), json!(failures));
    }
    payload
}

fn payload_str(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}

/// 命中的策略规则：顶层 `policy_denied` 直接用 `rule`；传输里任一条被沙箱拒绝时
/// 记 `transfer:sandbox`（单条规则的细节留在结果 `entries` 里）。
fn policy_rule_of(payload: &Value) -> Option<String> {
    if let Some(rule) = payload.get("rule").and_then(Value::as_str) {
        return Some(rule.to_string());
    }
    let entries = payload.get("entries")?.as_array()?;
    entries
        .iter()
        .any(|entry| entry.get("error_code").and_then(Value::as_str) == Some("policy_denied"))
        .then(|| "transfer:sandbox".to_string())
}

/// 从传输结果里抽取审计需要的条目数、序号/方向与 sha256（不记内容）。
fn transfer_audit(payload: &Value) -> (Option<u64>, Option<Vec<TransferAuditEntry>>) {
    let count = payload.get("entry_count").and_then(Value::as_u64);
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .enumerate()
                .map(|(position, entry)| TransferAuditEntry {
                    index: entry
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|index| index as usize)
                        .unwrap_or(position),
                    op: entry
                        .get("op")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                    sha256: entry
                        .get("sha256_local")
                        .and_then(Value::as_str)
                        .or_else(|| entry.get("sha256_remote").and_then(Value::as_str))
                        .map(str::to_string),
                })
                .collect::<Vec<_>>()
        });
    (count, entries)
}

/// 以 stdio 启动 MCP 服务，直到客户端关闭连接。
pub async fn serve_stdio(host_key_policy: HostKeyPolicy) -> Result<(), String> {
    let bridge = SshBridge::new(host_key_policy);
    // Web 观察页与 MCP 共用终端池的注册表。绑定失败在这里直接返回，
    // 由 main 以非零退出码结束，绝不静默降级成「没有观察页」。
    let web_config = match bridge.policy.as_ref() {
        Ok(policy) => policy.web().clone(),
        Err(_) => WebConfig::default().with_env()?,
    };
    // 观察页无鉴权：非回环绑定必须在启动时拒绝（绑定失败仍只警告）。
    web::ensure_safe_bind(&web_config)?;
    // 观察页是可选能力：端口被别的实例占住（多个 agent 各起一个 MCP 进程是常态）时
    // 只警告、不阻断 MCP——否则后启动的客户端会拿不到任何工具。
    let host_probe = Arc::new(crate::host_status::SshHostProbe::new(bridge.ssh.clone()));
    let _web = match web::start(&web_config, bridge.terminals.observer(), Some(host_probe)).await {
        Ok(server) => server,
        Err(message) => {
            eprintln!("警告：{message}；本次不提供 Web 观察页，MCP 继续运行。");
            None
        }
    };
    let service = bridge
        .serve(stdio())
        .await
        .map_err(|error| format!("MCP 启动失败：{error}"))?;
    service
        .waiting()
        .await
        .map_err(|error| format!("MCP 运行失败：{error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_by_name(name: &str) -> rmcp::model::Tool {
        SshBridge::tool_router()
            .list_all()
            .into_iter()
            .find(|tool| tool.name.as_ref() == name)
            .unwrap_or_else(|| panic!("工具 {name} 未注册"))
    }

    fn parameter_names(tool: &rmcp::model::Tool) -> Vec<&str> {
        let mut names: Vec<&str> = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("参数 schema 应有 properties")
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        names
    }

    fn required_names(tool: &rmcp::model::Tool) -> Vec<&str> {
        let mut names: Vec<&str> = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .expect("参数 schema 应有 required")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn tool_names_and_parameters_are_locked() {
        let tools = SshBridge::tool_router().list_all();
        let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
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
            ]
        );

        let exec = tool_by_name("terminal_exec");
        assert_eq!(
            parameter_names(&exec),
            ["command", "host", "terminal", "timeout_ms"]
        );
        assert_eq!(required_names(&exec), ["command", "host"]);
        assert_eq!(
            exec.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );

        let terminal = tool_by_name("terminal");
        assert_eq!(
            parameter_names(&terminal),
            ["host", "label", "op", "terminal"]
        );
        assert_eq!(required_names(&terminal), ["host", "op"]);
        assert_eq!(
            terminal.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );

        let screen = tool_by_name("terminal_screen");
        assert_eq!(
            parameter_names(&screen),
            ["host", "lines", "since_cursor", "terminal"]
        );
        assert_eq!(required_names(&screen), ["host"]);
        assert_eq!(
            screen.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );

        let wait = tool_by_name("terminal_wait");
        assert_eq!(
            parameter_names(&wait),
            ["arg", "host", "kind", "quiet_ms", "terminal", "timeout_ms"]
        );
        assert_eq!(required_names(&wait), ["host", "kind"]);
        assert_eq!(
            wait.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );

        let input = tool_by_name("terminal_input");
        assert_eq!(
            parameter_names(&input),
            ["data", "host", "keys", "terminal"]
        );
        assert_eq!(required_names(&input), ["host"]);
        assert_eq!(
            input.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );
        let shapes = input
            .input_schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("terminal_input 应声明 data 与 keys 二选一");
        assert_eq!(shapes.len(), 2, "data 与 keys 必须互斥：{shapes:?}");
        let keys = input
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("keys"))
            .expect("terminal_input 应有 keys");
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

        let transfer = tool_by_name("transfer");
        assert_eq!(
            parameter_names(&transfer),
            ["entries", "host", "local", "op", "overwrite", "remote"]
        );
        assert_eq!(required_names(&transfer), ["host"]);
        assert_eq!(
            transfer.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );
        let shapes = transfer
            .input_schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("transfer 应声明 entries[] 与扁平形二选一");
        assert_eq!(shapes.len(), 2, "两种参数形状必须互斥：{shapes:?}");
        let entries = transfer
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("entries"))
            .expect("transfer 应有 entries");
        assert_eq!(entries.get("maxItems"), Some(&json!(32)));
        assert_eq!(entries.get("minItems"), Some(&json!(1)));
        let item = entries.get("items").expect("entries.items 应有 schema");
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
        let op = transfer
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("op"))
            .expect("transfer 应有 op");
        let mut ops: Vec<&str> = op
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("op 应是 oneOf 枚举")
            .iter()
            .filter_map(|variant| variant.get("const").and_then(Value::as_str))
            .collect();
        ops.sort_unstable();
        assert_eq!(ops, ["get", "put"]);
    }

    #[test]
    fn wait_kind_enum_is_locked() {
        let tool = tool_by_name("terminal_wait");
        let kind = tool
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("kind"))
            .expect("terminal_wait 应有 kind");
        let allowed = kind
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("kind 应是 oneOf 枚举");
        let mut values: Vec<&str> = allowed
            .iter()
            .filter_map(|variant| variant.get("const").and_then(Value::as_str))
            .collect();
        values.sort_unstable();
        assert_eq!(values, ["exit", "idle", "pattern"]);
    }

    #[test]
    fn terminal_op_enum_is_locked() {
        let tool = tool_by_name("terminal");
        let op = tool
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("op"))
            .expect("terminal 应有 op");
        // schemars 把无数据的枚举渲染成 oneOf + const：未知值在 schema 层就无解。
        let allowed = op
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("op 应是 oneOf 枚举");
        let mut values: Vec<&str> = allowed
            .iter()
            .filter_map(|variant| variant.get("const").and_then(Value::as_str))
            .collect();
        values.sort_unstable();
        assert_eq!(values, ["close", "create", "list"]);
    }

    #[test]
    fn unknown_parameter_is_rejected_before_execution() {
        let error = serde_json::from_value::<TerminalExecParams>(json!({
            "host": "example",
            "command": "true",
            "timeout_ms": 100,
            "unexpected": true,
        }))
        .expect_err("未知参数必须反序列化失败");
        assert!(
            error.to_string().contains("unknown field"),
            "错误应明确指出未知字段：{error}"
        );

        let error = serde_json::from_value::<TerminalParams>(json!({
            "host": "example",
            "op": "create",
            "unexpected": true,
        }))
        .expect_err("未知参数必须反序列化失败");
        assert!(
            error.to_string().contains("unknown field"),
            "错误应明确指出未知字段：{error}"
        );

        serde_json::from_value::<TerminalParams>(json!({
            "host": "example",
            "op": "restart",
        }))
        .expect_err("未知 op 必须反序列化失败");

        let error = serde_json::from_value::<TerminalScreenParams>(json!({
            "host": "example",
            "since_cursor": 1,
            "unexpected": true,
        }))
        .expect_err("terminal_screen 的未知参数必须反序列化失败");
        assert!(
            error.to_string().contains("unknown field"),
            "错误应明确指出未知字段：{error}"
        );

        let error = serde_json::from_value::<TerminalWaitParams>(json!({
            "host": "example",
            "kind": "pattern",
            "arg": "READY",
            "unexpected": true,
        }))
        .expect_err("terminal_wait 的未知参数必须反序列化失败");
        assert!(
            error.to_string().contains("unknown field"),
            "错误应明确指出未知字段：{error}"
        );

        serde_json::from_value::<TerminalWaitParams>(json!({
            "host": "example",
            "kind": "forever",
        }))
        .expect_err("未知 kind 必须反序列化失败");
    }

    #[test]
    fn audit_write_failure_is_reported_without_changing_the_result() {
        let payload = with_audit_warning(
            json!({"ok": true, "terminal": "main", "stdout": "hi"}),
            "无法创建审计目录",
            3,
        );
        assert_eq!(payload["ok"], true, "审计失败不能改变成功状态");
        assert_eq!(payload["terminal"], "main");
        assert_eq!(payload["stdout"], "hi");
        assert_eq!(payload["audit_write_failures"], 3);
        assert!(
            payload["audit_warning"]
                .as_str()
                .unwrap_or_default()
                .contains("审计写入失败"),
            "失败必须显式提示：{payload}"
        );
    }

    #[test]
    fn transfer_audit_uses_local_or_remote_hash_and_keeps_index() {
        let payload = json!({
            "ok": false,
            "entry_count": 2,
            "entries": [
                {"index": 0, "op": "put", "sha256_local": "aa", "sha256_remote": "aa"},
                {"index": 1, "op": "get", "sha256_local": null, "sha256_remote": "bb"},
            ],
        });
        let (count, entries) = transfer_audit(&payload);
        assert_eq!(count, Some(2));
        let entries = entries.expect("结果里有 entries 就应生成审计条目");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, 0);
        assert_eq!(entries[0].op, "put");
        assert_eq!(entries[0].sha256.as_deref(), Some("aa"));
        assert_eq!(entries[1].index, 1);
        assert_eq!(entries[1].op, "get");
        assert_eq!(entries[1].sha256.as_deref(), Some("bb"));

        let (count, entries) = transfer_audit(&json!({"ok": false, "code": "bad_input"}));
        assert_eq!(count, None);
        assert!(entries.is_none());
    }

    #[test]
    fn policy_rule_is_recorded_for_top_level_and_transfer_denials() {
        assert_eq!(
            policy_rule_of(
                &json!({"ok": false, "code": "policy_denied", "rule": "redline:rm-root"})
            ),
            Some("redline:rm-root".to_string())
        );
        assert_eq!(
            policy_rule_of(&json!({
                "ok": false,
                "entries": [{"index": 0, "ok": false, "error_code": "policy_denied"}],
            })),
            Some("transfer:sandbox".to_string())
        );
        assert_eq!(policy_rule_of(&json!({"ok": true})), None);
    }
}
