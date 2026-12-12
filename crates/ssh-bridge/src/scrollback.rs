//! 回看溢出落盘：每条终端、每个输出流只保留最近若干行，更早的行追加到本地文件。
//!
//! - 内存上限来自 `[scrollback] max_lines`（默认 10000，允许 1..=100000）；省略整段配置
//!   时使用默认值。
//! - 落盘目录来自 `[scrollback] spill_dir`（默认 `~/.ssh_bridge/scrollback`），环境变量
//!   `SSH_BRIDGE_SCROLLBACK_DIR` 可覆盖它（测试用临时目录，避免污染用户 home）。
//! - 每个终端每个流一个文件，命名 `<host>__<terminal>__<stream>.log`；`host` 与 `terminal`
//!   里的非安全字符统一替换为 `_`，避免路径分隔符与冒号落到文件名里。
//! - 每行写成 `<seq>\t<text>`：`seq` 是该流内单调递增的行号（从 0 开始），`text` 与内存里
//!   的行完全一致（通常已带结尾换行；没有换行的尾巴补一个，保证一行一条记录）。
//! - 写入失败不阻断命令执行：该行仍然从内存移除（内存必须保持有界），失败次数与最后
//!   一个错误会累积下来，由工具结果以 `spill_write_failures` / `spill_warning` 回报。
//! - 目录在第一次真正溢出时才创建；没有溢出的会话不会在磁盘上留下空文件。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// 默认内存保留行数。
pub const DEFAULT_MAX_LINES: usize = 10_000;
/// 允许配置的最小行数。
pub const MIN_MAX_LINES: usize = 1;
/// 允许配置的最大行数。
pub const MAX_MAX_LINES: usize = 100_000;
/// 覆盖落盘目录的环境变量。
pub const DIR_ENV: &str = "SSH_BRIDGE_SCROLLBACK_DIR";

/// 回看缓冲的配置。`spill_dir` 已展开 `~`，并保证非空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollbackSettings {
    /// 每个输出流在内存里保留的最大行数。
    pub max_lines: usize,
    /// 溢出行的追加目录。
    pub spill_dir: PathBuf,
}

impl Default for ScrollbackSettings {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            spill_dir: default_spill_dir(),
        }
    }
}

impl ScrollbackSettings {
    /// 从 `[scrollback]` 配置段构造；字段省略时取默认值。
    ///
    /// `max_lines` 必须在 1..=100000 之间，`spill_dir` 必须是绝对路径或 `~/` 开头。
    pub fn from_section(max_lines: Option<u64>, spill_dir: Option<&str>) -> Result<Self, String> {
        let default = Self::default();
        let max_lines = match max_lines {
            None => default.max_lines,
            Some(value) => {
                let value = usize::try_from(value)
                    .map_err(|_| format!("scrollback.max_lines 过大：收到 {value}"))?;
                if !(MIN_MAX_LINES..=MAX_MAX_LINES).contains(&value) {
                    return Err(format!(
                        "scrollback.max_lines 必须在 {MIN_MAX_LINES}..={MAX_MAX_LINES} 之间，收到 {value}"
                    ));
                }
                value
            }
        };
        let spill_dir = match spill_dir {
            None => default.spill_dir,
            Some(raw) => {
                let expanded = expand_home(raw)
                    .map_err(|message| format!("scrollback.spill_dir 无法使用：{message}"))?;
                if !expanded.is_absolute() {
                    return Err(format!(
                        "scrollback.spill_dir 必须是绝对路径或 ~/ 开头，收到 {raw:?}"
                    ));
                }
                expanded
            }
        };
        Ok(Self {
            max_lines,
            spill_dir,
        })
    }

    /// 应用 `SSH_BRIDGE_SCROLLBACK_DIR` 覆盖（空值忽略）。在进程启动时调用一次。
    pub fn with_env(self) -> Self {
        let raw = std::env::var(DIR_ENV).ok();
        self.with_dir_override(raw.as_deref())
    }

