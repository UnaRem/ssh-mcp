//! 审计日志：每次工具调用追加一行 JSON，只追加、按大小轮转，模型没有写入通道。
//!
//! - 位置：默认 `~/.ssh_bridge/audit/audit-<pid>.jsonl`（每个桥进程一份，避免多进程
//!   共用文件时轮转与追加互相踩）；配置里 `[audit] path` 可改，
//!   环境变量 `SSH_BRIDGE_AUDIT` 覆盖配置（测试用临时目录，避免污染用户 home）。
//!   保留策略字段 `[audit] retention_days` / `max_total_bytes` 由维护引擎执行，
//!   只作用于默认审计目录中按进程命名生成的审计文件。
//! - 轮转：写新行之前，如果「现有文件大小 + 本行大小 > max_bytes」（默认 8 MiB，
//!   配置 `[audit] max_bytes`），先把当前文件改名为 `<path>.1`，再写新行。
//!   **只保留一份旧文件**：下一次轮转会覆盖上一份 `audit.jsonl.1`，因此可回看的历史
//!   上限约为两份文件的大小。
//! - 并发：进程内所有写入由一把互斥锁串行化，且每行只做一次 `write_all`，不会出现
//!   截断或两行交错；跨进程并发不在保证内（文件由桥独占）。
//! - 失败：写入失败不阻断工具返回，由调用方把错误合并进结果（`audit_warning`
//!   与累计计数 `audit_write_failures`），不静默失败。
//! - 单行比 max_bytes 还大时仍然整行写出（保证一次调用恰好一行），由下一次写入负责轮转。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// 未配置 `[audit].max_bytes` 时的默认轮转阈值：8 MiB。
pub const DEFAULT_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// 未配置 `[audit].retention_days` 时的默认跨文件保留天数。
pub const DEFAULT_RETENTION_DAYS: u64 = 30;
/// `[audit].retention_days` 的合法上界（0 表示关闭时间清理）。
pub const MAX_RETENTION_DAYS: u64 = 3650;
/// 未配置 `[audit].max_total_bytes` 时的默认跨文件总量上限：50 MiB。
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;
/// `[audit].max_total_bytes` 的合法上界（1 TiB；0 表示关闭总量清理）。
pub const MAX_TOTAL_BYTES_LIMIT: u64 = 1024 * 1024 * 1024 * 1024;
/// 轮转后旧文件的后缀：只保留一份，即 `audit.jsonl.1`。
pub const ROTATED_SUFFIX: &str = ".1";

/// 审计日志的位置与轮转阈值。路径在这里已经展开 `~` 并校验为绝对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditSettings {
    pub path: PathBuf,
    pub max_bytes: u64,
    /// 按修改时间清理旧审计文件的天数；`0` 表示关闭时间清理。
    pub retention_days: u64,
    /// 默认审计目录生成文件的总量上限；`0` 表示关闭总量清理。
    pub max_total_bytes: u64,
}

