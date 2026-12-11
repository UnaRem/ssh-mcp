//! 工具层错误：错误码可枚举，且与「命令失败」严格区分。

use serde_json::{Value, json};

use crate::config::ResolveError;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    BadInput(String),

    /// 参数形状不成立，同时附一条可直接复制的完整参数示例。
    #[error("{message}")]
    BadInputExample { message: String, example: Value },

    #[error("未知主机 {host:?}")]
    UnknownHost {
        host: String,
        available: Vec<String>,
    },

    #[error("连接 {target} 失败：{message}")]
    ConnectFailed { target: String, message: String },

    #[error("认证 {user}@{host} 失败：{message}")]
    AuthFailed {
        user: String,
        host: String,
        /// 已尝试的认证方式与结果；这里只放方法与原因，绝不放口令。
        attempted_methods: Vec<String>,
        /// 由 `attempted_methods` 拼出的人读摘要，同样不含口令。
        message: String,
    },

    #[error("主机 {host} 的 host key 校验失败")]
    HostKeyMismatch {
        host: String,
        fingerprint: String,
        recorded: Vec<String>,
        known_hosts: String,
        /// strict 模式下「从未记录」而不是「记录不同」。
        strict_unknown: bool,
    },

    /// 人类在观察页接管了该终端：模型侧的指令一律不执行，等交还后再试。
    #[error("终端 {terminal}（主机 {host}）正被人类接管（LOCKED_BY_HUMAN）：{reason}")]
    LockedByHuman {
        host: String,
        terminal: String,
        /// 为什么拒绝、等谁交还。
        reason: String,
    },

    #[error("未知终端 {terminal:?}（主机 {host}）")]
    UnknownTerminal {
        host: String,
        terminal: String,
        /// 当前活动终端清单，便于调用方改选。
        terminals: Vec<Value>,
    },

    #[error("命令被策略拒绝：规则 {rule} 命中 {command:?}；请求未发往远端。{detail}")]
    PolicyDenied {
        host: String,
        /// 命中的规则名（内置红线形如 `redline:rm-root`，配置规则用配置里的名字）。
        rule: String,
        /// 命中的原子命令文本。
        command: String,
        /// 为什么拒绝、可改用哪种合规做法。
        detail: String,
        /// 生效的策略模式：blacklist 或 whitelist。
        mode: String,
    },

    #[error("{0}")]
    Internal(String),
}

impl ToolError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadInput(_) | Self::BadInputExample { .. } => "bad_input",
            Self::UnknownHost { .. } => "unknown_host",
            Self::ConnectFailed { .. } => "connect_failed",
            Self::AuthFailed { .. } => "auth_failed",
            Self::HostKeyMismatch { .. } => "host_key_mismatch",
            Self::LockedByHuman { .. } => "locked_by_human",
            Self::UnknownTerminal { .. } => "unknown_terminal",
            Self::PolicyDenied { .. } => "policy_denied",
            Self::Internal(_) => "internal",
        }
    }

    /// 结构化错误体。工具错误用 `isError=true` 返回，内容仍然可读、可机判。
    pub fn payload(&self) -> Value {
        let mut payload = json!({
            "ok": false,
            "code": self.code(),
            "message": self.to_string(),
        });
        let Some(object) = payload.as_object_mut() else {
            return payload;
        };
        match self {
            Self::UnknownHost { host, available } => {
                object.insert("host".to_string(), json!(host));
                object.insert("hosts".to_string(), json!(available));
            }
            Self::ConnectFailed { target, message } => {
                object.insert("target".to_string(), json!(target));
                object.insert("detail".to_string(), json!(message));
            }
            Self::AuthFailed {
                user,
                host,
                attempted_methods,
                message,
            } => {
                object.insert("user".to_string(), json!(user));
                object.insert("host".to_string(), json!(host));
                object.insert("attempted_methods".to_string(), json!(attempted_methods));
                object.insert("message".to_string(), json!(message));
            }
            Self::HostKeyMismatch {
                host,
                fingerprint,
                recorded,
                known_hosts,
                strict_unknown,
            } => {
                object.insert("host".to_string(), json!(host));
                object.insert("fingerprint".to_string(), json!(fingerprint));
                object.insert("recorded".to_string(), json!(recorded));
                object.insert("known_hosts_file".to_string(), json!(known_hosts));
                object.insert("strict_unknown".to_string(), json!(strict_unknown));
                if *strict_unknown {
                    object.insert(
                        "message".to_string(),
                        json!(format!(
                            "strict 模式下主机 {host} 没有已记录的 host key；服务器指纹是 {fingerprint}"
                        )),
                    );
                } else {
                    object.insert(
                        "message".to_string(),
                        json!(format!(
                            "主机 {host} 的 host key 与已记录条目不一致；服务器指纹是 {fingerprint}，已记录：{}",
                            recorded.join(", ")
                        )),
                    );
                }
            }
            Self::LockedByHuman {
                host,
                terminal,
                reason,
            } => {
                object.insert("host".to_string(), json!(host));
                object.insert("terminal".to_string(), json!(terminal));
                object.insert("reason".to_string(), json!(reason));
                object.insert("state".to_string(), json!("LOCKED_BY_HUMAN"));
                // 明确告诉调用方：这条指令没有发往远端，也没有排队。
                object.insert("executed".to_string(), json!(false));
            }
            Self::UnknownTerminal {
                host,
                terminal,
                terminals,
            } => {
                object.insert("host".to_string(), json!(host));
                object.insert("terminal".to_string(), json!(terminal));
                object.insert("terminals".to_string(), json!(terminals));
            }
            Self::PolicyDenied {
                host,
                rule,
                command,
                detail,
                mode,
            } => {
                object.insert("host".to_string(), json!(host));
                object.insert("rule".to_string(), json!(rule));
                object.insert("command".to_string(), json!(command));
                object.insert("detail".to_string(), json!(detail));
                object.insert("mode".to_string(), json!(mode));
                // 明确告诉调用方：请求没有离开本机。
                object.insert("executed".to_string(), json!(false));
            }
            Self::BadInputExample { example, .. } => {
                object.insert("example".to_string(), example.clone());
            }
            Self::BadInput(_) | Self::Internal(_) => {}
        }
        payload
    }
}

impl From<ResolveError> for ToolError {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::UnknownHost { host, available } => Self::UnknownHost { host, available },
            ResolveError::BadInput(message) => Self::BadInput(message),
        }
    }
}
