//! 凭据来源、优先级与内存擦除。
//!
//! 口令来源按优先级从高到低：
//!
//! 1. 按主机环境变量 `SSH_BRIDGE_PASSWORD_<HOST>`（`HOST` 为别名或主机名大写化，
//!    非字母数字字符替换成下划线）；
//! 2. 全局环境变量 `SSH_BRIDGE_PASSWORD`；
//! 3. 本地凭据文件，默认 `~/.ssh_bridge/config.local.toml`，可用
//!    `SSH_BRIDGE_LOCAL_CONFIG` 覆盖路径。
//!
//! 本地文件格式：
//!
//! ```toml
//! [hosts.devbox]
//! password = "登录口令"
//! sudo_password = "提权口令"
//! allow_sudo_injection = true   # 默认 false；打开后 sudo 提示出现时由终端注入该口令
//! ```
//!
//! 键可以是 ssh 别名、`user@host:port` 或裸主机名；匹配时忽略大小写，并把
//! 非字母数字字符折叠成下划线，因此 `Dev-Box` 与 `dev_box` 视为同一台主机。
//! 文件不存在按「没有本地凭据」处理；文件存在但解析失败时返回带路径的错误，
//! 由上层转成 `bad_input`，不会悄悄当成没有配置。
//!
//! ## 擦除与不泄露
//!
//! 口令统一放在 [`Secret`] 里：底层是 `zeroize::Zeroizing<String>`，Drop 时清零；
//! 手写 `Debug` 只输出 `<redacted>`；不实现 `Clone`、`Display` 与 `Serialize`，
//! 避免明文被顺手复制到无法擦除的地方。错误体、结果与日志都不读取明文，
//! 认证失败只回报主机、用户与已尝试的方法名。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use zeroize::{Zeroize, Zeroizing};

use crate::config::{FileStamp, file_stamp};

/// 全局口令环境变量。
pub const PASSWORD_ENV: &str = "SSH_BRIDGE_PASSWORD";
/// 按主机口令环境变量的前缀。
const HOST_PASSWORD_PREFIX: &str = "SSH_BRIDGE_PASSWORD_";
/// 本地凭据文件路径的覆盖变量。
const LOCAL_CONFIG_ENV: &str = "SSH_BRIDGE_LOCAL_CONFIG";

/// 一份口令。Drop 时清零，Debug 输出脱敏，且故意不可克隆。
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// 接管一段明文；调用后原 `String` 的缓冲区交由本类型在 Drop 时清零。
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// 仅供协议层读取明文；调用方不得把它写进日志、错误或结果。
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// 空口令按「未配置」处理，避免把空串发给服务端。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// 把主机键归一化：去空白、小写、非 ASCII 字母数字折叠成下划线。
///
/// 文件键和查找候选都走同一套规则，因此大小写与 `-`、`@`、`:`、`.` 的差异
/// 不会导致匹配失败。
fn normalize(host: &str) -> String {
    host.trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// 把主机名转成按主机环境变量名：`SSH_BRIDGE_PASSWORD_<归一化后的大写主机>`。
pub fn host_env_name(host: &str) -> String {
    format!(
        "{HOST_PASSWORD_PREFIX}{}",
        normalize(host).to_ascii_uppercase()
    )
}

/// 凭据文件的默认路径：`SSH_BRIDGE_LOCAL_CONFIG` 或 `~/.ssh_bridge/config.local.toml`。
pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os(LOCAL_CONFIG_ENV) {
        return PathBuf::from(path);
    }
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh_bridge")
        .join("config.local.toml")
}

/// 一台主机的凭据。Debug 由 [`Secret`] 保证不输出明文。
#[derive(Debug)]
pub struct HostCredential {
    /// 文件里的原始键，用于报错。
    key: String,
    normalized: String,
    password: Option<Secret>,
    sudo_password: Option<Secret>,
    allow_sudo_injection: bool,
}

impl HostCredential {
    pub fn password(&self) -> Option<&Secret> {
        self.password.as_ref()
    }

    pub fn sudo_password(&self) -> Option<&Secret> {
        self.sudo_password.as_ref()
    }