impl Default for AuditSettings {
    fn default() -> Self {
        Self {
            path: default_path(),
            max_bytes: DEFAULT_MAX_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

impl AuditSettings {
    /// 从 `[audit]` 配置段构造。路径、阈值为 `None` 时取默认值；
    /// `retention_days` 与 `max_total_bytes` 合法范围分别为 `0..=3650` 与
    /// `0..=1 TiB`，0 表示关闭对应维度的清理。
    pub fn from_section(
        path: Option<&str>,
        max_bytes: Option<u64>,
        retention_days: Option<u64>,
        max_total_bytes: Option<u64>,
    ) -> Result<Self, String> {
        let default = Self::default();
        let path = match path {
            Some(raw) => {
                let expanded = expand_home(raw)?;
                if !expanded.is_absolute() {
                    return Err(format!("audit.path 必须是绝对路径或 ~/ 开头，收到 {raw:?}"));
                }
                expanded
            }
            None => default.path,
        };
        let max_bytes = match max_bytes {
            Some(0) => return Err("audit.max_bytes 必须大于 0".to_string()),
            Some(max_bytes) => max_bytes,
            None => default.max_bytes,
        };
        let retention_days = match retention_days {
            None => default.retention_days,
            Some(value) if value <= MAX_RETENTION_DAYS => value,
            Some(value) => {
                return Err(format!(
                    "audit.retention_days 必须在 0..={MAX_RETENTION_DAYS} 之间，收到 {value}"
                ));
            }
        };
        let max_total_bytes = match max_total_bytes {
            None => default.max_total_bytes,
            Some(value) if value <= MAX_TOTAL_BYTES_LIMIT => value,
            Some(value) => {
                return Err(format!(
                    "audit.max_total_bytes 必须在 0..={MAX_TOTAL_BYTES_LIMIT} 之间，收到 {value}"
                ));
            }
        };
        Ok(Self {
            path,
            max_bytes,
            retention_days,
            max_total_bytes,
        })
    }

    /// 应用 `SSH_BRIDGE_AUDIT` 覆盖（空值忽略）。在进程启动时调用一次。
    pub fn with_env(mut self) -> Self {
        if let Ok(raw) = std::env::var("SSH_BRIDGE_AUDIT") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                // 展开失败时保留原文：写不进去会变成 audit_warning，而不是启动失败。
                self.path = expand_home(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
            }
        }
        self
    }
}

/// ssh-bridge 默认状态根目录：`~/.ssh_bridge`（测试可用 HOME/USERPROFILE 隔离）。
pub fn default_state_root() -> PathBuf {
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh_bridge")
}

/// 默认审计目录：`~/.ssh_bridge/audit`；跨进程保留清理只作用于这里。
pub fn default_audit_dir() -> PathBuf {
    default_state_root().join("audit")
}

/// 给定状态根目录与进程号时的默认审计文件路径；便于测试隔离。
pub fn default_path_for_root(state_root: &Path, pid: u32) -> PathBuf {
    state_root.join("audit").join(format!("audit-{pid}.jsonl"))
}

/// 审计文件的默认路径：`~/.ssh_bridge/audit/audit-<pid>.jsonl`。每个桥进程一份，
/// 避免多个 agent 进程共用同一文件时轮转与追加互相踩。
pub fn default_path() -> PathBuf {
    default_path_for_root(&default_state_root(), std::process::id())
}

/// 轮转后的旧文件路径：`<path>.1`。
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(ROTATED_SUFFIX);
    PathBuf::from(name)
}

/// 一条审计记录。可选字段缺省时整字段省略，保证每次调用恰好一行。
#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    /// RFC3339（UTC，毫秒精度），例如 `2026-12-11T08:30:00.123Z`。
    pub ts: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// exec 类调用的命令原文。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// 传输条目数（`transfer` 专用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_entry_count: Option<u64>,
    /// 每条传输条目的序号、方向与内容摘要。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_entries: Option<Vec<TransferAuditEntry>>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// 命中的策略规则名（`policy_denied` 时出现）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_rule: Option<String>,
    /// 生效的策略模式（`blacklist` / `whitelist`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_mode: Option<String>,
    /// 调用是否超时（命令执行/等待类调用才有）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// 输出是否被截断。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// 连接是新建还是复用（`new` / `reused`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// 调用结束时终端的状态。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// 结构化结果 JSON 的字节数（不含本字段之外追加的审计提示）。
    pub result_bytes: u64,
    pub duration_ms: u64,
}

