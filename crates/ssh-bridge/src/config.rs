//! `~/.ssh/config` 的极简读取与目标解析。
//!
//! 只支持本票需要的关键字：`Host`、`HostName`、`User`、`Port`、`IdentityFile`。
//! 不实现 `Include`、`Match` 与令牌展开；这些按需再加。

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const DEFAULT_PORT: u16 = 22;

/// 一次连接需要的全部目标信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// 登录用户。
    pub user: String,
    /// 实际连接的主机名或 IP。
    pub host: String,
    /// SSH 端口。
    pub port: u16,
    /// 尝试使用的私钥文件，按配置顺序。
    pub identity_files: Vec<PathBuf>,
    /// 调用方传入的目标写法（别名或 `user@host:port`），用于按主机查凭据。
    pub alias: String,
}

impl Target {
    /// 连接池的键：认证身份与网络端点都不同才算不同连接。
    pub fn key(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }

    /// 按主机凭据的候选键，优先级从高到低（别名 → 连接键 → 主机 → 用户@主机）。
    ///
    /// 归一化与匹配由 `credentials` 模块负责；这里只保证候选覆盖常见的写法，
    /// 让 `SSH_BRIDGE_PASSWORD_<HOST>` 与本地凭据文件都能按别名命中。
    pub fn credential_candidates(&self) -> Vec<String> {
        let mut candidates: Vec<String> = Vec::new();
        for candidate in [
            self.alias.clone(),
            self.key(),
            self.host.clone(),
            format!("{}@{}", self.user, self.host),
        ] {
            if !candidate.is_empty() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        candidates
    }
}

/// 主机解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// 既不是配置里的别名，也不是可直接连接的地址。
    UnknownHost {
        host: String,
        available: Vec<String>,
    },
    BadInput(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownHost { host, available } => {
                if available.is_empty() {
                    write!(
                        f,
                        "未知主机 {host:?}：不是 ~/.ssh/config 的别名，也不是 IP 字面量；当前没有可用别名"
                    )
                } else {
                    write!(
                        f,
                        "未知主机 {host:?}：不是 ~/.ssh/config 的别名，也不是 IP 字面量；可用别名：{}",
                        available.join(", ")
                    )
                }
            }
            Self::BadInput(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ResolveError {}

#[derive(Debug, Default, Clone)]
struct HostBlock {
    patterns: Vec<String>,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_files: Vec<PathBuf>,
}

/// 解析后的 ssh config。
#[derive(Debug, Default, Clone)]
pub struct SshConfig {
    blocks: Vec<HostBlock>,
}

impl SshConfig {
    /// 读取配置文件；文件不存在按空配置处理。
    pub fn load(path: &Path) -> io::Result<Self> {
        Ok(Self::load_with_diagnostics(path)?.0)
    }

    /// 读取配置并返回被容错解析忽略的行，供 `--check-config` 提示。
    /// 文件不存在返回空配置与空诊断。
    pub fn load_with_diagnostics(path: &Path) -> io::Result<(Self, Vec<String>)> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((Self::default(), Vec::new()));
            }
            Err(error) => return Err(error),
        };
        Ok(Self::parse_with_diagnostics(&content))
    }

    /// 从文本解析。公开给测试与 `--check-config` 复用。
    pub fn parse(content: &str) -> Self {
        Self::parse_with_diagnostics(content).0
    }

