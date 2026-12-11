//! SSH 连接、认证、连接池与单条命令执行。
//!
//! 所有 russh 细节都收在本模块：上层只看到「解析后的目标 + 命令 + 超时」，拿到可判定的
//! `ExecOutcome`。命令边界由唯一哨兵判定，超时只表示桥停止等待。

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{ChannelMsg, Disconnect};
use tokio::sync::Mutex;

use crate::config::Target;
use crate::error::ToolError;
use crate::known_hosts::{HostKeyPolicy, Verdict, host_label, verify_or_record};

/// 单条命令默认也是最大的等待时间。
pub const MAX_TIMEOUT_MS: u64 = 5_000;
/// 每个流最多保留的字节数；超出只截断并回报真实总量。
pub const MAX_STREAM_BYTES: usize = 256 * 1024;

const SENTINEL_TAG: &[u8] = b"\x01MCPEND\x01";

/// 这次调用是新建连接还是复用了池里的连接。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    New,
    Reused,
}

impl ConnectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reused => "reused",
        }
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
    pub stdout: StreamOutput,
    pub stderr: StreamOutput,
    pub exit_code: Option<i32>,
    pub pwd: Option<String>,
    pub timed_out: bool,
    pub duration_ms: u128,
}

/// 客户端回调错误。host key 冲突需要原样带回调用方。
#[derive(Debug)]
enum ClientError {
    HostKeyMismatch {
        fingerprint: String,
        recorded: Vec<String>,
        strict_unknown: bool,
    },
    KnownHosts(io::Error),
    Russh(russh::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostKeyMismatch { fingerprint, .. } => {
                write!(f, "host key 校验失败（服务器指纹 {fingerprint}）")
            }
            Self::KnownHosts(error) => write!(f, "读取 host key 记录失败：{error}"),
            Self::Russh(error) => write!(f, "SSH 协议错误：{error}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<russh::Error> for ClientError {
    fn from(error: russh::Error) -> Self {
        Self::Russh(error)
    }
}

/// russh 的客户端回调：只处理 host key；其余事件保持默认行为。
struct BridgeClient {
    known_hosts_path: PathBuf,
    host_label: String,
    policy: HostKeyPolicy,
}

impl client::Handler for BridgeClient {
    type Error = ClientError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let public_key = server_public_key.public_key();
        let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
        match verify_or_record(
            &self.known_hosts_path,
            &self.host_label,
            &fingerprint,
            self.policy,
        ) {
            Ok(Verdict::Match | Verdict::Recorded) => Ok(true),
            Ok(Verdict::Mismatch(recorded)) => Err(ClientError::HostKeyMismatch {
                fingerprint,
                recorded,
                strict_unknown: false,
            }),
            Ok(Verdict::Unknown) => Err(ClientError::HostKeyMismatch {
                fingerprint,
                recorded: Vec::new(),
                strict_unknown: true,
            }),
            Err(error) => Err(ClientError::KnownHosts(error)),
        }
    }
}

/// 按 `user@host:port` 复用连接。
#[derive(Clone)]
pub struct SshPool {
    connections: Arc<Mutex<HashMap<String, Arc<Handle<BridgeClient>>>>>,
    known_hosts_path: PathBuf,
    host_key_policy: HostKeyPolicy,
}

impl SshPool {
    pub fn new(host_key_policy: HostKeyPolicy, known_hosts_path: PathBuf) -> Self {
        Self {
            connections: Arc::new(Mutex::new(HashMap::new())),
            known_hosts_path,
            host_key_policy,
        }
    }

    /// 在目标主机上执行一条命令，返回输出与连接来源。
    pub async fn exec(
        &self,
        target: &Target,
        command: &str,
        timeout: Duration,
    ) -> Result<(ExecOutcome, ConnectionKind), ToolError> {
        let (handle, connection) = self.acquire(target).await?;
        match self.run(&handle, target, command, timeout).await {
            Ok(outcome) => Ok((outcome, connection)),
            // 复用连接可能已经被对端关闭；只对「通道都没开起来」这种情况重连一次。
            Err(ToolError::ConnectFailed { .. }) if connection == ConnectionKind::Reused => {
                self.forget(target).await;
                let (handle, _) = self.acquire(target).await?;
                let outcome = self.run(&handle, target, command, timeout).await?;
                Ok((outcome, ConnectionKind::New))
            }
            Err(error) => Err(error),
        }
    }

