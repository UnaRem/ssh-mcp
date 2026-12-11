//! 常驻 SSH 桥的可执行入口：无参数时以 stdio 起 MCP 服务；
//! `--version` 只打印版本，`--check-config` 只读校验本机配置。

use std::process::ExitCode;
use std::str::FromStr;

use ssh_bridge::known_hosts::HostKeyPolicy;

const USAGE: &str = "用法: ssh-bridge [--version] [--check-config] [--host-key tofu|strict]

无参数时以 stdio 起 MCP 服务。--check-config 只加载并校验本机配置（策略、审计、落盘、
Web、凭据与 ~/.ssh/config），不连远端、不起 Web、不进 MCP；有错误时以非零退出码结束。
host key 默认 tofu（首次记录），strict 只接受已记录指纹。";

fn main() -> ExitCode {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(Some(command)) => command,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match command {
        Command::CheckConfig => check_config(),
        Command::Serve(options) => serve(options.host_key_policy),
    }
}

/// 无参数路径：以 stdio 起 MCP 服务（Web 观察页由库内部启动）。
fn serve(host_key_policy: HostKeyPolicy) -> ExitCode {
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

    match runtime.block_on(ssh_bridge::bridge::serve_stdio(host_key_policy)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// `--check-config`：完整报告写 stdout（可解析），错误项与结论再写一份到 stderr。
fn check_config() -> ExitCode {
    let report = ssh_bridge::check::run();
    print!("{}", report.render());
    if report.ok() {
        ExitCode::SUCCESS
    } else {
        eprint!("{}", report.failure_text());
        ExitCode::FAILURE
    }
}

enum Command {
    Serve(Options),
    CheckConfig,
}

struct Options {
    host_key_policy: HostKeyPolicy,
}

/// 返回 `Ok(None)` 表示已处理完（例如打印版本），不需要启动服务。
fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<Command>, String> {
    let mut host_key_policy = HostKeyPolicy::Tofu;
    let mut check_config = false;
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
            "--check-config" => check_config = true,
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
    if check_config {
        Ok(Some(Command::CheckConfig))
    } else {
        Ok(Some(Command::Serve(Options { host_key_policy })))
    }
}
