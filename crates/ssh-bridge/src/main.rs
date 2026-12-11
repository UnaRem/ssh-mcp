//! 常驻 SSH 桥的可执行入口：无参数时以 stdio 起 MCP 服务，`--version` 只打印版本。

use std::process::ExitCode;
use std::str::FromStr;

use ssh_bridge::known_hosts::HostKeyPolicy;

const USAGE: &str = "用法: ssh-bridge [--version] [--host-key tofu|strict]

无参数时以 stdio 起 MCP 服务。host key 默认 tofu（首次记录），strict 只接受已记录指纹。";

fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法创建异步运行时：{error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(ssh_bridge::bridge::serve_stdio(options.host_key_policy)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

struct Options {
    host_key_policy: HostKeyPolicy,
}

/// 返回 `Ok(None)` 表示已处理完（例如打印版本），不需要启动服务。
fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut host_key_policy = HostKeyPolicy::Tofu;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("ssh-bridge {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "--host-key" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--host-key 需要一个值：tofu 或 strict".to_string())?;
                host_key_policy = HostKeyPolicy::from_str(&value)?;
            }
            other if other.starts_with("--host-key=") => {
                let value = &other["--host-key=".len()..];
                host_key_policy = HostKeyPolicy::from_str(value)?;
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(Some(Options { host_key_policy }))
}
