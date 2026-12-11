//! SSH 连接、认证与连接池。
//!
//! 所有 russh 细节都收在本模块：上层只要求「按目标打开一条 channel」，拿到后自己决定
//! 在那条通道上跑命令还是跑常驻 shell。连接按 `user@host:port` 复用。

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{Channel, Disconnect};
use tokio::sync::Mutex;

use crate::config::Target;
use crate::error::ToolError;
use crate::known_hosts::{HostKeyPolicy, Verdict, host_label, verify_or_record};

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

    /// 在目标主机上打开一条新的 session 通道，并报告连接是新建还是复用。
    ///
    /// 复用连接可能已经被对端关闭：只对「通道都没开起来」这种情况重连一次。
    pub async fn open_channel(
        &self,
        target: &Target,
    ) -> Result<(Channel<Msg>, ConnectionKind), ToolError> {
        let (handle, connection) = self.acquire(target).await?;
        match handle.channel_open_session().await {
            Ok(channel) => Ok((channel, connection)),
            Err(_) if connection == ConnectionKind::Reused => {
                self.forget(target).await;
                let (handle, _) = self.acquire(target).await?;
                let channel = handle.channel_open_session().await.map_err(|error| {
                    ToolError::ConnectFailed {
                        target: target.key(),
                        message: format!("打开 SSH 通道失败：{error}"),
                    }
                })?;
                Ok((channel, ConnectionKind::New))
            }
            Err(error) => Err(ToolError::ConnectFailed {
                target: target.key(),
                message: format!("打开 SSH 通道失败：{error}"),
            }),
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
}