    async fn forget(&self, target: &Target) {
        let mut connections = self.connections.lock().await;
        connections.remove(&target.key());
    }

    async fn acquire(
        &self,
        target: &Target,
    ) -> Result<(Arc<Handle<BridgeClient>>, ConnectionKind), ToolError> {
        let key = target.key();
        {
            let connections = self.connections.lock().await;
            if let Some(handle) = connections.get(&key)
                && !handle.is_closed()
            {
                return Ok((handle.clone(), ConnectionKind::Reused));
            }
        }

        let handle = Arc::new(self.connect(target).await?);
        let mut connections = self.connections.lock().await;
        if let Some(existing) = connections.get(&key).cloned()
            && !existing.is_closed()
        {
            // 两次并发调用同时建连：保留先入池的那条，丢弃刚建好的。
            drop(connections);
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "zh-CN")
                .await;
            return Ok((existing, ConnectionKind::Reused));
        }
        connections.insert(key, handle.clone());
        Ok((handle, ConnectionKind::New))
    }

    async fn connect(&self, target: &Target) -> Result<Handle<BridgeClient>, ToolError> {
        let config = Arc::new(client::Config {
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            nodelay: true,
            ..Default::default()
        });
        let handler = BridgeClient {
            known_hosts_path: self.known_hosts_path.clone(),
            host_label: host_label(&target.host, target.port),
            policy: self.host_key_policy,
        };
        let mut handle = client::connect(config, (target.host.as_str(), target.port), handler)
            .await
            .map_err(|error| self.map_connect_error(target, error))?;
        self.authenticate(&mut handle, target).await?;
        Ok(handle)
    }

    fn map_connect_error(&self, target: &Target, error: ClientError) -> ToolError {
        match error {
            ClientError::HostKeyMismatch {
                fingerprint,
                recorded,
                strict_unknown,
            } => ToolError::HostKeyMismatch {
                host: target.key(),
                fingerprint,
                recorded,
                known_hosts: self.known_hosts_path.display().to_string(),
                strict_unknown,
            },
            ClientError::KnownHosts(error) => ToolError::Internal(format!(
                "读取 host key 记录 {} 失败：{error}",
                self.known_hosts_path.display()
            )),
            ClientError::Russh(error) => ToolError::ConnectFailed {
                target: target.key(),
                message: error.to_string(),
            },
        }
    }

    async fn authenticate(
        &self,
        handle: &mut Handle<BridgeClient>,
        target: &Target,
    ) -> Result<(), ToolError> {
        let mut attempts: Vec<String> = Vec::new();

        for identity in &target.identity_files {
            if !identity.is_file() {
                continue;
            }
            let key = match load_secret_key(identity, None) {
                Ok(key) => key,
                Err(error) => {
                    attempts.push(format!("私钥 {} 无法载入：{error}", identity.display()));
                    continue;
                }
            };
            let hash = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|error| ToolError::AuthFailed {
                    user: target.user.clone(),
                    host: target.key(),
                    message: error.to_string(),
                })?
                .flatten();
            match handle
                .authenticate_publickey(
                    target.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
            {
                Ok(result) if result.success() => return Ok(()),
                Ok(_) => attempts.push(format!("公钥认证被拒绝：{}", identity.display())),
                Err(error) => {
                    attempts.push(format!("公钥认证出错（{}）：{error}", identity.display()))
                }
            }
        }

        if let Ok(password) = std::env::var("SSH_BRIDGE_PASSWORD") {
            match handle
                .authenticate_password(target.user.clone(), password)
                .await
            {
                Ok(result) if result.success() => return Ok(()),
                Ok(_) => attempts.push("密码认证被拒绝".to_string()),
                Err(error) => attempts.push(format!("密码认证出错：{error}")),
            }
        } else {
            attempts.push("未设置 SSH_BRIDGE_PASSWORD".to_string());
        }

        Err(ToolError::AuthFailed {
            user: target.user.clone(),
            host: target.key(),
            message: if attempts.is_empty() {
                "没有可用的认证方式".to_string()
            } else {
                attempts.join("；")
            },
        })
    }