    /// 解析并收集容错项：非法 `Port` 与没有模式的 `Host` 会被忽略，这里逐条记下来。
    pub fn parse_with_diagnostics(content: &str) -> (Self, Vec<String>) {
        let mut diagnostics: Vec<String> = Vec::new();
        let mut blocks: Vec<HostBlock> = Vec::new();
        // 文件开头到第一个 Host 之间的选项属于隐含的 `Host *` 块。
        let mut current = HostBlock {
            patterns: vec!["*".to_string()],
            ..HostBlock::default()
        };

        for (index, raw_line) in content.lines().enumerate() {
            let line_number = index + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((keyword, value)) = split_keyword(line) else {
                continue;
            };
            if keyword.eq_ignore_ascii_case("host") {
                let patterns = split_words(value);
                if patterns.is_empty() {
                    diagnostics.push(format!("第 {line_number} 行 Host 没有任何模式，该块被忽略"));
                }
                blocks.push(std::mem::take(&mut current));
                current = HostBlock {
                    patterns,
                    ..HostBlock::default()
                };
                continue;
            }
            if keyword.eq_ignore_ascii_case("match") {
                // `Match` 之后的选项不属于任何 Host 块；本票不解释匹配条件。
                blocks.push(std::mem::take(&mut current));
                current = HostBlock {
                    patterns: Vec::new(),
                    ..HostBlock::default()
                };
                continue;
            }
            match keyword.to_ascii_lowercase().as_str() {
                "hostname" => current.hostname = Some(unquote(value)),
                "user" => current.user = Some(unquote(value)),
                "port" => match u16::from_str(value.trim()) {
                    Ok(port) => current.port = Some(port),
                    Err(_) => diagnostics.push(format!(
                        "第 {line_number} 行 Port {:?} 不是合法端口（0..=65535），该行被忽略",
                        value.trim()
                    )),
                },
                "identityfile" => {
                    current
                        .identity_files
                        .push(expand_identity_path(&unquote(value)));
                }
                _ => {}
            }
        }
        blocks.push(current);
        blocks.retain(|block| !block.patterns.is_empty());
        (Self { blocks }, diagnostics)
    }

    /// 可用于报错清单的别名：排除通配模式与否定模式。
    pub fn aliases(&self) -> Vec<String> {
        let mut aliases: Vec<String> = Vec::new();
        for block in &self.blocks {
            for pattern in &block.patterns {
                if pattern.starts_with('!') || pattern.contains('*') || pattern.contains('?') {
                    continue;
                }
                if !aliases.iter().any(|existing| existing == pattern) {
                    aliases.push(pattern.clone());
                }
            }
        }
        aliases.sort();
        aliases
    }

    /// 把 `host` 参数解析成可直接连接的 `Target`。
    ///
    /// `host` 可以是配置别名、`user@host`、`host:port` 或 IP 字面量。
    pub fn resolve(&self, spec: &str) -> Result<Target, ResolveError> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err(ResolveError::BadInput("host 不能为空".to_string()));
        }

        let (user, host_token, port) = split_host_spec(spec)?;
        if host_token.is_empty() {
            return Err(ResolveError::BadInput(format!("host {spec:?} 缺少主机名")));
        }

        let known_alias = self.blocks.iter().any(|block| {
            block.patterns.iter().any(|pattern| {
                !pattern.starts_with('!')
                    && !pattern.contains('*')
                    && !pattern.contains('?')
                    && pattern.eq_ignore_ascii_case(&host_token)
            })
        });
        let explicit = user.is_some() || port.is_some() || is_ip_literal(&host_token);
        if !known_alias && !explicit {
            return Err(ResolveError::UnknownHost {
                host: host_token,
                available: self.aliases(),
            });
        }

        let mut hostname: Option<String> = None;
        let mut configured_user: Option<String> = None;
        let mut configured_port: Option<u16> = None;
        let mut identity_files: Vec<PathBuf> = Vec::new();
        for block in &self.blocks {
            if !block_matches(&block.patterns, &host_token) {
                continue;
            }
            if hostname.is_none() {
                hostname = block.hostname.clone();
            }
            if configured_user.is_none() {
                configured_user = block.user.clone();
            }
            if configured_port.is_none() {
                configured_port = block.port;
            }
            identity_files.extend(block.identity_files.iter().cloned());
        }

        let host = if known_alias {
            hostname.unwrap_or_else(|| host_token.clone())
        } else {
            host_token.clone()
        };
        let user = user.or(configured_user).unwrap_or_else(default_user);
        let port = port.or(configured_port).unwrap_or(DEFAULT_PORT);

        Ok(Target {
            user,
            host,
            port,
            identity_files,
            alias: spec.to_string(),
        })
    }
}

/// 文件指纹：用于判断配置是否变化（修改时间 + 文件长度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

