//! 自更新：从 GitHub Releases 下载当前平台发布包，校验后替换当前可执行文件。
//!
//! 更新只替换二进制，不触碰 `~/.ssh_bridge` 下的配置、凭据、known_hosts 与审计；
//! 不结束或重启正在运行的 MCP 进程，由用户重启宿主后生效。

use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use semver::Version;
use sha2::{Digest, Sha256};

/// 固定名资产所在的发布通道；`releases/latest/download/<文件名>` 始终指向最新版。
pub const RELEASE_BASE_URL: &str = "https://github.com/UnaRem/ssh-mcp/releases/latest/download";
/// 直连失败时依次尝试的公共 GitHub 加速前缀；完整 GitHub URL 拼在前缀之后。
///
/// 公共镜像会失效或限速；单个候选失败（网络、404、校验失败或解包失败）会自动换下一个。
pub const GITHUB_PROXY_PREFIXES: &[&str] = &[
    "https://gh-proxy.com/",
    "https://gh-proxy.org/",
    "https://edgeone.gh-proxy.org/",
    "https://github.tbap.top/",
    "https://gh.dpik.top/",
    "https://cdn.gh-proxy.com/",
    "https://ghfast.top/",
];
/// 覆盖发布通道地址，供镜像与自动化测试使用。
pub const RELEASE_BASE_URL_ENV: &str = "SSH_BRIDGE_UPDATE_BASE_URL";
/// 发布流水线生成的校验和清单文件名。
pub const CHECKSUM_ASSET: &str = "SHA256SUMS.txt";
/// 校验和清单大小上限。
pub const CHECKSUM_MAX_BYTES: u64 = 64 * 1024;
/// 发布 zip 下载大小上限。
pub const ARCHIVE_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// 解压出的可执行文件大小上限。
pub const BINARY_MAX_BYTES: u64 = 128 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// 清单请求超时；直连入口卡住时尽快切换到下一个候选。
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 单次 update 的下载总预算，防止慢速滴流无限拖住命令。
const TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
/// 新版本二进制 `--version` 冒烟的时间上限。
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// 发布流水线当前覆盖的桌面平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    WindowsX64,
    LinuxX64,
}

impl Platform {
    /// 按运行环境识别平台；只支持发布流水线实际产出的两种组合。
    pub fn detect() -> Result<Self, UpdateError> {
        platform_for(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
            UpdateError::UnsupportedPlatform(format!(
                "{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        })
    }

    /// 固定名发布资产文件名。
    pub fn asset_name(self) -> &'static str {
        match self {
            Self::WindowsX64 => "ssh-bridge-windows-x64.zip",
            Self::LinuxX64 => "ssh-bridge-linux-x64.zip",
        }
    }

    /// 发布 zip 内可执行文件的文件名。
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::WindowsX64 => "ssh-bridge.exe",
            Self::LinuxX64 => "ssh-bridge",
        }
    }
}

fn platform_for(os: &str, arch: &str) -> Option<Platform> {
    match (os, arch) {
        ("windows", "x86_64") => Some(Platform::WindowsX64),
        ("linux", "x86_64") => Some(Platform::LinuxX64),
        _ => None,
    }
}

/// 自更新过程中可读的错误；区分下载、校验、解包与替换阶段。
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("当前平台 {0} 不在支持范围：仅支持 windows-x64 与 linux-x64")]
    UnsupportedPlatform(String),
    #[error("无法取得当前可执行文件：{0}")]
    Executable(String),
    #[error("SSH_BRIDGE_UPDATE_BASE_URL 不合法：{0}；只允许 HTTPS 或回环 HTTP 地址")]
    InvalidBaseUrl(String),
    #[error("代理配置无效：{0}")]
    Proxy(String),
    #[error("下载 {url} 失败：{reason}")]
    Download { url: String, reason: String },
    #[error("所有下载候选均失败：{0}")]
    AllSourcesFailed(String),
    #[error("下载内容超过上限 {0} 字节")]
    TooLarge(u64),
    #[error("校验和清单无效：{0}")]
    ChecksumFormat(String),
    #[error("SHA-256 校验失败：{asset} 期望 {expected}，实际 {actual}")]
    ChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
    #[error("解压发布包失败：{0}")]
    Archive(String),
    #[error("发布包中缺少可执行文件 {0}")]
    MissingBinary(String),
    #[error("写入更新文件失败：{0}")]
    Io(String),
    #[error("检查新版本二进制失败：{0}")]
    Probe(String),
    #[error("版本号无效：{0}")]
    Version(String),
    #[error("替换可执行文件失败：{0}")]
    Replace(String),
}

/// 一次更新的输入；把可变的环境因素显式传入，便于测试本地发布源与临时目标文件。
#[derive(Debug, Clone)]
struct UpdateOptions {
    /// 按顺序尝试的发布源基址；`SSH_BRIDGE_UPDATE_BASE_URL` 覆盖时只有一项。
    base_urls: Vec<String>,
    executable: PathBuf,
    current_version: Version,
    platform: Platform,
    /// 测试注入的强制代理；生产为 `None`，按每个候选 URL 解析环境/系统代理。
    proxy: Option<String>,
}

impl UpdateOptions {
    fn for_current_process() -> Result<Self, UpdateError> {
        let platform = Platform::detect()?;
        let executable = std::env::current_exe().map_err(|error| {
            UpdateError::Executable(format!("无法取得当前可执行文件路径：{error}"))
        })?;
        let base_urls = match std::env::var(RELEASE_BASE_URL_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(value) => vec![validate_base_url(&value)?],
            None => default_release_base_urls(),
        };
        let current_version = Version::parse(env!("CARGO_PKG_VERSION"))
            .map_err(|error| UpdateError::Version(error.to_string()))?;
        Ok(Self {
            base_urls,
            executable,
            current_version,
            platform,
            proxy: None,
        })
    }
}

/// 直连官方发布通道优先，之后依次使用公共 GitHub 加速前缀。
fn default_release_base_urls() -> Vec<String> {
    let mut urls = Vec::with_capacity(1 + GITHUB_PROXY_PREFIXES.len());
    urls.push(RELEASE_BASE_URL.to_string());
    urls.extend(
        GITHUB_PROXY_PREFIXES
            .iter()
            .map(|prefix| format!("{prefix}{RELEASE_BASE_URL}")),
    );
    urls
}

/// 镜像/测试覆盖只允许 HTTPS，或回环地址上的 HTTP。
fn validate_base_url(value: &str) -> Result<String, UpdateError> {
    let trimmed = value.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        if rest.is_empty() || rest.chars().any(char::is_whitespace) {
            return Err(UpdateError::InvalidBaseUrl(value.to_string()));
        }
        return Ok(trimmed.to_string());
    }
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return Err(UpdateError::InvalidBaseUrl(value.to_string()));
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let loopback = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .split_once(']')
            .is_some_and(|(host, tail)| host == "::1" && (tail.is_empty() || tail.starts_with(':')))
    } else {
        let host = authority.split(':').next().unwrap_or_default();
        matches!(host, "localhost" | "127.0.0.1")
    };
    if loopback && !authority.is_empty() {
        Ok(trimmed.to_string())
    } else {
        Err(UpdateError::InvalidBaseUrl(value.to_string()))
    }
}

/// 环境变量里的代理配置快照；与真实环境解耦，便于单测。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EnvProxy {
    http: Option<String>,
    https: Option<String>,
    all: Option<String>,
    no_proxy: Vec<String>,
}

