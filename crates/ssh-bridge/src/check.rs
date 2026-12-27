//! `--check-config`：只读加载并校验本机配置，不建连、不起 Web、不进 MCP。
//!
//! 输出一套人和脚本共用的行：`[ok]` / `[warn]` / `[error]` 后跟区域名与说明，
//! 首行是 `version: <版本>`，末行是 `result: ok|failed errors=<n> warnings=<n>`。
//! 有错误时同一批错误行与结论还会写到 stderr，进程以非零退出码结束。
//!
//! 只读保证：这里不创建目录、不打开监听端口、不写审计与落盘文件；所有路径是否存在
//! 只做提示，因为审计目录、回看目录都是首次写入时才创建。

use std::net::IpAddr;
use std::path::Path;

use crate::config::{SshConfig, default_config_path as default_ssh_config_path};
use crate::credentials::{CredentialsFile, default_path as default_credentials_path};
use crate::policy::{PolicyConfig, default_config_path as default_policy_config_path};

/// 一条检查结论的级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Error,
}

impl Level {
    fn tag(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// 一条检查项：区域名用于人读定位，消息里带实际路径与原因。
#[derive(Debug, Clone)]
pub struct CheckItem {
    pub level: Level,
    pub area: &'static str,
    pub message: String,
}

/// 一次 `--check-config` 的完整结论。
#[derive(Debug, Clone)]
pub struct Report {
    pub version: &'static str,
    pub items: Vec<CheckItem>,
}

impl Report {
    fn new() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            items: Vec::new(),
        }
    }

    fn push(&mut self, level: Level, area: &'static str, message: impl Into<String>) {
        self.items.push(CheckItem {
            level,
            area,
            message: message.into(),
        });
    }

    fn push_ok(&mut self, area: &'static str, message: impl Into<String>) {
        self.push(Level::Ok, area, message);
    }

    fn push_warn(&mut self, area: &'static str, message: impl Into<String>) {
        self.push(Level::Warn, area, message);
    }

    fn push_error(&mut self, area: &'static str, message: impl Into<String>) {
        self.push(Level::Error, area, message);
    }

    /// 错误项数量；`warn` 不计入，也不影响退出码。
    pub fn errors(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.level == Level::Error)
            .count()
    }

    /// 警告项数量。
    pub fn warnings(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.level == Level::Warn)
            .count()
    }

    /// 没有 `[error]` 项即视为通过。
    pub fn ok(&self) -> bool {
        self.errors() == 0
    }

    /// 人读 + 可解析的完整报告（以换行结尾）。
    pub fn render(&self) -> String {
        let mut out = format!("version: {}\n", self.version);
        for item in &self.items {
            out.push_str(&format_item(item));
            out.push('\n');
        }
        out.push_str(&summary(self));
        out
    }

    /// 失败时写到 stderr 的部分：错误项 + 结论，便于只读 stderr 的脚本。
    pub fn failure_text(&self) -> String {
        let mut out = String::new();
        for item in self.items.iter().filter(|item| item.level == Level::Error) {
            out.push_str(&format_item(item));
            out.push('\n');
        }
        out.push_str(&summary(self));
        out
    }
}

fn summary(report: &Report) -> String {
    format!(
        "result: {} errors={} warnings={}\n",
        if report.ok() { "ok" } else { "failed" },
        report.errors(),
        report.warnings()
    )
}

fn format_item(item: &CheckItem) -> String {
    format!(
        "{:<7} {:<12} {}",
        format!("[{}]", item.level.tag()),
        item.area,
        item.message
    )
}

/// 执行全部检查。只读文件、不创建目录、不监听端口。
pub fn run() -> Report {
    let mut report = Report::new();
    check_ssh_config(&mut report);
    check_policy(&mut report);
    check_credentials(&mut report);
    check_environment(&mut report);
    report
}

