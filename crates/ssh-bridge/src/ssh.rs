//! SSH 连接、认证与连接池。
//!
//! 所有 russh 细节都收在本模块：上层只要求「按目标打开一条 channel」，拿到后自己决定
//! 在那条通道上跑命令还是跑常驻 shell。连接按 `user@host:port` 复用。
//!
//! 复用连接随时可能被对端关掉（sshd 重启、网络中断、keepalive 超限）。本模块为每台
//! 主机维护一个独立的状态机：连接不可用时只丢弃该主机的连接，按指数退避重连，成功后
//! 换代并留下一次性的「环境已重置」提醒。其它主机的连接与提醒互不影响。

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use russh::Channel;
use russh::client::{self, Handle, Msg};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use tokio::sync::Mutex;

use crate::config::Target;
use crate::credentials::{CredentialsStore, SudoCredentials};
use crate::error::ToolError;
use crate::known_hosts::{HostKeyPolicy, Verdict, host_label, verify_or_record};

/// 这次调用是新建连接、复用池里的连接，还是断线后刚重连出来的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    New,
    Reused,
    Reconnected,
}

impl ConnectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reused => "reused",
            Self::Reconnected => "reconnected",
        }
    }
}

/// 断线重连的退避节奏：首试立刻进行，之后依次等 100ms、300ms、900ms。
const RECONNECT_BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(900),
];
/// 一次重连最多尝试的次数：首试 + 三次退避重试。
const RECONNECT_MAX_ATTEMPTS: usize = RECONNECT_BACKOFF.len() + 1;
/// 整次重连（全部尝试与退避）的时间预算；用尽即判失败，不静默拖到调用超时。
const RECONNECT_BUDGET: Duration = Duration::from_secs(5);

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

/// 一条连接的只读凭证。终端持有它判断自己所属的连接是否还活着，
/// 也用它确认连接代次，避免把上一代的失效误判成新连接的故障。
#[derive(Clone)]
pub struct ConnectionGuard {
    handle: Arc<Handle<BridgeClient>>,
    epoch: u64,
}

impl ConnectionGuard {
    /// 连接任务是否已经结束（对端关闭、keepalive 超限或主动断开）。
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// 连接代次：每次成功建连（含重连）递增。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 在同一条连接上开一条新通道；终端用它跑命令的 stdin 泵、信号与 FIFO 探测。
    pub(crate) async fn open_session(&self) -> Result<Channel<Msg>, russh::Error> {
        self.handle.channel_open_session().await
    }
}

/// 终端建连结果：一条新通道、连接种类，以及判断连接健康的凭证。
pub struct TerminalChannel {
    pub channel: Channel<Msg>,
    pub kind: ConnectionKind,
    pub connection: ConnectionGuard,
}

/// 一台主机的连接状态；不同主机各持一份，互不影响。
struct ConnectionSlot {
    /// 串行化该主机的建连与重连，避免并发调用各自重连一次。
    reconnect: Mutex<()>,
    state: Mutex<SlotState>,
}

struct SlotState {
    handle: Option<Arc<Handle<BridgeClient>>>,
    /// 成功建连的次数；每次成功建连（含重连）加一。
    epoch: u64,
    /// 是否成功建连过：用来区分「首次建连」与「断线重连」。
    established: bool,
    /// 重连成功后待派发的「环境已重置」提醒。
    reset_pending: bool,
    /// 最近一次断线原因；重连成功后清空。
    last_failure: Option<String>,
}

/// 按 `user@host:port` 复用连接。
#[derive(Clone)]
pub struct SshPool {
    slots: Arc<Mutex<HashMap<String, Arc<ConnectionSlot>>>>,
    known_hosts_path: PathBuf,
    host_key_policy: HostKeyPolicy,
    /// 本地凭据带变更检测，每次取用时比对文件指纹；读取/解析错误在真正需要口令时
    /// 以 `bad_input` 暴露（公钥认证可用的连接不受影响）。
    credentials: Arc<CredentialsStore>,
}

impl SshPool {
    pub fn new(host_key_policy: HostKeyPolicy, known_hosts_path: PathBuf) -> Self {
        let credentials = CredentialsStore::new(crate::credentials::default_path());
        if let Err(message) = credentials.current() {
            eprintln!("{message}；需要密码认证时将返回 bad_input");
        }
        Self {
            slots: Arc::new(Mutex::new(HashMap::new())),
            known_hosts_path,
            host_key_policy,
            credentials: Arc::new(credentials),
        }
    }

