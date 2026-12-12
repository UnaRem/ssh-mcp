//! 批量文件传输：一次调用、一条 SFTP 通道、两端字节数与 sha256 对账。
//!
//! 参数接受两种互斥形状：`entries[]` 数组形与扁平的 `op/local/remote` 单条形。
//! 形状不对时返回 `bad_input`，错误体里带一条可直接复制的完整参数示例。
//!
//! 传输不走终端字符流；所有字节都经 SFTP 通道以固定大小块搬运。上传时在本机读取
//! 的同时计算 sha256，之后再用 SFTP 读一遍远端文件计算 sha256；下载时先用 SFTP
//! 读一遍远端文件计算 sha256，再读一遍写入本机并计算本机 sha256。两端不一致的条目
//! `ok=false`，错误码为 `hash_mismatch`。
//!
//! 沙箱与大小上限来自策略配置的 `[transfer]` 段；远端沙箱还会并入命令策略里为
//! 该 host 生效的 `sandbox`（该字段本身是远端 POSIX 路径）。沙箱检查是词法的：
//! `..` 会被先行折叠，但符号链接仍可能把路径带到沙箱外。

use std::borrow::Cow;
use std::io::ErrorKind;
use std::io::SeekFrom;
use std::path::{Component, Path, PathBuf};

use russh_sftp::client::Config as SftpConfig;
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::File as SftpFile;
use russh_sftp::protocol::{OpenFlags, StatusCode};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::config::Target;
use crate::error::ToolError;
use crate::policy::{self, PolicyConfig};
use crate::ssh::SshPool;

/// 一次调用允许的条目上限。
pub const MAX_ENTRIES: usize = 32;

/// 传输块大小：固定 64 KiB，避免整文件进内存。
const CHUNK_BYTES: usize = 64 * 1024;

/// SFTP 单个请求的超时；大文件按块读写，单块远小于该上限。
const SFTP_REQUEST_TIMEOUT_SECS: u64 = 60;

/// `transfer` 的工具参数。serde 先原样收下 JSON，再在 handler 里解析：
/// 这样任何形状错误都能返回带 `example` 的 `bad_input`，而不是协议层错误。
#[derive(Debug)]
pub struct TransferParams(Value);

impl<'de> Deserialize<'de> for TransferParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self(Value::deserialize(deserializer)?))
    }
}

impl TransferParams {
    /// 参数里声明的目标主机。形状不成立时也可能拿不到，因此返回 `Option`；
    /// 它只用于把该主机待派发的「环境已重置」提醒带回本次结果。
    pub fn host(&self) -> Option<&str> {
        self.0.get("host").and_then(Value::as_str)
    }

    /// 解析两种形状并做条目级校验；形状不对时附带可复制的示例。
    pub fn into_request(self) -> Result<TransferRequest, ToolError> {
        let shape: TransferShape = serde_json::from_value(self.0).map_err(|error| {
            bad_shape(format!(
                "transfer 参数必须二选一：entries[] 数组形，或扁平 op/local/remote；两种形状不能混用。解析失败：{error}"
            ))
        })?;
        match shape {
            TransferShape::Batch(batch) => batch.into_request(),
            TransferShape::Flat(flat) => flat.into_request(),
        }
    }
}

impl JsonSchema for TransferParams {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("TransferParams")
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let entry = generator.subschema_for::<TransferEntry>();
        let mut op = generator.subschema_for::<TransferOp>();
        if let Some(object) = op.as_object_mut() {
            object.insert(
                "description".to_string(),
                json!("扁平形的操作：put（本机→远端）或 get（远端→本机）。"),
            );
        }
        let mut properties = Map::new();
        properties.insert(
            "host".to_string(),
            json!({
                "type": "string",
                "description": "~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。",
            }),
        );
        properties.insert(
            "entries".to_string(),
            json!({
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_ENTRIES,
                "items": entry,
                "description": "数组形：每条一个条目；与扁平 op/local/remote 互斥。",
            }),
        );
        properties.insert("op".to_string(), Value::from(op));
        properties.insert(
            "local".to_string(),
            json!({
                "type": "string",
                "description": "扁平形的本机路径，必须是绝对路径；与 entries[] 互斥。",
            }),
        );
        properties.insert(
            "remote".to_string(),
            json!({
                "type": "string",
                "description": "扁平形的远端 POSIX 绝对路径；与 entries[] 互斥。",
            }),
        );
        properties.insert(
            "overwrite".to_string(),
            json!({
                "type": "boolean",
                "default": false,
                "description": "目标已存在时是否覆盖；默认 false，条目级 overwrite 优先于顶层。",
            }),
        );