impl EnvProxy {
    fn from_process() -> Self {
        fn first_env(names: &[&str]) -> Option<String> {
            names.iter().find_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
        }
        let mut no_proxy = Vec::new();
        for name in ["NO_PROXY", "no_proxy"] {
            if let Ok(value) = std::env::var(name) {
                no_proxy.extend(split_proxy_rules(&value));
            }
        }
        Self {
            http: first_env(&["HTTP_PROXY", "http_proxy"]),
            https: first_env(&["HTTPS_PROXY", "https_proxy"]),
            all: first_env(&["ALL_PROXY", "all_proxy"]),
            no_proxy,
        }
    }

    fn proxy_for(&self, scheme: &str) -> Option<&str> {
        match scheme {
            "https" => self
                .https
                .as_deref()
                .or(self.all.as_deref())
                .or(self.http.as_deref()),
            _ => self.http.as_deref().or(self.all.as_deref()),
        }
    }
}

/// Windows 系统代理（WinINET）配置快照。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SystemProxy {
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
    overrides: Vec<String>,
}

impl SystemProxy {
    /// `ProxyServer` 可以是 `host:port`，也可以是 `http=...;https=...;socks=...`。
    #[cfg(any(windows, test))]
    fn parse(server: &str, override_rules: &str) -> Option<Self> {
        let server = server.trim();
        if server.is_empty() {
            return None;
        }
        let mut http = None;
        let mut https = None;
        let mut socks = None;
        if server.contains('=') {
            for entry in server.split(';') {
                let Some((kind, value)) = entry.split_once('=') else {
                    continue;
                };
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                match kind.trim().to_ascii_lowercase().as_str() {
                    "http" => http = Some(proxy_url_with_default_scheme(value, "http")),
                    "https" => https = Some(proxy_url_with_default_scheme(value, "http")),
                    "socks" => socks = Some(proxy_url_with_default_scheme(value, "socks5")),
                    _ => {}
                }
            }
        } else {
            let url = proxy_url_with_default_scheme(server, "http");
            http = Some(url.clone());
            https = Some(url);
        }
        if http.is_none() && https.is_none() && socks.is_none() {
            return None;
        }
        Some(Self {
            http,
            https,
            socks,
            overrides: split_proxy_rules(override_rules),
        })
    }

    fn proxy_for(&self, scheme: &str) -> Option<&str> {
        match scheme {
            "https" => self
                .https
                .as_deref()
                .or(self.http.as_deref())
                .or(self.socks.as_deref()),
            _ => self.http.as_deref().or(self.socks.as_deref()),
        }
    }
}

#[cfg(any(windows, test))]
fn proxy_url_with_default_scheme(value: &str, default_scheme: &str) -> String {
    let value = value.trim();
    if value.contains("://") {
        value.to_string()
    } else {
        format!("{default_scheme}://{value}")
    }
}

fn normalize_proxy_url(raw: &str) -> Result<String, UpdateError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(UpdateError::Proxy("代理地址为空".to_string()));
    }
    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("http".to_string(), raw),
    };
    if rest.trim().is_empty() {
        return Err(UpdateError::Proxy("代理地址为空".to_string()));
    }
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, value)| value)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        return Err(UpdateError::Proxy("暂不支持 IPv6 代理地址".to_string()));
    }
    match scheme.as_str() {
        "http" | "socks" | "socks4" | "socks4a" | "socks5" => Ok(format!("{scheme}://{rest}")),
        other => Err(UpdateError::Proxy(format!(
            "不支持的代理协议 {other:?}（仅支持 http:// 或 socks*://）"
        ))),
    }
}

fn split_proxy_rules(value: &str) -> Vec<String> {
    value
        .split(|character: char| character == ',' || character == ';' || character.is_whitespace())
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(|character| character == '[' || character == ']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn url_target(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, value)| value)
        .unwrap_or(authority);
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|value| value.parse().ok())
            .unwrap_or(default_port);
        (host.to_string(), port)
    } else if let Some((host, port_text)) = host_port.rsplit_once(':') {
        match port_text.parse::<u16>() {
            Ok(port) => (host.to_string(), port),
            Err(_) => (host_port.to_string(), default_port),
        }
    } else {
        (host_port.to_string(), default_port)
    };
    if host.is_empty() {
        None
    } else {
        Some((scheme, host, port))
    }
}

fn split_rule_host_port(rule: &str) -> (String, Option<u16>) {
    if let Some(after_bracket) = rule.strip_prefix('[')
        && let Some((host, tail)) = after_bracket.split_once(']')
    {
        let port = tail.strip_prefix(':').and_then(|value| value.parse().ok());
        return (host.to_string(), port);
    }
    if let Some((host, port_text)) = rule.rsplit_once(':')
        && !host.contains(':')
        && let Ok(port) = port_text.parse::<u16>()
    {
        return (host.to_string(), Some(port));
    }
    (rule.to_string(), None)
}

fn no_proxy_matches(host: &str, port: u16, rules: &[String]) -> bool {
    let host = host
        .trim_matches(|character| character == '[' || character == ']')
        .to_ascii_lowercase();
    let local = !host.contains('.') && !host.contains(':');
    for raw in rules {
        let rule = raw.trim().to_ascii_lowercase();
        if rule.is_empty() {
            continue;
        }
        if rule == "*" {
            return true;
        }
        if rule == "<local>" {
            if local {
                return true;
            }
            continue;
        }
        let (rule_host, rule_port) = split_rule_host_port(&rule);
        if rule_port.is_some_and(|rule_port| rule_port != port) {
            continue;
        }
        let domain = rule_host.trim_start_matches('.');
        if domain.is_empty() {
            continue;
        }
        if host == domain || host.ends_with(&format!(".{domain}")) {
            return true;
        }
        if let Some(suffix) = rule_host.strip_prefix('*')
            && !suffix.is_empty()
            && host.ends_with(suffix)
        {
            return true;
        }
    }
    false
}

/// 解析 URL 应使用的代理：环境变量优先，其次 Windows 系统代理；回环地址直连。
fn resolve_proxy_with(
    url: &str,
    env: &EnvProxy,
    system: Option<&SystemProxy>,
) -> Result<Option<String>, UpdateError> {
    let Some((scheme, host, port)) = url_target(url) else {
        return Ok(None);
    };
    if is_loopback_host(&host) {
        return Ok(None);
    }
    if no_proxy_matches(&host, port, &env.no_proxy) {
        return Ok(None);
    }
    if let Some(raw) = env.proxy_for(&scheme) {
        return normalize_proxy_url(raw).map(Some);
    }
    if let Some(system) = system {
        if no_proxy_matches(&host, port, &system.overrides) {
            return Ok(None);
        }
        if let Some(raw) = system.proxy_for(&scheme) {
            return normalize_proxy_url(raw).map(Some);
        }
    }
    Ok(None)
}

fn resolve_proxy(url: &str) -> Result<Option<String>, UpdateError> {
    let env = EnvProxy::from_process();
    let system = system_proxy();
    resolve_proxy_with(url, &env, system.as_ref())
}

#[cfg(windows)]
fn system_proxy() -> Option<SystemProxy> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled = match key.get_value::<u32, _>("ProxyEnable") {
        Ok(value) => value != 0,
        Err(_) => match key.get_value::<String, _>("ProxyEnable") {
            Ok(value) => matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"),
            Err(_) => return None,
        },
    };
    if !enabled {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let overrides: String = key.get_value("ProxyOverride").unwrap_or_default();
    SystemProxy::parse(&server, &overrides)
}

#[cfg(not(windows))]
fn system_proxy() -> Option<SystemProxy> {
    None
}

/// 更新命令对外结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    Applied {
        from: Version,
        to: Version,
        executable: PathBuf,
    },
    UpToDate {
        current: Version,
        latest: Version,
    },
    CurrentNewer {
        current: Version,
        latest: Version,
    },
}