    async fn run(
        &self,
        handle: &Handle<BridgeClient>,
        target: &Target,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecOutcome, ToolError> {
        let started = std::time::Instant::now();
        let mut channel =
            handle
                .channel_open_session()
                .await
                .map_err(|error| ToolError::ConnectFailed {
                    target: "复用的 SSH 连接".to_string(),
                    message: error.to_string(),
                })?;

        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let marker = marker_bytes(&nonce);
        let wrapped = wrap_command(command, &nonce);
        channel
            .exec(true, wrapped)
            .await
            .map_err(|error| ToolError::ConnectFailed {
                target: target.key(),
                message: format!("下发 exec 失败：{error}"),
            })?;

        let deadline = tokio::time::Instant::now() + timeout;
        let mut stdout = ByteSink::new(MAX_STREAM_BYTES);
        let mut stderr = ByteSink::new(MAX_STREAM_BYTES);
        let mut pending: Vec<u8> = Vec::new();
        let mut exit_status: Option<u32> = None;
        let mut frame: Option<Frame> = None;
        let mut timed_out = false;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            let message = match tokio::time::timeout(remaining, channel.wait()).await {
                Ok(message) => message,
                Err(_) => {
                    timed_out = true;
                    break;
                }
            };
            let Some(message) = message else {
                break;
            };
            match message {
                ChannelMsg::Data { data } => {
                    if frame.is_none()
                        && let Some(parsed) =
                            feed_stdout(&mut stdout, &mut pending, data.as_ref(), &marker)
                    {
                        frame = Some(parsed);
                    }
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    stderr.push(&data);
                }
                ChannelMsg::ExitStatus {
                    exit_status: status,
                } => {
                    exit_status = Some(status);
                }
                ChannelMsg::Failure => {
                    return Err(ToolError::ConnectFailed {
                        target: target.key(),
                        message: "远端拒绝 exec 请求".to_string(),
                    });
                }
                ChannelMsg::Eof => {
                    // EOF 只说明不会再有数据；退出码可能随后到达。
                }
                ChannelMsg::Close => break,
                _ => {}
            }
            if frame.is_some() {
                break;
            }
        }

        if frame.is_none() {
            // 没等到完整哨兵（超时或通道提前结束）：已到达的字节仍然要交付。
            flush_stdout_tail(&mut stdout, &mut pending, &marker);
        }

        let (exit_code, pwd) = match frame {
            Some(frame) => (Some(frame.exit_code), Some(frame.pwd)),
            None => (exit_status.map(|status| status as i32), None),
        };

        Ok(ExecOutcome {
            stdout: stdout.finish(),
            stderr: stderr.finish(),
            exit_code,
            pwd,
            timed_out,
            duration_ms: started.elapsed().as_millis(),
        })
    }
}

/// 哨兵帧解析结果。
struct Frame {
    exit_code: i32,
    pwd: String,
}

fn marker_bytes(nonce: &str) -> Vec<u8> {
    let mut marker = Vec::with_capacity(SENTINEL_TAG.len() + nonce.len() + 1);
    marker.extend_from_slice(SENTINEL_TAG);
    marker.extend_from_slice(nonce.as_bytes());
    marker.push(0x01);
    marker
}

