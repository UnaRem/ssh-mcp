//! 常驻 SSH 桥的库入口：配置解析、host key 存储、连接池与 MCP 工具面。
//!
//! 二进制入口只负责命令行参数；真正的行为都在这些模块里，测试也经由同一组类型。

pub mod audit;
pub mod bridge;
pub mod cdp;
pub mod check;
pub mod config;
pub mod credentials;
pub mod error;
pub mod host_status;
pub mod known_hosts;
pub mod maintenance;
pub mod policy;
mod screen;
pub mod scrollback;
pub mod ssh;
pub mod terminal;
pub mod transfer;
pub mod update;
pub mod web;