impl UpdateOutcome {
    /// 面向用户的单行结论文案。
    pub fn describe(&self) -> String {
        match self {
            Self::Applied {
                from,
                to,
                executable,
            } => format!(
                "已更新到 ssh-bridge {to}（原 {from}）：{}；重启 MCP 客户端/agent 后生效",
                executable.display()
            ),
            Self::UpToDate { current, latest } => {
                format!("已是最新版本 ssh-bridge {current}（最新发布版 {latest}，未替换）")
            }
            Self::CurrentNewer { current, latest } => {
                format!("当前版本 ssh-bridge {current} 高于最新发布版 {latest}，未降级")
            }
        }
    }
}

/// 一次更新的结果与警告；警告不影响成功退出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub outcome: UpdateOutcome,
    pub warnings: Vec<String>,
}

/// 更新当前正在运行的可执行文件。
pub fn update_current() -> Result<UpdateReport, UpdateError> {
    let options = UpdateOptions::for_current_process()?;
    cleanup_stale_files(&options.executable);
    run_with_probe(&options, probe_binary_version)
}

/// 启动时顺手清理上次自更新留下的旧备份与中断下载的候选文件。
pub fn cleanup_stale_update_files_for_current() {
    if let Ok(executable) = std::env::current_exe() {
        cleanup_stale_files(&executable);
    }
}

/// 下载、校验、解包、探测新版本并视情况替换；`probe` 只在测试中注入。
fn run_with_probe(
    options: &UpdateOptions,
    probe: impl FnOnce(&Path) -> Result<Version, UpdateError>,
) -> Result<UpdateReport, UpdateError> {
    let metadata = fs::metadata(&options.executable).map_err(|error| {
        UpdateError::Executable(format!(
            "无法读取 {}：{error}",
            options.executable.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(UpdateError::Executable(format!(
            "{} 不是普通文件",
            options.executable.display()
        )));
    }

    let downloaded = download_release(options)?;
    let warnings = downloaded.warnings;
    let binary = downloaded.binary;
    let candidate = write_candidate(&options.executable, &metadata, &binary)?;
    let latest = probe(candidate.path())?;
    let ordering = latest.cmp(&options.current_version);
    match ordering {
        Ordering::Greater => {
            replace_executable(&options.executable, candidate.path())?;
            let mut candidate = candidate;
            candidate.disarm();
            Ok(UpdateReport {
                outcome: UpdateOutcome::Applied {
                    from: options.current_version.clone(),
                    to: latest,
                    executable: options.executable.clone(),
                },
                warnings,
            })
        }
        Ordering::Equal => Ok(UpdateReport {
            outcome: UpdateOutcome::UpToDate {
                current: options.current_version.clone(),
                latest,
            },
            warnings,
        }),
        Ordering::Less => Ok(UpdateReport {
            outcome: UpdateOutcome::CurrentNewer {
                current: options.current_version.clone(),
                latest,
            },
            warnings,
        }),
    }
}

/// 下载并校验、解包后的发布内容。
struct DownloadedRelease {
    binary: Vec<u8>,
    warnings: Vec<String>,
}

/// 依次尝试候选下载源；单个候选网络、校验或解包失败时自动换下一个。
fn download_release(options: &UpdateOptions) -> Result<DownloadedRelease, UpdateError> {
    let mut failures = Vec::new();
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    for base in &options.base_urls {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            failures.push((
                base.clone(),
                UpdateError::Download {
                    url: base.clone(),
                    reason: format!(
                        "超过单次更新下载总预算 {} 秒，未尝试",
                        TOTAL_TIMEOUT.as_secs()
                    ),
                },
            ));
            continue;
        }
        let proxy = match &options.proxy {
            Some(proxy) => Some(proxy.clone()),
            None => resolve_proxy(base)?,
        };
        let agent = build_agent(proxy.as_deref())?;
        // 只有官方直连入口（或显式单一覆盖）保留旧 Release 缺清单的兼容路径；
        // 第三方镜像不能靠 404 清单绕开 SHA-256 校验。
        let allow_missing_manifest = options.base_urls.len() == 1 || base == RELEASE_BASE_URL;
        match download_from_base(
            &agent,
            base,
            options.platform,
            allow_missing_manifest,
            remaining,
        ) {
            Ok(downloaded) => return Ok(downloaded),
            Err(error) => failures.push((base.clone(), error)),
        }
    }
    if failures.len() == 1 {
        return Err(failures.pop().expect("单候选失败").1);
    }
    let details = failures
        .iter()
        .map(|(base, error)| format!("{base}：{error}"))
        .collect::<Vec<_>>()
        .join("；");
    Err(UpdateError::AllSourcesFailed(details))
}

fn download_from_base(
    agent: &ureq::Agent,
    base: &str,
    platform: Platform,
    allow_missing_manifest: bool,
    budget: Duration,
) -> Result<DownloadedRelease, UpdateError> {
    let deadline = Instant::now() + budget;
    let base = base.trim_end_matches('/');
    let asset = platform.asset_name();
    let manifest_url = format!("{base}/{CHECKSUM_ASSET}");
    let mut warnings = Vec::new();
    let manifest_text = match fetch(
        agent,
        &manifest_url,
        CHECKSUM_MAX_BYTES,
        true,
        MANIFEST_TIMEOUT.min(budget),
    )? {
        Some(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
            UpdateError::ChecksumFormat(format!("{CHECKSUM_ASSET} 不是 UTF-8 文本"))
        })?),
        None if allow_missing_manifest => {
            warnings.push(format!(
                "{CHECKSUM_ASSET} 缺失，跳过 SHA-256 校验（兼容旧 Release）"
            ));
            None
        }
        None => {
            return Err(UpdateError::Download {
                url: manifest_url,
                reason: "缺少校验和清单（HTTP 404）".to_string(),
            });
        }
    };
    let expected = match &manifest_text {
        Some(text) => Some(parse_checksum_manifest(text, asset)?),
        None => None,
    };

    let archive_url = format!("{base}/{asset}");
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(UpdateError::Download {
            url: archive_url,
            reason: format!("超过单次更新下载总预算 {} 秒", TOTAL_TIMEOUT.as_secs()),
        });
    }
    let archive =
        fetch(agent, &archive_url, ARCHIVE_MAX_BYTES, true, remaining)?.ok_or_else(|| {
            UpdateError::Download {
                url: archive_url.clone(),
                reason: "发布资产不存在（HTTP 404）".to_string(),
            }
        })?;
    if let Some(expected) = &expected {
        let actual = sha256_hex(&archive);
        if &actual != expected {
            return Err(UpdateError::ChecksumMismatch {
                asset: asset.to_string(),
                expected: expected.clone(),
                actual,
            });
        }
    }
    let binary = extract_binary(&archive, platform)?;
    Ok(DownloadedRelease { binary, warnings })
}

fn build_agent(proxy: Option<&str>) -> Result<ureq::Agent, UpdateError> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .user_agent(concat!("ssh-bridge/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy) = proxy {
        let proxy = ureq::Proxy::new(proxy)
            .map_err(|error| UpdateError::Proxy(format!("无法解析代理地址：{error}")))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

/// 下载到内存并限制大小；`allow_not_found` 为真时把 404 当作 `None`。
fn fetch(
    agent: &ureq::Agent,
    url: &str,
    limit: u64,
    allow_not_found: bool,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, UpdateError> {
    let response = match agent.get(url).timeout(timeout).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(404, _)) if allow_not_found => return Ok(None),
        Err(ureq::Error::Status(code, _)) => {
            return Err(UpdateError::Download {
                url: url.to_string(),
                reason: format!("HTTP {code}"),
            });
        }
        Err(error) => {
            return Err(UpdateError::Download {
                url: url.to_string(),
                reason: error.to_string(),
            });
        }
    };
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| UpdateError::Download {
            url: url.to_string(),
            reason: format!("读取响应失败：{error}"),
        })?;
    if bytes.len() as u64 > limit {
        return Err(UpdateError::TooLarge(limit));
    }
    Ok(Some(bytes))
}