    /// 按 host 查询提权配置；终端建立时读取，真正的口令注入在 `terminal` 模块里完成。
    pub fn sudo_credentials(&self, target: &Target) -> Result<SudoCredentials, ToolError> {
        let credentials = self
            .credentials
            .current()
            .map_err(|message| ToolError::BadInput(format!("{message}；无法读取提权凭据")))?;
        let candidates = target.credential_candidates();
        let candidates: Vec<&str> = candidates.iter().map(String::as_str).collect();
        Ok(credentials.sudo(&candidates))
    }

    /// 在目标主机上打开一条新的 session 通道，并报告连接是新建、复用还是重连。
    ///
    /// 通道都开不起来说明这条连接已不可用：标记这一代失效并在预算内重连一次。
    pub async fn open_channel(
        &self,
        target: &Target,
    ) -> Result<(Channel<Msg>, ConnectionKind), ToolError> {
        let (connection, kind) = self.acquire(target).await?;
        match connection.open_session().await {
            Ok(channel) => Ok((channel, kind)),
            Err(error) => {
                self.mark_broken(
                    target,
                    format!("打开 SSH 通道失败：{error}"),
                    connection.epoch(),
                )
                .await;
                let (connection, _) = self.acquire(target).await?;
                let channel =
                    connection
                        .open_session()
                        .await
                        .map_err(|error| ToolError::ConnectFailed {
                            target: target.key(),
                            message: format!("重连后打开 SSH 通道仍失败：{error}"),
                        })?;
                Ok((channel, ConnectionKind::Reconnected))
            }
        }
    }

    /// 只在已存在的健康连接上开一条 session 通道；不重连、不标记连接失效。
    /// 机器状态探测走这条路径，通道被拒或超时只影响本次探测，不能波及终端。
    pub(crate) async fn open_channel_on_existing(
        &self,
        host_key: &str,
    ) -> Result<Channel<Msg>, String> {
        let slot = {
            let slots = self.slots.lock().await;
            slots.get(host_key).cloned()
        };
        let Some(slot) = slot else {
            return Err(format!("主机 {host_key} 尚无可用 SSH 连接"));
        };
        let guard = {
            let state = slot.state.lock().await;
            let Some(handle) = state
                .handle
                .as_ref()
                .filter(|handle| !handle.is_closed())
                .cloned()
            else {
                return Err(format!("主机 {host_key} 的 SSH 连接当前不可用"));
            };
            ConnectionGuard {
                handle,
                epoch: state.epoch,
            }
        };
        guard
            .open_session()
            .await
            .map_err(|error| format!("打开探测通道失败：{error}"))
    }

    /// 打开一条供常驻终端使用的通道，并把连接凭证交给调用方做后续健康判断。
    pub async fn open_terminal_channel(
        &self,
        target: &Target,
    ) -> Result<TerminalChannel, ToolError> {
        let (connection, kind) = self.acquire(target).await?;
        match connection.open_session().await {
            Ok(channel) => Ok(TerminalChannel {
                channel,
                kind,
                connection,
            }),
            Err(error) => {
                self.mark_broken(
                    target,
                    format!("打开终端通道失败：{error}"),
                    connection.epoch(),
                )
                .await;
                let (connection, _) = self.acquire(target).await?;
                let channel =
                    connection
                        .open_session()
                        .await
                        .map_err(|error| ToolError::ConnectFailed {
                            target: target.key(),
                            message: format!("重连后打开终端通道仍失败：{error}"),
                        })?;
                Ok(TerminalChannel {
                    channel,
                    kind: ConnectionKind::Reconnected,
                    connection,
                })
            }
        }
    }

    /// 该主机是否已断线：曾经连上过，而现在连接已被关闭或已被标记失效。
    pub(crate) async fn connection_lost(&self, target: &Target) -> bool {
        let Some(slot) = self.existing_slot(target).await else {
            return false;
        };
        let state = slot.state.lock().await;
        if !state.established {
            return false;
        }
        state
            .handle
            .as_ref()
            .map(|handle| handle.is_closed())
            .unwrap_or(true)
    }

    /// 当前连接代次；从未建连时返回 `None`。
    pub(crate) async fn current_epoch(&self, target: &Target) -> Option<u64> {
        let slot = self.existing_slot(target).await?;
        let epoch = slot.state.lock().await.epoch;
        Some(epoch)
    }

    /// 标记某一代连接不可用。代次不匹配说明别的调用已经重连过，什么也不做，
    /// 以免把刚建立的新连接误杀。
    pub(crate) async fn mark_broken(&self, target: &Target, reason: String, epoch: u64) {
        let slot = self.slot(target).await;
        let mut state = slot.state.lock().await;
        if state.epoch != epoch {
            return;
        }
        state.handle = None;
        state.last_failure = Some(reason);
    }