/// 传输条目摘要：只记序号、方向与两端一致的 sha256，不记文件内容。
#[derive(Debug, Clone, Serialize)]
pub struct TransferAuditEntry {
    pub index: usize,
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl AuditRecord {
    /// 新记录：时间戳现在生成，其余字段由调用方填充。
    pub fn new(tool: impl Into<String>) -> Self {
        Self {
            ts: now_rfc3339(),
            tool: tool.into(),
            host: None,
            terminal: None,
            command: None,
            transfer_entry_count: None,
            transfer_entries: None,
            ok: false,
            error_code: None,
            policy_rule: None,
            policy_mode: None,
            timed_out: None,
            truncated: None,
            connection: None,
            state: None,
            result_bytes: 0,
            duration_ms: 0,
        }
    }
}

/// 追加式审计日志。同一实例可在多任务间共享（内部互斥）。
#[derive(Debug)]
pub struct AuditLog {
    settings: AuditSettings,
    write_lock: Mutex<()>,
    failures: AtomicU64,
}

impl AuditLog {
    pub fn new(settings: AuditSettings) -> Self {
        Self {
            settings,
            write_lock: Mutex::new(()),
            failures: AtomicU64::new(0),
        }
    }

    pub fn settings(&self) -> &AuditSettings {
        &self.settings
    }

    /// 累计写入失败次数；用于在结果里给出非致命提示。
    pub fn failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// 追加一条记录。错误只报告给调用方（结果里附带提示），不影响工具本身。
    pub fn record(&self, record: &AuditRecord) -> Result<(), String> {
        let line = serialize_line(record)?;
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.append(line.as_bytes()) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                Err(error)
            }
        }
    }

    /// 写一行：必要时先轮转，再以追加模式做一次 `write_all`。
    fn append(&self, line: &[u8]) -> Result<(), String> {
        let path = &self.settings.path;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|error| format!("无法创建审计目录 {}：{error}", parent.display()))?;
        }
        let size = match fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(format!("无法读取审计文件 {}：{error}", path.display())),
        };
        if size > 0 && size.saturating_add(line.len() as u64) > self.settings.max_bytes {
            self.rotate()?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("无法打开审计文件 {}：{error}", path.display()))?;
        file.write_all(line)
            .map_err(|error| format!("写入审计文件 {} 失败：{error}", path.display()))
    }

    /// 把当前文件改名为 `<path>.1`；旧的一份直接覆盖（只保留一份）。
    fn rotate(&self) -> Result<(), String> {
        let path = &self.settings.path;
        let rotated = rotated_path(path);
        match fs::remove_file(&rotated) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("无法清理旧审计文件 {}：{error}", rotated.display()));
            }
        }
        fs::rename(path, &rotated).map_err(|error| {
            format!(
                "审计文件 {} 轮转为 {} 失败：{error}",
                path.display(),
                rotated.display()
            )
        })
    }
}

fn serialize_line(record: &AuditRecord) -> Result<String, String> {
    let mut line =
        serde_json::to_string(record).map_err(|error| format!("审计记录序列化失败：{error}"))?;
    line.push('\n');
    Ok(line)
}

/// 当前时刻的 RFC3339 文本（UTC，毫秒精度），不引入额外依赖。
pub fn now_rfc3339() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let seconds = elapsed.as_secs() as i64;
    let millis = elapsed.subsec_millis();
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Unix 纪元天数转公历年月日（Howard Hinnant 的 civil_from_days）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