/// 把命令包进 `bash -lc`，并在后面打印唯一的结束哨兵（退出码 + 当前目录）。
fn wrap_command(command: &str, nonce: &str) -> String {
    format!(
        "bash -lc {quoted}; printf '\\001MCPEND\\001{nonce}\\001%s\\001%s\\001\\n' \"$?\" \"$PWD\"",
        quoted = shell_quote(command)
    )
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

/// 向 stdout 喂数据；在跨块拼出的哨兵处截断并解析。
fn feed_stdout(
    sink: &mut ByteSink,
    pending: &mut Vec<u8>,
    data: &[u8],
    marker: &[u8],
) -> Option<Frame> {
    pending.extend_from_slice(data);
    if let Some(index) = find_subslice(pending, marker) {
        if let Some(frame) = parse_frame(pending, index, marker) {
            sink.push(&pending[..index]);
            pending.clear();
            return Some(frame);
        }
        // 帧还没收全：先交付哨兵之前的稳定输出，保留从哨兵开始的尾巴。
        if index > 0 {
            sink.push(&pending[..index]);
            pending.drain(..index);
        }
        return None;
    }
    // 保留可能是半个哨兵的尾部，其余直接交付。
    let keep = marker.len().saturating_sub(1);
    let safe = pending.len().saturating_sub(keep);
    if safe > 0 {
        sink.push(&pending[..safe]);
        pending.drain(..safe);
    }
    None
}

/// 放弃等待时把残留字节交付出去；按最长「哨兵前缀」裁掉不完整的结束标记。
fn flush_stdout_tail(sink: &mut ByteSink, pending: &mut Vec<u8>, marker: &[u8]) {
    let mut keep = 0;
    let max = marker.len().min(pending.len());
    for length in 1..=max {
        if pending.ends_with(&marker[..length]) {
            keep = length;
        }
    }
    let visible = pending.len() - keep;
    sink.push(&pending[..visible]);
    pending.clear();
}

fn parse_frame(bytes: &[u8], start: usize, marker: &[u8]) -> Option<Frame> {
    let rest = bytes.get(start + marker.len()..)?;
    let exit_end = rest.iter().position(|byte| *byte == 0x01)?;
    let exit_code = std::str::from_utf8(&rest[..exit_end])
        .ok()?
        .parse::<i32>()
        .ok()?;
    let pwd_and_rest = &rest[exit_end + 1..];
    let pwd_end = pwd_and_rest.iter().position(|byte| *byte == 0x01)?;
    let pwd = String::from_utf8_lossy(&pwd_and_rest[..pwd_end]).into_owned();
    Some(Frame { exit_code, pwd })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 有界输出缓冲：保留前缀，同时记录真实总量。
struct ByteSink {
    kept: Vec<u8>,
    total: usize,
    limit: usize,
}

impl ByteSink {
    fn new(limit: usize) -> Self {
        Self {
            kept: Vec::new(),
            total: 0,
            limit,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.total = self.total.saturating_add(data.len());
        let room = self.limit.saturating_sub(self.kept.len());
        if room == 0 {
            return;
        }
        let take = room.min(data.len());
        self.kept.extend_from_slice(&data[..take]);
    }

    fn finish(self) -> StreamOutput {
        StreamOutput {
            truncated: self.total > self.kept.len(),
            bytes: self.total,
            text: String::from_utf8_lossy(&self.kept).into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_is_unique_and_parsed_across_chunks() {
        let nonce = "abc123";
        let marker = marker_bytes(nonce);
        let frame = format!("\x01MCPEND\x01{nonce}\x017\x01/home/user\x01\n");
        let mut sink = ByteSink::new(1024);
        let mut pending = Vec::new();

        let bytes = format!("hello\n{frame}");
        let split = bytes.len() - 4;
        assert!(
            feed_stdout(&mut sink, &mut pending, &bytes.as_bytes()[..split], &marker).is_none()
        );
        let parsed = feed_stdout(&mut sink, &mut pending, &bytes.as_bytes()[split..], &marker)
            .expect("跨块哨兵应被识别");
        assert_eq!(parsed.exit_code, 7);
        assert_eq!(parsed.pwd, "/home/user");
        let output = sink.finish();
        assert_eq!(output.text, "hello\n");
        assert_eq!(output.bytes, 6);
    }

    #[test]
    fn timeout_flush_keeps_partial_marker_out_of_output() {
        let nonce = "abc123";
        let marker = marker_bytes(nonce);
        let bytes = b"before\n\x01MCPEND\x01abc";
        let mut sink = ByteSink::new(1024);
        let mut pending = bytes.to_vec();
        flush_stdout_tail(&mut sink, &mut pending, &marker);
        assert_eq!(sink.finish().text, "before\n");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("echo 'hi'"), "'echo '\\''hi'\\'''");
    }

    #[test]
    fn sink_truncates_but_reports_real_total() {
        let mut sink = ByteSink::new(4);
        sink.push(b"abcdef");
        let output = sink.finish();
        assert_eq!(output.text, "abcd");
        assert_eq!(output.bytes, 6);
        assert!(output.truncated);
    }
}