/// 取文件指纹；文件不存在或无法读取元数据时返回 `None`。
pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::metadata(path).ok().map(|meta| FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

struct CachedSshConfig {
    stamp: Option<FileStamp>,
    config: Arc<SshConfig>,
}

/// 带变更检测的 `SshConfig`：每次解析目标前比对文件指纹，文件变了才重读。
///
/// 重读失败保留上一份并往 stderr 打一行警告；文件被删除按空配置处理。
pub struct SshConfigStore {
    path: PathBuf,
    cached: Mutex<CachedSshConfig>,
}

impl SshConfigStore {
    /// 启动时加载一次；读取失败按空配置继续并打一行警告。
    pub fn new(path: PathBuf) -> Self {
        let stamp = file_stamp(&path);
        let config = match SshConfig::load(&path) {
            Ok(config) => config,
            Err(error) => {
                eprintln!(
                    "无法读取 SSH 配置 {}：{error}；按空配置继续",
                    path.display()
                );
                SshConfig::default()
            }
        };
        Self {
            path,
            cached: Mutex::new(CachedSshConfig {
                stamp,
                config: Arc::new(config),
            }),
        }
    }

    fn current(&self) -> Arc<SshConfig> {
        let stamp = file_stamp(&self.path);
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cached.stamp == stamp {
            return Arc::clone(&cached.config);
        }
        match SshConfig::load(&self.path) {
            Ok(config) => {
                cached.stamp = stamp;
                cached.config = Arc::new(config);
            }
            Err(error) => {
                eprintln!(
                    "重新读取 SSH 配置 {} 失败：{error}；继续使用上一份",
                    self.path.display()
                );
                // 记下新指纹，避免文件持续不可读时每次调用都重读并刷屏。
                cached.stamp = stamp;
            }
        }
        Arc::clone(&cached.config)
    }

    /// 解析目标；配置文件改过时自动重载。
    pub fn resolve(&self, spec: &str) -> Result<Target, ResolveError> {
        self.current().resolve(spec)
    }
}

/// 桥默认读取的 ssh config，可用 `SSH_BRIDGE_SSH_CONFIG` 覆盖（测试夹具需要隔离）。
pub fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SSH_BRIDGE_SSH_CONFIG") {
        return PathBuf::from(path);
    }
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".ssh").join("config")
}

/// 本机家目录；Windows 下 Git Bash 通常设置 `HOME`，原生进程则回退到 `USERPROFILE`。
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".to_string())
}