fn parse_checksum_manifest(text: &str, asset: &str) -> Result<String, UpdateError> {
    let mut found: Option<String> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            return Err(UpdateError::ChecksumFormat(format!(
                "第 {} 行缺少文件名",
                index + 1
            )));
        };
        if parts.next().is_some() {
            return Err(UpdateError::ChecksumFormat(format!(
                "第 {} 行应为 `<sha256>  <文件名>`",
                index + 1
            )));
        }
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(UpdateError::ChecksumFormat(format!(
                "第 {} 行的 SHA-256 不是 64 位十六进制",
                index + 1
            )));
        }
        let name = raw_name.strip_prefix('*').unwrap_or(raw_name);
        if name == asset {
            if found.is_some() {
                return Err(UpdateError::ChecksumFormat(format!(
                    "清单中 {asset} 出现多次"
                )));
            }
            found = Some(hash.to_ascii_lowercase());
        }
    }
    found.ok_or_else(|| UpdateError::ChecksumFormat(format!("清单中没有 {asset} 的校验和")))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn extract_binary(archive: &[u8], platform: Platform) -> Result<Vec<u8>, UpdateError> {
    let expected = platform.binary_name();
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|error| UpdateError::Archive(format!("无法打开 zip：{error}")))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| UpdateError::Archive(format!("无法读取 zip 条目：{error}")))?;
        let name = entry.name().rsplit('/').next().unwrap_or(entry.name());
        if name != expected {
            continue;
        }
        if entry.size() > BINARY_MAX_BYTES {
            return Err(UpdateError::TooLarge(BINARY_MAX_BYTES));
        }
        let mut bytes = Vec::with_capacity(entry.size().min(1024 * 1024) as usize);
        entry
            .by_ref()
            .take(BINARY_MAX_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| UpdateError::Archive(format!("读取 {expected} 失败：{error}")))?;
        if bytes.len() as u64 > BINARY_MAX_BYTES {
            return Err(UpdateError::TooLarge(BINARY_MAX_BYTES));
        }
        if bytes.is_empty() {
            return Err(UpdateError::Archive(format!("发布包里的 {expected} 为空")));
        }
        return Ok(bytes);
    }
    Err(UpdateError::MissingBinary(expected.to_string()))
}

fn parse_version_output(output: &str) -> Result<Version, UpdateError> {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(line) = lines.next() else {
        return Err(UpdateError::Version("`--version` 没有输出".to_string()));
    };
    if lines.next().is_some() {
        return Err(UpdateError::Version(format!(
            "`--version` 输出了多行：{output:?}"
        )));
    }
    let Some(raw) = line.strip_prefix("ssh-bridge ") else {
        return Err(UpdateError::Version(format!(
            "`--version` 输出格式不符：{line:?}"
        )));
    };
    Version::parse(raw.trim()).map_err(|error| UpdateError::Version(format!("{raw:?}：{error}")))
}

/// 用 `--version` 探测一个可执行文件的版本；发布包校验后的第二道冒烟。
fn probe_binary_version(path: &Path) -> Result<Version, UpdateError> {
    probe_binary_version_with_timeout(path, PROBE_TIMEOUT)
}