/// `~/.ssh/config`（或 `SSH_BRIDGE_SSH_CONFIG`）只做可读性与容错项检查：
/// 桥对这种文件本来就是容错解析，非法行按警告列出，不阻断启动。
fn check_ssh_config(report: &mut Report) {
    let path = default_ssh_config_path();
    match SshConfig::load_with_diagnostics(&path) {
        Ok((config, diagnostics)) => {
            let aliases = config.aliases();
            if path.exists() {
                let list = if aliases.is_empty() {
                    "（没有可用别名）".to_string()
                } else {
                    format!("：{}", aliases.join(", "))
                };
                report.push_ok(
                    "ssh-config",
                    format!("{} 已加载，{} 个别名{list}", path.display(), aliases.len()),
                );
            } else {
                report.push_ok(
                    "ssh-config",
                    format!(
                        "{} 不存在，按空配置处理（host 需写成 user@host:port 或 IP 字面量）",
                        path.display()
                    ),
                );
            }
            for diagnostic in diagnostics {
                report.push_warn("ssh-config", format!("{}：{diagnostic}", path.display()));
            }
        }
        Err(error) => report.push_error(
            "ssh-config",
            format!("{} 无法读取：{error}", path.display()),
        ),
    }
}

/// 策略文件与它的审计、回看、Web 段；环境变量覆盖也在这里生效。
fn check_policy(report: &mut Report) {
    let path = default_policy_config_path();
    let policy = match PolicyConfig::load(&path) {
        Ok(policy) => policy,
        Err(message) => {
            // 环境变量导致的错误没有文件路径，归到它实际影响的那一段。
            let area = if message.contains("SSH_BRIDGE_WEB_PORT") {
                "web"
            } else {
                "policy"
            };
            report.push_error(area, message);
            return;
        }
    };

    let summary = policy.summary();
    let source = if path.exists() {
        path.display().to_string()
    } else {
        format!("{}（不存在，按默认配置）", path.display())
    };
    report.push_ok(
        "policy",
        format!(
            "{source}：mode={} sandbox={} allow={} redlines={} hosts={}",
            summary.mode.as_str(),
            summary.sandbox_count,
            summary.allow_count,
            summary.redline_count,
            summary.host_count
        ),
    );

    let audit = policy.audit();
    let audit_override = non_empty_env("SSH_BRIDGE_AUDIT");
    let audit_level = if audit_override.is_some() && !audit.path.is_absolute() {
        Level::Error
    } else {
        Level::Ok
    };
    report.push(
        audit_level,
        "audit",
        format!(
            "{} max_bytes={} retention_days={} max_total_bytes={}{}{}",
            audit.path.display(),
            audit.max_bytes,
            audit.retention_days,
            audit.max_total_bytes,
            dir_note(audit.path.parent()),
            if audit_level == Level::Error {
                "；SSH_BRIDGE_AUDIT 覆盖后不是绝对路径"
            } else {
                ""
            }
        ),
    );
    // 默认路径按进程分文件；只有配置里显式指定共享路径时才提示并发丢行风险。
    if audit_override.is_none() && audit.path != crate::audit::default_path() {
        report.push_warn(
            "audit",
            "审计路径被显式指定；多个桥进程共用同一文件时并发写入可能丢行",
        );
    }

    let scrollback = policy.scrollback();
    let spill_override = non_empty_env("SSH_BRIDGE_SCROLLBACK_DIR");
    let spill_level = if spill_override.is_some() && !scrollback.spill_dir.is_absolute() {
        Level::Error
    } else {
        Level::Ok
    };
    report.push(
        spill_level,
        "scrollback",
        format!(
            "max_lines={} spill_dir={}{}{}",
            scrollback.max_lines,
            scrollback.spill_dir.display(),
            if scrollback.spill_dir.exists() {
                ""
            } else {
                "（目录不存在，首次溢出时创建）"
            },
            if spill_level == Level::Error {
                "；SSH_BRIDGE_SCROLLBACK_DIR 覆盖后不是绝对路径"
            } else {
                ""
            }
        ),
    );

    let web = policy.web();
    if web.enabled {
        report.push_ok(
            "web",
            format!(
                "enabled=true bind={}:{} host_status={} interval_ms={}",
                web.bind, web.port, web.host_status, web.host_status_interval_ms
            ),
        );
        if !is_loopback_bind(&web.bind) {
            report.push_warn(
                "web",
                format!(
                    "bind={} 不是回环地址：观察页没有鉴权，接管后的键盘输入也会暴露给该网段",
                    web.bind
                ),
            );
        }
    } else {
        report.push_ok("web", "enabled=false：不绑定端口");
    }
}