    /// 是否允许自动注入提权口令；默认 false。
    pub fn allow_sudo_injection(&self) -> bool {
        self.allow_sudo_injection
    }

    /// 文件中的原始主机键（不含口令）。
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// 本地凭据文件的内容。
#[derive(Debug, Default)]
pub struct CredentialsFile {
    hosts: Vec<HostCredential>,
}

/// 一次凭据解析的结果。口令已按优先级选定，来源不再参与后续判断。
#[derive(Debug, Default)]
pub struct ResolvedCredentials {
    pub password: Option<Secret>,
    pub sudo_password: Option<Secret>,
    pub allow_sudo_injection: bool,
}

/// 按 host 的提权配置，供票 16 的注入逻辑使用。
#[derive(Debug, Default)]
pub struct SudoCredentials {
    pub sudo_password: Option<Secret>,
    pub allow_sudo_injection: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    hosts: BTreeMap<String, RawHost>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawHost {
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    sudo_password: Option<String>,
    #[serde(default)]
    allow_sudo_injection: bool,
}

impl CredentialsFile {
    /// 从文件加载。文件不存在返回空配置；读取或解析失败的错误信息带文件路径。
    pub fn load(path: &Path) -> Result<Self, String> {
        // 文件原文里含明文口令：解析后立刻清零这块缓冲区。
        let mut content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!("凭据文件 {} 无法读取：{error}", path.display()));
            }
        };
        let parsed = Self::parse(&content)
            .map_err(|message| format!("凭据文件 {} 无法使用：{message}", path.display()));
        content.zeroize();
        parsed
    }

    /// 从文本解析。错误信息指出具体主机与字段，但不回显口令。
    pub fn parse(content: &str) -> Result<Self, String> {
        let raw: RawConfig =
            toml::from_str(content).map_err(|error| format!("TOML 解析失败：{error}"))?;
        let mut hosts = Vec::new();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for (key, host) in raw.hosts {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err("hosts 里存在空主机键".to_string());
            }
            let normalized = normalize(trimmed);
            if let Some(existing) = seen.insert(normalized.clone(), trimmed.to_string()) {
                return Err(format!(
                    "hosts 里的主机键 {existing:?} 与 {trimmed:?} 归一化后相同（忽略大小写与符号）"
                ));
            }
            let password = match host.password {
                Some(value) => Some(parse_secret(value, trimmed, "password")?),
                None => None,
            };
            let sudo_password = match host.sudo_password {
                Some(value) => Some(parse_secret(value, trimmed, "sudo_password")?),
                None => None,
            };
            hosts.push(HostCredential {
                key: trimmed.to_string(),
                normalized,
                password,
                sudo_password,
                allow_sudo_injection: host.allow_sudo_injection,
            });
        }
        Ok(Self { hosts })
    }

    /// 登记的主机数；`--check-config` 用它打印结论，不暴露任何口令。
    pub fn host_count(&self) -> usize {
        self.hosts.len()
    }

    /// 按候选主机名查找条目；候选按调用方给出的顺序匹配，命中第一个即返回。
    pub fn lookup(&self, candidates: &[&str]) -> Option<&HostCredential> {
        for candidate in candidates {
            let normalized = normalize(candidate);
            if normalized.is_empty() {
                continue;
            }
            if let Some(host) = self.hosts.iter().find(|host| host.normalized == normalized) {
                return Some(host);
            }
        }
        None
    }

    /// 解析登录口令：按主机环境变量 → 全局环境变量 → 文件。
    pub fn resolve(&self, candidates: &[&str]) -> ResolvedCredentials {
        self.resolve_with_env(candidates, |name| std::env::var(name).ok())
    }

    /// 可注入环境读取闭包的版本，便于测试不依赖进程全局环境。
    pub fn resolve_with_env<E>(&self, candidates: &[&str], env: E) -> ResolvedCredentials
    where
        E: Fn(&str) -> Option<String>,
    {
        let host = self.lookup(candidates);
        let password = candidates
            .iter()
            .find_map(|candidate| env(&host_env_name(candidate)))
            .filter(|value| !value.is_empty())
            .map(Secret::new)
            .or_else(|| {
                env(PASSWORD_ENV)
                    .filter(|value| !value.is_empty())
                    .map(Secret::new)
            })
            .or_else(|| {
                host.and_then(HostCredential::password)
                    .filter(|secret| !secret.is_empty())
                    .map(|secret| Secret::new(secret.expose().to_string()))
            });

        let sudo = host
            .and_then(HostCredential::sudo_password)
            .filter(|secret| !secret.is_empty())
            .map(|secret| Secret::new(secret.expose().to_string()));
        ResolvedCredentials {
            password,
            sudo_password: sudo,
            allow_sudo_injection: host.is_some_and(HostCredential::allow_sudo_injection),
        }
    }

    /// 只查提权配置（不碰登录口令），供票 16 使用。
    pub fn sudo(&self, candidates: &[&str]) -> SudoCredentials {
        match self.lookup(candidates) {
            Some(host) => SudoCredentials {
                sudo_password: host
                    .sudo_password()
                    .filter(|secret| !secret.is_empty())
                    .map(|secret| Secret::new(secret.expose().to_string())),
                allow_sudo_injection: host.allow_sudo_injection(),
            },
            None => SudoCredentials::default(),
        }
    }
}