    /// 目录覆盖的实际映射；拆出来便于测试，避免用例改动进程级环境变量。
    fn with_dir_override(mut self, raw: Option<&str>) -> Self {
        if let Some(raw) = raw {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                self.spill_dir = expand_home(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
            }
        }
        self
    }
}

/// 回看落盘的默认目录：`~/.ssh_bridge/scrollback`。
pub fn default_spill_dir() -> PathBuf {
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh_bridge")
        .join("scrollback")
}

/// 一个流（stdout / stderr）的落盘器。文件名在构造时确定，文件在首次写入时创建。
#[derive(Debug)]
pub struct SpillWriter {
    path: PathBuf,
    dir: PathBuf,
    file: Option<File>,
    failures: u64,
    last_error: Option<String>,
}

impl SpillWriter {
    /// 为一个终端的某个流建立落盘器；不触碰磁盘。
    pub fn new(dir: &Path, host: &str, terminal: &str, stream: &'static str) -> Self {
        Self {
            path: dir.join(file_name(host, terminal, stream)),
            dir: dir.to_path_buf(),
            file: None,
            failures: 0,
            last_error: None,
        }
    }

    /// 落盘文件的完整路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 已失败的行数。
    pub fn failures(&self) -> u64 {
        self.failures
    }

    /// 最后一次失败的说明。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 追加一行。失败只记账，不返回错误给读任务。
    pub fn write_line(&mut self, seq: u64, text: &str) {
        if let Err(error) = self.append(seq, text) {
            self.failures = self.failures.saturating_add(1);
            self.last_error = Some(error.to_string());
            // 下一次写入重新打开，避免把一次瞬时失败变成永久失败。
            self.file = None;
        }
    }

    fn append(&mut self, seq: u64, text: &str) -> io::Result<()> {
        if self.file.is_none() {
            if !self.dir.as_os_str().is_empty() {
                fs::create_dir_all(&self.dir)?;
            }
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("落盘文件未打开"))?;
        write!(file, "{seq}\t")?;
        file.write_all(text.as_bytes())?;
        if !text.ends_with('\n') {
            file.write_all(b"\n")?;
        }
        Ok(())
    }
}

/// 落盘文件名：`<host>__<terminal>__<stream>__<pid>.log`。进程 id 保证
/// 多个桥进程（每个 agent 一个）不会写同一个文件、把历史混在一起。
pub fn file_name(host: &str, terminal: &str, stream: &str) -> String {
    format!(
        "{}__{}__{}__{}.log",
        sanitize_component(host),
        sanitize_component(terminal),
        sanitize_component(stream),
        std::process::id()
    )
}

/// 同步落盘调用：在多线程运行时里用 `block_in_place` 让出工作线程，
/// 避免慢磁盘拖住其它任务；单线程运行时与测试里直接写。
pub fn write_line_blocking(writer: &mut SpillWriter, seq: u64, text: &str) {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| writer.write_line(seq, text));
        }
        _ => writer.write_line(seq, text),
    }
}

