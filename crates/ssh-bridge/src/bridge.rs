//! MCP 工具面：标准输入输出上的 JSON-RPC 服务，当前只注册 `terminal_exec`。

use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::transport::stdio;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{SshConfig, default_config_path};
use crate::error::ToolError;
use crate::known_hosts::{HostKeyPolicy, default_path};
use crate::ssh::{MAX_TIMEOUT_MS, SshPool};

/// `terminal_exec` 的参数。`deny_unknown_fields` 让未知字段在进入 handler 前就被拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("additionalProperties" = false))]
struct TerminalExecParams {
    /// ~/.ssh/config 里的 Host 别名，或 user@host:port 形式的直接目标。
    host: String,
    /// 原样交给远端 `bash -lc` 的命令。
    command: String,
    /// 等待上限（毫秒）。默认 5000，传更大值会被截断并在结果里回报。
    #[schemars(range(min = 1))]
    timeout_ms: Option<u64>,
}

#[derive(Clone)]
struct SshBridge {
    pool: SshPool,
    config: Arc<SshConfig>,
}

#[tool_router]
impl SshBridge {
    #[tool(
        name = "terminal_exec",
        description = "在 ~/.ssh/config 的主机上执行一条命令并返回可判定结果。host 可为别名或 user@host:port；command 原样交给远端 bash -lc；timeout_ms 默认与上限均为 5000，超出只截断并回报。stdout 与 stderr 分开，退出码、超时、截断都是数据而非工具错误。超时只表示桥停止等待，不表示命令已终止。Keywords: ssh, exec, terminal, host, timeout"
    )]
    async fn terminal_exec(
        &self,
        Parameters(params): Parameters<TerminalExecParams>,
    ) -> Result<CallToolResult, CallToolResult> {
        match self.execute(params).await {
            Ok(value) => Ok(structured_ok(value)),
            Err(error) => Err(structured_error(&error)),
        }
    }
}

impl SshBridge {
    fn new(host_key_policy: HostKeyPolicy) -> Self {
        let config_path = default_config_path();
        let config = match SshConfig::load(&config_path) {
            Ok(config) => config,
            Err(error) => {
                eprintln!(
                    "无法读取 SSH 配置 {}：{error}；按空配置继续",
                    config_path.display()
                );
                SshConfig::default()
            }
        };
        Self {
            pool: SshPool::new(host_key_policy, default_path()),
            config: Arc::new(config),
        }
    }

    async fn execute(&self, params: TerminalExecParams) -> Result<Value, ToolError> {
        if params.command.trim().is_empty() {
            return Err(ToolError::BadInput("command 不能为空".to_string()));
        }
        let requested = params.timeout_ms.unwrap_or(MAX_TIMEOUT_MS);
        if requested == 0 {
            return Err(ToolError::BadInput(
                "timeout_ms 必须大于 0；默认与上限均为 5000".to_string(),
            ));
        }
        let effective = requested.min(MAX_TIMEOUT_MS);
        let timeout_capped = requested > MAX_TIMEOUT_MS;

        let target = self.config.resolve(&params.host)?;
        let (outcome, connection) = self
            .pool
            .exec(&target, &params.command, Duration::from_millis(effective))
            .await?;

        let truncated = outcome.stdout.truncated || outcome.stderr.truncated;
        Ok(json!({
            "ok": true,
            "terminal": "main",
            "state": "IDLE",
            // 一次性 exec 没有可续用的 shell；pwd 是远端承载 exec 的 shell 的当前目录，
            // 不是命令内部 cd 之后的位置。
            "pwd": outcome.pwd,
            "last_exit_code": outcome.exit_code,
            "stdout": outcome.stdout.text,
            "stderr": outcome.stderr.text,
            "stdout_bytes": outcome.stdout.bytes,
            "stderr_bytes": outcome.stderr.bytes,
            "truncated": truncated,
            "timed_out": outcome.timed_out,
            "timeout_ms": effective,
            "timeout_ms_requested": requested,
            "timeout_capped": timeout_capped,
            "connection": connection.as_str(),
            "duration_ms": outcome.duration_ms as u64,
        }))
    }
}

#[tool_handler(
    name = "ssh-bridge",
    instructions = "对 ~/.ssh/config 中的主机执行命令；命令失败、超时与截断都以结果字段表达。"
)]
impl ServerHandler for SshBridge {}

fn structured_ok(value: Value) -> CallToolResult {
    CallToolResult::structured(value)
}

fn structured_error(error: &ToolError) -> CallToolResult {
    CallToolResult::structured_error(error.payload())
}

/// 以 stdio 启动 MCP 服务，直到客户端关闭连接。
pub async fn serve_stdio(host_key_policy: HostKeyPolicy) -> Result<(), String> {
    let service = SshBridge::new(host_key_policy)
        .serve(stdio())
        .await
        .map_err(|error| format!("MCP 启动失败：{error}"))?;
    service
        .waiting()
        .await
        .map_err(|error| format!("MCP 运行失败：{error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_name_and_parameters_are_locked() {
        let tools = SshBridge::tool_router().list_all();
        assert_eq!(tools.len(), 1, "当前只暴露一个工具");
        let tool = &tools[0];
        assert_eq!(tool.name.as_ref(), "terminal_exec");

        let schema = &tool.input_schema;
        let properties = schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("参数 schema 应有 properties");
        let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["command", "host", "timeout_ms"]);

        let mut required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .expect("参数 schema 应有 required")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        required.sort_unstable();
        assert_eq!(required, ["command", "host"]);

        assert_eq!(
            schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "未知参数必须在 schema 层被拒绝"
        );
    }

    #[test]
    fn unknown_parameter_is_rejected_before_execution() {
        let error = serde_json::from_value::<TerminalExecParams>(json!({
            "host": "example",
            "command": "true",
            "timeout_ms": 100,
            "unexpected": true,
        }))
        .expect_err("未知参数必须反序列化失败");
        assert!(
            error.to_string().contains("unknown field"),
            "错误应明确指出未知字段：{error}"
        );
    }
}