struct CachedCredentials {
    stamp: Option<FileStamp>,
    file: Result<Arc<CredentialsFile>, String>,
}

/// 带变更检测的本地凭据：每次取用前比对文件指纹，文件变了才重读。
///
/// 重读解析失败时缓存该错误，等真正需要口令时以 `bad_input` 暴露。
pub struct CredentialsStore {
    path: PathBuf,
    cached: Mutex<CachedCredentials>,
}

impl CredentialsStore {
    /// 启动时加载一次；加载错误先缓存，等真正需要口令时再报。
    pub fn new(path: PathBuf) -> Self {
        let stamp = file_stamp(&path);
        let file = CredentialsFile::load(&path).map(Arc::new);
        Self {
            path,
            cached: Mutex::new(CachedCredentials { stamp, file }),
        }
    }

    /// 取当前凭据快照；文件改过后自动重读。
    pub fn current(&self) -> Result<Arc<CredentialsFile>, String> {
        let stamp = file_stamp(&self.path);
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cached.stamp != stamp {
            cached.file = CredentialsFile::load(&self.path).map(Arc::new);
            cached.stamp = stamp;
        }
        cached.file.clone()
    }
}

fn parse_secret(value: String, key: &str, field: &str) -> Result<Secret, String> {
    if value.is_empty() {
        return Err(format!("hosts.{key} 的 {field} 不能为空"));
    }
    Ok(Secret::new(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const FILE: &str = r#"
[hosts."Web-1"]
password = "file-password"
sudo_password = "file-sudo"
allow_sudo_injection = true

[hosts.db]
password = "db-password"
"#;

    fn file() -> CredentialsFile {
        CredentialsFile::parse(FILE).expect("样例凭据文件应可解析")
    }

    #[test]
    fn per_host_env_wins_over_global_and_file() {
        let env = HashMap::from([
            (
                "SSH_BRIDGE_PASSWORD_WEB_1".to_string(),
                "host-env".to_string(),
            ),
            ("SSH_BRIDGE_PASSWORD".to_string(), "global-env".to_string()),
        ]);
        let resolved = file().resolve_with_env(&["web-1"], |name| env.get(name).cloned());
        let password = resolved.password.expect("应解析出口令");
        assert_eq!(password.expose(), "host-env");
    }

    #[test]
    fn global_env_wins_over_file() {
        let env = HashMap::from([("SSH_BRIDGE_PASSWORD".to_string(), "global-env".to_string())]);
        let resolved = file().resolve_with_env(&["web-1"], |name| env.get(name).cloned());
        assert_eq!(
            resolved.password.expect("应解析出口令").expose(),
            "global-env"
        );
    }

    #[test]
    fn file_is_used_when_env_is_absent() {
        let resolved = file().resolve_with_env(&["web-1"], |_| None);
        assert_eq!(
            resolved.password.expect("应解析出口令").expose(),
            "file-password"
        );
    }

    #[test]
    fn host_matching_ignores_case_and_separators() {
        let resolved = file().resolve_with_env(&["WEB_1"], |_| None);
        assert_eq!(
            resolved.password.expect("应解析出口令").expose(),
            "file-password"
        );
        let resolved = file().resolve_with_env(&["db"], |_| None);
        assert_eq!(
            resolved.password.expect("应解析出口令").expose(),
            "db-password"
        );
    }

    #[test]
    fn host_env_name_normalizes_to_uppercase_underscores() {
        assert_eq!(host_env_name("Dev-Box"), "SSH_BRIDGE_PASSWORD_DEV_BOX");
        assert_eq!(
            host_env_name("bridge@127.0.0.1:2222"),
            "SSH_BRIDGE_PASSWORD_BRIDGE_127_0_0_1_2222"
        );
    }

    #[test]
    fn sudo_injection_is_off_by_default_and_can_be_enabled_per_host() {
        let file = file();
        let enabled = file.sudo(&["web-1"]);
        assert!(enabled.allow_sudo_injection);
        assert_eq!(
            enabled.sudo_password.expect("应解析出提权口令").expose(),
            "file-sudo"
        );

        let default = file.sudo(&["db"]);
        assert!(!default.allow_sudo_injection, "默认必须为 false");
        assert!(default.sudo_password.is_none());
        assert!(!file.sudo(&["unknown"]).allow_sudo_injection);
    }

    #[test]
    fn debug_output_never_contains_passwords() {
        let secret = Secret::new("super-secret".to_string());
        let debug = format!("{secret:?}");
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("redacted"));

        let file = file();
        let debug = format!("{file:?}");
        assert!(!debug.contains("file-password"));
        assert!(!debug.contains("file-sudo"));

        let resolved = file.resolve_with_env(&["web-1"], |name| {
            (name == "SSH_BRIDGE_PASSWORD").then(|| "env-secret".to_string())
        });
        let debug = format!("{resolved:?}");
        assert!(!debug.contains("env-secret"));
    }

    #[test]
    fn store_reloads_after_file_changes() {
        let path = std::env::temp_dir().join(format!(
            "ssh-bridge-credentials-store-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, "[hosts.box]\npassword = \"one\"\n").expect("写入临时凭据文件");
        let store = CredentialsStore::new(path.clone());
        let first = store.current().expect("首次加载应成功");
        let resolved = first.resolve_with_env(&["box"], |_| None);
        assert_eq!(resolved.password.as_ref().map(Secret::expose), Some("one"));

        std::fs::write(&path, "[hosts.box]\npassword = \"second-value\"\n")
            .expect("改写临时凭据文件");
        let second = store.current().expect("改写后应重新加载成功");
        let resolved = second.resolve_with_env(&["box"], |_| None);
        assert_eq!(
            resolved.password.as_ref().map(Secret::expose),
            Some("second-value")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_error_mentions_the_file_path() {
        let path = std::env::temp_dir().join(format!(
            "ssh-bridge-credentials-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, "hosts = 42\n").expect("写入临时凭据文件");
        let error = CredentialsFile::load(&path).expect_err("非法 TOML 应报错");
        assert!(
            error.contains(&path.display().to_string()),
            "错误信息应带文件路径：{error}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let path = std::env::temp_dir().join("ssh-bridge-credentials-missing-xyz.toml");
        let _ = std::fs::remove_file(&path);
        let file = CredentialsFile::load(&path).expect("文件不存在不应报错");
        assert!(file.lookup(&["anything"]).is_none());
    }

    #[test]
    fn duplicate_host_keys_after_normalization_are_rejected() {
        let error = CredentialsFile::parse(
            r#"
[hosts."web-1"]
password = "a"

[hosts."WEB_1"]
password = "b"
"#,
        )
        .expect_err("归一化后重复的主机键应报错");
        assert!(error.contains("归一化后相同"));
    }
}
