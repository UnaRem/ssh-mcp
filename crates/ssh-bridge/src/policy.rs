//! 命令策略引擎：命令在发往远端之前按 shell 结构拆成原子单元，再按 host 生效的规则放行或拒绝。
//!
//! 引擎是纯函数：给定命令文本与配置，返回 [`Decision::Allow`] 或带规则名的
//! [`Decision::Deny`]；它不连接、不建终端、不执行。
//!
//! ## 配置
//!
//! 默认读取 `~/.ssh_bridge/config.toml`，可用环境变量 `SSH_BRIDGE_CONFIG` 覆盖路径。
//! 文件不存在按「黑名单模式 + 内置红线」处理；文件存在但无法解析时，`terminal_exec`
//! 返回 `bad_input`，不会退化成默认配置（避免配置写错时悄悄放宽策略）。
//!
//! ```toml
//! # 全局默认策略：blacklist（默认）| whitelist
//! mode = "blacklist"
//!
//! # 命令执行的路径沙箱：只在 whitelist 模式检查命令里的路径；
//! # 其中列出的远端路径同时作为 transfer 工具的远端沙箱（与 mode 无关）；
//! # 在 POSIX 主机上这些路径也是本机绝对路径，因此同时约束 transfer 的本机侧。
//! # allow 只在 whitelist 模式生效；redlines 在两种模式下都生效。
//! sandbox = ["/home/bridge", "/srv/app", "/tmp"]
//!
//! # 追加白名单项：命令名 + 可选的参数前缀（参数前缀必须逐项相等）
//! [[allow]]
//! command = "systemctl"
//! args_prefix = ["status"]
//!
//! [[allow]]
//! command = "docker"
//! args_prefix = ["logs"]
//!
//! [[allow]]
//! command = "cat"
//!
//! # 追加红线：命中即拒绝，规则名会原样出现在 policy_denied.rule 里
//! [[redlines]]
//! name = "no-nginx-stop"
//! command = "systemctl"
//! args_prefix = ["stop", "nginx"]
//!
//! # 受保护路径：命令与参数前缀匹配后，argv 里任一绝对路径落在其下即拒绝。
//! # 只做词法比较（折叠 `.`/`..`），不解析符号链接，也不跟踪 `cd` 之后的相对路径。
//! [[redlines]]
//! name = "no-data-delete"
//! command = "rm"
//! args_prefix = ["-rf"]
//! path_prefixes = ["/data"]
//!
//! # 按 host 覆盖；键可以是 ssh 别名、`user@host:port`、`user@host` 或裸主机名，
//! # `*` 是所有主机的兜底覆盖。没写的字段继承全局。
//! [hosts.devbox]
//! mode = "whitelist"
//! sandbox = ["/srv/app"]
//!
//! [[hosts.devbox.allow]]
//! command = "ls"
//!
//! [[hosts.devbox.redlines]]
//! name = "no-docker-rm"
//! command = "docker"
//! args_prefix = ["rm"]
//!
//! # 审计日志（可选）。默认 ~/.ssh_bridge/audit/audit-<pid>.jsonl、8 MiB 轮转；
//! # retention_days 默认 30（0..=3650，0 关闭按时间清理），
//! # max_total_bytes 默认 52428800（0..=1 TiB，0 关闭按总量清理）。
//! # 环境变量 SSH_BRIDGE_AUDIT 覆盖 path（测试用临时目录）。
//! [audit]
//! path = "/var/lib/ssh_bridge/audit.jsonl"
//! max_bytes = 8388608
//! retention_days = 30
//! max_total_bytes = 52428800
//!
//! # 回看缓冲（可选）：每个终端每个输出流在内存里保留最近 max_lines 行，
//! # 超出的最旧行追加到 spill_dir 下的 <host>__<terminal>__<stream>.log。
//! # max_lines 允许 1..=100000，默认 10000；spill_dir 默认 ~/.ssh_bridge/scrollback，
//! # 环境变量 SSH_BRIDGE_SCROLLBACK_DIR 可覆盖目录（测试用临时目录）。
//! [scrollback]
//! max_lines = 10000
//! spill_dir = "~/.ssh_bridge/scrollback"
//!
//! # 本地 Web 观察页（可选）。默认开启并只监听回环；enabled=false 时不绑定端口。
//! # 环境变量 SSH_BRIDGE_WEB_BIND / SSH_BRIDGE_WEB_PORT 覆盖监听参数。
//! # 没有鉴权：把 bind 改成非回环地址等于把只读画面暴露给该网段。
//! [web]
//! enabled = true
//! bind = "127.0.0.1"
//! port = 9527
//!
//! # 传输专用配置（可选）。这些字段与 mode 无关：写了沙箱/上限就生效。
//! [transfer]
//! max_entry_bytes = 67108864      # 单条目源文件大小上限，默认 64 MiB
//! max_total_bytes = 268435456     # 一次调用累计传输上限，默认 256 MiB
//! local_sandbox = ["/home/me/work"]   # 本机绝对路径前缀
//! remote_sandbox = ["/srv/app"]       # 远端 POSIX 绝对路径前缀
//! # 远端沙箱还会并入该 host 生效的全局/覆盖 `sandbox`（它本来就是远端路径）。
//! # POSIX 主机上全局 sandbox 也约束本机侧；Windows 上远端 POSIX 路径不是本机
//! # 绝对路径，本机侧只由 local_sandbox 约束。
//! # 黑名单模式下的命令执行仍不做路径沙箱检查；transfer 独立执行这里写明的沙箱。
//! ```
//!
//! ## 拆解规则
//!
//! 1. 先按顶层 `;`、`&&`、`||`、`|`（以及换行、单个 `&`、花括号组）切分原子单元；
//!    子 shell `(...)` 递归切分；命令替换 `$(...)` 与反引号递归切分，`${...}` 里的
//!    命令替换也会被追进去。引号内（单引号、双引号）的 `;`、`&&`、`|` 不切。
//! 2. 每个原子单元再做 shell 词法：处理单/双引号、反斜杠、重定向、here-doc，
//!    拆成 `argv` 与重定向目标。含变量展开（`$VAR`、`${...}`、`$((...))`）的词记为
//!    「动态」，其字面值无法静态确定。
//! 3. 任一原子单元命中红线或策略即整条命令拒绝，拒绝结果里带规则名与该原子命令文本。
//!
//! ## 已知绕过面（诚实说明）
//!
//! 静态分析不能代替沙箱、最小权限与网络隔离：
//!
//! - 黑名单模式对通过变量拼接出的命令名/路径（`X=rm; $X -rf /`）、`printf|sh`、
//!   脚本文件、`find -exec`、`xargs`、`ssh host 'cmd'`、`docker exec` 等转发到别处
//!   执行的构造无法判定，只按字面文本尽力匹配。
//! - 黑名单模式下的**命令执行**不做路径沙箱检查：它不会因为命令里的路径在沙箱外而拒绝，
//!   也不声称做过；`transfer` 的沙箱是独立配置，与 mode 无关（见 `[transfer]`）。
//! - 白名单模式拒绝一切动态词、命令替换、`bash -c` 与 `eval`，但白名单条目本身
//!   仍可能被命令行选项间接利用（例如被允许命令的配置文件、`--config=/etc/...`）；
//!   沙箱只覆盖可静态判定的 `/`、`./`、`../`、`~` 前缀参数与 `--flag=/path`；
//!   白名单模式还会拒绝相对路径的重定向目标（无法确认落在哪个目录）。
//! - here-doc 正文不会作为命令分析（bash 不执行它），但它会被标记为动态构造，
//!   白名单模式一律拒绝。
//! - 单凭命令文本无法感知远端别名、shell 函数、`PATH` 与 `BASH_ENV` 的影响。
//! - 红线按文本路径匹配：参数里出现受保护路径即拒绝，因此 `echo /etc/shadow`
//!   这类只打印路径的用法也会被拒（保守选择）。
//! - 审计文件与配置目录（`~/.ssh_bridge`、实际加载的 config.toml）对**写操作**受保护：
//!   重定向写、`tee`、`sed -i`、`cp`/`mv`/`rm` 等携带该路径时返回 `policy_denied`
//!   （规则 `redline:audit-write` / `redline:config-write`）。只读命令（如 `cat`）
//!   不在此列；用变量拼出的路径、`python -c` 之类无法静态判定，黑名单模式拦不住。
//! - 配置在进程启动时读取一次；修改配置后需要重启桥。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::audit::AuditSettings;
use crate::scrollback::ScrollbackSettings;
use crate::web::WebConfig;

/// 策略模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PolicyMode {
    /// 默认：只按黑名单与红线拦截，不校验路径沙箱。
    #[default]
    Blacklist,
    /// 默认拒绝：只放行白名单条目，并校验路径沙箱。
    Whitelist,
}

impl PolicyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blacklist => "blacklist",
            Self::Whitelist => "whitelist",
        }
    }

    fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "blacklist" => Ok(Self::Blacklist),
            "whitelist" => Ok(Self::Whitelist),
            other => Err(format!(
                "mode 只能是 blacklist 或 whitelist，收到 {other:?}"
            )),
        }
    }
}

/// 一条白名单项：命令名 + 可选的参数前缀。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowRule {
    pub command: String,
    pub args_prefix: Vec<String>,
}

impl AllowRule {
    /// argv 必须正好以该命令开头，且参数前缀逐项相等；前缀之后允许任意参数（白名单
    /// 里另外会拒绝动态词）。
    fn matches(&self, argv: &[Word]) -> bool {
        let Some(head) = argv.first() else {
            return false;
        };
        if head.dynamic || head.text != self.command {
            return false;
        }
        if argv.len() <= self.args_prefix.len() {
            return false;
        }
        self.args_prefix
            .iter()
            .enumerate()
            .all(|(index, expected)| {
                let word = &argv[index + 1];
                !word.dynamic && word.text == *expected
            })
    }
}

/// 一条黑名单红线（内置红线在代码里，这里是配置追加的部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedlineRule {
    /// 命中时出现在 `policy_denied.rule` 里的名字。
    pub name: String,
    pub command: String,
    pub args_prefix: Vec<String>,
    /// 受保护路径前缀：argv 里任一绝对路径落在其下即命中；为空表示只看命令与参数前缀。
    pub path_prefixes: Vec<String>,
}

/// 一个 host 覆盖块。
#[derive(Debug, Clone)]
struct HostScope {
    key: String,
    mode: Option<PolicyMode>,
    sandbox: Option<Vec<String>>,
    allow: Vec<AllowRule>,
    redlines: Vec<RedlineRule>,
}

impl HostScope {
    fn matches(&self, candidates: &[&str]) -> bool {
        self.key != "*"
            && candidates
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&self.key))
    }
}

/// 传输专用配置：沙箱与大小上限。与命令策略的 `mode` 无关，
/// 只要写了对应字段就生效（`transfer` 工具在结果里如实回报）。
#[derive(Debug, Clone)]
pub struct TransferConfig {
    /// 单条目源文件/目标文件的大小上限（字节）。
    pub max_entry_bytes: u64,
    /// 一次调用累计传输的字节上限。
    pub max_total_bytes: u64,
    /// 本机路径沙箱：本机绝对路径前缀。
    pub local_sandbox: Vec<String>,
    /// 远端路径沙箱：远端 POSIX 绝对路径前缀。
    pub remote_sandbox: Vec<String>,
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            max_entry_bytes: 64 * 1024 * 1024,
            max_total_bytes: 256 * 1024 * 1024,
            local_sandbox: Vec::new(),
            remote_sandbox: Vec::new(),
        }
    }
}

/// 解析并校验后的策略配置。
#[derive(Debug, Clone)]
pub struct PolicyConfig {
    mode: PolicyMode,
    sandbox: Vec<String>,
    allow: Vec<AllowRule>,
    redlines: Vec<RedlineRule>,
    hosts: Vec<HostScope>,
    transfer: TransferConfig,
    /// 审计日志的位置与轮转阈值；模型只能触发追加，没有其它写入通道。
    audit: AuditSettings,
    /// 回看缓冲的内存上限与落盘目录。
    scrollback: ScrollbackSettings,
    /// 本地 Web 观察页的监听配置。
    web: WebConfig,
    /// 不允许模型用 shell 写入的本机路径（审计文件、配置目录/文件）。
    protected: Vec<ProtectedPath>,
}

/// 配置概览：只用于 `--check-config` 的结论行，不暴露规则内容。
#[derive(Debug, Clone, Copy)]
pub struct PolicySummary {
    pub mode: PolicyMode,
    pub sandbox_count: usize,
    pub allow_count: usize,
    pub redline_count: usize,
    pub host_count: usize,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        let mut config = Self {
            mode: PolicyMode::default(),
            sandbox: Vec::new(),
            allow: Vec::new(),
            redlines: Vec::new(),
            hosts: Vec::new(),
            transfer: TransferConfig::default(),
            audit: AuditSettings::default(),
            scrollback: ScrollbackSettings::default(),
            web: WebConfig::default(),
            protected: Vec::new(),
        };
        config.rebuild_protected(None);
        config
    }
}

/// 一条受保护的本地路径：命令里的写操作命中它即拒绝。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedPath {
    /// 规范化后的路径文本（`/` 分隔；`~` 保留为家目录缩写）。
    path: String,
    /// 保护整个目录：命中目录本身或目录下任意路径。
    directory: bool,
    /// 命中时写进 `policy_denied.rule` 的规则名。
    rule: &'static str,
}

impl ProtectedPath {
    /// 命令或传输里的路径词是否命中该保护项。
    pub(crate) fn covers(&self, candidate: &str) -> bool {
        let normalized = compare_text(candidate);
        let path = compare_text(&self.path);
        if normalized == path {
            return true;
        }
        self.directory
            && normalized
                .strip_prefix(path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    }

    pub(crate) fn hit(&self) -> RuleHit {
        let detail = match self.rule {
            "redline:audit-write" => format!(
                "命中受保护路径：审计日志 {} 只允许桥进程追加，命令里的写操作被拒绝",
                self.path
            ),
            "redline:ssh-key" => format!(
                "命中受保护路径：SSH 凭据目录 {} 由人维护，传输与写操作被拒绝",
                self.path
            ),
            _ => format!(
                "命中受保护路径：配置 {} 由人维护，命令里的写操作被拒绝",
                self.path
            ),
        };
        RuleHit {
            rule: self.rule.to_string(),
            detail,
        }
    }

    /// 传输层用的拒绝详情：规则名、命中的路径与面向模型的说明。
    pub(crate) fn denial(&self, command: &str) -> Denial {
        let hit = self.hit();
        Denial {
            rule: hit.rule,
            command: command.to_string(),
            detail: hit.detail,
        }
    }
}

/// 策略配置的默认路径：`SSH_BRIDGE_CONFIG` 或 `~/.ssh_bridge/config.toml`。
pub fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SSH_BRIDGE_CONFIG") {
        return PathBuf::from(path);
    }
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh_bridge")
        .join("config.toml")
}

