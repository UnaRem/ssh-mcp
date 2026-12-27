//! 常驻 SSH 桥的可执行入口：无参数时以 stdio 起 MCP 服务；
//! `--version` 只打印版本，`--check-config` 只读校验本机配置，`update` 更新当前二进制，
//! `gc` 执行运行产物清理与旧布局迁移。

use std::process::ExitCode;
use std::str::FromStr;

use ssh_bridge::known_hosts::HostKeyPolicy;

const USAGE: &str = "用法: ssh-bridge [--version] [--check-config] [--host-key tofu|strict]
       ssh-bridge update
       ssh-bridge gc [--dry-run] [--audit-dir <dir>]

无参数时以 stdio 起 MCP 服务。--check-config 只加载并校验本机配置（策略、审计、落盘、
Web、凭据与 ~/.ssh/config），不连远端、不起 Web、不进 MCP；有错误时以非零退出码结束。
host key 默认 tofu（首次记录），strict 只接受已记录指纹。
update 从 GitHub Releases 下载当前平台最新发布包并替换当前可执行文件，需重启 MCP 进程生效。
gc 清理默认审计目录中的过期生成审计文件与更新器瞬态文件，并迁移旧布局；--dry-run 只预览。";

const GC_USAGE: &str = "用法: ssh-bridge gc [--dry-run] [--audit-dir <dir>]

默认执行与 MCP 启动相同的维护：迁移旧审计/旧配置、清理默认审计目录中超过
[audit] retention_days / max_total_bytes 的生成文件、清理更新器瞬态文件。
--dry-run 只报告计划动作，不创建目录、不移动或删除文件。
--audit-dir <dir> 只处理指定审计目录中的生成审计文件，不执行默认状态迁移。
单个文件被占用或无权限时跳过并在摘要中列出，不影响其他项。";

const UPDATE_USAGE: &str = "用法: ssh-bridge update

从 GitHub Releases 下载当前平台（windows-x64 / linux-x64）的最新发布包，
校验 SHA-256 与 `--version` 后替换当前可执行文件。只替换二进制，不修改配置、
凭据与 known_hosts，也不会重启正在运行的 MCP 进程；更新后需重启 MCP 客户端/agent。
直连 GitHub 失败时自动按顺序尝试内置公共 GitHub 加速镜像。
可用 SSH_BRIDGE_UPDATE_BASE_URL 覆盖发布通道（HTTPS 镜像或回环 HTTP，测试用；覆盖时只尝试该地址）。
下载自动使用 HTTPS_PROXY / HTTP_PROXY / ALL_PROXY / NO_PROXY 环境变量（NO_PROXY 按发布入口主机匹配），
未配置时在 Windows 读取系统代理；回环地址始终直连。";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("update") {
        args.remove(0);
        return update_command(&args);
    }
    if args.first().map(String::as_str) == Some("gc") {
        args.remove(0);
        return gc_command(&args);
    }
    let command = match parse_args(args.into_iter()) {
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

fn gc_command(args: &[String]) -> ExitCode {
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        println!("{GC_USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut dry_run = false;
    let mut audit_dir: Option<std::path::PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--dry-run" => {
                if dry_run {
                    eprintln!("gc 参数重复：--dry-run\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                }
                dry_run = true;
            }
            "--audit-dir" => {
                if audit_dir.is_some() {
                    eprintln!("gc 参数重复：--audit-dir\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                }
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("gc 缺少 --audit-dir 的目录值\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                };
                if value.is_empty() || value.starts_with("--") {
                    eprintln!("gc 缺少 --audit-dir 的目录值\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                }
                audit_dir = Some(std::path::PathBuf::from(value));
            }
            other if other.starts_with("--audit-dir=") => {
                if audit_dir.is_some() {
                    eprintln!("gc 参数重复：--audit-dir\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                }
                let value = &other["--audit-dir=".len()..];
                if value.is_empty() {
                    eprintln!("gc 的 --audit-dir 不能为空\n\n{GC_USAGE}");
                    return ExitCode::from(2);
                }
                audit_dir = Some(std::path::PathBuf::from(value));
            }
            "--help" | "-h" => {
                eprintln!("gc 的 --help 只能单独使用\n\n{GC_USAGE}");
                return ExitCode::from(2);
            }
            other => {
                eprintln!("gc 未知参数：{other}\n\n{GC_USAGE}");
                return ExitCode::from(2);
            }
        }
        index += 1;
    }

    let policy_path = ssh_bridge::policy::default_config_path();
    let policy = match ssh_bridge::policy::PolicyConfig::load(&policy_path) {
        Ok(policy) => policy,
        Err(error) => {
            eprintln!("清理失败：策略配置无法加载：{error}");
            return ExitCode::FAILURE;
        }
    };
    let options = ssh_bridge::maintenance::GcOptions { dry_run, audit_dir };
    match ssh_bridge::maintenance::gc_for_current(policy.audit(), &options) {
        Ok(report) => {
            print!("{}", report.render_gc());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("清理失败：{error}");
            ExitCode::FAILURE
        }
    }
}

fn update_command(args: &[String]) -> ExitCode {
    if args.is_empty() {
        return match ssh_bridge::update::update_current() {
            Ok(report) => {
                for warning in &report.warnings {
                    eprintln!("警告：{warning}");
                }
                println!("{}", report.outcome.describe());
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("更新失败：{error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        println!("{UPDATE_USAGE}");
        return ExitCode::SUCCESS;
    }
    eprintln!("update 不接受参数：{}\n\n{UPDATE_USAGE}", args.join(" "));
    ExitCode::from(2)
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
