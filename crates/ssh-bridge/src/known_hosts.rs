//! 桥自己的 host key 存储。
//!
//! 不复用系统 `~/.ssh/known_hosts`：桥只认自己记录过的指纹，避免与用户日常 ssh 的信任决策互相污染。
//! 文件每行是 `<主机标签> <SHA256 指纹>`，主机标签沿用 OpenSSH 的 `[host]:port` 写法。

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// host key 校验策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// 第一次见到的 key 直接记录，之后必须一致。
    Tofu,
    /// 只接受已经记录过的 key。
    Strict,
}

impl HostKeyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tofu => "tofu",
            Self::Strict => "strict",
        }
    }
}

impl FromStr for HostKeyPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tofu" => Ok(Self::Tofu),
            "strict" => Ok(Self::Strict),
            other => Err(format!(
                "host key 策略只能是 tofu 或 strict，收到 {other:?}"
            )),
        }
    }
}

impl fmt::Display for HostKeyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一次校验的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 指纹与已记录条目一致。
    Match,
    /// TOFU 首次见到并已写入文件。
    Recorded,
    /// 该主机已有其他指纹，返回已记录条目以便调用方说明冲突。
    Mismatch(Vec<String>),
    /// strict 模式下该主机还没有任何记录。
    Unknown,
}

/// 用于 known_hosts 文件的主机标签：非 22 端口写成 `[host]:port`。
pub fn host_label(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

/// 读取该主机已记录的指纹（保持文件顺序、去重）。
fn recorded_fingerprints(path: &Path, label: &str) -> io::Result<Vec<String>> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let Some(entry_label) = fields.next() else {
            continue;
        };
        if entry_label != label {
            continue;
        }
        let Some(fingerprint) = fields.next() else {
            continue;
        };
        if !out.iter().any(|existing| existing == fingerprint) {
            out.push(fingerprint.to_string());
        }
    }
    Ok(out)
}

fn append_fingerprint(path: &Path, label: &str, fingerprint: &str) -> io::Result<()> {
    // 同主机同指纹只记一次：重复连接不产生重复行，文件不会无限增长。
    if recorded_fingerprints(path, label)?
        .iter()
        .any(|existing| existing == fingerprint)
    {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{label} {fingerprint}")
}

/// 校验服务器指纹；TOFU 模式下未知主机在通过校验的同时被记录。
pub fn verify_or_record(
    path: &Path,
    label: &str,
    fingerprint: &str,
    policy: HostKeyPolicy,
) -> io::Result<Verdict> {
    let recorded = recorded_fingerprints(path, label)?;
    if recorded.iter().any(|entry| entry == fingerprint) {
        return Ok(Verdict::Match);
    }
    if !recorded.is_empty() {
        return Ok(Verdict::Mismatch(recorded));
    }
    if policy == HostKeyPolicy::Strict {
        return Ok(Verdict::Unknown);
    }
    append_fingerprint(path, label, fingerprint)?;
    Ok(Verdict::Recorded)
}

/// 桥默认的 known_hosts 路径，可用 `SSH_BRIDGE_KNOWN_HOSTS` 覆盖（测试夹具需要隔离）。
pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SSH_BRIDGE_KNOWN_HOSTS") {
        return PathBuf::from(path);
    }
    let home = crate::config::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".ssh").join("ssh_bridge_known_hosts")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ssh-bridge-known-hosts-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("known_hosts")
    }

    #[test]
    fn tofu_records_then_matches_and_flags_mismatch() {
        let path = temp_file("tofu");
        let first = verify_or_record(&path, "[h]:2222", "SHA256:AAA", HostKeyPolicy::Tofu);
        assert_eq!(first.expect("写入应成功"), Verdict::Recorded);

        let second = verify_or_record(&path, "[h]:2222", "SHA256:AAA", HostKeyPolicy::Tofu);
        assert_eq!(second.expect("读取应成功"), Verdict::Match);

        let conflict = verify_or_record(&path, "[h]:2222", "SHA256:BBB", HostKeyPolicy::Tofu);
        assert_eq!(
            conflict.expect("冲突应可判定"),
            Verdict::Mismatch(vec!["SHA256:AAA".to_string()])
        );
    }

    #[test]
    fn strict_never_records_unknown_host() {
        let path = temp_file("strict");
        let verdict = verify_or_record(&path, "h", "SHA256:AAA", HostKeyPolicy::Strict);
        assert_eq!(verdict.expect("校验应成功"), Verdict::Unknown);
        assert!(!path.exists(), "strict 模式不应写入文件");
    }

    #[test]
    fn repeated_records_of_same_fingerprint_do_not_duplicate_lines() {
        let path = temp_file("dedupe");
        append_fingerprint(&path, "h", "SHA256:AAA").expect("首次写入应成功");
        append_fingerprint(&path, "h", "SHA256:AAA").expect("重复写入应成功");
        append_fingerprint(&path, "h", "SHA256:BBB").expect("新指纹应写入");
        let content = fs::read_to_string(&path).expect("known_hosts 应可读");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "同主机同指纹只应有一行：{lines:?}");
        assert!(lines.contains(&"h SHA256:AAA"));
        assert!(lines.contains(&"h SHA256:BBB"));
    }
}