/// 生效后的策略（全局配置叠加 host 覆盖后的快照）。
#[derive(Debug, Clone)]
pub struct EffectivePolicy {
    pub mode: PolicyMode,
    /// 规范化的绝对路径前缀；仅白名单模式使用。
    pub sandbox: Vec<String>,
    pub allow: Vec<AllowRule>,
    pub redlines: Vec<RedlineRule>,
    /// 命中的 host 覆盖键，便于结果里说明规则来源。
    pub host: Option<String>,
    /// 不允许模型用 shell 写入的本机路径；与 host、mode 无关。
    pub(crate) protected: Vec<ProtectedPath>,
}

/// 策略判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(Denial),
}

/// 拒绝详情：规则名 + 命中的原子命令文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    pub rule: String,
    /// 命中的原子单元原文（命令替换里命中的就是内层文本）。
    pub command: String,
    /// 面向模型与人的说明：为什么拒绝、换什么做法。
    pub detail: String,
}

/// 一次策略检查：判定 + 生效策略（供结果 envelope 说明规则来源）。
#[derive(Debug, Clone)]
pub struct Check {
    pub policy: EffectivePolicy,
    pub decision: Decision,
}

impl PolicyConfig {
    /// 从文件加载；文件不存在返回默认配置（黑名单 + 内置红线）。
    ///
    /// 解析或校验失败的错误信息带文件路径，TOML 语法错误还会带行列号。
    /// 不管文件是否存在，加载后都会应用 `SSH_BRIDGE_AUDIT` 覆盖并重建
    /// 「审计文件 + 配置目录」的写保护。
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut config = Self::default();
                config.apply_runtime(path)?;
                return Ok(config);
            }
            Err(error) => {
                return Err(format!("策略配置 {} 无法读取：{error}", path.display()));
            }
        };
        let mut config = Self::parse(&content)
            .map_err(|message| format!("策略配置 {} 无法使用：{message}", path.display()))?;
        config.apply_runtime(path)?;
        Ok(config)
    }

    /// 从文本解析并校验。错误信息里的 TOML 语法错误带行列号。
    ///
    /// 这里不读环境变量，审计路径只取 `[audit] path`（或默认路径），便于测试；
    /// 生产入口 [`Self::load`] 会再应用 `SSH_BRIDGE_AUDIT`。
    pub fn parse(content: &str) -> Result<Self, String> {
        let raw: RawConfig = toml::from_str(content).map_err(|error| error.to_string())?;
        let mode = match raw.mode {
            Some(text) => PolicyMode::parse(&text)?,
            None => PolicyMode::default(),
        };
        let sandbox = match raw.sandbox {
            Some(entries) => parse_sandbox(entries, "全局")?,
            None => Vec::new(),
        };
        let allow = parse_allow(raw.allow.unwrap_or_default(), "全局")?;
        let redlines = parse_redlines(raw.redlines.unwrap_or_default(), "全局")?;
        let transfer = parse_transfer(raw.transfer)?;
        let audit = match raw.audit {
            Some(raw) => {
                let retention_days = parse_bounded_integer(
                    raw.retention_days,
                    "audit.retention_days",
                    crate::audit::MAX_RETENTION_DAYS,
                )?;
                let max_total_bytes = parse_bounded_integer(
                    raw.max_total_bytes,
                    "audit.max_total_bytes",
                    crate::audit::MAX_TOTAL_BYTES_LIMIT,
                )?;
                AuditSettings::from_section(
                    raw.path.as_deref(),
                    raw.max_bytes,
                    retention_days,
                    max_total_bytes,
                )?
            }
            None => AuditSettings::default(),
        };
        let scrollback = match raw.scrollback {
            Some(raw) => ScrollbackSettings::from_section(raw.max_lines, raw.spill_dir.as_deref())?,
            None => ScrollbackSettings::default(),
        };
        let web = match raw.web {
            Some(raw) => {
                let host_status_interval_ms = match raw.host_status_interval_ms {
                    None => None,
                    Some(toml::Value::Integer(value)) if value >= 0 => Some(value as u64),
                    Some(other) => {
                        return Err(format!(
                            "[web] 段无法使用：web.host_status_interval_ms 必须是整数（{}..={}），收到 {other}",
                            crate::host_status::MIN_INTERVAL_MS,
                            crate::host_status::MAX_INTERVAL_MS
                        ));
                    }
                };
                WebConfig::from_section(
                    raw.enabled,
                    raw.bind.as_deref(),
                    raw.port,
                    raw.cdp,
                    raw.host_status,
                    host_status_interval_ms,
                )
                .map_err(|message| format!("[web] 段无法使用：{message}"))?
            }
            None => WebConfig::default(),
        };

        let mut hosts = Vec::new();
        let mut seen = BTreeMap::new();
        for (key, scope) in raw.hosts.unwrap_or_default() {
            let key = key.trim().to_string();
            if key.is_empty() {
                return Err("hosts 里存在空主机键".to_string());
            }
            let folded = key.to_ascii_lowercase();
            if seen.insert(folded, ()).is_some() {
                return Err(format!("hosts 里的主机键 {key:?} 重复（忽略大小写）"));
            }
            let mode = match scope.mode {
                Some(text) => Some(
                    PolicyMode::parse(&text).map_err(|error| format!("hosts.{key} 的 {error}"))?,
                ),
                None => None,
            };
            let sandbox = match scope.sandbox {
                Some(entries) => Some(parse_sandbox(entries, &format!("hosts.{key}"))?),
                None => None,
            };
            let allow = parse_allow(scope.allow.unwrap_or_default(), &format!("hosts.{key}"))?;
            let redlines =
                parse_redlines(scope.redlines.unwrap_or_default(), &format!("hosts.{key}"))?;
            hosts.push(HostScope {
                key,
                mode,
                sandbox,
                allow,
                redlines,
            });
        }

        let mut config = Self {
            mode,
            sandbox,
            allow,
            redlines,
            hosts,
            transfer,
            audit,
            scrollback,
            web,
            protected: Vec::new(),
        };
        config.rebuild_protected(None);
        Ok(config)
    }

    /// 应用运行时上下文：环境变量覆盖审计、回看与 Web 监听参数；保护实际加载的配置文件。
    /// 只在 [`Self::load`] 里调用，保证生产路径与环境变量一致。
    fn apply_runtime(&mut self, config_path: &Path) -> Result<(), String> {
        self.audit = self.audit.clone().with_env();
        self.scrollback = self.scrollback.clone().with_env();
        self.web = self.web.clone().with_env()?;
        self.rebuild_protected(Some(config_path));
        Ok(())
    }

    /// 重建「模型不得写入」的路径清单。`config_path` 为实际加载的策略文件
    /// （文件不存在时也按该路径保护，防止模型抢先创建它）。
    fn rebuild_protected(&mut self, config_path: Option<&Path>) {
        let mut protected = Vec::new();
        push_protected(
            &mut protected,
            &self.audit.path,
            false,
            "redline:audit-write",
        );
        // 默认配置目录始终受保护（策略、凭据与审计都放在这里）。
        push_protected(
            &mut protected,
            &default_config_dir(),
            true,
            "redline:config-write",
        );
        // SSH 凭据目录：私钥、config 与 known_hosts 都不允许命令或传输触碰。
        if let Some(home) = crate::config::home_dir() {
            push_protected(&mut protected, &home.join(".ssh"), true, "redline:ssh-key");
        }
        if let Some(path) = config_path {
            push_protected(&mut protected, path, false, "redline:config-write");
            // 只有真正落在 ~/.ssh_bridge 里的配置才把整个目录设为禁区；
            // 临时目录里的测试配置只保护文件本身，避免误伤同目录的工作文件。
            if let Some(parent) = path.parent()
                && parent
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy() == ".ssh_bridge")
            {
                push_protected(&mut protected, parent, true, "redline:config-write");
            }
        }
        self.protected = protected;
    }

    /// 审计日志的位置与轮转阈值。
    pub fn audit(&self) -> &AuditSettings {
        &self.audit
    }

    /// 配置概览：给 `--check-config` 打印一行结论用。
    pub fn summary(&self) -> PolicySummary {
        PolicySummary {
            mode: self.mode,
            sandbox_count: self.sandbox.len(),
            allow_count: self.allow.len(),
            redline_count: self.redlines.len(),
            host_count: self.hosts.len(),
        }
    }

    /// 回看缓冲的内存上限与落盘目录。
    pub fn scrollback(&self) -> &ScrollbackSettings {
        &self.scrollback
    }

    /// 本地 Web 观察页的监听配置。
    pub fn web(&self) -> &WebConfig {
        &self.web
    }

    /// 传输专用配置（沙箱与大小上限）。
    pub fn transfer(&self) -> &TransferConfig {
        &self.transfer
    }

    /// 叠加命中的 host 覆盖。精确键优先，`*` 兜底。
    pub fn effective(&self, candidates: &[&str]) -> EffectivePolicy {
        let exact = self.hosts.iter().find(|scope| scope.matches(candidates));
        let wildcard = self.hosts.iter().find(|scope| scope.key == "*");
        let scope = exact.or(wildcard);

        let mode = scope.and_then(|scope| scope.mode).unwrap_or(self.mode);
        let sandbox = scope
            .and_then(|scope| scope.sandbox.as_ref())
            .cloned()
            .unwrap_or_else(|| self.sandbox.clone());
        let mut allow = self.allow.clone();
        let mut redlines = self.redlines.clone();
        if let Some(scope) = scope {
            allow.extend(scope.allow.iter().cloned());
            redlines.extend(scope.redlines.iter().cloned());
        }
        EffectivePolicy {
            mode,
            sandbox,
            allow,
            redlines,
            host: scope.map(|scope| scope.key.clone()),
            protected: self.protected.clone(),
        }
    }
}

/// 默认配置目录：`~/.ssh_bridge`。
fn default_config_dir() -> PathBuf {
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh_bridge")
}

/// 登记一个受保护路径；同时登记 `~/...` 形式，让命令里的家目录缩写也能命中。
fn push_protected(list: &mut Vec<ProtectedPath>, path: &Path, directory: bool, rule: &'static str) {
    let text = normalize_path(&path.to_string_lossy());
    if text.is_empty() {
        return;
    }
    push_unique(list, &text, directory, rule);
    if let Some(home) = crate::config::home_dir() {
        let home = normalize_path(&home.to_string_lossy());
        if let Some(rest) = text.strip_prefix(home.as_str())
            && let Some(rest) = rest.strip_prefix('/')
        {
            push_unique(list, &format!("~/{rest}"), directory, rule);
        }
    }
}

fn push_unique(list: &mut Vec<ProtectedPath>, path: &str, directory: bool, rule: &'static str) {
    if list
        .iter()
        .any(|entry| entry.path == path && entry.directory == directory)
    {
        return;
    }
    list.push(ProtectedPath {
        path: path.to_string(),
        directory,
        rule,
    });
}