fn expand_home(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("audit.path 不能为空".to_string());
    }
    let rest = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"));
    match rest {
        Some(rest) => {
            let home = crate::config::home_dir()
                .ok_or_else(|| "audit.path 用了 ~ 但无法确定家目录".to_string())?;
            Ok(home.join(rest))
        }
        None => Ok(PathBuf::from(trimmed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "ssh-bridge-audit-{}-{}-{}",
                label,
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("创建审计测试临时目录");
            Self { path }
        }

        fn file(&self) -> PathBuf {
            self.path.join("audit.jsonl")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn record(tool: &str, command: &str) -> AuditRecord {
        let mut record = AuditRecord::new(tool);
        record.host = Some("bridge@127.0.0.1:2222".to_string());
        record.command = Some(command.to_string());
        record.ok = true;
        record.result_bytes = 128;
        record.duration_ms = 7;
        record
    }

    fn lines(path: &Path) -> Vec<Value> {
        let content = fs::read_to_string(path).expect("审计文件应可读");
        content
            .lines()
            .map(|line| serde_json::from_str(line).expect("审计行应是合法 JSON"))
            .collect()
    }

    #[test]
    fn rfc3339_timestamp_has_expected_shape() {
        let ts = now_rfc3339();
        assert_eq!(ts.len(), 24, "时间戳应是毫秒精度 RFC3339：{ts}");
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[19..20], ".");
        assert!(ts.ends_with('Z'));
        let year: i64 = ts[..4].parse().expect("年份应是数字");
        assert!(year >= 2024, "年份应合理：{ts}");
    }

    #[test]
    fn default_path_is_per_process() {
        let name = default_path()
            .file_name()
            .expect("默认审计路径应有文件名")
            .to_string_lossy()
            .into_owned();
        assert!(name.starts_with("audit-"), "{name}");
        assert!(name.ends_with(".jsonl"), "{name}");
        assert!(
            name.contains(&std::process::id().to_string()),
            "默认文件名应带进程 id：{name}"
        );
    }

    #[test]
    fn record_appends_one_parseable_line_with_required_fields() {
        let temp = TempDir::new("basic");
        let log = AuditLog::new(AuditSettings {
            path: temp.file(),
            max_bytes: DEFAULT_MAX_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        });
        log.record(&record("terminal_exec", "echo hi"))
            .expect("首次写入应成功");

        let parsed = lines(&temp.file());
        assert_eq!(parsed.len(), 1, "一次调用应恰好一行");
        let line = &parsed[0];
        for field in [
            "ts",
            "tool",
            "host",
            "command",
            "ok",
            "result_bytes",
            "duration_ms",
        ] {
            assert!(line.get(field).is_some(), "缺少字段 {field}：{line}");
        }
        assert_eq!(line["tool"], "terminal_exec");
        assert_eq!(line["command"], "echo hi");
        assert_eq!(line["ok"], true);
        assert_eq!(line["result_bytes"], 128);
        assert_eq!(line["duration_ms"], 7);
    }

    #[test]
    fn optional_fields_are_omitted_instead_of_null() {
        let temp = TempDir::new("optional");
        let log = AuditLog::new(AuditSettings {
            path: temp.file(),
            max_bytes: DEFAULT_MAX_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        });
        let mut simple = record("terminal_screen", "");
        simple.command = None;
        simple.terminal = Some("main".to_string());
        log.record(&simple).expect("写入应成功");

        let line = lines(&temp.file()).remove(0);
        assert!(line.get("command").is_none());
        assert!(line.get("error_code").is_none());
        assert!(line.get("policy_rule").is_none());
        assert_eq!(line["terminal"], "main");
    }

    #[test]
    fn rotation_keeps_one_readable_old_file() {
        let temp = TempDir::new("rotate");
        // 每条记录约 180 字节；把阈值设在 300，第二次写入即触发轮转。
        let log = AuditLog::new(AuditSettings {
            path: temp.file(),
            max_bytes: 300,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        });
        for index in 0..4 {
            log.record(&record("terminal_exec", &format!("echo {index}")))
                .expect("写入应成功");
        }

        let rotated = rotated_path(&temp.file());
        assert!(rotated.exists(), "超过 max_bytes 后应出现 audit.jsonl.1");
        let old = lines(&rotated);
        assert!(!old.is_empty(), "旧文件应可读且非空");
        assert!(
            fs::metadata(&rotated).map(|m| m.len()).unwrap_or(u64::MAX) <= 300,
            "旧文件不应超过阈值"
        );
        let current = lines(&temp.file());
        assert!(!current.is_empty());
        assert_eq!(
            current.last().and_then(|line| line["command"].as_str()),
            Some("echo 3"),
            "最新一条应留在当前文件"
        );
        for line in old.iter().chain(current.iter()) {
            assert_eq!(line["tool"], "terminal_exec");
        }
    }

    #[test]
    fn concurrent_writes_do_not_interleave_lines() {
        let temp = TempDir::new("concurrent");
        let log = Arc::new(AuditLog::new(AuditSettings {
            path: temp.file(),
            max_bytes: 1 << 20,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }));
        std::thread::scope(|scope| {
            for index in 0..20 {
                let log = Arc::clone(&log);
                scope.spawn(move || {
                    log.record(&record("terminal_exec", &format!("echo {index}")))
                        .expect("并发写入应成功");
                });
            }
        });

        let parsed = lines(&temp.file());
        assert_eq!(parsed.len(), 20, "20 次并发调用应写 20 行");
        for line in &parsed {
            assert_eq!(line["tool"], "terminal_exec");
        }
    }

    #[test]
    fn write_failure_is_reported_and_counted() {
        let temp = TempDir::new("failure");
        // 把父路径做成普通文件，create_dir_all 与 open 都会失败。
        let blocker = temp.path.join("blocker");
        fs::write(&blocker, b"not a directory").expect("写占位文件");
        let log = AuditLog::new(AuditSettings {
            path: blocker.join("audit.jsonl"),
            max_bytes: DEFAULT_MAX_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        });

        let error = log
            .record(&record("terminal_exec", "echo hi"))
            .expect_err("目录不可创建时应报错");
        assert!(error.contains("审计"), "错误应说明审计写入失败：{error}");
        assert_eq!(log.failures(), 1, "失败次数应被计数");
        assert!(
            log.record(&record("terminal_exec", "echo hi")).is_err(),
            "连续失败同样要报错而不是静默"
        );
        assert_eq!(log.failures(), 2);
    }

    #[test]
    fn settings_validate_path_and_threshold() {
        assert!(
            AuditSettings::from_section(None, Some(0), None, None).is_err(),
            "max_bytes=0 应被拒绝"
        );
        assert!(
            AuditSettings::from_section(Some("relative/audit.jsonl"), None, None, None).is_err(),
            "相对路径应被拒绝"
        );
        let absolute = if cfg!(windows) {
            "C:/tmp/audit.jsonl"
        } else {
            "/tmp/audit.jsonl"
        };
        let settings = AuditSettings::from_section(Some(absolute), Some(64), Some(0), Some(0))
            .expect("合法配置");
        assert_eq!(settings.max_bytes, 64);
        assert_eq!(settings.path, PathBuf::from(absolute));
        assert_eq!(settings.retention_days, 0);
        assert_eq!(settings.max_total_bytes, 0);

        let defaults = AuditSettings::from_section(None, None, None, None).expect("默认配置");
        assert_eq!(defaults.retention_days, DEFAULT_RETENTION_DAYS);
        assert_eq!(defaults.max_total_bytes, DEFAULT_MAX_TOTAL_BYTES);
        assert!(
            defaults
                .path
                .ends_with(Path::new("audit").join(format!("audit-{}.jsonl", std::process::id())))
        );
        assert!(AuditSettings::from_section(None, None, Some(MAX_RETENTION_DAYS), None).is_ok());
        assert!(AuditSettings::from_section(None, None, None, Some(MAX_TOTAL_BYTES_LIMIT)).is_ok());
        let error = AuditSettings::from_section(None, None, Some(MAX_RETENTION_DAYS + 1), None)
            .expect_err("超过 retention_days 上界必须报错");
        assert!(
            error.contains("retention_days") && error.contains("3650"),
            "{error}"
        );
        let error = AuditSettings::from_section(None, None, None, Some(MAX_TOTAL_BYTES_LIMIT + 1))
            .expect_err("超过 max_total_bytes 上界必须报错");
        assert!(error.contains("max_total_bytes"), "{error}");
    }
}