    /// 取走「环境已重置」提醒：同一台主机只派发一次。
    pub(crate) async fn take_reset_notice(&self, target: &Target) -> Option<String> {
        let slot = self.existing_slot(target).await?;
        let mut state = slot.state.lock().await;
        if !state.reset_pending {
            return None;
        }
        state.reset_pending = false;
        Some(reset_warning(target))
    }

    /// 返回该主机当前可用的连接；断过线时在预算内重连，首次连接则直接建连。
    pub(crate) async fn ensure_connected(
        &self,
        target: &Target,
    ) -> Result<ConnectionGuard, ToolError> {
        self.acquire(target).await.map(|(guard, _)| guard)
    }

    async fn acquire(
        &self,
        target: &Target,
    ) -> Result<(ConnectionGuard, ConnectionKind), ToolError> {
        let slot = self.slot(target).await;
        if let Some(guard) = self.healthy(&slot).await {
            return Ok((guard, ConnectionKind::Reused));
        }
        let _serialized = slot.reconnect.lock().await;
        // 等锁期间别的调用可能已经完成重连：拿到锁后重新看一次。
        if let Some(guard) = self.healthy(&slot).await {
            return Ok((guard, ConnectionKind::Reused));
        }
        let established = slot.state.lock().await.established;
        if established {
            let guard = self.reconnect(target, &slot).await?;
            Ok((guard, ConnectionKind::Reconnected))
        } else {
            let guard = self.first_connect(target, &slot).await?;
            Ok((guard, ConnectionKind::New))
        }
    }

    /// 池里有这一代仍然可用的连接时才返回；已被对端关闭的连接顺手标记断线。
    async fn healthy(&self, slot: &Arc<ConnectionSlot>) -> Option<ConnectionGuard> {
        let mut state = slot.state.lock().await;
        let handle = state.handle.as_ref()?;
        if handle.is_closed() {
            state.handle = None;
            state
                .last_failure
                .get_or_insert_with(|| "连接已被对端关闭".to_string());
            return None;
        }
        Some(ConnectionGuard {
            handle: handle.clone(),
            epoch: state.epoch,
        })
    }

    async fn first_connect(
        &self,
        target: &Target,
        slot: &Arc<ConnectionSlot>,
    ) -> Result<ConnectionGuard, ToolError> {
        let handle = Arc::new(self.connect(target).await?);
        let mut state = slot.state.lock().await;
        state.epoch += 1;
        state.established = true;
        state.handle = Some(handle.clone());
        Ok(ConnectionGuard {
            handle,
            epoch: state.epoch,
        })
    }