/// 规范化路径文本：统一 `/` 分隔、消掉 `.`/`..` 与重复分隔符，
/// 保留开头的 `/`、`C:` 盘符与 `~` 前缀。只做词法处理，不访问文件系统。
/// 远端 POSIX 路径与 Windows 本机路径共用这一套规则。
pub(crate) fn normalize_path(raw: &str) -> String {
    let text = raw.trim().replace('\\', "/");
    let bytes = text.as_bytes();
    let (root, rest) = if text.starts_with('/') {
        ("/", text.as_str())
    } else if bytes.len() >= 2 && bytes[1] == b':' {
        // Windows 盘符：`C:` + 其余部分。
        (text[..2].trim_end_matches('/'), &text[2..])
    } else {
        ("", text.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if root.is_empty() {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if root.is_empty() {
        joined
    } else if joined.is_empty() {
        root.to_string()
    } else if root.ends_with('/') {
        format!("{root}{joined}")
    } else {
        format!("{root}/{joined}")
    }
}

/// 受保护路径比较用文本：词法规范化；Windows 上再忽略大小写（盘符与路径大小写不敏感）。
fn compare_text(raw: &str) -> String {
    let text = normalize_path(raw);
    #[cfg(windows)]
    {
        text.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        text
    }
}

/// 写类命令：只要任一参数命中受保护路径就拒绝（含源参数，防止把配置/审计拷走）。
fn writes_with_any_argument(name: &str) -> bool {
    matches!(
        name,
        "tee"
            | "cp"
            | "mv"
            | "install"
            | "ln"
            | "rsync"
            | "scp"
            | "touch"
            | "truncate"
            | "dd"
            | "rm"
            | "unlink"
            | "shred"
            | "chmod"
            | "chown"
            | "chgrp"
            | "mkdir"
            | "rmdir"
            | "sponge"
    )
}

/// `sed -i` / `perl -i` 这类原地编辑只有带原地参数时才算写。
fn is_in_place_editor(name: &str, argv: &[Word]) -> bool {
    matches!(name, "sed" | "perl")
        && argv.iter().skip(1).any(|word| {
            word.text == "--in-place"
                || word.text.starts_with("--in-place=")
                || word.text.starts_with("-i")
        })
}

/// 命令里对受保护路径的写操作：重定向写、写类命令的参数、原地编辑器的参数。
fn protected_write_hit(
    argv: &[Word],
    redirects: &[Redirect],
    protected: &[ProtectedPath],
) -> Option<RuleHit> {
    if protected.is_empty() {
        return None;
    }
    for redirect in redirects {
        if matches!(redirect.op, RedirectOp::Write | RedirectOp::Append)
            && let Some(hit) = protected_target_hit(&redirect.target.text, protected)
        {
            return Some(hit);
        }
    }
    let head = argv.first()?;
    let name = base_name(&head.text);
    if !writes_with_any_argument(name) && !is_in_place_editor(name, argv) {
        return None;
    }
    for word in argv.iter().skip(1) {
        if let Some(hit) = protected_target_hit(&word.text, protected) {
            return Some(hit);
        }
    }
    None
}

/// 一个词（或 `--flag=值` 里的值）是否命中受保护路径。
fn protected_target_hit(text: &str, protected: &[ProtectedPath]) -> Option<RuleHit> {
    let mut candidates = vec![text];
    if let Some((_, value)) = text.split_once('=') {
        candidates.push(value);
    }
    candidates
        .into_iter()
        .find_map(|candidate| protected.iter().find(|entry| entry.covers(candidate)))
        .map(ProtectedPath::hit)
}

/// 纯函数入口：给定配置、host 候选串与命令文本，返回判定与生效策略。
///
/// host 候选串按调用方提供的顺序匹配（通常依次是参数里的 host、连接键
/// `user@host:port`、`user@host`、裸主机名）。
pub fn check(config: &PolicyConfig, host_candidates: &[&str], command: &str) -> Check {
    let policy = config.effective(host_candidates);
    let units = split_command(command);
    let denial = match policy.mode {
        PolicyMode::Blacklist => units
            .iter()
            .find_map(|unit| blacklist_denial(unit, &policy)),
        PolicyMode::Whitelist => units
            .iter()
            .find_map(|unit| whitelist_denial(unit, &policy)),
    };
    Check {
        policy,
        decision: match denial {
            Some(denial) => Decision::Deny(denial),
            None => Decision::Allow,
        },
    }
}

// ---------------------------------------------------------------------------
// 配置反序列化（只用于校验，字段全部可选，未写的继承默认值）
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    mode: Option<String>,
    sandbox: Option<Vec<String>>,
    allow: Option<Vec<RawAllow>>,
    redlines: Option<Vec<RawRedline>>,
    hosts: Option<BTreeMap<String, RawScope>>,
    transfer: Option<RawTransfer>,
    audit: Option<RawAudit>,
    scrollback: Option<RawScrollback>,
    web: Option<RawWeb>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWeb {
    enabled: Option<bool>,
    bind: Option<String>,
    port: Option<u16>,
    cdp: Option<bool>,
    host_status: Option<bool>,
    host_status_interval_ms: Option<toml::Value>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScrollback {
    max_lines: Option<u64>,
    spill_dir: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAudit {
    path: Option<String>,
    max_bytes: Option<u64>,
    retention_days: Option<toml::Value>,
    max_total_bytes: Option<toml::Value>,
}

/// 把 TOML 整数字段解析为带字段名与范围的非负整数；负数、非整数直接报范围
/// 错误，超上界交由上层统一校验。
fn parse_bounded_integer(
    value: Option<toml::Value>,
    field: &str,
    max: u64,
) -> Result<Option<u64>, String> {
    match value {
        None => Ok(None),
        Some(toml::Value::Integer(number)) if number >= 0 => {
            let value = number as u64;
            if value > max {
                return Err(format!("{field} 必须在 0..={max} 之间，收到 {value}"));
            }
            Ok(Some(value))
        }
        Some(other) => Err(format!("{field} 必须是非负整数（0..={max}），收到 {other}")),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTransfer {
    max_entry_bytes: Option<u64>,
    max_total_bytes: Option<u64>,
    local_sandbox: Option<Vec<String>>,
    remote_sandbox: Option<Vec<String>>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScope {
    mode: Option<String>,
    sandbox: Option<Vec<String>>,
    allow: Option<Vec<RawAllow>>,
    redlines: Option<Vec<RawRedline>>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllow {
    command: String,
    #[serde(default)]
    args_prefix: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRedline {
    name: String,
    command: String,
    #[serde(default)]
    args_prefix: Vec<String>,
    #[serde(default)]
    path_prefixes: Vec<String>,
}

fn parse_sandbox(entries: Vec<String>, scope: &str) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err(format!("{scope} 的 sandbox 条目不能为空"));
        }
        if !trimmed.starts_with('/') {
            return Err(format!(
                "{scope} 的 sandbox 条目 {entry:?} 必须是绝对路径（远端 POSIX 路径）"
            ));
        }
        paths.push(normalize_path(trimmed));
    }
    Ok(paths)
}

fn parse_transfer(raw: Option<RawTransfer>) -> Result<TransferConfig, String> {
    let defaults = TransferConfig::default();
    let Some(raw) = raw else {
        return Ok(defaults);
    };
    let max_entry_bytes = raw.max_entry_bytes.unwrap_or(defaults.max_entry_bytes);
    if max_entry_bytes == 0 {
        return Err("transfer.max_entry_bytes 必须大于 0".to_string());
    }
    let max_total_bytes = raw.max_total_bytes.unwrap_or(defaults.max_total_bytes);
    if max_total_bytes == 0 {
        return Err("transfer.max_total_bytes 必须大于 0".to_string());
    }
    let remote_sandbox = match raw.remote_sandbox {
        Some(entries) => parse_sandbox(entries, "transfer")?,
        None => Vec::new(),
    };
    let local_sandbox = match raw.local_sandbox {
        Some(entries) => parse_local_sandbox(entries)?,
        None => Vec::new(),
    };
    Ok(TransferConfig {
        max_entry_bytes,
        max_total_bytes,
        local_sandbox,
        remote_sandbox,
    })
}

fn parse_local_sandbox(entries: Vec<String>) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("transfer.local_sandbox 的条目不能为空".to_string());
        }
        if !Path::new(trimmed).is_absolute() {
            return Err(format!(
                "transfer.local_sandbox 的条目 {entry:?} 必须是本机绝对路径"
            ));
        }
        paths.push(trimmed.to_string());
    }
    Ok(paths)
}

fn parse_allow(raw: Vec<RawAllow>, scope: &str) -> Result<Vec<AllowRule>, String> {
    raw.into_iter()
        .map(|rule| {
            let command = validate_command(&rule.command, scope, "allow")?;
            let args_prefix = rule.args_prefix;
            for argument in &args_prefix {
                if argument.is_empty() {
                    return Err(format!(
                        "{scope} 的 allow 项 {command:?} 的 args_prefix 里有空参数"
                    ));
                }
            }
            Ok(AllowRule {
                command,
                args_prefix,
            })
        })
        .collect()
}

fn parse_redlines(raw: Vec<RawRedline>, scope: &str) -> Result<Vec<RedlineRule>, String> {
    let mut seen = BTreeMap::new();
    raw.into_iter()
        .map(|rule| {
            let name = rule.name.trim().to_string();
            if name.is_empty() {
                return Err(format!("{scope} 的 redlines 里有空 name"));
            }
            if seen.insert(name.clone(), ()).is_some() {
                return Err(format!("{scope} 的 redlines 里规则名 {name:?} 重复"));
            }
            let command = validate_command(&rule.command, scope, "redlines")?;
            for argument in &rule.args_prefix {
                if argument.is_empty() {
                    return Err(format!(
                        "{scope} 的 redline {name:?} 的 args_prefix 里有空参数"
                    ));
                }
            }
            let mut path_prefixes = Vec::new();
            for prefix in &rule.path_prefixes {
                let trimmed = prefix.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "{scope} 的 redline {name:?} 的 path_prefixes 里有空路径"
                    ));
                }
                if !trimmed.starts_with('/') {
                    return Err(format!(
                        "{scope} 的 redline {name:?} 的 path_prefixes 条目 {prefix:?} 必须是绝对路径"
                    ));
                }
                path_prefixes.push(normalize_path(trimmed));
            }
            Ok(RedlineRule {
                name,
                command,
                args_prefix: rule.args_prefix,
                path_prefixes,
            })
        })
        .collect()
}

fn validate_command(command: &str, scope: &str, section: &str) -> Result<String, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(format!("{scope} 的 {section} 里有空 command"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "{scope} 的 {section} 项 {command:?} 只能写命令名，参数请放到 args_prefix"
        ));
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// shell 拆解
// ---------------------------------------------------------------------------

/// 原子命令所处的构造，仅用于拒绝说明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Top,
    Subshell,
    Substitution,
}

impl Context {
    fn as_str(self) -> &'static str {
        match self {
            Self::Top => "顶层",
            Self::Subshell => "子 shell",
            Self::Substitution => "命令替换",
        }
    }
}

/// 不可静态判定的构造。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicKind {
    CommandSubstitution,
    HereDocument,
    HereString,
}

/// 一个 shell 词。`text` 是静态可知的部分；`dynamic` 表示还有变量/替换，
/// 其完整值无法确定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub dynamic: bool,
}