fn probe_binary_version_with_timeout(
    path: &Path,
    timeout: Duration,
) -> Result<Version, UpdateError> {
    let mut child = Command::new(path)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            UpdateError::Probe(format!("无法执行 {} --version：{error}", path.display()))
        })?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|error| {
            UpdateError::Probe(format!("等待 {} --version 失败：{error}", path.display()))
        })? {
            Some(status) => break status,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(UpdateError::Probe(format!(
                        "{} --version 超过 {}ms 未退出",
                        path.display(),
                        timeout.as_millis()
                    )));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    let mut stdout = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        pipe.read_to_end(&mut stdout).map_err(|error| {
            UpdateError::Probe(format!(
                "读取 {} --version 输出失败：{error}",
                path.display()
            ))
        })?;
    }
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut stderr).map_err(|error| {
            UpdateError::Probe(format!(
                "读取 {} --version 错误输出失败：{error}",
                path.display()
            ))
        })?;
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        return Err(UpdateError::Probe(format!(
            "{} --version 退出码 {}：{}",
            path.display(),
            status,
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&stdout);
    parse_version_output(&stdout)
}

/// 下载中的候选文件；未成功交接前在退出作用域时删除。
struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    fn path(&self) -> &Path {
        self.path.as_deref().expect("候选文件尚未交接")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_candidate(
    executable: &Path,
    metadata: &fs::Metadata,
    bytes: &[u8],
) -> Result<TempFile, UpdateError> {
    #[cfg(not(unix))]
    let _ = metadata;
    let nonce = short_nonce();
    let path = sibling_path(executable, &format!("update-{nonce}"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| UpdateError::Io(format!("创建 {} 失败：{error}", path.display())))?;
    let guard = TempFile { path: Some(path) };
    file.write_all(bytes).map_err(|error| {
        UpdateError::Io(format!("写入 {} 失败：{error}", guard.path().display()))
    })?;
    file.flush().map_err(|error| {
        UpdateError::Io(format!("刷新 {} 失败：{error}", guard.path().display()))
    })?;
    file.sync_all().map_err(|error| {
        UpdateError::Io(format!("落盘 {} 失败：{error}", guard.path().display()))
    })?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        fs::set_permissions(guard.path(), fs::Permissions::from_mode(mode)).map_err(|error| {
            UpdateError::Io(format!(
                "设置 {} 执行权限失败：{error}",
                guard.path().display()
            ))
        })?;
    }
    Ok(guard)
}

fn short_nonce() -> String {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    nonce[..12].to_string()
}

fn sibling_path(executable: &Path, tag: &str) -> PathBuf {
    let parent = executable.parent().unwrap_or_else(|| Path::new("."));
    let stem = executable
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("ssh-bridge");
    match executable
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
    {
        Some(extension) => parent.join(format!("{stem}.{tag}.{extension}")),
        None => parent.join(format!("{stem}.{tag}")),
    }
}

fn replace_executable(executable: &Path, candidate: &Path) -> Result<(), UpdateError> {
    #[cfg(not(windows))]
    {
        fs::rename(candidate, executable).map_err(|error| {
            UpdateError::Replace(format!("替换 {} 失败：{error}", executable.display()))
        })
    }
    #[cfg(windows)]
    {
        let backup = sibling_path(executable, &format!("old-{}", short_nonce()));
        fs::rename(executable, &backup).map_err(|error| {
            UpdateError::Replace(format!(
                "把当前可执行文件 {} 移到备份失败：{error}",
                executable.display()
            ))
        })?;
        if let Err(error) = fs::rename(candidate, executable) {
            let rollback = fs::rename(&backup, executable);
            let rollback_note = match rollback {
                Ok(()) => "已回滚".to_string(),
                Err(rollback_error) => format!("回滚失败：{rollback_error}"),
            };
            return Err(UpdateError::Replace(format!(
                "替换 {} 失败：{error}（{rollback_note}）",
                executable.display()
            )));
        }
        // 当前进程仍在运行旧文件，Windows 上这里通常删不掉；下次启动或更新时再清理。
        let _ = fs::remove_file(&backup);
        Ok(())
    }
}

/// 枚举之前中断或替换留下的候选文件与旧备份；只匹配本工具生成的严格命名，
/// 不触碰用户手工保留的 `.bak`、版本号后缀或其他文件。
pub(crate) fn stale_update_file_paths(executable: &Path) -> Vec<PathBuf> {
    let Some(parent) = executable.parent() else {
        return Vec::new();
    };
    let stem = executable
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("ssh-bridge");
    let extension = executable
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty());
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_generated_update_file(&name, stem, extension)
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    paths
}

/// 清理之前中断或替换留下的候选文件与旧备份；只匹配本工具生成的严格命名。
pub(crate) fn cleanup_stale_files(executable: &Path) {
    for path in stale_update_file_paths(executable) {
        let _ = fs::remove_file(path);
    }
}

/// `<stem>.(old|update)-<12 位小写十六进制>[.<ext>]`；其余同前缀文件可能是用户自己的。
fn is_generated_update_file(name: &str, stem: &str, extension: Option<&str>) -> bool {
    let rest = ["old-", "update-"].iter().find_map(|tag| {
        let prefix = format!("{stem}.{tag}");
        name.strip_prefix(&prefix)
    });
    let Some(rest) = rest else {
        return false;
    };
    let rest = match extension {
        Some(extension) => {
            let suffix = format!(".{extension}");
            match rest.strip_suffix(&suffix) {
                Some(value) => value,
                None => return false,
            }
        }
        None => rest,
    };
    rest.len() == 12
        && rest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration as StdDuration;

    use super::*;

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "ssh-bridge-update-test-{label}-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("创建测试目录");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 极简本地 HTTP 发布源：按请求路径返回固定状态码与字节。
    struct TestServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl TestServer {
        fn start(responses: HashMap<&'static str, (u16, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地发布源");
            listener.set_nonblocking(true).expect("设置非阻塞");
            let addr = listener.local_addr().expect("读取本地端口");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = stop.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_thread = requests.clone();
            let join = thread::spawn(move || {
                while !stop_thread.load(AtomicOrdering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => handle_http(stream, &responses, &requests_thread),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(StdDuration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base_url: format!("http://{addr}"),
                stop,
                join: Some(join),
                requests,
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().expect("读取请求记录").clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, AtomicOrdering::Relaxed);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn handle_http(
        mut stream: TcpStream,
        responses: &HashMap<&'static str, (u16, Vec<u8>)>,
        requests: &Arc<Mutex<Vec<String>>>,
    ) {
        let _ = stream.set_read_timeout(Some(StdDuration::from_secs(2)));
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let first_line = String::from_utf8_lossy(&request)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        requests.lock().expect("记录请求").push(first_line.clone());
        let target = first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_string();
        // 通过 HTTP 代理访问时请求行是绝对 URI，按路径部分查响应表。
        let path = target
            .strip_prefix("http://")
            .or_else(|| target.strip_prefix("https://"))
            .map(|rest| match rest.find('/') {
                Some(index) => rest[index..].to_string(),
                None => "/".to_string(),
            })
            .unwrap_or(target);
        let (status, body) = responses
            .get(path.as_str())
            .cloned()
            .unwrap_or((404, Vec::new()));
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();
    }

    fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut output);
            for (name, data) in entries {
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                writer.start_file(*name, options).expect("创建 zip 条目");
                writer.write_all(data).expect("写入 zip 条目");
            }
            writer.finish().expect("完成 zip");
        }
        output.into_inner()
    }

    fn release_responses(
        archive: Vec<u8>,
        manifest: Option<String>,
    ) -> HashMap<&'static str, (u16, Vec<u8>)> {
        let mut responses = HashMap::new();
        responses.insert("/ssh-bridge-windows-x64.zip", (200, archive));
        if let Some(manifest) = manifest {
            responses.insert("/SHA256SUMS.txt", (200, manifest.into_bytes()));
        }
        responses
    }

    fn options(server: &TestServer, executable: PathBuf) -> UpdateOptions {
        UpdateOptions {
            base_urls: vec![server.base_url.clone()],
            executable,
            current_version: Version::parse("0.3.0").expect("当前版本"),
            platform: Platform::WindowsX64,
            proxy: None,
        }
    }

    fn temp_executable(dir: &TestDir) -> PathBuf {
        let path = dir.path.join("ssh-bridge.exe");
        fs::write(&path, b"OLD").expect("写入旧可执行文件");
        path
    }

    #[test]
    fn base_url_override_allows_https_and_loopback_only() {
        assert_eq!(
            validate_base_url(" https://example.com/releases/ ").expect("HTTPS 合法"),
            "https://example.com/releases"
        );
        assert_eq!(
            validate_base_url("http://127.0.0.1:19640/").expect("回环 IPv4 合法"),
            "http://127.0.0.1:19640"
        );
        assert_eq!(
            validate_base_url("http://localhost:1234/base").expect("localhost 合法"),
            "http://localhost:1234/base"
        );
        assert_eq!(
            validate_base_url("http://[::1]:1234").expect("回环 IPv6 合法"),
            "http://[::1]:1234"
        );
        for bad in [
            "http://example.com",
            "http://127.0.0.1.evil:80",
            "http://[::1]evil",
            "ftp://127.0.0.1",
            "https://",
            "http://",
            "http://user@127.0.0.1",
        ] {
            assert!(
                matches!(validate_base_url(bad), Err(UpdateError::InvalidBaseUrl(_))),
                "应拒绝 {bad}"
            );
        }
    }

    #[test]
    fn default_release_candidates_put_official_first_and_validate_proxy_prefixes() {
        let urls = default_release_base_urls();
        assert_eq!(urls[0], RELEASE_BASE_URL);
        assert_eq!(urls.len(), 1 + GITHUB_PROXY_PREFIXES.len());
        assert!(
            GITHUB_PROXY_PREFIXES
                .iter()
                .all(|prefix| prefix.starts_with("https://") && prefix.ends_with('/')),
            "代理前缀必须是带尾部斜杠的 HTTPS 地址：{GITHUB_PROXY_PREFIXES:?}"
        );
        assert_eq!(
            urls[1],
            "https://gh-proxy.com/https://github.com/UnaRem/ssh-mcp/releases/latest/download"
        );
        for url in &urls {
            assert!(validate_base_url(url).is_ok(), "候选地址应合法：{url}");
        }
    }

    #[cfg(unix)]
    fn executable_script(dir: &TestDir, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path.join(name);
        fs::write(&path, body).expect("写脚本");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("设置脚本权限");
        path
    }

    #[cfg(unix)]
    #[test]
    fn probe_runs_candidate_and_parses_version() {
        let dir = TestDir::new("probe-run");
        let script = executable_script(
            &dir,
            "fake-ssh-bridge",
            "#!/bin/sh\necho 'ssh-bridge 1.2.3'\n",
        );
        assert_eq!(
            probe_binary_version(&script).expect("探测版本"),
            Version::parse("1.2.3").expect("期望版本")
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_times_out_and_kills_hanging_candidate() {
        let dir = TestDir::new("probe-timeout");
        let script = executable_script(&dir, "slow-ssh-bridge", "#!/bin/sh\nsleep 10\n");
        let started = std::time::Instant::now();
        let error = probe_binary_version_with_timeout(&script, Duration::from_millis(150))
            .expect_err("应超时");
        assert!(matches!(error, UpdateError::Probe(_)), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "超时应及时返回：{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn proxy_resolution_honors_env_no_proxy_and_windows_system() {
        let env = EnvProxy {
            https: Some("127.0.0.1:7890".to_string()),
            ..EnvProxy::default()
        };
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &env, None).expect("解析代理"),
            Some("http://127.0.0.1:7890".to_string())
        );
        let env = EnvProxy {
            all: Some("socks5://127.0.0.1:1080".to_string()),
            ..EnvProxy::default()
        };
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &env, None).expect("解析SOCKS代理"),
            Some("socks5://127.0.0.1:1080".to_string())
        );
        let env = EnvProxy {
            https: Some("http://127.0.0.1:7890".to_string()),
            no_proxy: vec!["github.com".to_string(), "*.internal".to_string()],
            ..EnvProxy::default()
        };
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &env, None).expect("NO_PROXY"),
            None
        );
        assert_eq!(
            resolve_proxy_with("https://api.github.com/x", &env, None).expect("NO_PROXY 子域"),
            None
        );
        assert_eq!(
            resolve_proxy_with("https://api.internal/x", &env, None).expect("NO_PROXY 通配"),
            None
        );
        assert_eq!(
            resolve_proxy_with("https://example.com/x", &env, None).expect("不匹配 NO_PROXY"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            resolve_proxy_with("http://127.0.0.1:8080/x", &env, None).expect("回环地址应直连"),
            None
        );
        assert_eq!(
            resolve_proxy_with("https://127.example.com/x", &env, None)
                .expect("以 127. 开头的域名不是回环地址"),
            Some("http://127.0.0.1:7890".to_string())
        );

        let system = SystemProxy::parse(
            "http=10.0.0.1:3128;https=10.0.0.2:8443;socks=10.0.0.3:1080",
            "<local>;*.internal;example.com:443",
        )
        .expect("解析系统代理");
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &EnvProxy::default(), Some(&system))
                .expect("系统 HTTPS 代理"),
            Some("http://10.0.0.2:8443".to_string())
        );
        assert_eq!(
            resolve_proxy_with("http://github.com/x", &EnvProxy::default(), Some(&system))
                .expect("系统 HTTP 代理"),
            Some("http://10.0.0.1:3128".to_string())
        );
        assert_eq!(
            resolve_proxy_with("https://example.com/x", &EnvProxy::default(), Some(&system))
                .expect("系统覆盖列表按端口匹配"),
            None
        );
        assert_eq!(
            resolve_proxy_with(
                "https://example.com:8443/x",
                &EnvProxy::default(),
                Some(&system)
            )
            .expect("端口不同应走代理"),
            Some("http://10.0.0.2:8443".to_string())
        );
        assert_eq!(
            resolve_proxy_with(
                "https://api.internal/x",
                &EnvProxy::default(),
                Some(&system)
            )
            .expect("系统覆盖通配"),
            None
        );
        assert_eq!(
            resolve_proxy_with("https://printer/x", &EnvProxy::default(), Some(&system))
                .expect("系统 <local> 覆盖"),
            None
        );

        let system = SystemProxy::parse("10.0.0.5:8080", "").expect("单地址系统代理");
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &EnvProxy::default(), Some(&system))
                .expect("单地址同时用于 HTTP/HTTPS"),
            Some("http://10.0.0.5:8080".to_string())
        );

        let env = EnvProxy {
            https: Some("http://127.0.0.1:7890".to_string()),
            ..EnvProxy::default()
        };
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &env, Some(&system))
                .expect("环境变量优先于系统代理"),
            Some("http://127.0.0.1:7890".to_string())
        );
        let env = EnvProxy {
            no_proxy: vec!["github.com".to_string()],
            ..EnvProxy::default()
        };
        assert_eq!(
            resolve_proxy_with("https://github.com/x", &env, Some(&system))
                .expect("环境 NO_PROXY 也阻止回落系统代理"),
            None
        );

        let env = EnvProxy {
            https: Some("https://proxy.example:443".to_string()),
            ..EnvProxy::default()
        };
        assert!(matches!(
            resolve_proxy_with("https://github.com/x", &env, None),
            Err(UpdateError::Proxy(_))
        ));
        let env = EnvProxy {
            https: Some("http://[::1]:7890".to_string()),
            ..EnvProxy::default()
        };
        assert!(matches!(
            resolve_proxy_with("https://github.com/x", &env, None),
            Err(UpdateError::Proxy(_))
        ));
    }

    #[test]
    fn update_routes_requests_through_explicit_proxy() {
        let dir = TestDir::new("proxy-route");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[("ssh-bridge.exe", b"PROXY_NEW")]);
        let manifest = format!(
            "{}  {}\n",
            sha256_hex(&archive),
            Platform::WindowsX64.asset_name()
        );
        let server = TestServer::start(release_responses(archive, Some(manifest)));
        let mut options = options(&server, executable.clone());
        options.base_urls = vec!["http://updates.invalid".to_string()];
        options.proxy = Some(server.base_url.clone());
        let report = run_with_probe(&options, |_| Ok(Version::parse("9.9.9").expect("新版本")))
            .expect("经代理更新成功");
        assert!(matches!(report.outcome, UpdateOutcome::Applied { .. }));
        assert_eq!(fs::read(&executable).expect("读取更新后文件"), b"PROXY_NEW");
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|line| line.contains("http://updates.invalid/SHA256SUMS.txt")),
            "清单请求应走 HTTP 代理：{requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|line| line.contains("http://updates.invalid/ssh-bridge-windows-x64.zip")),
            "资产请求应走 HTTP 代理：{requests:?}"
        );
    }

    #[test]
    fn platform_mapping_matches_release_assets() {
        assert_eq!(
            platform_for("windows", "x86_64"),
            Some(Platform::WindowsX64)
        );
        assert_eq!(platform_for("linux", "x86_64"), Some(Platform::LinuxX64));
        assert_eq!(platform_for("linux", "aarch64"), None);
        assert_eq!(platform_for("macos", "x86_64"), None);
        assert_eq!(
            Platform::WindowsX64.asset_name(),
            "ssh-bridge-windows-x64.zip"
        );
        assert_eq!(Platform::WindowsX64.binary_name(), "ssh-bridge.exe");
        assert_eq!(Platform::LinuxX64.asset_name(), "ssh-bridge-linux-x64.zip");
        assert_eq!(Platform::LinuxX64.binary_name(), "ssh-bridge");
    }

    #[test]
    fn checksum_manifest_finds_asset_and_rejects_bad_lines() {
        let hash = "a".repeat(64);
        let hash_b = "B".repeat(64);
        let text = format!("{hash}  other.zip\r\n{hash_b} *ssh-bridge-windows-x64.zip\r\n");
        assert_eq!(
            parse_checksum_manifest(&text, "ssh-bridge-windows-x64.zip").expect("命中资产"),
            hash_b.to_ascii_lowercase()
        );
        assert!(matches!(
            parse_checksum_manifest(
                &format!("{hash}  other.zip\n"),
                "ssh-bridge-windows-x64.zip"
            ),
            Err(UpdateError::ChecksumFormat(_))
        ));
        assert!(matches!(
            parse_checksum_manifest(
                "not-a-hash ssh-bridge-windows-x64.zip\n",
                "ssh-bridge-windows-x64.zip"
            ),
            Err(UpdateError::ChecksumFormat(_))
        ));
        assert!(matches!(
            parse_checksum_manifest(&format!("{hash}\n"), "ssh-bridge-windows-x64.zip"),
            Err(UpdateError::ChecksumFormat(_))
        ));
        let duplicate = format!("{hash}  a.zip\n{hash_b}  a.zip\n");
        assert!(matches!(
            parse_checksum_manifest(&duplicate, "a.zip"),
            Err(UpdateError::ChecksumFormat(_))
        ));
    }

    #[test]
    fn version_output_parser_requires_exact_prefix() {
        assert_eq!(
            parse_version_output("ssh-bridge 1.2.3\n").expect("解析版本"),
            Version::parse("1.2.3").expect("期望版本")
        );
        assert_eq!(
            parse_version_output("\n  ssh-bridge 1.2.3  \n").expect("忽略空白"),
            Version::parse("1.2.3").expect("期望版本")
        );
        assert!(matches!(
            parse_version_output(""),
            Err(UpdateError::Version(_))
        ));
        assert!(matches!(
            parse_version_output("other 1.2.3\n"),
            Err(UpdateError::Version(_))
        ));
        assert!(matches!(
            parse_version_output("ssh-bridge 1.2.3\nssh-bridge 1.2.4\n"),
            Err(UpdateError::Version(_))
        ));
        assert!(matches!(
            parse_version_output("ssh-bridge not-a-version\n"),
            Err(UpdateError::Version(_))
        ));
    }

    #[test]
    fn extract_binary_finds_nested_member_and_rejects_bad_archives() {
        let archive = zip_with(&[
            ("config.example.toml", b"mode = \"blacklist\"\n"),
            ("nested/ssh-bridge.exe", b"WINDOWS"),
            ("nested/ssh-bridge", b"LINUX"),
        ]);
        assert_eq!(
            extract_binary(&archive, Platform::WindowsX64).expect("Windows 二进制"),
            b"WINDOWS"
        );
        assert_eq!(
            extract_binary(&archive, Platform::LinuxX64).expect("Linux 二进制"),
            b"LINUX"
        );
        assert!(matches!(
            extract_binary(b"not a zip", Platform::LinuxX64),
            Err(UpdateError::Archive(_))
        ));
        let missing = zip_with(&[("config.example.toml", b"")]);
        assert!(matches!(
            extract_binary(&missing, Platform::LinuxX64),
            Err(UpdateError::MissingBinary(_))
        ));
        let empty = zip_with(&[("ssh-bridge", b"")]);
        assert!(matches!(
            extract_binary(&empty, Platform::LinuxX64),
            Err(UpdateError::Archive(_))
        ));
    }

    #[test]
    fn update_replaces_target_when_release_is_newer() {
        let dir = TestDir::new("newer");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[
            ("config.example.toml", b"x"),
            ("ssh-bridge.exe", b"NEWBINARY"),
        ]);
        let manifest = format!(
            "{}  {}\n{}  other.zip\n",
            sha256_hex(&archive),
            Platform::WindowsX64.asset_name(),
            "b".repeat(64)
        );
        let server = TestServer::start(release_responses(archive, Some(manifest)));
        let options = options(&server, executable.clone());
        let report = run_with_probe(&options, |path| {
            assert!(path.exists(), "探测前候选文件应已写好");
            Ok(Version::parse("0.4.0").expect("新版本"))
        })
        .expect("更新成功");
        assert!(report.warnings.is_empty());
        assert_eq!(
            report.outcome,
            UpdateOutcome::Applied {
                from: Version::parse("0.3.0").expect("旧版本"),
                to: Version::parse("0.4.0").expect("新版本"),
                executable: executable.clone(),
            }
        );
        assert_eq!(fs::read(&executable).expect("读取更新后文件"), b"NEWBINARY");
        let remaining: Vec<_> = fs::read_dir(&dir.path)
            .expect("列出目录")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["ssh-bridge.exe".to_string()]);
        assert!(
            server
                .requests()
                .iter()
                .any(|line| line.contains(Platform::WindowsX64.asset_name())),
            "应请求发布资产：{:?}",
            server.requests()
        );
    }

    #[test]
    fn update_keeps_target_when_same_or_current_newer() {
        let archive = zip_with(&[("ssh-bridge.exe", b"RELEASE")]);
        let manifest = format!(
            "{}  {}\n",
            sha256_hex(&archive),
            Platform::WindowsX64.asset_name()
        );
        for latest in ["0.3.0", "0.2.0"] {
            let dir = TestDir::new(&format!("noop-{latest}"));
            let executable = temp_executable(&dir);
            let server =
                TestServer::start(release_responses(archive.clone(), Some(manifest.clone())));
            let options = options(&server, executable.clone());
            let report = run_with_probe(&options, |_| {
                Version::parse(latest).map_err(|_| unreachable!())
            })
            .expect("无更新也应成功");
            if latest == "0.3.0" {
                assert_eq!(
                    report.outcome,
                    UpdateOutcome::UpToDate {
                        current: Version::parse("0.3.0").expect("当前"),
                        latest: Version::parse("0.3.0").expect("最新"),
                    }
                );
            } else {
                assert_eq!(
                    report.outcome,
                    UpdateOutcome::CurrentNewer {
                        current: Version::parse("0.3.0").expect("当前"),
                        latest: Version::parse("0.2.0").expect("最新"),
                    }
                );
            }
            assert_eq!(fs::read(&executable).expect("读取未变文件"), b"OLD");
            let entries: Vec<_> = fs::read_dir(&dir.path)
                .expect("列出目录")
                .flatten()
                .collect();
            assert_eq!(entries.len(), 1, "不应留下临时文件");
        }
    }

    #[test]
    fn update_allows_missing_manifest_with_warning() {
        let dir = TestDir::new("legacy");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[("ssh-bridge.exe", b"NEW")]);
        let server = TestServer::start(release_responses(archive, None));
        let options = options(&server, executable.clone());
        let report = run_with_probe(&options, |_| Ok(Version::parse("0.4.0").expect("新版本")))
            .expect("旧 Release 兼容更新");
        assert_eq!(
            report.warnings.len(),
            1,
            "缺失清单应给出一条警告：{:?}",
            report.warnings
        );
        assert!(report.warnings[0].contains(CHECKSUM_ASSET));
        assert_eq!(fs::read(&executable).expect("读取更新后文件"), b"NEW");
    }

    #[test]
    fn update_rejects_checksum_mismatch_without_probing_or_replacing() {
        let dir = TestDir::new("mismatch");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[("ssh-bridge.exe", b"EVIL")]);
        let manifest = format!(
            "{}  {}\n",
            "0".repeat(64),
            Platform::WindowsX64.asset_name()
        );
        let server = TestServer::start(release_responses(archive, Some(manifest)));
        let options = options(&server, executable.clone());
        let error = run_with_probe(&options, |_| panic!("校验失败时不应探测候选二进制"))
            .expect_err("校验失败必须报错");
        assert!(matches!(error, UpdateError::ChecksumMismatch { .. }));
        assert_eq!(fs::read(&executable).expect("读取旧文件"), b"OLD");
        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("列出目录")
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn update_rejects_probe_failure_and_cleans_candidate() {
        let dir = TestDir::new("probe");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[("ssh-bridge.exe", b"NEW")]);
        let manifest = format!(
            "{}  {}\n",
            sha256_hex(&archive),
            Platform::WindowsX64.asset_name()
        );
        let server = TestServer::start(release_responses(archive, Some(manifest)));
        let options = options(&server, executable.clone());
        let error = run_with_probe(&options, |_| Err(UpdateError::Probe("坏了".to_string())))
            .expect_err("探测失败应报错");
        assert!(matches!(error, UpdateError::Probe(_)));
        assert_eq!(fs::read(&executable).expect("读取旧文件"), b"OLD");
        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("列出目录")
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1, "探测失败后应清理候选文件");
    }

    #[test]
    fn update_falls_back_to_next_candidate_after_download_failure() {
        let dir = TestDir::new("fallback-download");
        let executable = temp_executable(&dir);
        let archive = zip_with(&[("ssh-bridge.exe", b"FALLBACK_NEW")]);
        let manifest = format!(
            "{}  {}\n",
            sha256_hex(&archive),
            Platform::WindowsX64.asset_name()
        );
        let server = TestServer::start(release_responses(archive, Some(manifest)));
        let mut options = options(&server, executable.clone());
        options.base_urls = vec![
            format!("{}/broken", server.base_url),
            server.base_url.clone(),
        ];
        let report = run_with_probe(&options, |_| Ok(Version::parse("9.9.9").expect("新版本")))
            .expect("第二个候选应成功");
        assert!(matches!(report.outcome, UpdateOutcome::Applied { .. }));
        assert_eq!(
            fs::read(&executable).expect("读取更新后文件"),
            b"FALLBACK_NEW"
        );
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|line| line.starts_with("GET /broken/SHA256SUMS.txt ")),
            "应先尝试第一个候选：{requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|line| line.starts_with("GET /SHA256SUMS.txt ")),
            "失败后应切换到第二个候选：{requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|line| line.starts_with("GET /broken/ssh-bridge-")),
            "镜像缺少清单时不应跳过校验直接下载资产：{requests:?}"
        );
    }

    #[test]
    fn update_falls_back_to_next_candidate_after_checksum_mismatch() {
        let dir = TestDir::new("fallback-checksum");
        let executable = temp_executable(&dir);
        let bad_archive = zip_with(&[("ssh-bridge.exe", b"BAD")]);
        let bad_manifest = format!(
            "{}  {}\n",
            "0".repeat(64),
            Platform::WindowsX64.asset_name()
        );
        let bad_server = TestServer::start(release_responses(bad_archive, Some(bad_manifest)));
        let good_archive = zip_with(&[("ssh-bridge.exe", b"GOOD")]);
        let good_manifest = format!(
            "{}  {}\n",
            sha256_hex(&good_archive),
            Platform::WindowsX64.asset_name()
        );
        let good_server = TestServer::start(release_responses(good_archive, Some(good_manifest)));
        let mut options = options(&good_server, executable.clone());
        options.base_urls = vec![bad_server.base_url.clone(), good_server.base_url.clone()];
        let report = run_with_probe(&options, |_| Ok(Version::parse("9.9.9").expect("新版本")))
            .expect("校验失败的候选后应尝试下一个");
        assert!(matches!(report.outcome, UpdateOutcome::Applied { .. }));
        assert_eq!(fs::read(&executable).expect("读取更新后文件"), b"GOOD");
        assert!(
            bad_server
                .requests()
                .iter()
                .any(|line| line.contains(Platform::WindowsX64.asset_name())),
            "坏候选应完成到校验阶段"
        );
        assert!(
            good_server
                .requests()
                .iter()
                .any(|line| line.contains("SHA256SUMS.txt")),
            "应继续尝试好候选"
        );
    }

    #[test]
    fn update_reports_all_candidate_failures_when_every_source_fails() {
        let dir = TestDir::new("all-sources-failed");
        let executable = temp_executable(&dir);
        let server = TestServer::start(HashMap::new());
        let mut options = options(&server, executable.clone());
        options.base_urls = vec![
            format!("{}/first", server.base_url),
            format!("{}/second", server.base_url),
        ];
        let error = run_with_probe(&options, |_| panic!("全部失败时不应探测"))
            .expect_err("所有候选失败应报错");
        assert!(matches!(error, UpdateError::AllSourcesFailed(_)), "{error}");
        let text = error.to_string();
        assert!(
            text.contains("/first/SHA256SUMS.txt") && text.contains("/second/SHA256SUMS.txt"),
            "错误应汇总每个候选：{text}"
        );
        assert_eq!(fs::read(&executable).expect("读取旧文件"), b"OLD");
    }

    #[test]
    fn update_fails_when_manifest_or_archive_is_missing() {
        let dir = TestDir::new("missing");
        let executable = temp_executable(&dir);
        let server = TestServer::start(HashMap::from([(
            "/SHA256SUMS.txt",
            (
                200,
                format!(
                    "{}  {}\n",
                    "a".repeat(64),
                    Platform::WindowsX64.asset_name()
                )
                .into_bytes(),
            ),
        )]));
        let options = options(&server, executable.clone());
        let error = run_with_probe(&options, |_| panic!("缺资产时不应探测"))
            .expect_err("缺少发布 zip 应报错");
        assert!(matches!(error, UpdateError::Download { .. }));
        assert_eq!(fs::read(&executable).expect("读取旧文件"), b"OLD");
    }

    #[test]
    fn fetch_rejects_oversized_manifest() {
        let body = vec![b'a'; (CHECKSUM_MAX_BYTES + 1) as usize];
        let server = TestServer::start(HashMap::from([("/big", (200, body))]));
        let agent = build_agent(None).expect("构建客户端");
        let error = fetch(
            &agent,
            &format!("{}/big", server.base_url),
            CHECKSUM_MAX_BYTES,
            false,
            TOTAL_TIMEOUT,
        )
        .expect_err("超限响应应拒绝");
        assert!(matches!(error, UpdateError::TooLarge(_)));
    }

    #[test]
    fn outcome_messages_name_versions_and_restart_requirement() {
        let applied = UpdateOutcome::Applied {
            from: Version::parse("0.3.0").expect("旧版本"),
            to: Version::parse("0.4.0").expect("新版本"),
            executable: PathBuf::from("C:/tools/ssh-bridge.exe"),
        };
        let text = applied.describe();
        assert!(text.contains("0.3.0") && text.contains("0.4.0"));
        assert!(text.contains("重启"));
        assert!(
            UpdateOutcome::UpToDate {
                current: Version::parse("0.3.0").expect("当前"),
                latest: Version::parse("0.3.0").expect("最新"),
            }
            .describe()
            .contains("已是最新版本")
        );
        assert!(
            UpdateOutcome::CurrentNewer {
                current: Version::parse("0.4.0").expect("当前"),
                latest: Version::parse("0.3.0").expect("最新"),
            }
            .describe()
            .contains("未降级")
        );
    }

    #[test]
    fn cleanup_stale_files_removes_only_generated_names() {
        let dir = TestDir::new("backup-cleanup");
        let executable = dir.path.join("ssh-bridge.exe");
        fs::write(&executable, b"NEW").expect("写入当前文件");
        let own_backup = dir.path.join("ssh-bridge.old-deadbeefcafe.exe");
        let own_candidate = dir.path.join("ssh-bridge.update-0123456789ab.exe");
        let user_old = dir.path.join("ssh-bridge.old-0.2.2.exe");
        let wrong_nonce = dir.path.join("ssh-bridge.update-nothex.exe");
        let other_ext = dir.path.join("ssh-bridge.old-deadbeef.txt");
        let other_stem = dir.path.join("unrelated.old-deadbeefcafe.exe");
        for path in [
            &own_backup,
            &own_candidate,
            &user_old,
            &wrong_nonce,
            &other_ext,
            &other_stem,
        ] {
            fs::write(path, b"KEEP").expect("写入测试文件");
        }
        cleanup_stale_files(&executable);
        assert!(!own_backup.exists(), "应清理旧备份");
        assert!(!own_candidate.exists(), "应清理中断的候选文件");
        assert!(user_old.exists(), "不碰用户自己的同前缀文件");
        assert!(wrong_nonce.exists(), "不碰非标准 nonce 文件");
        assert!(other_ext.exists(), "不碰其它后缀");
        assert!(other_stem.exists(), "不碰其它文件名");
    }
}