    /// 断线重连：立刻试一次，随后按 100/300/900ms 退避，最多 4 次尝试，
    /// 整体不超过 5 秒。成功时换代、清掉断线原因并置「待提醒」。
    async fn reconnect(
        &self,
        target: &Target,
        slot: &Arc<ConnectionSlot>,
    ) -> Result<ConnectionGuard, ToolError> {
        let reason = slot
            .state
            .lock()
            .await
            .last_failure
            .clone()
            .unwrap_or_else(|| "连接不可用".to_string());
        let started = Instant::now();
        let mut attempts = 0usize;
        let mut last_error = String::new();

        loop {
            if attempts > 0 {
                let backoff = RECONNECT_BACKOFF[(attempts - 1).min(RECONNECT_BACKOFF.len() - 1)];
                let remaining = RECONNECT_BUDGET.saturating_sub(started.elapsed());
                if backoff >= remaining {
                    break;
                }
                tokio::time::sleep(backoff).await;
            }
            let remaining = RECONNECT_BUDGET.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            attempts += 1;
            match tokio::time::timeout(remaining, self.connect(target)).await {
                Ok(Ok(handle)) => {
                    let handle = Arc::new(handle);
                    let mut state = slot.state.lock().await;
                    state.epoch += 1;
                    state.established = true;
                    state.reset_pending = true;
                    state.last_failure = None;
                    state.handle = Some(handle.clone());
                    return Ok(ConnectionGuard {
                        handle,
                        epoch: state.epoch,
                    });
                }
                Ok(Err(error @ ToolError::ConnectFailed { .. }))
                | Ok(Err(error @ ToolError::Internal(_))) => last_error = error.to_string(),
                // 认证与 host key 问题重试多少次都一样，原样上报。
                Ok(Err(error)) => return Err(error),
                Err(_) => last_error = "单次重连超出剩余时间预算".to_string(),
            }
            if attempts >= RECONNECT_MAX_ATTEMPTS {
                break;
            }
        }

        Err(ToolError::ConnectFailed {
            target: target.key(),
            message: format!(
                "连接已断开（{reason}）；已尝试重连 {attempts} 次（退避 100/300/900ms，总预算 5 秒）仍失败：{last_error}"
            ),
        })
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
        let mut attempted_methods: Vec<String> = Vec::new();

        for identity in &target.identity_files {
            if !identity.is_file() {
                continue;
            }
            let method = format!("publickey({})", identity.display());
            let key = match load_secret_key(identity, None) {
                Ok(key) => key,
                Err(error) => {
                    attempted_methods.push(format!("{method}: 私钥无法载入：{error}"));
                    continue;
                }
            };
            let hash = match handle.best_supported_rsa_hash().await {
                Ok(hash) => hash.flatten(),
                Err(error) => {
                    attempted_methods.push(format!("{method}: 协商 RSA 算法失败：{error}"));
                    continue;
                }
            };
            match handle
                .authenticate_publickey(
                    target.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
            {
                Ok(result) if result.success() => return Ok(()),
                Ok(_) => attempted_methods.push(format!("{method}: 被拒绝")),
                Err(error) => attempted_methods.push(format!("{method}: 出错：{error}")),
            }
        }

        // 只有真要走密码认证时才把凭据读取/解析错误暴露给调用方。
        let credentials = self
            .credentials
            .current()
            .map_err(|message| ToolError::BadInput(format!("{message}；无法进行密码认证")))?;
        let candidates = target.credential_candidates();
        let candidates: Vec<&str> = candidates.iter().map(String::as_str).collect();
        // 唯一的明文出口：借给协议层，不写日志、不进结果。
        let resolved = credentials.resolve(&candidates);
        match resolved.password.as_ref().filter(|password| !password.is_empty()) {
            Some(password) => {
                match handle
                    .authenticate_password(target.user.clone(), password.expose().to_string())
                    .await
                {
                    Ok(result) if result.success() => return Ok(()),
                    Ok(_) => attempted_methods.push("password: 被拒绝".to_string()),
                    Err(error) => attempted_methods.push(format!("password: 出错：{error}")),
                }
            }
            None => attempted_methods.push(
                "password: 没有可用的口令（SSH_BRIDGE_PASSWORD_<HOST>、SSH_BRIDGE_PASSWORD 与本地凭据文件均未配置）"
                    .to_string(),
            ),
        }

        let message = if attempted_methods.is_empty() {
            "没有可用的认证方式".to_string()
        } else {
            attempted_methods.join("；")
        };
        Err(ToolError::AuthFailed {
            user: target.user.clone(),
            host: target.key(),
            attempted_methods,
            message,
        })
    }

    async fn existing_slot(&self, target: &Target) -> Option<Arc<ConnectionSlot>> {
        self.slots.lock().await.get(&target.key()).cloned()
    }

    async fn slot(&self, target: &Target) -> Arc<ConnectionSlot> {
        let key = target.key();
        let mut slots = self.slots.lock().await;
        if let Some(slot) = slots.get(&key) {
            return slot.clone();
        }
        let slot = Arc::new(ConnectionSlot {
            reconnect: Mutex::new(()),
            state: Mutex::new(SlotState {
                handle: None,
                epoch: 0,
                established: false,
                reset_pending: false,
                last_failure: None,
            }),
        });
        slots.insert(key, slot.clone());
        slot
    }
}

/// 重连成功后给模型的高优先级警告：明确列出已丢失的东西。
pub(crate) fn reset_warning(target: &Target) -> String {
    format!(
        "⚠ 环境已重置：主机 {} 的 SSH 连接中断后已自动重连。该主机的旧终端已全部失效，\
默认终端 main 会按需重建；工作目录、导出的环境变量、后台进程与正在运行的命令都已丢失。\
不要假设之前的 cd、export、nohup 或后台任务仍然有效，需要时请重新设置。",
        target.key()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn existing_channel_probe_does_not_create_slot_or_reconnect() {
        let pool = SshPool::new(
            HostKeyPolicy::Tofu,
            std::env::temp_dir().join("ssh-bridge-existing-channel-test-known_hosts"),
        );
        let error = pool
            .open_channel_on_existing("u@missing:22")
            .await
            .expect_err("不存在的连接应返回错误");
        assert!(error.contains("尚无可用 SSH 连接"), "{error}");
        assert!(
            pool.slots.lock().await.is_empty(),
            "探测失败不应登记新连接槽"
        );
    }
}