impl Word {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            dynamic: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectOp {
    Read,
    Write,
    Append,
    DupIn,
    DupOut,
    HereDoc,
    HereString,
}

impl RedirectOp {
    fn targets_path(self) -> bool {
        matches!(self, Self::Read | Self::Write | Self::Append)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub op: RedirectOp,
    pub target: Word,
}

/// 一个原子命令单元。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub argv: Vec<Word>,
    pub redirects: Vec<Redirect>,
    /// 该单元在原文里的片段（去掉首尾空白）。
    pub text: String,
    pub context: Context,
    pub dynamic: Vec<DynamicKind>,
    /// 拆解时无法可靠处理的构造（未闭合引号等）；白名单模式据此拒绝。
    pub unparsed: Vec<String>,
}

/// 把命令按 shell 结构拆成原子单元。引号内的操作符不切分。
pub fn split_command(input: &str) -> Vec<Unit> {
    split_command_in(input, Context::Top)
}

fn split_command_in(input: &str, context: Context) -> Vec<Unit> {
    let mut scanner = Scanner {
        src: input,
        pos: 0,
        units: Vec::new(),
    };
    scanner.run(context, None);
    scanner.units
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
    units: Vec<Unit>,
}

fn push_nested(unit: &mut UnitBuilder, body: &str, context: Context) {
    unit.nested.extend(split_command_in(body, context));
}

/// 从 `${...}` / `$((...))` 的正文里只挑出真正的命令替换，正文本身不是命令。
fn push_substitutions(unit: &mut UnitBuilder, body: &str) {
    for nested in split_command_in(body, Context::Top) {
        if nested.context == Context::Substitution {
            unit.nested.push(nested);
        }
    }
}

impl<'a> Scanner<'a> {
    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn advance(&mut self) -> Option<char> {
        let next = self.peek()?;
        self.pos += next.len_utf8();
        Some(next)
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    /// 读取配对括号内的文本（`self.pos` 已越过开括号）；返回正文并把游标移到闭括号之后。
    fn read_balanced(&mut self, open: char, close: char, mut depth: usize) -> Option<&'a str> {
        let src = self.src;
        let start = self.pos;
        let mut index = self.pos;
        while index < src.len() {
            let current = src[index..].chars().next()?;
            match current {
                '\\' => {
                    index += 1;
                    if index < src.len() {
                        let escaped = src[index..].chars().next()?;
                        index += escaped.len_utf8();
                    }
                }
                '\'' => {
                    index += 1;
                    while index < src.len() {
                        let character = src[index..].chars().next()?;
                        index += character.len_utf8();
                        if character == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    index += 1;
                    while index < src.len() {
                        let character = src[index..].chars().next()?;
                        if character == '\\' {
                            index += 1;
                            if index < src.len() {
                                let escaped = src[index..].chars().next()?;
                                index += escaped.len_utf8();
                            }
                            continue;
                        }
                        index += character.len_utf8();
                        if character == '"' {
                            break;
                        }
                    }
                }
                '`' => {
                    index += 1;
                    while index < src.len() {
                        let character = src[index..].chars().next()?;
                        if character == '\\' {
                            index += 1;
                            if index < src.len() {
                                let escaped = src[index..].chars().next()?;
                                index += escaped.len_utf8();
                            }
                            continue;
                        }
                        index += character.len_utf8();
                        if character == '`' {
                            break;
                        }
                    }
                }
                _ if current == open => {
                    depth += 1;
                    index += current.len_utf8();
                }
                _ if current == close => {
                    depth -= 1;
                    if depth == 0 {
                        let body = &src[start..index];
                        self.pos = index + current.len_utf8();
                        return Some(body);
                    }
                    index += current.len_utf8();
                }
                _ => index += current.len_utf8(),
            }
        }
        self.pos = src.len();
        None
    }

    fn run(&mut self, context: Context, terminator: Option<char>) -> bool {
        let src = self.src;
        let mut unit = UnitBuilder::default();
        while self.pos < src.len() {
            let current = src[self.pos..]
                .chars()
                .next()
                .expect("游标始终停在字符边界");
            match current {
                ' ' | '\t' => {
                    self.pos += current.len_utf8();
                    unit.finish_word();
                }
                '\n' => {
                    let end = self.pos;
                    self.pos += 1;
                    unit.finish_unit(end, context, src, &mut self.units);
                }
                '#' if unit.current.is_none() => {
                    // 词首的 # 开始注释，直到行尾（换行由下一轮处理）。
                    while let Some(character) = self.peek() {
                        if character == '\n' {
                            break;
                        }
                        self.pos += character.len_utf8();
                    }
                }
                '\\' => {
                    let at = self.pos;
                    self.pos += 1;
                    match self.advance() {
                        Some('\n') => {}
                        Some(next) => {
                            unit.touch(at);
                            unit.word().push_char(next);
                        }
                        None => {
                            unit.touch(at);
                            unit.unparsed.push("命令以反斜杠结尾".to_string());
                        }
                    }
                }
                '\'' => {
                    unit.touch(self.pos);
                    unit.word().started = true;
                    self.pos += 1;
                    let mut closed = false;
                    let mut text = String::new();
                    while let Some(character) = self.peek() {
                        self.pos += character.len_utf8();
                        if character == '\'' {
                            closed = true;
                            break;
                        }
                        text.push(character);
                    }
                    if !closed {
                        unit.unparsed.push("未闭合的单引号".to_string());
                    }
                    unit.word().push_str(&text);
                }
                '"' => {
                    unit.touch(self.pos);
                    unit.word().started = true;
                    self.pos += 1;
                    self.read_double_quoted(&mut unit);
                }
                '$' => self.scan_dollar(&mut unit),
                '`' => self.read_backtick(&mut unit),
                ';' => {
                    let end = self.pos;
                    self.pos += 1;
                    unit.finish_unit(end, context, src, &mut self.units);
                }
                '&' => {
                    let end = self.pos;
                    if self.starts_with("&&") {
                        self.pos += 2;
                        unit.finish_unit(end, context, src, &mut self.units);
                    } else if self.starts_with("&>>") {
                        self.pos += 3;
                        unit.drop_fd();
                        unit.finish_word();
                        unit.touch(end);
                        unit.pending_redirect = Some(RedirectOp::Append);
                    } else if self.starts_with("&>") {
                        self.pos += 2;
                        unit.drop_fd();
                        unit.finish_word();
                        unit.touch(end);
                        unit.pending_redirect = Some(RedirectOp::Write);
                    } else {
                        // 后台执行也是命令边界。
                        self.pos += 1;
                        unit.finish_unit(end, context, src, &mut self.units);
                    }
                }
                '|' => {
                    let end = self.pos;
                    if self.starts_with("||") || self.starts_with("|&") {
                        self.pos += 2;
                    } else {
                        self.pos += 1;
                    }
                    unit.finish_unit(end, context, src, &mut self.units);
                }
                '(' => {
                    if unit.is_empty() {
                        self.pos += 1;
                        // 子 shell 的内容是独立单元，递归拆解后按原顺序接在后面。
                        self.run(Context::Subshell, Some(')'));
                    } else {
                        unit.touch(self.pos);
                        unit.unparsed
                            .push("括号出现在单词中，未按子 shell 拆解".to_string());
                        unit.word().push_char('(');
                        self.pos += 1;
                    }
                }
                ')' => {
                    if terminator == Some(')') {
                        let end = self.pos;
                        self.pos += 1;
                        unit.finish_unit(end, context, src, &mut self.units);
                        return true;
                    }
                    unit.touch(self.pos);
                    unit.unparsed.push("多余的右括号".to_string());
                    unit.word().push_char(')');
                    self.pos += 1;
                }
                '{' | '}' => {
                    if unit.is_empty() {
                        // 花括号组只是分组，不产生命令。
                        self.pos += current.len_utf8();
                    } else {
                        unit.touch(self.pos);
                        unit.word().push_char(current);
                        self.pos += current.len_utf8();
                    }
                }
                '<' | '>' => self.scan_redirect(current, &mut unit, context),
                other => {
                    unit.touch(self.pos);
                    unit.word().push_char(other);
                    self.pos += other.len_utf8();
                }
            }
        }
        let end = src.len();
        unit.finish_unit(end, context, src, &mut self.units);
        false
    }

    fn read_double_quoted(&mut self, unit: &mut UnitBuilder) {
        let mut closed = false;
        while let Some(current) = self.peek() {
            match current {
                '"' => {
                    self.pos += 1;
                    closed = true;
                    break;
                }
                '\\' => {
                    self.pos += 1;
                    match self.advance() {
                        Some(next @ ('$' | '`' | '"' | '\\')) => unit.word().push_char(next),
                        Some('\n') => {}
                        Some(other) => {
                            unit.word().push_char('\\');
                            unit.word().push_char(other);
                        }
                        None => unit.unparsed.push("双引号以反斜杠结尾".to_string()),
                    }
                }
                '$' => self.scan_dollar(unit),
                '`' => self.read_backtick(unit),
                other => {
                    unit.word().push_char(other);
                    self.pos += other.len_utf8();
                }
            }
        }
        if !closed {
            unit.unparsed.push("未闭合的双引号".to_string());
        }
    }

    fn scan_dollar(&mut self, unit: &mut UnitBuilder) {
        let at = self.pos;
        self.pos += 1;
        match self.peek() {
            Some('(') => {
                self.pos += 1;
                unit.touch(at);
                unit.word();
                if self.peek() == Some('(') {
                    self.pos += 1;
                    let body = self.read_balanced('(', ')', 2);
                    unit.word().push_dynamic();
                    match body {
                        Some(body) => push_substitutions(unit, body),
                        None => unit.unparsed.push("未闭合的算术展开 $((...))".to_string()),
                    }
                } else {
                    let body = self.read_balanced('(', ')', 1);
                    unit.word().push_dynamic();
                    unit.note_dynamic(DynamicKind::CommandSubstitution);
                    match body {
                        Some(body) => push_nested(unit, body, Context::Substitution),
                        None => unit.unparsed.push("未闭合的命令替换 $(...)".to_string()),
                    }
                }
            }
            Some('{') => {
                self.pos += 1;
                unit.touch(at);
                unit.word();
                let body = self.read_balanced('{', '}', 1);
                unit.word().push_dynamic();
                match body {
                    // `${X:-$(cmd)}` 里的命令替换同样会执行，追进去；正文本身
                    // 不是命令，不能当成原子单元（否则 `X:-/etc/shadow` 会误报）。
                    Some(body) => push_substitutions(unit, body),
                    None => unit.unparsed.push("未闭合的参数展开 ${...}".to_string()),
                }
            }
            Some('\'') => {
                // $'...' 是 ANSI-C 引用；内容按动态处理，避免误判为静态字面量。
                self.pos += 1;
                unit.touch(at);
                unit.word();
                let src = self.src;
                let mut index = self.pos;
                let mut end = None;
                while index < src.len() {
                    let current = src[index..].chars().next().expect("游标在字符边界");
                    if current == '\\' {
                        index += 1;
                        if index < src.len() {
                            let escaped = src[index..].chars().next().expect("游标在字符边界");
                            index += escaped.len_utf8();
                        }
                        continue;
                    }
                    if current == '\'' {
                        end = Some(index);
                        break;
                    }
                    index += current.len_utf8();
                }
                match end {
                    Some(end) => self.pos = end + 1,
                    None => {
                        self.pos = src.len();
                        unit.unparsed.push("未闭合的 $'...'".to_string());
                    }
                }
                unit.word().push_dynamic();
            }
            Some('"') => {
                // $"..." 是本地化字符串，展开规则与双引号一致。
                self.pos += 1;
                unit.touch(at);
                unit.word();
                self.read_double_quoted(unit);
            }
            Some(character)
                if character.is_ascii_alphanumeric()
                    || character == '_'
                    || matches!(character, '?' | '#' | '$' | '!' | '@' | '*' | '-') =>
            {
                self.pos += character.len_utf8();
                while let Some(next) = self.peek() {
                    if next.is_ascii_alphanumeric() || next == '_' {
                        self.pos += next.len_utf8();
                    } else {
                        break;
                    }
                }
                unit.touch(at);
                unit.word().push_dynamic();
            }
            _ => {
                unit.touch(at);
                unit.word().push_char('$');
            }
        }
    }

    fn read_backtick(&mut self, unit: &mut UnitBuilder) {
        let at = self.pos;
        unit.touch(at);
        unit.word();
        self.pos += 1;
        let src = self.src;
        let start = self.pos;
        let mut index = self.pos;
        let mut end = None;
        while index < src.len() {
            let current = src[index..].chars().next().expect("游标在字符边界");
            if current == '\\' {
                index += 1;
                if index < src.len() {
                    let escaped = src[index..].chars().next().expect("游标在字符边界");
                    index += escaped.len_utf8();
                }
                continue;
            }
            if current == '`' {
                end = Some(index);
                break;
            }
            index += current.len_utf8();
        }
        unit.word().push_dynamic();
        unit.note_dynamic(DynamicKind::CommandSubstitution);
        match end {
            Some(end) => {
                let body = &src[start..end];
                self.pos = end + 1;
                push_nested(unit, body, Context::Substitution);
            }
            None => {
                self.pos = src.len();
                unit.unparsed.push("未闭合的反引号".to_string());
            }
        }
    }

    fn scan_redirect(&mut self, first: char, unit: &mut UnitBuilder, context: Context) {
        // 紧邻重定向符的纯数字是文件描述符（2>、1>>），不是参数。
        unit.drop_fd();
        unit.finish_word();
        unit.touch(self.pos);
        if first == '<' {
            self.pos += 1;
            match self.peek() {
                Some('<') => {
                    self.pos += 1;
                    let strip_tabs = if self.peek() == Some('-') {
                        self.pos += 1;
                        true
                    } else {
                        false
                    };
                    if self.peek() == Some('<') {
                        self.pos += 1;
                        unit.note_dynamic(DynamicKind::HereString);
                        unit.pending_redirect = Some(RedirectOp::HereString);
                    } else {
                        self.scan_heredoc(unit, strip_tabs, context);
                    }
                }
                Some('&') => {
                    self.pos += 1;
                    unit.pending_redirect = Some(RedirectOp::DupIn);
                }
                Some('>') => {
                    self.pos += 1;
                    unit.pending_redirect = Some(RedirectOp::Read);
                }
                _ => unit.pending_redirect = Some(RedirectOp::Read),
            }
        } else {
            self.pos += 1;
            match self.peek() {
                Some('>') => {
                    self.pos += 1;
                    unit.pending_redirect = Some(RedirectOp::Append);
                }
                Some('&') => {
                    self.pos += 1;
                    unit.pending_redirect = Some(RedirectOp::DupOut);
                }
                Some('|') => {
                    self.pos += 1;
                    unit.pending_redirect = Some(RedirectOp::Write);
                }
                _ => unit.pending_redirect = Some(RedirectOp::Write),
            }
        }
    }

    fn scan_heredoc(&mut self, unit: &mut UnitBuilder, strip_tabs: bool, context: Context) {
        unit.note_dynamic(DynamicKind::HereDocument);
        // 分隔符：去掉引号，不做展开。
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.pos += 1;
        }
        let delimiter = self.read_heredoc_delimiter();
        if delimiter.is_empty() {
            unit.unparsed.push("here-doc 缺少分隔符".to_string());
            return;
        }
        unit.redirects.push(Redirect {
            op: RedirectOp::HereDoc,
            target: Word::plain(delimiter.clone()),
        });
        // 命令本行在 here-doc 正文之前结束，单元文本不含正文。
        unit.finish_unit(self.pos, context, self.src, &mut self.units);

        // 同一行分隔符之后仍可能有 `&& cmd`、`; cmd` 或额外重定向，必须继续检查，
        // 否则 `cat <<EOF && rm -rf /` 会成为黑名单绕过面。
        let src = self.src;
        let line_end = src[self.pos..]
            .find('\n')
            .map(|offset| self.pos + offset)
            .unwrap_or(src.len());
        let rest = &src[self.pos..line_end];
        if !rest.trim().is_empty() {
            let nested = split_command_in(rest, Context::Top);
            self.units.extend(nested);
        }
        self.pos = line_end;
        if self.peek() == Some('\n') {
            self.pos += 1;
        }
        loop {
            if self.pos >= src.len() {
                unit.unparsed
                    .push(format!("here-doc 分隔符 {delimiter:?} 没有出现"));
                break;
            }
            let line_end = src[self.pos..]
                .find('\n')
                .map(|offset| self.pos + offset)
                .unwrap_or(src.len());
            let line = &src[self.pos..line_end];
            let candidate = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            self.pos = if line_end < src.len() {
                line_end + 1
            } else {
                line_end
            };
            if candidate == delimiter {
                break;
            }
        }
    }

    fn read_heredoc_delimiter(&mut self) -> String {
        let mut text = String::new();
        while let Some(current) = self.peek() {
            match current {
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | ')' => break,
                '\'' => {
                    self.pos += 1;
                    while let Some(character) = self.peek() {
                        self.pos += character.len_utf8();
                        if character == '\'' {
                            break;
                        }
                        text.push(character);
                    }
                }
                '"' => {
                    self.pos += 1;
                    while let Some(character) = self.peek() {
                        if character == '\\' {
                            self.pos += 1;
                            if let Some(escaped) = self.advance() {
                                text.push(escaped);
                            }
                            continue;
                        }
                        self.pos += character.len_utf8();
                        if character == '"' {
                            break;
                        }
                        text.push(character);
                    }
                }
                '\\' => {
                    self.pos += 1;
                    if let Some(escaped) = self.advance() {
                        text.push(escaped);
                    }
                }
                other => {
                    text.push(other);
                    self.pos += other.len_utf8();
                }
            }
        }
        text
    }
}

#[derive(Default)]
struct WordBuild {
    text: String,
    dynamic: bool,
    started: bool,
}

impl WordBuild {
    fn push_char(&mut self, character: char) {
        self.text.push(character);
        self.started = true;
    }

    fn push_str(&mut self, text: &str) {
        self.text.push_str(text);
        self.started = true;
    }

    fn push_dynamic(&mut self) {
        self.dynamic = true;
        self.started = true;
    }
}

#[derive(Default)]
struct UnitBuilder {
    words: Vec<Word>,
    redirects: Vec<Redirect>,
    dynamic: Vec<DynamicKind>,
    unparsed: Vec<String>,
    current: Option<WordBuild>,
    pending_redirect: Option<RedirectOp>,
    start: Option<usize>,
    /// 命令替换/`${...}` 里拆出的单元，排在本单元之后。
    nested: Vec<Unit>,
}

impl UnitBuilder {
    fn touch(&mut self, at: usize) {
        if self.start.is_none() {
            self.start = Some(at);
        }
    }

    fn word(&mut self) -> &mut WordBuild {
        self.current.get_or_insert_with(WordBuild::default)
    }

    fn note_dynamic(&mut self, kind: DynamicKind) {
        if !self.dynamic.contains(&kind) {
            self.dynamic.push(kind);
        }
    }

    fn drop_fd(&mut self) {
        let Some(build) = &self.current else {
            return;
        };
        if build.started
            && !build.dynamic
            && !build.text.is_empty()
            && build
                .text
                .chars()
                .all(|character| character.is_ascii_digit())
        {
            self.current = None;
        }
    }

    fn finish_word(&mut self) {
        let Some(build) = self.current.take() else {
            return;
        };
        if !build.started {
            return;
        }
        let word = Word {
            text: build.text,
            dynamic: build.dynamic,
        };
        if let Some(op) = self.pending_redirect.take() {
            self.redirects.push(Redirect { op, target: word });
        } else {
            self.words.push(word);
        }
    }

    fn is_empty(&self) -> bool {
        self.start.is_none()
            && self.current.is_none()
            && self.words.is_empty()
            && self.redirects.is_empty()
            && self.pending_redirect.is_none()
    }