/// 本地凭据文件：只报主机数，不读取、不回显任何口令。
fn check_credentials(report: &mut Report) {
    let path = default_credentials_path();
    match CredentialsFile::load(&path) {
        Ok(credentials) => {
            if path.exists() {
                report.push_ok(
                    "credentials",
                    format!(
                        "{} 已加载，{} 台主机",
                        path.display(),
                        credentials.host_count()
                    ),
                );
            } else {
                report.push_ok(
                    "credentials",
                    format!(
                        "{} 不存在，按没有本地凭据处理（可只用环境变量）",
                        path.display()
                    ),
                );
            }
        }
        Err(message) => report.push_error("credentials", message),
    }
}

/// 把生效的覆盖项原样列出，便于对照报告里的路径来自哪里。
fn check_environment(report: &mut Report) {
    const KEYS: [&str; 8] = [
        "SSH_BRIDGE_CONFIG",
        "SSH_BRIDGE_SSH_CONFIG",
        "SSH_BRIDGE_AUDIT",
        "SSH_BRIDGE_SCROLLBACK_DIR",
        "SSH_BRIDGE_LOCAL_CONFIG",
        "SSH_BRIDGE_WEB_BIND",
        "SSH_BRIDGE_WEB_PORT",
        "SSH_BRIDGE_KNOWN_HOSTS",
    ];
    let active: Vec<String> = KEYS
        .iter()
        .filter_map(|key| non_empty_env(key).map(|value| format!("{key}={value}")))
        .collect();
    if active.is_empty() {
        report.push_ok("env", "没有环境变量覆盖，全部使用默认路径");
    } else {
        report.push_ok("env", active.join(" "));
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `localhost` 与回环 IP 都算只监听本机。
fn is_loopback_bind(bind: &str) -> bool {
    let trimmed = bind.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

/// 审计目录由首次写入创建，缺失只提示，不算错误。
fn dir_note(parent: Option<&Path>) -> &'static str {
    match parent {
        Some(parent) if !parent.as_os_str().is_empty() && !parent.exists() => {
            "（目录不存在，首次写入时创建）"
        }
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> Report {
        let mut report = Report::new();
        report.push_ok("policy", "配置正常");
        report.push_warn("web", "bind 不是回环地址");
        report.push_error("audit", "路径不可用");
        report
    }

    #[test]
    fn render_is_parseable_and_counts_levels() {
        let report = sample_report();
        let text = report.render();
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some(format!("version: {}", env!("CARGO_PKG_VERSION")).as_str())
        );
        let body: Vec<&str> = lines.collect();
        assert!(body[0].starts_with("[ok]"));
        assert!(body[1].starts_with("[warn]"));
        assert!(body[2].starts_with("[error]"));
        assert_eq!(
            body.last().copied(),
            Some("result: failed errors=1 warnings=1")
        );
        assert_eq!(report.errors(), 1);
        assert_eq!(report.warnings(), 1);
        assert!(!report.ok());
    }

    #[test]
    fn failure_text_only_carries_errors_and_summary() {
        let text = sample_report().failure_text();
        assert!(text.contains("[error]"));
        assert!(!text.contains("[ok]"));
        assert!(!text.contains("[warn]"));
        assert!(text.contains("result: failed errors=1 warnings=1"));
    }

    #[test]
    fn report_without_errors_passes() {
        let mut report = Report::new();
        report.push_ok("policy", "配置正常");
        report.push_warn("web", "只是提醒");
        assert!(report.ok());
        assert!(
            report
                .render()
                .ends_with("result: ok errors=0 warnings=1\n")
        );
    }

    #[test]
    fn loopback_bind_detection() {
        for bind in ["127.0.0.1", "::1", "localhost", "LOCALHOST"] {
            assert!(is_loopback_bind(bind), "{bind} 应视为回环");
        }
        for bind in ["0.0.0.0", "192.168.1.10", "example.com"] {
            assert!(!is_loopback_bind(bind), "{bind} 不应视为回环");
        }
    }
}