        let entry_shape = json!({
            "required": ["entries"],
            "not": {
                "anyOf": [
                    { "required": ["op"] },
                    { "required": ["local"] },
                    { "required": ["remote"] },
                ],
            },
        });
        let flat_shape = json!({
            "required": ["op", "local", "remote"],
            "not": { "required": ["entries"] },
        });

        let mut schema = Map::new();
        schema.insert("type".to_string(), json!("object"));
        schema.insert("properties".to_string(), Value::Object(properties));
        schema.insert("required".to_string(), json!(["host"]));
        schema.insert("additionalProperties".to_string(), json!(false));
        schema.insert("oneOf".to_string(), json!([entry_shape, flat_shape]));
        schema.insert(
            "description".to_string(),
            json!("批量传输：entries[] 与扁平 op/local/remote 二选一。"),
        );
        Schema::from(schema)
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TransferShape {
    Batch(TransferBatch),
    Flat(TransferFlat),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferBatch {
    host: String,
    entries: Vec<TransferEntry>,
    overwrite: Option<bool>,
}

impl TransferBatch {
    fn into_request(self) -> Result<TransferRequest, ToolError> {
        if self.entries.is_empty() {
            return Err(bad_shape(
                "entries 不能为空；数组形至少需要一条".to_string(),
            ));
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(bad_shape(format!(
                "entries 最多 {MAX_ENTRIES} 条，收到 {} 条",
                self.entries.len()
            )));
        }
        let default_overwrite = self.overwrite.unwrap_or(false);
        let mut entries = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.into_iter().enumerate() {
            entries.push(entry.into_item(index, default_overwrite)?);
        }
        Ok(TransferRequest {
            host: self.host,
            entries,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferFlat {
    host: String,
    op: TransferOp,
    local: String,
    remote: String,
    overwrite: Option<bool>,
}

impl TransferFlat {
    fn into_request(self) -> Result<TransferRequest, ToolError> {
        let item = TransferEntry {
            op: self.op,
            local: self.local,
            remote: self.remote,
            overwrite: self.overwrite,
        }
        .into_item(0, self.overwrite.unwrap_or(false))?;
        Ok(TransferRequest {
            host: self.host,
            entries: vec![item],
        })
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum TransferOp {
    /// 本机文件上传到远端。
    Put,
    /// 远端文件下载到本机。
    Get,
}

impl TransferOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Get => "get",
        }
    }
}

/// 条目：serde 层要求 op/local/remote 必填；空字符串在 handler 里再拒绝并给示例。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline, extend("additionalProperties" = false))]
struct TransferEntry {
    /// put（本机→远端）或 get（远端→本机）。
    op: TransferOp,
    /// 本机路径，必须是绝对路径。
    local: String,
    /// 远端 POSIX 绝对路径。
    remote: String,
    /// 该条是否覆盖目标；省略时继承顶层 overwrite，再缺省为 false。
    overwrite: Option<bool>,
}

impl TransferEntry {
    fn into_item(self, index: usize, default_overwrite: bool) -> Result<TransferItem, ToolError> {
        if self.local.trim().is_empty() {
            return Err(bad_shape(format!("entries[{index}].local 不能为空")));
        }
        if self.remote.trim().is_empty() {
            return Err(bad_shape(format!("entries[{index}].remote 不能为空")));
        }
        Ok(TransferItem {
            op: self.op,
            local: self.local,
            remote: self.remote,
            overwrite: self.overwrite.unwrap_or(default_overwrite),
        })
    }
}

/// 解析后的请求：host + 已合并 overwrite 的条目。
#[derive(Debug)]
pub struct TransferRequest {
    pub host: String,
    pub entries: Vec<TransferItem>,
}

#[derive(Debug)]
pub struct TransferItem {
    op: TransferOp,
    local: String,
    remote: String,
    overwrite: bool,
}

/// 形状不对时的 `bad_input`；附一条完整、可直接复制的参数示例。
fn bad_shape(message: String) -> ToolError {
    ToolError::BadInputExample {
        message: format!("{message}；可复制下面的 example 修改后重试"),
        example: example_request(),
    }
}

fn example_request() -> Value {
    json!({
        "host": "bridge@127.0.0.1:2222",
        "entries": [
            {
                "op": "put",
                "local": "C:/work/report.txt",
                "remote": "/tmp/ssh-bridge/report.txt",
                "overwrite": false
            },
            {
                "op": "get",
                "local": "C:/work/remote.txt",
                "remote": "/tmp/ssh-bridge/remote.txt"
            }
        ],
        "overwrite": false
    })
}

/// 一次调用的沙箱与上限。
struct TransferRules {
    max_entry_bytes: u64,
    max_total_bytes: u64,
    local_sandbox: Vec<String>,
    remote_sandbox: Vec<String>,
    /// 本机侧不得读写的路径：桥配置、审计、凭据与 `~/.ssh`。
    local_protected: Vec<policy::ProtectedPath>,
}

/// 批量执行：只开一条 SFTP 通道，所有条目顺序复用。
pub async fn execute(
    pool: &SshPool,
    target: &Target,
    policy: &PolicyConfig,
    candidates: &[&str],
    entries: Vec<TransferItem>,
) -> Result<Value, ToolError> {
    let effective = policy.effective(candidates);
    let config = policy.transfer();
    let mut remote_sandbox = effective.sandbox.clone();
    for root in &config.remote_sandbox {
        if !remote_sandbox.contains(root) {
            remote_sandbox.push(root.clone());
        }
    }
    let mut local_sandbox = Vec::with_capacity(config.local_sandbox.len());
    for raw in &config.local_sandbox {
        let normalized = lexical_absolute(Path::new(raw)).ok_or_else(|| {
            ToolError::Internal(format!(
                "transfer.local_sandbox 条目 {raw:?} 不是可用的本机绝对路径"
            ))
        })?;
        local_sandbox.push(local_path_text(&normalized));
    }
    // 全局/覆盖 sandbox 是远端 POSIX 路径。在 POSIX 主机上它同时是一个本机绝对
    // 路径，因此也约束本机侧；Windows 上 `/tmp` 不是本机绝对路径，自动跳过，
    // 本机侧只由 [transfer].local_sandbox 约束。
    for root in &effective.sandbox {
        let path = Path::new(root);
        if !path.is_absolute() {
            continue;
        }
        let normalized = lexical_absolute(path)
            .ok_or_else(|| ToolError::Internal(format!("策略 sandbox 条目 {root:?} 无法规范化")))?;
        let text = local_path_text(&normalized);
        if !local_sandbox.contains(&text) {
            local_sandbox.push(text);
        }
    }
    let rules = TransferRules {
        max_entry_bytes: config.max_entry_bytes,
        max_total_bytes: config.max_total_bytes,
        local_sandbox,
        remote_sandbox,
        local_protected: effective.protected.clone(),
    };

    let (channel, connection) = pool.open_channel(target).await?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|error| ToolError::ConnectFailed {
            target: target.key(),
            message: format!("请求 SFTP 子系统失败：{error}"),
        })?;
    let sftp = SftpSession::new_with_config(
        channel.into_stream(),
        SftpConfig {
            request_timeout_secs: SFTP_REQUEST_TIMEOUT_SECS,
            ..SftpConfig::default()
        },
    )
    .await
    .map_err(|error| ToolError::ConnectFailed {
        target: target.key(),
        message: format!("初始化 SFTP 会话失败：{error}"),
    })?;

    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut used = 0u64;
    let mut results = Vec::with_capacity(entries.len());
    let mut succeeded = 0usize;
    for (index, item) in entries.iter().enumerate() {
        let report = process_entry(index, item, &sftp, &rules, &mut buffer, used).await;
        used = used.saturating_add(report.consumed);
        if report.ok {
            succeeded += 1;
        }
        results.push(report.to_json());
    }
    let _ = sftp.close().await;

    let failed = results.len() - succeeded;
    Ok(json!({
        "ok": failed == 0,
        "host": target.key(),
        "connection": connection.as_str(),
        "entry_count": results.len(),
        "succeeded": succeeded,
        "failed": failed,
        "bytes_transferred": used,
        "limits": {
            "max_entry_bytes": rules.max_entry_bytes,
            "max_total_bytes": rules.max_total_bytes,
        },
        "sandbox": {
            "local": rules.local_sandbox,
            "remote": rules.remote_sandbox,
            "enforced": !rules.local_sandbox.is_empty() || !rules.remote_sandbox.is_empty(),
        },
        "policy": {
            "mode": effective.mode.as_str(),
            "host_override": effective.host,
            "note": "transfer 的沙箱与命令策略模式无关：写了对应沙箱就生效",
        },
        "entries": results,
    }))
}

struct EntryReport {
    index: usize,
    op: TransferOp,
    local_path: String,
    remote_path: String,
    ok: bool,
    bytes_local: Option<u64>,
    bytes_remote: Option<u64>,
    bytes_match: Option<bool>,
    sha256_local: Option<String>,
    sha256_remote: Option<String>,
    error_code: Option<&'static str>,
    message: Option<String>,
    consumed: u64,
}

impl EntryReport {
    fn new(index: usize, item: &TransferItem) -> Self {
        Self {
            index,
            op: item.op,
            local_path: item.local.clone(),
            remote_path: item.remote.clone(),
            ok: false,
            bytes_local: None,
            bytes_remote: None,
            bytes_match: None,
            sha256_local: None,
            sha256_remote: None,
            error_code: None,
            message: None,
            consumed: 0,
        }
    }

    fn fail(mut self, code: &'static str, message: impl Into<String>) -> Self {
        self.ok = false;
        self.error_code = Some(code);
        self.message = Some(message.into());
        self
    }

    fn to_json(&self) -> Value {
        let mut value = json!({
            "index": self.index,
            "op": self.op.as_str(),
            "local_path": self.local_path,
            "remote_path": self.remote_path,
            "ok": self.ok,
            "bytes_local": self.bytes_local,
            "bytes_remote": self.bytes_remote,
            "bytes_match": self.bytes_match,
            "sha256_local": self.sha256_local,
            "sha256_remote": self.sha256_remote,
        });
        if let Some(object) = value.as_object_mut() {
            if let Some(code) = self.error_code {
                object.insert("error_code".to_string(), json!(code));
            }
            if let Some(message) = &self.message {
                object.insert("message".to_string(), json!(message));
            }
        }
        value
    }
}

/// 处理一条条目。单条失败只写进该条结果，不影响后续条目。
async fn process_entry(
    index: usize,
    item: &TransferItem,
    sftp: &SftpSession,
    rules: &TransferRules,
    buffer: &mut [u8],
    used_before: u64,
) -> EntryReport {
    let mut report = EntryReport::new(index, item);

    let remote_path = match normalize_remote_path(&item.remote) {
        Ok(path) => {
            report.remote_path = path.clone();
            path
        }
        Err(message) => return report.fail("invalid_path", message),
    };
    let (local_path, local_text) = match normalize_local_path(&item.local) {
        Ok((path, text)) => {
            report.local_path = path.display().to_string();
            (path, text)
        }
        Err(message) => return report.fail("invalid_path", message),
    };

    // 本机保护先于沙箱：配置、审计、凭据与 ~/.ssh 两个方向都不允许触碰。
    if let Some(hit) = rules
        .local_protected
        .iter()
        .find(|entry| entry.covers(&local_text))
    {
        let denial = hit.denial(&local_text);
        report.error_code = Some("policy_denied");
        report.message = Some(denial.detail);
        return report;
    }

    if !rules.remote_sandbox.is_empty()
        && !policy::within_sandbox(&remote_path, &rules.remote_sandbox)
    {
        return report.fail(
            "policy_denied",
            format!(
                "远端路径 {remote_path:?} 不在沙箱 {} 内",
                rules.remote_sandbox.join(", ")
            ),
        );
    }
    if !rules.local_sandbox.is_empty() && !within_local_sandbox(&local_text, &rules.local_sandbox) {
        let message = format!(
            "本机路径 {:?} 不在沙箱 {} 内",
            report.local_path,
            rules.local_sandbox.join(", ")
        );
        return report.fail("policy_denied", message);
    }

    match item.op {
        TransferOp::Put => {
            process_put(
                &mut report,
                item,
                &local_path,
                &remote_path,
                sftp,
                rules,
                buffer,
                used_before,
            )
            .await
        }
        TransferOp::Get => {
            process_get(
                &mut report,
                item,
                &local_path,
                &remote_path,
                sftp,
                rules,
                buffer,
                used_before,
            )
            .await
        }
    }

    report
}

#[allow(clippy::too_many_arguments)]
async fn process_put(
    report: &mut EntryReport,
    item: &TransferItem,
    local_path: &Path,
    remote_path: &str,
    sftp: &SftpSession,
    rules: &TransferRules,
    buffer: &mut [u8],
    used_before: u64,
) {
    let metadata = match tokio::fs::metadata(local_path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            let (code, message) = local_error("读取本机源文件元数据", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    if !metadata.is_file() {
        report.error_code = Some("invalid_path");
        report.message = Some(format!("本机源路径 {:?} 不是普通文件", local_path));
        return;
    }
    let source_bytes = metadata.len();

    let destination_exists = match sftp.symlink_metadata(remote_path).await {
        Ok(metadata) => Some(metadata),
        Err(error) if is_not_found(&error) => None,
        Err(error) => {
            let (code, message) = sftp_error("检查远端目标", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    if let Some(metadata) = &destination_exists {
        if metadata.is_dir() {
            report.error_code = Some("invalid_path");
            report.message = Some(format!("远端目标 {remote_path:?} 是目录"));
            return;
        }
        if !item.overwrite {
            report.error_code = Some("exists");
            report.message = Some(format!(
                "远端目标 {remote_path:?} 已存在；overwrite=false 不覆盖"
            ));
            return;
        }
    }

    let limit = match check_limits(report, source_bytes, rules, used_before) {
        Some(limit) => limit,
        None => return,
    };

    let mut local_file = match tokio::fs::File::open(local_path).await {
        Ok(file) => file,
        Err(error) => {
            let (code, message) = local_error("打开本机源文件", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };

    let flags = if item.overwrite {
        OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE
    } else {
        OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE
    };
    let mut remote_file = match sftp.open_with_flags(remote_path, flags).await {
        Ok(file) => file,
        Err(error) if !item.overwrite && destination_exists.is_none() && is_failure(&error) => {
            // EXCLUDE 与预检查之间被抢占：重新看一眼，确实存在就按 exists 报。
            match sftp.symlink_metadata(remote_path).await {
                Ok(_) => {
                    report.error_code = Some("exists");
                    report.message = Some(format!(
                        "远端目标 {remote_path:?} 已存在；overwrite=false 不覆盖"
                    ));
                }
                Err(_) => {
                    let (code, message) = sftp_error("打开远端目标", &error);
                    report.error_code = Some(code);
                    report.message = Some(message);
                }
            }
            return;
        }
        Err(error) => {
            let (code, message) = sftp_error("打开远端目标", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };

    let mut consumed = 0u64;
    let upload = stream_upload(
        &mut local_file,
        &mut remote_file,
        buffer,
        limit,
        &mut consumed,
    )
    .await;
    drop(remote_file);

    let (uploaded, local_hash) = match upload {
        Ok(result) => result,
        Err(error) => {
            let _ = sftp.remove_file(remote_path).await;
            report.consumed = consumed;
            let (code, message) = transfer_io_error(error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    report.bytes_local = Some(uploaded);
    report.consumed = uploaded;
    report.sha256_local = Some(local_hash);

    let remote_metadata = match sftp.metadata(remote_path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            let (code, message) = sftp_error("读取远端目标元数据", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    if remote_metadata.is_dir() {
        report.error_code = Some("invalid_path");
        report.message = Some(format!("远端目标 {remote_path:?} 变成目录"));
        return;
    }
    let remote_bytes = remote_metadata.size.unwrap_or(uploaded);
    report.bytes_remote = Some(remote_bytes);

    let remote_hash = match hash_remote_path(sftp, remote_path, buffer, limit).await {
        Ok((_, hash)) => hash,
        Err(error) => {
            let (code, message) = transfer_io_error(error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    report.sha256_remote = Some(remote_hash.clone());

    let bytes_match = uploaded == remote_bytes;
    report.bytes_match = Some(bytes_match);
    if bytes_match && report.sha256_local.as_deref() == Some(remote_hash.as_str()) {
        report.ok = true;
    } else {
        report.error_code = Some("hash_mismatch");
        report.message = Some(format!(
            "两端内容不一致：本机 {uploaded} 字节 sha256={}，远端 {remote_bytes} 字节 sha256={remote_hash}",
            report.sha256_local.as_deref().unwrap_or("?")
        ));
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_get(
    report: &mut EntryReport,
    item: &TransferItem,
    local_path: &Path,
    remote_path: &str,
    sftp: &SftpSession,
    rules: &TransferRules,
    buffer: &mut [u8],
    used_before: u64,
) {
    let remote_metadata = match sftp.metadata(remote_path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            let (code, message) = sftp_error("读取远端源文件元数据", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    if remote_metadata.is_dir() {
        report.error_code = Some("invalid_path");
        report.message = Some(format!("远端源路径 {remote_path:?} 是目录"));
        return;
    }
    let remote_bytes = match remote_metadata.size {
        Some(size) => size,
        None => {
            report.error_code = Some("remote_io");
            report.message = Some(format!("远端没有返回 {remote_path:?} 的文件大小"));
            return;
        }
    };

    let destination_exists = match tokio::fs::symlink_metadata(local_path).await {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            let (code, message) = local_error("检查本机目标", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    if let Some(metadata) = &destination_exists {
        if metadata.is_dir() {
            report.error_code = Some("invalid_path");
            report.message = Some(format!("本机目标 {:?} 是目录", local_path.display()));
            return;
        }
        if !item.overwrite {
            report.error_code = Some("exists");
            report.message = Some(format!(
                "本机目标 {:?} 已存在；overwrite=false 不覆盖",
                local_path.display()
            ));
            return;
        }
    }

    let limit = match check_limits(report, remote_bytes, rules, used_before) {
        Some(limit) => limit,
        None => return,
    };

    let mut remote_file = match sftp.open(remote_path).await {
        Ok(file) => file,
        Err(error) => {
            let (code, message) = sftp_error("打开远端源文件", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };

    let remote_hash = match hash_remote_file(&mut remote_file, buffer, limit).await {
        Ok((_, hash)) => hash,
        Err(error) => {
            let (code, message) = transfer_io_error(error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    report.sha256_remote = Some(remote_hash.clone());
    report.bytes_remote = Some(remote_bytes);

    if let Err(error) = remote_file.seek(SeekFrom::Start(0)).await {
        report.error_code = Some("remote_io");
        report.message = Some(format!("远端源文件回绕失败：{error}"));
        return;
    }

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true);
    if item.overwrite {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut local_file = match options.open(local_path).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists && !item.overwrite => {
            report.error_code = Some("exists");
            report.message = Some(format!(
                "本机目标 {:?} 已存在；overwrite=false 不覆盖",
                local_path.display()
            ));
            return;
        }
        Err(error) => {
            let (code, message) = local_error("打开本机目标", &error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };

    let mut consumed = 0u64;
    let download = stream_download(
        &mut remote_file,
        &mut local_file,
        buffer,
        limit,
        &mut consumed,
    )
    .await;
    drop(remote_file);
    let (downloaded, local_hash) = match download {
        Ok(result) => result,
        Err(error) => {
            drop(local_file);
            let _ = tokio::fs::remove_file(local_path).await;
            report.consumed = consumed;
            let (code, message) = transfer_io_error(error);
            report.error_code = Some(code);
            report.message = Some(message);
            return;
        }
    };
    report.bytes_local = Some(downloaded);
    report.consumed = downloaded;
    report.sha256_local = Some(local_hash);

    let bytes_match = downloaded == remote_bytes;
    report.bytes_match = Some(bytes_match);
    if bytes_match && report.sha256_local.as_deref() == Some(remote_hash.as_str()) {
        report.ok = true;
    } else {
        report.error_code = Some("hash_mismatch");
        report.message = Some(format!(
            "两端内容不一致：本机 {downloaded} 字节 sha256={}，远端 {remote_bytes} 字节 sha256={remote_hash}",
            report.sha256_local.as_deref().unwrap_or("?")
        ));
    }
}

/// 预检查大小上限，返回本次条目可用的字节预算。
fn check_limits(
    report: &mut EntryReport,
    source_bytes: u64,
    rules: &TransferRules,
    used_before: u64,
) -> Option<u64> {
    if source_bytes > rules.max_entry_bytes {
        report.error_code = Some("too_large");
        report.message = Some(format!(
            "文件实际大小 {source_bytes} 字节，超过单条目上限 {} 字节",
            rules.max_entry_bytes
        ));
        return None;
    }
    let remaining = rules.max_total_bytes.saturating_sub(used_before);
    if source_bytes > remaining {
        report.error_code = Some("too_large");
        report.message = Some(format!(
            "文件实际大小 {source_bytes} 字节；此前已传输 {used_before} 字节，本次调用总上限 {} 字节，剩余 {remaining} 字节",
            rules.max_total_bytes
        ));
        return None;
    }
    Some(source_bytes.min(rules.max_entry_bytes).min(remaining))
}

/// 本机 → 远端：边读边算本机 sha256，写失败/超限即中止。
async fn stream_upload(
    local: &mut tokio::fs::File,
    remote: &mut SftpFile,
    buffer: &mut [u8],
    limit: u64,
    consumed: &mut u64,
) -> Result<(u64, String), TransferIoError> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let read = local
            .read(buffer)
            .await
            .map_err(|error| TransferIoError::Local(format!("读取本机源文件失败：{error}")))?;
        if read == 0 {
            break;
        }
        let next = total.saturating_add(read as u64);
        if next > limit {
            return Err(TransferIoError::TooLarge { bytes: next, limit });
        }
        hasher.update(&buffer[..read]);
        remote
            .write_all(&buffer[..read])
            .await
            .map_err(|error| TransferIoError::Remote(format!("写入远端目标失败：{error}")))?;
        total = next;
        *consumed = total;
    }
    remote
        .shutdown()
        .await
        .map_err(|error| TransferIoError::Remote(format!("关闭远端目标失败：{error}")))?;
    Ok((total, sha256_hex(hasher)))
}

/// 远端 → 本机：先由调用方算好远端 sha256 并回绕，这里边读边写边算本机 sha256。
async fn stream_download(
    remote: &mut SftpFile,
    local: &mut tokio::fs::File,
    buffer: &mut [u8],
    limit: u64,
    consumed: &mut u64,
) -> Result<(u64, String), TransferIoError> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let read = remote
            .read(buffer)
            .await
            .map_err(|error| TransferIoError::Remote(format!("读取远端源文件失败：{error}")))?;
        if read == 0 {
            break;
        }
        let next = total.saturating_add(read as u64);
        if next > limit {
            return Err(TransferIoError::TooLarge { bytes: next, limit });
        }
        hasher.update(&buffer[..read]);
        local
            .write_all(&buffer[..read])
            .await
            .map_err(|error| TransferIoError::Local(format!("写入本机目标失败：{error}")))?;
        total = next;
        *consumed = total;
    }
    local
        .flush()
        .await
        .map_err(|error| TransferIoError::Local(format!("刷新本机目标失败：{error}")))?;
    Ok((total, sha256_hex(hasher)))
}

async fn hash_remote_path(
    sftp: &SftpSession,
    path: &str,
    buffer: &mut [u8],
    limit: u64,
) -> Result<(u64, String), TransferIoError> {
    let mut file = sftp
        .open(path)
        .await
        .map_err(|error| TransferIoError::Remote(format!("读取远端文件失败：{error}")))?;
    hash_remote_file(&mut file, buffer, limit).await
}

async fn hash_remote_file(
    file: &mut SftpFile,
    buffer: &mut [u8],
    limit: u64,
) -> Result<(u64, String), TransferIoError> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let read = file
            .read(buffer)
            .await
            .map_err(|error| TransferIoError::Remote(format!("读取远端文件失败：{error}")))?;
        if read == 0 {
            break;
        }
        let next = total.saturating_add(read as u64);
        if next > limit {
            return Err(TransferIoError::TooLarge { bytes: next, limit });
        }
        hasher.update(&buffer[..read]);
        total = next;
    }
    Ok((total, sha256_hex(hasher)))
}

enum TransferIoError {
    Local(String),
    Remote(String),
    TooLarge { bytes: u64, limit: u64 },
}

fn transfer_io_error(error: TransferIoError) -> (&'static str, String) {
    match error {
        TransferIoError::Local(message) => ("local_io", message),
        TransferIoError::Remote(message) => ("remote_io", message),
        TransferIoError::TooLarge { bytes, limit } => (
            "too_large",
            format!("传输中止：已读入 {bytes} 字节，超过本次可用上限 {limit} 字节"),
        ),
    }
}

fn local_error(action: &str, error: &std::io::Error) -> (&'static str, String) {
    let code = match error.kind() {
        ErrorKind::NotFound => "not_found",
        ErrorKind::PermissionDenied => "permission_denied",
        _ => "local_io",
    };
    (code, format!("{action}失败：{error}"))
}

fn sftp_error(action: &str, error: &SftpError) -> (&'static str, String) {
    let code = match error {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => "not_found",
            StatusCode::PermissionDenied => "permission_denied",
            _ => "remote_io",
        },
        SftpError::Timeout => "timeout",
        _ => "remote_io",
    };
    (code, format!("{action}失败：{error}"))
}

fn is_not_found(error: &SftpError) -> bool {
    matches!(
        error,
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile
    )
}

fn is_failure(error: &SftpError) -> bool {
    matches!(
        error,
        SftpError::Status(status)
            if matches!(
                status.status_code,
                StatusCode::Failure | StatusCode::PermissionDenied
            )
    )
}

fn sha256_hex(hasher: Sha256) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn normalize_remote_path(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("远端路径不能为空".to_string());
    }
    if raw.contains('\0') {
        return Err("远端路径不能包含 NUL 字节".to_string());
    }
    if !raw.starts_with('/') {
        return Err(format!(
            "远端路径 {raw:?} 必须是绝对 POSIX 路径（以 / 开头）"
        ));
    }
    Ok(policy::normalize_path(raw))
}

fn normalize_local_path(raw: &str) -> Result<(PathBuf, String), String> {
    if raw.trim().is_empty() {
        return Err("本机路径不能为空".to_string());
    }
    if raw.contains('\0') {
        return Err("本机路径不能包含 NUL 字节".to_string());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!("本机路径 {raw:?} 必须是绝对路径"));
    }
    let normalized =
        lexical_absolute(path).ok_or_else(|| format!("本机路径 {raw:?} 无法规范化为绝对路径"))?;
    let text = local_path_text(&normalized);
    Ok((normalized, text))
}

/// 词法规范化绝对路径：折叠 `.` 与 `..`，不访问文件系统、不解析符号链接。
fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => {
                normalized.push(std::path::MAIN_SEPARATOR.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized.is_absolute().then_some(normalized)
}

/// 沙箱比较用的本机路径文本：统一 `/`，Windows 忽略大小写并去掉尾部 `/`。
fn local_path_text(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    text.make_ascii_lowercase();
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    text
}

fn within_local_sandbox(path: &str, sandbox: &[String]) -> bool {
    sandbox.iter().any(|root| {
        path == root
            || path
                .strip_prefix(root.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_is_a_valid_batch_request() {
        let request = TransferParams(example_request())
            .into_request()
            .expect("示例应能直接作为参数使用");
        assert_eq!(request.host, "bridge@127.0.0.1:2222");
        assert_eq!(request.entries.len(), 2);
        assert!(matches!(request.entries[0].op, TransferOp::Put));
        assert!(!request.entries[0].overwrite);
        assert!(matches!(request.entries[1].op, TransferOp::Get));
    }

    #[test]
    fn flat_shape_is_accepted_and_batch_wins_over_flat_fields() {
        let request = TransferParams(json!({
            "host": "example",
            "op": "put",
            "local": "/tmp/a",
            "remote": "/tmp/b",
            "overwrite": true,
        }))
        .into_request()
        .expect("扁平形应被接受");
        assert_eq!(request.entries.len(), 1);
        assert!(request.entries[0].overwrite);

        let error = TransferParams(json!({
            "host": "example",
            "entries": [{"op": "put", "local": "/tmp/a", "remote": "/tmp/b"}],
            "op": "put",
            "local": "/tmp/c",
            "remote": "/tmp/d",
        }))
        .into_request()
        .expect_err("两种形状混用必须被拒绝");
        assert_eq!(error.code(), "bad_input");
        assert!(matches!(error, ToolError::BadInputExample { .. }));

        // 顶层 overwrite 是条目缺省值；条目级 false 可以覆盖它。
        let request = TransferParams(json!({
            "host": "example",
            "overwrite": true,
            "entries": [
                {"op": "put", "local": "/tmp/a", "remote": "/tmp/b"},
                {"op": "get", "local": "/tmp/c", "remote": "/tmp/d", "overwrite": false},
            ],
        }))
        .into_request()
        .expect("顶层 overwrite 应可被条目继承");
        assert!(request.entries[0].overwrite);
        assert!(!request.entries[1].overwrite);
    }

    #[test]
    fn bad_shape_carries_example_and_entry_limits_are_enforced() {
        let error = TransferParams(json!({ "host": "example" }))
            .into_request()
            .expect_err("缺少条目形状必须被拒绝");
        let payload = error.payload();
        assert_eq!(
            payload.get("code").and_then(Value::as_str),
            Some("bad_input")
        );
        assert!(
            payload
                .get("example")
                .and_then(|example| example.get("entries"))
                .and_then(Value::as_array)
                .is_some_and(|entries| !entries.is_empty()),
            "错误体应附完整示例：{payload}"
        );

        let entries: Vec<Value> = (0..=MAX_ENTRIES)
            .map(|index| {
                json!({
                    "op": "put",
                    "local": format!("/tmp/a{index}"),
                    "remote": format!("/tmp/b{index}")
                })
            })
            .collect();
        let error = TransferParams(json!({ "host": "example", "entries": entries }))
            .into_request()
            .expect_err("超过条目上限必须被拒绝");
        assert_eq!(error.code(), "bad_input");
    }

    #[test]
    fn local_sandbox_is_component_aware() {
        let root_path = std::env::temp_dir().join("ssh-bridge-sandbox-test");
        let normalized = lexical_absolute(&root_path).expect("临时目录应是绝对路径");
        let root = local_path_text(&normalized);
        assert!(within_local_sandbox(&root, std::slice::from_ref(&root)));
        assert!(within_local_sandbox(
            &format!("{root}/nested/file"),
            std::slice::from_ref(&root)
        ));
        assert!(!within_local_sandbox(
            &format!("{root}-evil/file"),
            std::slice::from_ref(&root)
        ));
    }
}