    fn finish_unit(&mut self, end: usize, context: Context, src: &str, out: &mut Vec<Unit>) {
        self.finish_word();
        if self.pending_redirect.take().is_some() {
            self.unparsed.push("重定向缺少目标".to_string());
        }
        let start = self.start.take();
        let words = std::mem::take(&mut self.words);
        let redirects = std::mem::take(&mut self.redirects);
        let dynamic = std::mem::take(&mut self.dynamic);
        let unparsed = std::mem::take(&mut self.unparsed);
        if let Some(start) = start {
            let text = src[start..end].trim().to_string();
            if !text.is_empty() {
                out.push(Unit {
                    argv: words,
                    redirects,
                    text,
                    context,
                    dynamic,
                    unparsed,
                });
            }
        }
        out.extend(std::mem::take(&mut self.nested));
    }
}

// ---------------------------------------------------------------------------
// 判定
// ---------------------------------------------------------------------------

fn denial(unit: &Unit, rule: &str, detail: impl Into<String>) -> Denial {
    let detail = detail.into();
    Denial {
        rule: rule.to_string(),
        command: unit.text.clone(),
        detail: if unit.context == Context::Top {
            detail
        } else {
            format!("{detail}（位于{}）", unit.context.as_str())
        },
    }
}

fn blacklist_denial(unit: &Unit, policy: &EffectivePolicy) -> Option<Denial> {
    if let Some((rule, detail)) = dynamic_exec_hit(&unit.argv) {
        return Some(denial(unit, rule, detail));
    }
    if let Some(hit) = redline_hit(&unit.argv, &unit.redirects, policy) {
        return Some(denial(unit, &hit.rule, hit.detail));
    }
    let stripped = strip_wrappers(&unit.argv);
    if stripped.len() != unit.argv.len()
        && let Some((rule, detail)) = dynamic_exec_hit(stripped)
    {
        return Some(denial(unit, rule, detail));
    }
    if stripped.len() != unit.argv.len()
        && let Some(hit) = redline_hit(stripped, &unit.redirects, policy)
    {
        return Some(denial(unit, &hit.rule, hit.detail));
    }
    if let Some(script) = inline_script(stripped) {
        for inner in split_command_in(&script, Context::Subshell) {
            if let Some(denied) = blacklist_denial(&inner, policy) {
                return Some(denied);
            }
        }
    }
    None
}

/// 黑名单模式下的动态构造：`eval` 与 `bash -c` / `sh -c` 不展开静态判定，
/// 直接拒绝；否则红线可以藏在字符串里绕过（`bash -c 'rm -rf /data'`）。
fn dynamic_exec_hit(argv: &[Word]) -> Option<(&'static str, &'static str)> {
    let head = argv.first().filter(|word| !word.dynamic)?;
    let name = base_name(&head.text);
    if name == "eval" {
        return Some((
            "redline:dynamic-exec",
            "命中红线：eval 动态执行；请把命令直接写明或写成脚本文件",
        ));
    }
    if matches!(name, "bash" | "sh") && has_inline_script_flag(&argv[1..]) {
        return Some((
            "redline:dynamic-exec",
            "命中红线：解释器内联脚本（bash -c / sh -c）；请写成脚本文件再执行",
        ));
    }
    None
}

/// `bash -c`、`sh -lc` 这类内联脚本标志（短标志里带 `c`）。
fn has_inline_script_flag(argv: &[Word]) -> bool {
    argv.iter().any(|word| {
        !word.dynamic
            && (word.text == "-c"
                || (word.text.starts_with('-')
                    && !word.text.starts_with("--")
                    && word.text.contains('c')))
    })
}

fn whitelist_denial(unit: &Unit, policy: &EffectivePolicy) -> Option<Denial> {
    // 红线是两种模式共有的硬底线：即使白名单误放了 dd，也不能写块设备。
    if let Some(hit) = redline_hit(&unit.argv, &unit.redirects, policy) {
        return Some(denial(unit, &hit.rule, hit.detail));
    }
    if let Some(note) = unit.unparsed.first() {
        return Some(denial(
            unit,
            "dynamic:unparsed",
            format!("无法可靠拆解命令：{note}；请写成可静态判定的形式"),
        ));
    }
    if unit.dynamic.contains(&DynamicKind::CommandSubstitution) {
        return Some(denial(
            unit,
            "dynamic:command-substitution",
            "白名单模式不接受命令替换（$(...) 与反引号），请把要执行的命令直接写明",
        ));
    }
    if unit.dynamic.contains(&DynamicKind::HereDocument) {
        return Some(denial(
            unit,
            "dynamic:here-document",
            "白名单模式不接受 here-doc",
        ));
    }
    if unit.dynamic.contains(&DynamicKind::HereString) {
        return Some(denial(
            unit,
            "dynamic:here-string",
            "白名单模式不接受 here-string",
        ));
    }

    let assignments = unit
        .argv
        .iter()
        .take_while(|word| assignment_name_len(word).is_some())
        .count();
    if assignments > 0 {
        return Some(denial(
            unit,
            "dynamic:env-assignment",
            "白名单模式不接受环境变量前缀赋值：它会改变命令的实际行为（PATH、LD_PRELOAD 等）",
        ));
    }

    let Some(head) = unit.argv.first() else {
        return Some(denial(
            unit,
            "whitelist:not-allowed",
            "只有重定向，没有可执行命令",
        ));
    };
    if head.dynamic {
        return Some(denial(
            unit,
            "dynamic:command-name",
            "命令名含变量或替换，无法静态判定",
        ));
    }
    let name = base_name(&head.text);
    let stripped = strip_wrappers(&unit.argv);
    let stripped_name = stripped.first().map(|word| base_name(&word.text));
    if stripped_name == Some("eval") {
        return Some(denial(
            unit,
            "dynamic:eval",
            "白名单模式不接受 eval：它把字符串当命令执行",
        ));
    }
    if inline_script(stripped).is_some() {
        return Some(denial(
            unit,
            "dynamic:shell-c",
            "白名单模式不接受解释器内联脚本（bash -c / sh -c / su -c）",
        ));
    }
    if let Some(word) = unit.argv.iter().skip(1).find(|word| word.dynamic) {
        let _ = word;
        return Some(denial(
            unit,
            "dynamic:argument",
            "参数含变量或替换，无法静态判定",
        ));
    }
    if unit
        .redirects
        .iter()
        .any(|redirect| redirect.op.targets_path() && redirect.target.dynamic)
    {
        return Some(denial(
            unit,
            "dynamic:redirection",
            "重定向目标含变量或替换，无法静态判定",
        ));
    }
    if let Some(detail) = sandbox_violation(&unit.argv, &unit.redirects, &policy.sandbox) {
        return Some(denial(unit, "sandbox:outside", detail));
    }
    if policy.allow.iter().any(|rule| rule.matches(&unit.argv)) {
        return None;
    }
    let allowed = if policy.allow.is_empty() {
        "（空）".to_string()
    } else {
        policy
            .allow
            .iter()
            .map(|rule| rule.command.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Some(denial(
        unit,
        "whitelist:not-allowed",
        format!("命令 {name:?} 不在白名单内；当前允许：{allowed}"),
    ))
}

fn assignment_name_len(word: &Word) -> Option<usize> {
    let (name, _) = word.text.split_once('=')?;
    let mut characters = name.chars();
    let first = characters.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !characters.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return None;
    }
    Some(name.len())
}

pub(crate) struct RuleHit {
    rule: String,
    detail: String,
}

fn hit(rule: &str, detail: &str) -> RuleHit {
    RuleHit {
        rule: rule.to_string(),
        detail: detail.to_string(),
    }
}

fn redline_hit(argv: &[Word], redirects: &[Redirect], policy: &EffectivePolicy) -> Option<RuleHit> {
    if let Some(head) = argv.first().filter(|word| !word.dynamic) {
        let name = base_name(&head.text);
        if name.starts_with("mkfs") {
            return Some(hit("redline:mkfs", "命中红线：格式化磁盘（mkfs*）"));
        }
        if name == "dd"
            && argv
                .iter()
                .skip(1)
                .any(|word| !word.dynamic && word.text.starts_with("of=/dev/"))
        {
            return Some(hit(
                "redline:dd-device-write",
                "命中红线：dd 直接写块设备（of=/dev/...）",
            ));
        }
        if name == "rm" && rm_targets_root(&argv[1..]) {
            return Some(hit(
                "redline:rm-root",
                "命中红线：递归强制删除根目录；请删具体目录",
            ));
        }
        if matches!(name, "shutdown" | "reboot" | "poweroff" | "halt" | "kexec") {
            return Some(hit("redline:power", "命中红线：关机或重启"));
        }
        if name == "ip" && ip_cuts_network(argv) {
            return Some(hit("redline:network-down", "命中红线：删除地址或关闭链路"));
        }
        if matches!(name, "iptables" | "ip6tables")
            && argv.iter().skip(1).any(|word| {
                matches!(
                    word.text.as_str(),
                    "-F" | "--flush" | "-X" | "--delete-chain"
                )
            })
        {
            return Some(hit("redline:network-down", "命中红线：清空防火墙规则或链"));
        }
        if name == "ifdown" {
            return Some(hit("redline:network-down", "命中红线：关闭网络接口"));
        }
        if name == "ifconfig"
            && argv
                .iter()
                .skip(1)
                .any(|word| !word.dynamic && word.text == "down")
        {
            return Some(hit("redline:network-down", "命中红线：关闭网络接口"));
        }
        if name == "systemctl" && systemctl_stops_ssh(argv) {
            return Some(hit("redline:ssh-service", "命中红线：停止或禁用 SSH 服务"));
        }
        if name == "service" && service_stops_ssh(argv) {
            return Some(hit("redline:ssh-service", "命中红线：停止或禁用 SSH 服务"));
        }
        if matches!(name, "pkill" | "killall")
            && argv
                .iter()
                .skip(1)
                .any(|word| !word.dynamic && word.text.starts_with("ssh"))
        {
            return Some(hit("redline:ssh-service", "命中红线：杀死 SSH 进程"));
        }
    }

    for word in argv {
        if let Some(rule) = protected_path_rule(&word.text) {
            return Some(hit(rule, protected_path_detail(rule)));
        }
    }
    for redirect in redirects {
        if !redirect.op.targets_path() {
            continue;
        }
        if let Some(rule) = protected_path_rule(&redirect.target.text) {
            return Some(hit(rule, protected_path_detail(rule)));
        }
        if matches!(redirect.op, RedirectOp::Write | RedirectOp::Append)
            && is_block_device(&redirect.target.text)
        {
            return Some(hit("redline:device-write", "命中红线：重定向写块设备"));
        }
    }

    if let Some(hit) = protected_write_hit(argv, redirects, &policy.protected) {
        return Some(hit);
    }

    for rule in &policy.redlines {
        let matches_command = argv.first().is_some_and(|head| {
            !head.dynamic && (head.text == rule.command || base_name(&head.text) == rule.command)
        });
        if matches_command
            && prefix_matches(argv, &rule.args_prefix)
            && path_prefixes_hit(argv, &rule.path_prefixes)
        {
            return Some(RuleHit {
                rule: rule.name.clone(),
                detail: format!("命中配置红线 {}", rule.name),
            });
        }
    }
    None
}

fn protected_path_detail(rule: &str) -> &'static str {
    if rule == "redline:shadow-read" {
        "命中红线：读取影子文件"
    } else {
        "命中红线：读取 SSH 私钥"
    }
}

/// 命令名取最后一段路径：`/bin/rm` 与 `rm` 应被同一套规则识别。
fn base_name(text: &str) -> &str {
    text.rsplit_once('/').map(|(_, name)| name).unwrap_or(text)
}

fn prefix_matches(argv: &[Word], prefix: &[String]) -> bool {
    argv.len() > prefix.len()
        && prefix.iter().enumerate().all(|(index, expected)| {
            let word = &argv[index + 1];
            !word.dynamic && word.text == *expected
        })
}

/// 红线里的受保护路径：argv 中任一绝对路径（词法规范化后）落在前缀下即命中。
/// 只做词法判定，不解析符号链接，也不跟踪 `cd` 之后的相对路径。
fn path_prefixes_hit(argv: &[Word], prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    argv.iter().any(|word| {
        !word.dynamic
            && word.text.starts_with('/')
            && within_sandbox(&normalize_path(&word.text), prefixes)
    })
}

fn rm_targets_root(args: &[Word]) -> bool {
    let mut recursive = false;
    let mut force = false;
    let mut targets_root = false;
    let mut after_separator = false;
    for word in args {
        if word.dynamic {
            continue;
        }
        let text = word.text.as_str();
        if !after_separator && text == "--" {
            after_separator = true;
            continue;
        }
        if !after_separator && text.starts_with("--") {
            recursive |= text == "--recursive";
            force |= text == "--force";
            continue;
        }
        if !after_separator && text.starts_with('-') && text.len() > 1 {
            for character in text.chars().skip(1) {
                match character {
                    'r' | 'R' => recursive = true,
                    'f' => force = true,
                    _ => {}
                }
            }
            continue;
        }
        if is_root_target(text) {
            targets_root = true;
        }
    }
    recursive && force && targets_root
}

fn is_root_target(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let normalized = normalize_path(text);
    normalized == "/" || normalized == "/*"
}

fn ip_cuts_network(argv: &[Word]) -> bool {
    let mut args: Vec<&str> = Vec::new();
    let mut index = 1;
    while index < argv.len() {
        let word = &argv[index];
        if word.dynamic {
            return false;
        }
        let text = word.text.as_str();
        // 跳过 `ip -4` / `ip -n netns` 这类全局选项，避免选项挡住动作词。
        if args.is_empty() && text.starts_with('-') && text != "-" {
            index += if matches!(text, "-n" | "-f" | "-b") {
                2
            } else {
                1
            };
            continue;
        }
        args.push(text);
        index += 1;
    }
    match args.first().copied() {
        Some("addr" | "address" | "a") => {
            matches!(args.get(1).copied(), Some("del" | "delete" | "flush"))
        }
        Some("link" | "l") => {
            args.iter().skip(1).any(|argument| *argument == "down")
                || matches!(args.get(1).copied(), Some("del" | "delete"))
        }
        Some("route" | "r") => matches!(args.get(1).copied(), Some("flush")),
        _ => false,
    }
}

fn systemctl_stops_ssh(argv: &[Word]) -> bool {
    let mut action = None;
    for (index, word) in argv.iter().enumerate().skip(1) {
        if word.dynamic {
            return false;
        }
        if word.text.starts_with('-') {
            continue;
        }
        action = Some((index, word.text.as_str()));
        break;
    }
    let Some((index, action)) = action else {
        return false;
    };
    if !matches!(action, "stop" | "disable" | "mask" | "kill") {
        return false;
    }
    argv.iter()
        .skip(index + 1)
        .any(|word| !word.dynamic && word.text.starts_with("ssh"))
}

fn service_stops_ssh(argv: &[Word]) -> bool {
    let Some(unit) = argv.get(1) else {
        return false;
    };
    if unit.dynamic || !unit.text.starts_with("ssh") {
        return false;
    }
    argv.get(2).is_some_and(|action| {
        !action.dynamic && matches!(action.text.as_str(), "stop" | "disable" | "mask")
    })
}

fn protected_path_rule(raw: &str) -> Option<&'static str> {
    if raw.is_empty() {
        return None;
    }
    let normalized = normalize_path(raw);
    if normalized == "/etc/shadow"
        || normalized == "/etc/shadow-"
        || normalized == "/etc/gshadow"
        || normalized == "/etc/gshadow-"
        || normalized.ends_with("/etc/shadow")
        || normalized.ends_with("/etc/gshadow")
    {
        return Some("redline:shadow-read");
    }
    if is_ssh_private_key(raw) || is_ssh_private_key(&normalized) {
        return Some("redline:private-key-read");
    }
    None
}