/// 把任意主机/终端文本转成安全的文件名片段。只保留 ASCII 字母数字与 `-`、`_`，
/// 其余字符（含 `/`、`\`、`:`、`@`）都替换为 `_`；过长时截断到一个保守长度。
fn sanitize_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 96 {
            break;
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

fn expand_home(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("目录不能为空".to_string());
    }
    let rest = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"));
    match rest {
        Some(rest) => {
            let home = crate::config::home_dir()
                .ok_or_else(|| "路径用了 ~ 但无法确定家目录".to_string())?;
            Ok(home.join(rest))
        }
        None => Ok(PathBuf::from(trimmed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ssh-bridge-spill-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn defaults_are_used_when_section_is_absent() {
        let settings = ScrollbackSettings::from_section(None, None).expect("默认值应合法");
        assert_eq!(settings.max_lines, DEFAULT_MAX_LINES);
        assert_eq!(settings.spill_dir, default_spill_dir());
        assert_eq!(settings, ScrollbackSettings::default());
    }

    #[test]
    fn max_lines_bounds_are_validated() {
        assert_eq!(
            ScrollbackSettings::from_section(Some(1), None)
                .expect("1 应合法")
                .max_lines,
            1
        );
        assert_eq!(
            ScrollbackSettings::from_section(Some(MAX_MAX_LINES as u64), None)
                .expect("上限应合法")
                .max_lines,
            MAX_MAX_LINES
        );
        assert!(ScrollbackSettings::from_section(Some(0), None).is_err());
        assert!(ScrollbackSettings::from_section(Some(MAX_MAX_LINES as u64 + 1), None).is_err());
        assert!(ScrollbackSettings::from_section(Some(u64::MAX), None).is_err());
    }

    #[test]
    fn spill_dir_must_be_absolute_or_home_relative() {
        assert!(ScrollbackSettings::from_section(None, Some("relative/dir")).is_err());
        assert!(ScrollbackSettings::from_section(None, Some("")).is_err());
        let absolute = std::env::temp_dir().join("ssh-bridge-spill-test");
        let text = absolute.to_string_lossy().into_owned();
        assert_eq!(
            ScrollbackSettings::from_section(None, Some(&text))
                .expect("绝对路径应合法")
                .spill_dir,
            absolute
        );
    }

    #[test]
    fn env_override_replaces_spill_dir() {
        let temp = TempDir::new();
        let text = temp.path.to_string_lossy().into_owned();
        let settings =
            ScrollbackSettings::default().with_dir_override(Some(&format!("  {text}  ")));
        assert_eq!(settings.spill_dir, temp.path);
        // 空值与原值为 None 都保持默认。
        let defaults = ScrollbackSettings::default();
        assert_eq!(defaults.clone().with_dir_override(Some("   ")), defaults);
        assert_eq!(defaults.clone().with_dir_override(None), defaults);
    }

    #[test]
    fn file_name_sanitizes_host_and_terminal() {
        let pid = std::process::id();
        assert_eq!(
            file_name("bridge@127.0.0.1:2222", "term-1", "stdout"),
            format!("bridge_127_0_0_1_2222__term-1__stdout__{pid}.log")
        );
        assert_eq!(
            file_name("", "../etc", "stderr"),
            format!("______etc__stderr__{pid}.log")
        );
    }

    #[test]
    fn writer_appends_in_order_with_seq_prefix() {
        let temp = TempDir::new();
        let mut writer = SpillWriter::new(&temp.path.join("nested"), "host", "main", "stdout");
        writer.write_line(0, "first\n");
        writer.write_line(1, "second\n");
        writer.write_line(2, "tail-without-newline");
        assert_eq!(writer.failures(), 0);
        let content = fs::read_to_string(writer.path()).expect("落盘文件应可读");
        assert_eq!(content, "0\tfirst\n1\tsecond\n2\ttail-without-newline\n");
        // 再次打开同一个文件应继续追加，而不是覆盖。
        let mut reopened = SpillWriter::new(&temp.path.join("nested"), "host", "main", "stdout");
        reopened.write_line(3, "third\n");
        let content = fs::read_to_string(reopened.path()).expect("落盘文件应可读");
        assert!(content.ends_with("3\tthird\n"));
    }

    #[test]
    fn write_failure_is_counted_without_panicking() {
        let temp = TempDir::new();
        // 把目录位置指向一个普通文件：create_dir_all 必然失败。
        let blocker = temp.path.join("blocker");
        fs::write(&blocker, "not a directory").expect("写入阻塞文件");
        let mut writer = SpillWriter::new(&blocker, "host", "main", "stderr");
        writer.write_line(0, "lost\n");
        assert_eq!(writer.failures(), 1);
        assert!(writer.last_error().is_some());
        writer.write_line(1, "lost-again\n");
        assert_eq!(writer.failures(), 2);
    }
}
