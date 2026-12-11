//! 常驻 SSH 桥。MCP 以 stdio 挂载；Web 观察页默认只监听回环地址。

use std::process::ExitCode;

const USAGE: &str = "用法: ssh-bridge [--version]

常驻 SSH 桥：MCP 以 stdio 挂载，Web 观察页默认监听 127.0.0.1:9527。";

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--version") | Some("-V") => {
            println!("ssh-bridge {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("未知参数：{other}\n\n{USAGE}");
            ExitCode::from(2)
        }
        None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
    }
}