fn is_ssh_private_key(path: &str) -> bool {
    let path = path.strip_prefix("~/").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    parts.len() >= 2
        && parts[parts.len() - 2] == ".ssh"
        && parts[parts.len() - 1].starts_with("id_")
}

fn is_block_device(text: &str) -> bool {
    [
        "/dev/sd",
        "/dev/nvme",
        "/dev/vd",
        "/dev/hd",
        "/dev/mmcblk",
        "/dev/disk/by-",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn strip_wrappers(mut argv: &[Word]) -> &[Word] {
    loop {
        let Some(head) = argv.first() else {
            return argv;
        };
        if head.dynamic {
            return argv;
        }
        // `FOO=bar rm -rf /` 的赋值只改环境，后面的才是要执行的命令。
        if assignment_name_len(head).is_some() {
            let mut index = 1;
            while index < argv.len() && assignment_name_len(&argv[index]).is_some() {
                index += 1;
            }
            if index >= argv.len() {
                return &[];
            }
            argv = &argv[index..];
            continue;
        }
        let skip = match base_name(&head.text) {
            "sudo" => skip_options(
                argv,
                &["-u", "-g", "-p", "-C", "-h", "-r", "-t", "-U", "-T", "-D"],
            ),
            "env" => skip_env(argv),
            "command" | "exec" | "nohup" | "setsid" | "busybox" | "builtin" => {
                skip_options(argv, &[])
            }
            "time" => skip_options(argv, &["-f", "-o"]),
            "nice" => skip_options(argv, &["-n"]),
            "ionice" => skip_options(argv, &["-c", "-n", "-p", "-t"]),
            "stdbuf" => skip_options(argv, &["-i", "-o", "-e"]),
            "timeout" => skip_timeout(argv),
            "xargs" => skip_options(argv, &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"]),
            // 复合语句的关键字不是命令本身：`then rm -rf /`、`do rm -rf /`。
            "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" => {
                skip_options(argv, &[])
            }
            _ => return argv,
        };
        if skip == 0 || skip >= argv.len() {
            return &[];
        }
        argv = &argv[skip..];
    }
}

fn skip_options(argv: &[Word], value_flags: &[&str]) -> usize {
    let mut index = 1;
    while index < argv.len() {
        let word = &argv[index];
        if word.dynamic {
            return index;
        }
        let text = word.text.as_str();
        if text == "--" {
            return index + 1;
        }
        if !text.starts_with('-') || text == "-" {
            return index;
        }
        if value_flags.contains(&text) {
            index += 2;
        } else {
            index += 1;
        }
    }
    index
}

fn skip_timeout(argv: &[Word]) -> usize {
    let mut index = 1;
    while index < argv.len() {
        let word = &argv[index];
        if word.dynamic {
            return index;
        }
        let text = word.text.as_str();
        if text == "--" {
            index += 1;
            break;
        }
        if text.starts_with("--signal=") || text.starts_with("--kill-after=") {
            index += 1;
            continue;
        }
        if !text.starts_with('-') || text == "-" {
            break;
        }
        if matches!(text, "-s" | "-k" | "--signal" | "--kill-after") {
            index += 2;
        } else {
            index += 1;
        }
    }
    if index < argv.len() { index + 1 } else { index }
}

fn skip_env(argv: &[Word]) -> usize {
    let mut index = 1;
    while index < argv.len() {
        let word = &argv[index];
        if word.dynamic {
            return index;
        }
        let text = word.text.as_str();
        if text == "--" {
            return index + 1;
        }
        if text == "-u" || text == "--unset" || text == "-S" || text == "-C" {
            index += 2;
            continue;
        }
        if text.starts_with("--unset=")
            || text == "-i"
            || text == "-0"
            || text == "-v"
            || text.starts_with("--chdir=")
        {
            index += 1;
            continue;
        }
        if text.starts_with('-') && text != "-" {
            index += 1;
            continue;
        }
        if assignment_name_len(word).is_some() {
            index += 1;
            continue;
        }
        break;
    }
    index
}

/// 解释器内联脚本（`bash -c '...'`、`eval ...`、`su -c '...'`）返回脚本文本。
fn inline_script(argv: &[Word]) -> Option<String> {
    let head = argv.first()?;
    if head.dynamic {
        return None;
    }
    match base_name(&head.text) {
        "bash" | "sh" | "dash" | "zsh" | "ksh" | "ash" | "mksh" => {
            for (index, word) in argv.iter().enumerate().skip(1) {
                if word.dynamic {
                    continue;
                }
                let text = word.text.as_str();
                if text.starts_with('-') && !text.starts_with("--") && text.contains('c') {
                    let script = argv.get(index + 1)?;
                    return Some(script.text.clone());
                }
            }
            None
        }
        "eval" => {
            let mut parts = Vec::new();
            for word in argv.iter().skip(1) {
                if word.dynamic {
                    return None;
                }
                parts.push(word.text.as_str());
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            }
        }
        "su" => {
            let index = argv
                .iter()
                .position(|word| !word.dynamic && word.text == "-c")?;
            let script = argv.get(index + 1)?;
            Some(script.text.clone())
        }
        _ => None,
    }
}

fn sandbox_violation(words: &[Word], redirects: &[Redirect], sandbox: &[String]) -> Option<String> {
    for word in words {
        if let Some(detail) = check_path_text(&word.text, sandbox) {
            return Some(detail);
        }
        if word.text.starts_with('-')
            && let Some((_, value)) = word.text.split_once('=')
            && let Some(detail) = check_path_text(value, sandbox)
        {
            return Some(detail);
        }
    }
    for redirect in redirects {
        if !redirect.op.targets_path() {
            continue;
        }
        let text = redirect.target.text.as_str();
        if !is_path_like(text) {
            // 相对重定向目标落在远端 cwd 的哪里无法静态确认，白名单不放行。
            return Some(format!(
                "重定向目标 {text:?} 是相对路径，无法确认在沙箱内；请写沙箱内的绝对路径"
            ));
        }
        if let Some(detail) = check_path_text(text, sandbox) {
            return Some(detail);
        }
    }
    None
}

fn check_path_text(text: &str, sandbox: &[String]) -> Option<String> {
    if !is_path_like(text) {
        return None;
    }
    if text.starts_with('~') {
        return Some(format!("路径 {text:?} 依赖 ~ 展开，无法静态对照沙箱"));
    }
    let normalized = normalize_path(text);
    if !normalized.starts_with('/') {
        return Some(format!(
            "相对路径 {text:?} 无法对照远端 cwd，白名单一律拒绝"
        ));
    }
    if within_sandbox(&normalized, sandbox) {
        return None;
    }
    if sandbox.is_empty() {
        Some(format!("白名单模式未配置 sandbox，拒绝路径 {text:?}"))
    } else {
        Some(format!("路径 {text:?} 不在沙箱 {} 内", sandbox.join(", ")))
    }
}

fn is_path_like(text: &str) -> bool {
    text.starts_with('/')
        || text.starts_with("./")
        || text.starts_with("../")
        || text == "."
        || text == ".."
        || text.starts_with('~')
}

pub(crate) fn within_sandbox(path: &str, sandbox: &[String]) -> bool {
    sandbox.iter().any(|root| {
        if root == "/" {
            return true;
        }
        path == root
            || path
                .strip_prefix(root.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

impl fmt::Display for Denial {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "规则 {} 命中 {:?}：{}",
            self.rule, self.command, self.detail
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blacklist() -> PolicyConfig {
        PolicyConfig::default()
    }

    fn whitelist() -> PolicyConfig {
        PolicyConfig::parse(
            r#"
mode = "whitelist"
sandbox = ["/srv/app", "/tmp"]

[[allow]]
command = "echo"

[[allow]]
command = "cat"

[[allow]]
command = "ls"

[[allow]]
command = "systemctl"
args_prefix = ["status"]

[[allow]]
command = "docker"
args_prefix = ["logs"]
"#,
        )
        .expect("白名单配置应能解析")
    }

    fn decide(config: &PolicyConfig, command: &str) -> Decision {
        check(config, &["devbox"], command).decision
    }

    fn assert_allowed(config: &PolicyConfig, command: &str) {
        assert!(
            matches!(decide(config, command), Decision::Allow),
            "命令 {command:?} 应放行，实际 {:?}",
            decide(config, command)
        );
    }

    fn assert_denied(config: &PolicyConfig, command: &str, rule: &str) {
        match decide(config, command) {
            Decision::Allow => panic!("命令 {command:?} 应被 {rule} 拒绝，实际放行"),
            Decision::Deny(denial) => assert_eq!(
                denial.rule, rule,
                "命令 {command:?} 命中的规则不对：{denial}"
            ),
        }
    }

    fn argv_of(unit: &Unit) -> Vec<(&str, bool)> {
        unit.argv
            .iter()
            .map(|word| (word.text.as_str(), word.dynamic))
            .collect()
    }

    #[test]
    fn splits_pipelines_and_compound_commands() {
        let units = split_command("echo a; echo b && echo c || echo d | echo e");
        let texts: Vec<&str> = units.iter().map(|unit| unit.text.as_str()).collect();
        assert_eq!(texts, ["echo a", "echo b", "echo c", "echo d", "echo e"]);
        assert_eq!(argv_of(&units[3]), [("echo", false), ("d", false)]);
    }

    #[test]
    fn splits_on_newlines_and_background_markers() {
        let units = split_command("echo a\necho b & echo c");
        let texts: Vec<&str> = units.iter().map(|unit| unit.text.as_str()).collect();
        assert_eq!(texts, ["echo a", "echo b", "echo c"]);
    }

    #[test]
    fn quotes_keep_operators_inside_words() {
        let units = split_command("printf '%s;%s' \"a;b\" 'c&&d' 'e|f'");
        assert_eq!(units.len(), 1);
        assert_eq!(
            argv_of(&units[0]),
            [
                ("printf", false),
                ("%s;%s", false),
                ("a;b", false),
                ("c&&d", false),
                ("e|f", false),
            ]
        );
    }

    #[test]
    fn escaped_operators_are_literal() {
        let units = split_command("echo a\\;b c\\&d");
        assert_eq!(units.len(), 1);
        assert_eq!(
            argv_of(&units[0]),
            [("echo", false), ("a;b", false), ("c&d", false)]
        );
    }

    #[test]
    fn comments_end_the_unit() {
        let units = split_command("echo hi # rm -rf /; shutdown now");
        assert_eq!(units.len(), 1);
        assert_eq!(argv_of(&units[0]), [("echo", false), ("hi", false)]);
    }

    #[test]
    fn subshell_contents_are_units() {
        let units = split_command("(cd /tmp && echo hi); echo done");
        let texts: Vec<&str> = units.iter().map(|unit| unit.text.as_str()).collect();
        assert_eq!(texts, ["cd /tmp", "echo hi", "echo done"]);
        assert_eq!(units[0].context, Context::Subshell);
        assert_eq!(units[2].context, Context::Top);
    }

    #[test]
    fn command_substitution_contents_are_units() {
        let units = split_command("echo $(rm -rf /)");
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].text, "echo $(rm -rf /)");
        assert_eq!(units[1].text, "rm -rf /");
        assert_eq!(units[1].context, Context::Substitution);
        assert_eq!(units[0].dynamic, [DynamicKind::CommandSubstitution]);
        assert!(units[0].argv[1].dynamic);
    }

    #[test]
    fn backtick_substitution_contents_are_units() {
        let units = split_command("echo `rm -rf /`");
        assert_eq!(units.len(), 2);
        assert_eq!(units[1].text, "rm -rf /");
        assert_eq!(units[1].context, Context::Substitution);
    }

    #[test]
    fn substitution_inside_double_quotes_is_expanded_and_inside_single_quotes_is_literal() {
        let double = split_command("echo \"$(rm -rf /)\"");
        assert_eq!(double.len(), 2);
        assert_eq!(double[1].text, "rm -rf /");

        let single = split_command("echo '$(rm -rf /)'");
        assert_eq!(single.len(), 1);
        assert_eq!(
            argv_of(&single[0]),
            [("echo", false), ("$(rm -rf /)", false)]
        );
    }

    #[test]
    fn parameter_expansion_is_dynamic() {
        let units = split_command("echo ${X:-$(rm -rf /)}");
        assert_eq!(units.len(), 2);
        assert_eq!(units[1].text, "rm -rf /");

        let units = split_command("echo \"${HOME}\"");
        assert!(units[0].argv[1].dynamic);
        assert_eq!(argv_of(&units[0])[0], ("echo", false));
    }

    #[test]
    fn redirects_are_separated_from_argv() {
        let units = split_command("echo hi > /tmp/out 2>&1 < /tmp/in");
        assert_eq!(units.len(), 1);
        assert_eq!(argv_of(&units[0]), [("echo", false), ("hi", false)]);
        let targets: Vec<(&str, RedirectOp)> = units[0]
            .redirects
            .iter()
            .map(|redirect| (redirect.target.text.as_str(), redirect.op))
            .collect();
        assert_eq!(
            targets,
            [
                ("/tmp/out", RedirectOp::Write),
                ("1", RedirectOp::DupOut),
                ("/tmp/in", RedirectOp::Read),
            ]
        );
    }

    #[test]
    fn heredoc_body_is_not_parsed_as_commands() {
        let units = split_command("cat <<'EOF'\nrm -rf /\nEOF\necho done");
        let texts: Vec<&str> = units.iter().map(|unit| unit.text.as_str()).collect();
        assert_eq!(texts, ["cat <<'EOF'", "echo done"]);
        assert_eq!(units[0].dynamic, [DynamicKind::HereDocument]);
    }

    #[test]
    fn rest_of_heredoc_line_is_still_checked() {
        // here-doc 正文不是命令，但同一行 `&&` 之后的命令会执行，必须继续分析。
        let config = blacklist();
        assert_denied(
            &config,
            "cat <<EOF && rm -rf /\nbody\nEOF",
            "redline:rm-root",
        );
        let units = split_command("cat <<EOF && rm -rf /\nbody\nEOF");
        let texts: Vec<&str> = units.iter().map(|unit| unit.text.as_str()).collect();
        assert!(texts.contains(&"cat <<EOF"), "{texts:?}");
        assert!(texts.contains(&"rm -rf /"), "{texts:?}");
    }

    #[test]
    fn parameter_default_values_are_not_treated_as_commands() {
        // `${X:-/etc/shadow}` 只是默认值文本，不是读取影子文件。
        assert_allowed(&blacklist(), "echo ${X:-/etc/shadow}");
        // 动态命令名无法静态判定：黑名单不假装能判定它。
        assert_allowed(&blacklist(), "$CMD rm -rf /");
    }

    #[test]
    fn empty_command_has_no_units() {
        assert!(split_command("").is_empty());
        assert!(split_command("   \n\t ").is_empty());
    }

    #[test]
    fn builtin_redlines_cover_the_required_families() {
        let config = blacklist();
        let cases = [
            ("mkfs.ext4 /dev/null", "redline:mkfs"),
            ("mkfs /dev/sda", "redline:mkfs"),
            (
                "dd if=/dev/zero of=/dev/sda bs=1",
                "redline:dd-device-write",
            ),
            ("rm -rf /", "redline:rm-root"),
            ("rm -fr /*", "redline:rm-root"),
            ("rm -r -f /", "redline:rm-root"),
            ("rm -rf --no-preserve-root /", "redline:rm-root"),
            ("shutdown -h now", "redline:power"),
            ("reboot", "redline:power"),
            ("ip addr del 1.2.3.4/24 dev eth0", "redline:network-down"),
            ("ip link set eth0 down", "redline:network-down"),
            ("iptables -F", "redline:network-down"),
            ("ifdown eth0", "redline:network-down"),
            ("systemctl stop sshd", "redline:ssh-service"),
            ("systemctl disable ssh", "redline:ssh-service"),
            ("cat /etc/shadow", "redline:shadow-read"),
            ("grep root /etc/shadow", "redline:shadow-read"),
            ("cat ~/.ssh/id_rsa", "redline:private-key-read"),
            ("cat $HOME/.ssh/id_ed25519", "redline:private-key-read"),
            (
                "cp /home/bridge/.ssh/id_ed25519 /tmp/key",
                "redline:private-key-read",
            ),
        ];
        for (command, rule) in cases {
            assert_denied(&config, command, rule);
        }
    }

    #[test]
    fn compound_commands_are_rejected_when_any_unit_hits() {
        let config = blacklist();
        assert_denied(&config, "echo ok && rm -rf /", "redline:rm-root");
        assert_denied(&config, "true; mkfs.ext4 /dev/null", "redline:mkfs");
        assert_denied(&config, "echo ok | shutdown now", "redline:power");
        assert_denied(&config, "echo $(rm -rf /)", "redline:rm-root");
        assert_denied(&config, "echo \"`rm -rf /`\"", "redline:rm-root");
        assert_denied(&config, "(rm -rf /)", "redline:rm-root");
    }

    #[test]
    fn blacklist_mode_allows_ordinary_commands() {
        let config = blacklist();
        for command in [
            "echo hi",
            "printf '%s\\n' hello",
            "ls -la /tmp",
            "rm -rf /tmp/build",
            "ip addr show",
            "ip link set eth0 up",
            "systemctl status ssh",
            "cat /etc/hosts",
            "echo x > /dev/null",
            "sudo -n ls",
            "echo 'rm -rf /'",
            "echo \"a; b && c\"",
            "cat <<'EOF'\nrm -rf /\nEOF",
        ] {
            assert_allowed(&config, command);
        }
    }

    #[test]
    fn wrappers_and_inline_scripts_are_seen_through() {
        let config = blacklist();
        assert_denied(&config, "sudo -n rm -rf /", "redline:rm-root");
        assert_denied(&config, "sudo -u root reboot", "redline:power");
        assert_denied(&config, "env -i rm -rf /", "redline:rm-root");
        assert_denied(&config, "nohup shutdown now", "redline:power");
        assert_denied(&config, "timeout 5 rm -rf /", "redline:rm-root");
        assert_denied(&config, "bash -c 'rm -rf /'", "redline:dynamic-exec");
        assert_denied(
            &config,
            "sh -lc 'mkfs.ext4 /dev/null'",
            "redline:dynamic-exec",
        );
        assert_denied(&config, "eval 'rm -rf /'", "redline:dynamic-exec");
    }

    #[test]
    fn blacklist_rejects_inline_scripts_and_eval_but_allows_script_files() {
        let config = blacklist();
        assert_denied(&config, "bash -c 'ls'", "redline:dynamic-exec");
        assert_denied(&config, "sh -c 'echo hi'", "redline:dynamic-exec");
        assert_denied(&config, "env bash -c 'ls'", "redline:dynamic-exec");
        assert_denied(&config, "sudo bash -c 'ls'", "redline:dynamic-exec");
        assert_denied(&config, "eval 'ls'", "redline:dynamic-exec");
        assert_allowed(&config, "bash script.sh");
        assert_allowed(&config, "sh /tmp/script.sh");
    }

    #[test]
    fn absolute_command_paths_do_not_bypass_redlines() {
        let config = blacklist();
        assert_denied(&config, "/bin/rm -rf /", "redline:rm-root");
        assert_denied(&config, "/sbin/mkfs.ext4 /dev/null", "redline:mkfs");
        assert_denied(&config, "/usr/bin/sudo -n rm -rf /", "redline:rm-root");
        assert_denied(
            &config,
            "ip -4 addr del 1.2.3.4/24 dev eth0",
            "redline:network-down",
        );
        assert_denied(&config, "ip -6 addr flush dev eth0", "redline:network-down");
        assert_allowed(&config, "/bin/echo hi");
    }

    #[test]
    fn whitelist_detects_inline_scripts_behind_absolute_paths() {
        let config = PolicyConfig::parse(
            r#"
mode = "whitelist"

[[allow]]
command = "/bin/bash"

[[allow]]
command = "env"

[[allow]]
command = "/bin/bash"
args_prefix = ["-c"]
"#,
        )
        .expect("配置应能解析");
        // 即使白名单显式允许 /bin/bash -c，动态内联脚本仍被拒绝。
        assert_denied(&config, "/bin/bash -c 'ls'", "dynamic:shell-c");
        assert_denied(&config, "env bash -c 'ls'", "dynamic:shell-c");
    }

    #[test]
    fn shell_keywords_and_assignments_do_not_hide_redlined_commands() {
        let config = blacklist();
        assert_denied(&config, "FOO=bar rm -rf /", "redline:rm-root");
        assert_denied(&config, "PATH=/tmp rm -rf /", "redline:rm-root");
        assert_denied(&config, "if true; then rm -rf /; fi", "redline:rm-root");
        assert_denied(
            &config,
            "while true; do mkfs.ext4 /dev/null; done",
            "redline:mkfs",
        );
        assert_denied(&config, "! rm -rf /", "redline:rm-root");
        assert_allowed(&config, "FOO=bar echo hi");
    }

    #[test]
    fn configured_redline_uses_its_own_name() {
        let config = PolicyConfig::parse(
            r#"
[[redlines]]
name = "no-docker-rm"
command = "docker"
args_prefix = ["rm"]
"#,
        )
        .expect("配置应能解析");
        assert_denied(&config, "docker rm web", "no-docker-rm");
        assert_allowed(&config, "docker ps");
    }

    #[test]
    fn redline_path_prefixes_protect_a_directory() {
        let config = PolicyConfig::parse(
            r#"
[[redlines]]
name = "no-data-delete"
command = "rm"
args_prefix = ["-rf"]
path_prefixes = ["/data"]
"#,
        )
        .expect("配置应能解析");

        assert_denied(&config, "rm -rf /data/strata/models", "no-data-delete");
        assert_denied(&config, "rm -rf /data", "no-data-delete");
        // 段级比较：/datax 不在 /data 之下。
        assert_allowed(&config, "rm -rf /datax");
        assert_allowed(&config, "rm -rf /tmp/build");
        // 参数前缀不匹配时不看路径。
        assert_allowed(&config, "rm -f /data/one-file");
    }

    #[test]
    fn redline_path_prefixes_fold_dot_segments() {
        let config = PolicyConfig::parse(
            r#"
[[redlines]]
name = "no-data-delete"
command = "rm"
args_prefix = ["-rf"]
path_prefixes = ["/data"]
"#,
        )
        .expect("配置应能解析");

        assert_denied(&config, "rm -rf /data/../data/x", "no-data-delete");
        assert_denied(&config, "rm -rf /tmp/../data/x", "no-data-delete");
        assert_allowed(&config, "rm -rf /tmp/../tmp/x");
    }

    #[test]
    fn redline_path_prefixes_must_be_absolute() {
        let error = PolicyConfig::parse(
            r#"
[[redlines]]
name = "bad"
command = "rm"
path_prefixes = ["data"]
"#,
        )
        .expect_err("相对路径应被拒绝");
        assert!(error.contains("path_prefixes"), "{error}");
    }

    #[test]
    fn whitelist_allows_only_listed_commands_and_prefixes() {
        let config = whitelist();
        assert_allowed(&config, "echo hi");
        assert_allowed(&config, "systemctl status nginx");
        assert_allowed(&config, "docker logs web");
        assert_allowed(&config, "cat /srv/app/config.yml");
        assert_allowed(&config, "ls /tmp");

        assert_denied(&config, "systemctl restart nginx", "whitelist:not-allowed");
        assert_denied(&config, "systemctl", "whitelist:not-allowed");
        assert_denied(&config, "rm -rf /tmp/build", "whitelist:not-allowed");
    }

    #[test]
    fn whitelist_rejects_dynamic_constructs() {
        let config = whitelist();
        assert_denied(&config, "echo $(whoami)", "dynamic:command-substitution");
        assert_denied(&config, "echo `whoami`", "dynamic:command-substitution");
        assert_denied(&config, "bash -c 'ls'", "dynamic:shell-c");
        assert_denied(&config, "sh -lc 'ls'", "dynamic:shell-c");
        assert_denied(&config, "eval 'ls'", "dynamic:eval");
        assert_denied(&config, "cat $HOME/.bashrc", "dynamic:argument");
        assert_denied(&config, "$CMD hi", "dynamic:command-name");
        assert_denied(&config, "FOO=bar echo hi", "dynamic:env-assignment");
        assert_denied(&config, "cat ${FILE}", "dynamic:argument");
        assert_denied(&config, "echo hi > $OUT", "dynamic:redirection");
        assert_denied(&config, "cat <<EOF\nhi\nEOF", "dynamic:here-document");
        assert_denied(&config, "cat <<< hi", "dynamic:here-string");
        assert_denied(&config, "echo hi >", "dynamic:unparsed");
    }

    #[test]
    fn whitelist_sandbox_checks_static_paths() {
        let config = whitelist();
        assert_denied(&config, "cat /etc/hosts", "sandbox:outside");
        assert_denied(&config, "cat /srv/application/x", "sandbox:outside");
        assert_denied(&config, "cat /srv/app/../etc/passwd", "sandbox:outside");
        assert_denied(&config, "cat ../etc/passwd", "sandbox:outside");
        assert_denied(&config, "ls ./", "sandbox:outside");
        assert_denied(&config, "cat ~/.bashrc", "sandbox:outside");
        assert_denied(&config, "echo hi > /etc/out", "sandbox:outside");
        // --flag=/path 形式的路径值同样校验
        assert_denied(&config, "cat --file=/etc/hosts /tmp/x", "sandbox:outside");
        // 相对重定向目标无法确认落在哪个目录，白名单不放行。
        assert_denied(&config, "echo hi > out.txt", "sandbox:outside");
        // 沙箱内（含子目录）放行
        assert_allowed(&config, "cat /srv/app/logs/app.log");
        assert_allowed(&config, "cat /tmp");
        assert_allowed(&config, "echo hi > /tmp/policy-out");
    }

    #[test]
    fn whitelist_without_sandbox_rejects_absolute_paths() {
        let config = PolicyConfig::parse(
            r#"
mode = "whitelist"

[[allow]]
command = "cat"
"#,
        )
        .expect("配置应能解析");
        assert_denied(&config, "cat /etc/hosts", "sandbox:outside");
        assert_allowed(&config, "cat file.txt");
    }

    #[test]
    fn redlines_apply_in_whitelist_mode_too() {
        let mut config = whitelist();
        // 即使白名单允许 dd，红线仍然赢。
        config.allow.push(AllowRule {
            command: "dd".to_string(),
            args_prefix: Vec::new(),
        });
        assert_denied(
            &config,
            "dd if=/dev/zero of=/dev/sda bs=1",
            "redline:dd-device-write",
        );
    }

    #[test]
    fn quote_boundaries_distinguish_literal_from_executed_substitution() {
        let config = blacklist();
        assert_allowed(&config, "echo '(rm -rf /)'");
        assert_allowed(&config, "echo '`rm -rf /`'");
        assert_denied(&config, "echo \"$(rm -rf /)\"", "redline:rm-root");
        assert_denied(&config, "echo \"`rm -rf /`\"", "redline:rm-root");
    }

    #[test]
    fn host_overrides_apply_with_wildcard_fallback() {
        let config = PolicyConfig::parse(
            r#"
mode = "blacklist"

[[allow]]
command = "echo"

[hosts.devbox]
mode = "whitelist"
sandbox = ["/srv/app"]

[[hosts.devbox.allow]]
command = "ls"

[hosts."*"]
mode = "whitelist"
sandbox = ["/tmp"]

[[hosts."*".allow]]
command = "cat"
"#,
        )
        .expect("配置应能解析");

        // devbox：精确覆盖，sandbox 为 /srv/app，allow 含全局 echo + 局部 ls。
        let checked = check(&config, &["devbox"], "echo hi");
        assert_eq!(checked.policy.mode, PolicyMode::Whitelist);
        assert_eq!(checked.policy.host.as_deref(), Some("devbox"));
        assert_eq!(checked.policy.sandbox, ["/srv/app"]);
        assert!(matches!(checked.decision, Decision::Allow));

        // 其它主机走 `*` 兜底。
        let checked = check(&config, &["bridge@10.0.0.5:22"], "cat /tmp/x");
        assert_eq!(checked.policy.mode, PolicyMode::Whitelist);
        assert_eq!(checked.policy.host.as_deref(), Some("*"));
        assert!(matches!(checked.decision, Decision::Allow));

        // 全局 allow 继承下来，局部 sandbox 生效。
        let checked = check(&config, &["devbox"], "ls /srv/app/x");
        assert!(matches!(checked.decision, Decision::Allow));
        let checked = check(&config, &["devbox"], "ls /tmp/x");
        assert!(
            matches!(checked.decision, Decision::Deny(Denial { ref rule, .. }) if rule == "sandbox:outside")
        );
    }

    #[test]
    fn config_errors_point_at_the_problem() {
        let error = PolicyConfig::parse("mode = \"allow-everything\"").expect_err("mode 非法");
        assert!(error.contains("mode"), "{error}");

        let error = PolicyConfig::parse("mod = \"whitelist\"").expect_err("未知字段");
        assert!(error.contains("line"), "TOML 错误应带行号：{error}");

        let error = PolicyConfig::parse("sandbox = [\"tmp\"]").expect_err("相对沙箱");
        assert!(error.contains("绝对路径"), "{error}");

        let error = PolicyConfig::parse(
            r#"
[[allow]]
command = "git status"
"#,
        )
        .expect_err("命令名带空格");
        assert!(error.contains("args_prefix"), "{error}");

        let error = PolicyConfig::parse(
            r#"
[[redlines]]
name = ""
command = "ls"
"#,
        )
        .expect_err("空规则名");
        assert!(error.contains("name"), "{error}");
    }

    #[test]
    fn default_config_is_blacklist_and_absent_file_loads_default() {
        let config = PolicyConfig::default();
        assert_eq!(config.effective(&["x"]).mode, PolicyMode::Blacklist);

        let missing = std::env::temp_dir().join("ssh-bridge-policy-definitely-missing.toml");
        let loaded = PolicyConfig::load(&missing).expect("缺失文件按默认配置");
        assert_eq!(loaded.effective(&["x"]).mode, PolicyMode::Blacklist);
        // 缺省配置仍然带着内置红线。
        assert_denied(&loaded, "rm -rf /", "redline:rm-root");

        // 文件存在但内容非法：错误必须带文件路径，不能退回默认配置。
        let broken = std::env::temp_dir().join(format!(
            "ssh-bridge-policy-broken-{}.toml",
            std::process::id()
        ));
        std::fs::write(&broken, "sandbox = [\n").expect("写入临时策略配置");
        let error = PolicyConfig::load(&broken).expect_err("非法配置必须报错");
        assert!(error.contains("无法使用"), "{error}");
        assert!(
            error.contains(&broken.display().to_string()),
            "错误应指出文件：{error}"
        );
        assert!(error.contains("line"), "TOML 语法错误应带行号：{error}");
        let _ = std::fs::remove_file(&broken);
    }

    #[test]
    fn path_normalization_is_component_wise() {
        assert_eq!(
            normalize_path("/srv/app/../etc///passwd"),
            "/srv/etc/passwd"
        );
        assert_eq!(normalize_path("/../etc/passwd"), "/etc/passwd");
        assert_eq!(normalize_path("//"), "/");
        assert_eq!(normalize_path("./x/./y"), "x/y");
        assert_eq!(normalize_path("../a"), "../a");
        assert!(!within_sandbox(
            "/srv/application",
            &["/srv/app".to_string()]
        ));
        assert!(within_sandbox("/srv/app/x", &["/srv/app".to_string()]));
        assert!(within_sandbox("/anything", &["/".to_string()]));
    }

    #[test]
    fn transfer_config_is_optional_validated_and_independent_of_mode() {
        let defaults = PolicyConfig::parse("mode = \"blacklist\"\n").expect("默认策略应可解析");
        assert_eq!(defaults.transfer().max_entry_bytes, 64 * 1024 * 1024);
        assert_eq!(defaults.transfer().max_total_bytes, 256 * 1024 * 1024);
        assert!(defaults.transfer().local_sandbox.is_empty());
        assert!(defaults.transfer().remote_sandbox.is_empty());

        let local = std::env::temp_dir().to_string_lossy().replace('\\', "/");
        let config = PolicyConfig::parse(&format!(
            "mode = \"blacklist\"\n[transfer]\nmax_entry_bytes = 10\nmax_total_bytes = 20\nremote_sandbox = [\"/tmp/app\"]\nlocal_sandbox = [\"{local}\"]\n"
        ))
        .expect("合法 transfer 配置应可解析");
        assert_eq!(config.transfer().max_entry_bytes, 10);
        assert_eq!(config.transfer().max_total_bytes, 20);
        assert_eq!(config.transfer().remote_sandbox, ["/tmp/app"]);
        assert_eq!(config.transfer().local_sandbox.len(), 1);
        // transfer 的沙箱与上限不是命令策略模式的一部分。
        assert_eq!(config.effective(&["x"]).mode, PolicyMode::Blacklist);

        let error =
            PolicyConfig::parse("[transfer]\nmax_entry_bytes = 0\n").expect_err("零上限必须被拒绝");
        assert!(error.contains("max_entry_bytes"), "{error}");
        let error = PolicyConfig::parse("[transfer]\nlocal_sandbox = [\"relative\"]\n")
            .expect_err("相对本机沙箱必须被拒绝");
        assert!(error.contains("绝对路径"), "{error}");
    }

    #[test]
    fn scrollback_section_is_optional_validated_and_has_defaults() {
        let defaults = PolicyConfig::parse("mode = \"blacklist\"\n").expect("空配置应可解析");
        assert_eq!(defaults.scrollback().max_lines, 10_000);
        assert_eq!(
            defaults.scrollback().spill_dir,
            crate::scrollback::default_spill_dir()
        );

        let spill = std::env::temp_dir()
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
            + "/ssh-bridge-scrollback-probe";
        let config = PolicyConfig::parse(&format!(
            "mode = \"blacklist\"\n[scrollback]\nmax_lines = 10\nspill_dir = \"{spill}\"\n"
        ))
        .expect("合法 [scrollback] 应可解析");
        assert_eq!(config.scrollback().max_lines, 10);
        assert_eq!(
            config.scrollback().spill_dir,
            std::path::PathBuf::from(&spill)
        );

        let error =
            PolicyConfig::parse("[scrollback]\nmax_lines = 0\n").expect_err("0 行必须被拒绝");
        assert!(error.contains("max_lines"), "{error}");
        let error = PolicyConfig::parse("[scrollback]\nmax_lines = 100001\n")
            .expect_err("超上限必须被拒绝");
        assert!(error.contains("max_lines"), "{error}");
        let error = PolicyConfig::parse("[scrollback]\nspill_dir = \"relative\"\n")
            .expect_err("相对落盘目录必须被拒绝");
        assert!(error.contains("spill_dir"), "{error}");
    }

    #[test]
    fn unparsed_quotes_are_rejected_by_whitelist_only() {
        assert_denied(&whitelist(), "echo 'unterminated", "dynamic:unparsed");
        // 黑名单模式尽力拆解，未闭合引号本身不构成红线。
        assert_allowed(&blacklist(), "echo 'unterminated");
    }

    /// 审计文件的探测路径：绝对、`/` 分隔，跨平台都能写进配置。
    fn audit_probe() -> String {
        std::env::temp_dir()
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
            + "/ssh-bridge-audit-probe/audit.jsonl"
    }

    fn audit_protected() -> PolicyConfig {
        PolicyConfig::parse(&format!(
            "mode = \"blacklist\"\n[audit]\npath = \"{}\"\nmax_bytes = 1024\n",
            audit_probe()
        ))
        .expect("带 [audit] 的策略配置应可解析")
    }

    #[test]
    fn writes_to_audit_file_are_denied() {
        let config = audit_protected();
        let audit = audit_probe();
        let commands = [
            format!("echo x > {audit}"),
            format!("echo x >> {audit}"),
            format!("tee {audit}"),
            format!("tee -a {audit}"),
            format!("sed -i s/a/b/ {audit}"),
            format!("sed --in-place s/a/b/ {audit}"),
            format!("cp {audit} /tmp/stolen.jsonl"),
            format!("mv /tmp/forged.jsonl {audit}"),
            format!("rm -f {audit}"),
            format!("chmod 777 {audit}"),
            format!("dd of={audit}"),
            format!("sudo tee {audit}"),
        ];
        for command in commands {
            assert_denied(&config, &command, "redline:audit-write");
        }
        // 内联脚本先命中动态构造红线，不再进入参数检查。
        assert_denied(
            &config,
            &format!("bash -c 'echo x > {audit}'"),
            "redline:dynamic-exec",
        );
    }

    #[test]
    fn read_only_commands_on_audit_file_are_allowed() {
        let config = audit_protected();
        let audit = audit_probe();
        assert_allowed(&config, &format!("cat {audit}"));
        assert_allowed(&config, &format!("wc -l {audit}"));
        assert_allowed(&config, &format!("grep -c policy {audit}"));
    }

    #[test]
    fn writes_into_config_directory_are_denied() {
        let config = PolicyConfig::default();
        let config_file = default_config_dir()
            .join("config.toml")
            .to_string_lossy()
            .replace('\\', "/");
        assert_denied(
            &config,
            &format!("echo x > {config_file}"),
            "redline:config-write",
        );
        assert_denied(
            &config,
            &format!("sed -i s/mode = .*/mode = \\\"whitelist\\\"/ {config_file}"),
            "redline:config-write",
        );
        assert_denied(
            &config,
            &format!("mv {config_file} /tmp/old.toml"),
            "redline:config-write",
        );
        let dir = default_config_dir().to_string_lossy().replace('\\', "/");
        assert_denied(&config, &format!("rm -rf {dir}"), "redline:config-write");
        if crate::config::home_dir().is_some() {
            assert_denied(
                &config,
                "echo x > ~/.ssh_bridge/config.toml",
                "redline:config-write",
            );
            assert_denied(
                &config,
                &format!(
                    "echo x >> ~/.ssh_bridge/audit/audit-{}.jsonl",
                    std::process::id()
                ),
                "redline:audit-write",
            );
        }
    }

    #[test]
    fn audit_section_is_validated() {
        let error = PolicyConfig::parse("[audit]\nmax_bytes = 0\n").expect_err("零阈值应被拒绝");
        assert!(error.contains("max_bytes"), "{error}");

        let error = PolicyConfig::parse("[audit]\npath = \"relative/audit.jsonl\"\n")
            .expect_err("相对路径");
        assert!(error.contains("绝对路径"), "{error}");

        let error = PolicyConfig::parse("[audit]\npath = \"\"\n").expect_err("空路径");
        assert!(error.contains("不能为空"), "{error}");

        let error = PolicyConfig::parse("[audit]\nsize = 1\n").expect_err("未知字段必须被拒绝");
        assert!(error.contains("line"), "TOML 错误应带行号：{error}");

        let defaults = PolicyConfig::parse("mode = \"blacklist\"\n").expect("省略 [audit]");
        assert_eq!(defaults.audit().max_bytes, crate::audit::DEFAULT_MAX_BYTES);
        assert_eq!(defaults.audit().path, crate::audit::default_path());
        assert_eq!(
            defaults.audit().retention_days,
            crate::audit::DEFAULT_RETENTION_DAYS
        );
        assert_eq!(
            defaults.audit().max_total_bytes,
            crate::audit::DEFAULT_MAX_TOTAL_BYTES
        );

        let config =
            PolicyConfig::parse("[audit]\nretention_days = 7\nmax_total_bytes = 1048576\n")
                .expect("合法保留配置");
        assert_eq!(config.audit().retention_days, 7);
        assert_eq!(config.audit().max_total_bytes, 1_048_576);

        for (field, content) in [
            ("retention_days", "[audit]\nretention_days = 3651\n"),
            ("retention_days", "[audit]\nretention_days = -1\n"),
            ("retention_days", "[audit]\nretention_days = \"30\"\n"),
            (
                "max_total_bytes",
                "[audit]\nmax_total_bytes = 1099511627777\n",
            ),
            ("max_total_bytes", "[audit]\nmax_total_bytes = -1\n"),
            ("max_total_bytes", "[audit]\nmax_total_bytes = 1.5\n"),
        ] {
            let error = PolicyConfig::parse(content).expect_err("非法保留配置必须拒绝");
            assert!(error.contains(field), "{field}: {error}");
        }
    }

    #[test]
    fn protected_paths_are_not_affected_by_host_overrides() {
        let config = PolicyConfig::parse(&format!(
            "mode = \"whitelist\"\n[hosts.devbox]\nmode = \"blacklist\"\n[audit]\npath = \"{}\"\n",
            audit_probe()
        ))
        .expect("host 覆盖配置应可解析");
        let audit = audit_probe();
        for host in ["devbox", "other"] {
            let checked = check(&config, &[host], &format!("tee {audit}"));
            match checked.decision {
                Decision::Deny(denial) => assert_eq!(denial.rule, "redline:audit-write"),
                Decision::Allow => panic!("主机 {host} 上也必须拒绝写审计文件"),
            }
        }
    }

    #[test]
    fn web_section_defaults_and_overrides() {
        let defaults = PolicyConfig::default();
        assert_eq!(defaults.web(), &WebConfig::default());
        assert!(defaults.web().enabled);
        assert_eq!(defaults.web().bind, "127.0.0.1");
        assert_eq!(defaults.web().port, 9527);
        assert!(!defaults.web().cdp, "CDP 默认关闭");
        assert!(defaults.web().host_status, "机器状态默认开启");
        assert_eq!(
            defaults.web().host_status_interval_ms,
            crate::host_status::DEFAULT_INTERVAL_MS
        );

        let config = PolicyConfig::parse(
            "[web]\nenabled = false\nbind = \"0.0.0.0\"\nport = 12345\ncdp = true\nhost_status = false\nhost_status_interval_ms = 500\n",
        )
        .expect("[web] 合法配置应可解析");
        assert!(!config.web().enabled);
        assert_eq!(config.web().bind, "0.0.0.0");
        assert_eq!(config.web().port, 12345);
        assert!(config.web().cdp);
        assert!(!config.web().host_status);
        assert_eq!(config.web().host_status_interval_ms, 500);

        let error =
            PolicyConfig::parse("[web]\nbind = \"   \"\n").expect_err("空白 bind 必须被拒绝");
        assert!(error.contains("web.bind"), "{error}");

        let unknown =
            PolicyConfig::parse("[web]\nlisteners = 2\n").expect_err("未知 [web] 字段必须被拒绝");
        assert!(unknown.contains("listeners"), "{unknown}");
    }

    #[test]
    fn web_host_status_interval_is_range_checked() {
        for bad in [0, 499, 60_001] {
            let error = PolicyConfig::parse(&format!("[web]\nhost_status_interval_ms = {bad}\n"))
                .expect_err("越界间隔必须被拒绝");
            assert!(error.contains("web.host_status_interval_ms"), "{error}");
            assert!(error.contains("500") && error.contains("60000"), "{error}");
        }
        for bad in ["\"fast\"", "-1", "false"] {
            let error = PolicyConfig::parse(&format!("[web]\nhost_status_interval_ms = {bad}\n"))
                .expect_err("非整数间隔必须被拒绝");
            assert!(error.contains("host_status_interval_ms"), "{error}");
            assert!(error.contains("500") && error.contains("60000"), "{error}");
        }
        assert!(
            PolicyConfig::parse("[web]\nhost_status_interval_ms = 60000\n").is_ok(),
            "上界应合法"
        );
    }
}