fn split_keyword(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let keyword = parts.next()?;
    let value = parts.next().unwrap_or("").trim();
    if keyword.is_empty() {
        return None;
    }
    Some((keyword, value))
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        if (bytes[0] == b'"' && bytes[trimmed.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[trimmed.len() - 1] == b'\'')
        {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

/// 按空白切分，支持单双引号包裹整段。
fn split_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in value.chars() {
        match (quote, ch) {
            (Some(active), c) if c == active => quote = None,
            (Some(_), c) => current.push(c),
            (None, '"') | (None, '\'') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (None, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn expand_identity_path(value: &str) -> PathBuf {
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    let expanded = value.replace("%d", &home.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        home.join(rest)
    } else {
        let path = PathBuf::from(expanded);
        if path.is_absolute() {
            path
        } else {
            // OpenSSH 把相对路径按家目录解释。
            home.join(path)
        }
    }
}

fn split_host_spec(spec: &str) -> Result<(Option<String>, String, Option<u16>), ResolveError> {
    let (user, rest) = match spec.split_once('@') {
        Some((user, rest)) => {
            if user.is_empty() {
                return Err(ResolveError::BadInput(format!(
                    "host {spec:?} 的用户名为空"
                )));
            }
            (Some(user.to_string()), rest)
        }
        None => (None, spec),
    };
    if rest.is_empty() {
        return Err(ResolveError::BadInput(format!("host {spec:?} 缺少主机名")));
    }

    let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return Err(ResolveError::BadInput(format!(
                "host {spec:?} 的 IPv6 方括号没有闭合"
            )));
        };
        let port = match tail {
            "" => None,
            tail => {
                let Some(port_text) = tail.strip_prefix(':') else {
                    return Err(ResolveError::BadInput(format!(
                        "host {spec:?} 的端口格式不合法"
                    )));
                };
                Some(parse_port(port_text, spec)?)
            }
        };
        (host.to_string(), port)
    } else if rest.matches(':').count() == 1 {
        let (host, port_text) = rest.split_once(':').expect("split_once 在单冒号时必有值");
        (host.to_string(), Some(parse_port(port_text, spec)?))
    } else {
        // 裸 IPv6 或多冒号写法按主机名处理，端口用默认值。
        (rest.to_string(), None)
    };

    Ok((user, host, port))
}

fn parse_port(text: &str, spec: &str) -> Result<u16, ResolveError> {
    text.parse::<u16>()
        .map_err(|_| ResolveError::BadInput(format!("host {spec:?} 的端口 {text:?} 不是合法端口")))
}

fn is_ip_literal(value: &str) -> bool {
    std::net::IpAddr::from_str(value).is_ok()
}

fn block_matches(patterns: &[String], name: &str) -> bool {
    let mut positive = false;
    for pattern in patterns {
        let (negated, pattern) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern.as_str()),
        };
        if glob_match(pattern, name) {
            if negated {
                return false;
            }
            positive = true;
        }
    }
    positive
}

/// `Host` 模式只支持 `*` 与 `?`，大小写不敏感。
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();

    let mut p = 0;
    let mut n = 0;
    let mut star: Option<usize> = None;
    let mut star_match = 0;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_match = n;
            p += 1;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            star_match += 1;
            n = star_match;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
Host web web-*
    HostName 10.0.0.10
    User deploy
    Port 2222
    IdentityFile ~/.ssh/web_key

Host db
    HostName db.internal

Host *
    IdentityFile ~/.ssh/default_key
"#;

    #[test]
    fn resolves_alias_with_all_fields() {
        let config = SshConfig::parse(SAMPLE);
        let target = config.resolve("web").expect("别名应可解析");
        assert_eq!(target.user, "deploy");
        assert_eq!(target.host, "10.0.0.10");
        assert_eq!(target.port, 2222);
        assert_eq!(target.identity_files.len(), 2);
    }

    #[test]
    fn accepts_explicit_user_and_port() {
        let config = SshConfig::parse(SAMPLE);
        let target = config
            .resolve("bridge@127.0.0.1:2222")
            .expect("显式目标应可解析");
        assert_eq!(target.user, "bridge");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 2222);
    }

    #[test]
    fn unknown_alias_lists_available_names() {
        let config = SshConfig::parse(SAMPLE);
        let error = config.resolve("nope").expect_err("未知别名应报错");
        match error {
            ResolveError::UnknownHost { available, .. } => {
                assert!(available.contains(&"web".to_string()));
                assert!(available.contains(&"db".to_string()));
                assert!(!available.contains(&"web-*".to_string()));
            }
            other => panic!("错误类型不对：{other:?}"),
        }
    }

    #[test]
    fn wildcard_does_not_make_unknown_host_known() {
        let config = SshConfig::parse(SAMPLE);
        assert!(config.resolve("random.example").is_err());
    }

    #[test]
    fn diagnostics_report_ignored_port_and_empty_host() {
        let (config, diagnostics) = SshConfig::parse_with_diagnostics(
            "Host broken-port\n    Port not-a-number\n\nHost\n    HostName nowhere\n",
        );
        assert_eq!(
            diagnostics.len(),
            2,
            "两条被忽略的行都应记录：{diagnostics:?}"
        );
        assert!(
            diagnostics[0].contains("Port") && diagnostics[0].contains("not-a-number"),
            "非法端口应带行号与原文：{diagnostics:?}"
        );
        assert!(
            diagnostics[1].contains("Host") && diagnostics[1].contains("模式"),
            "空 Host 应被记录：{diagnostics:?}"
        );
        assert_eq!(
            config.aliases(),
            vec!["broken-port".to_string()],
            "空 Host 块被丢弃，带模式的块仍是有效别名"
        );
    }
}
