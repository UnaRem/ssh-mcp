//! `--version` 与 `--check-config` 的进程级契约：真实二进制、隔离的配置路径。
//!
//! 每个用例把全部 `SSH_BRIDGE_*` 覆盖指向自己的临时目录，既不读开发机的
//! `~/.ssh_bridge`，也不会在 home 里留下审计或落盘文件。

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ssh-bridge-cli-{}-{}-{}",
            label,
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试临时目录");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, content).expect("写入测试配置");
        path
    }

    /// 启动一个隔离的桥进程：所有可覆盖路径都落在本次临时目录里。
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ssh-bridge"));
        // 先清掉宿主环境里的覆盖项，避免开发机的真实配置混进来。
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("SSH_BRIDGE_") {
                command.env_remove(key);
            }
        }
        command
            .env("SSH_BRIDGE_SSH_CONFIG", self.path("ssh_config"))
            .env("SSH_BRIDGE_CONFIG", self.path("policy.toml"))
            .env("SSH_BRIDGE_AUDIT", self.path("audit.jsonl"))
            .env("SSH_BRIDGE_SCROLLBACK_DIR", self.path("scrollback"))
            .env("SSH_BRIDGE_LOCAL_CONFIG", self.path("credentials.toml"))
            // 0 让 Web 段始终有合法端口，但不真的绑定（--check-config 不监听）。
            .env("SSH_BRIDGE_WEB_PORT", "0");
        command
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .output()
        .expect("运行 ssh-bridge 子进程")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// 版本号唯一来源：workspace Cargo.toml 的 `[workspace.package] version`。
fn workspace_version() -> String {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("Cargo.toml");
    let content = std::fs::read_to_string(&manifest).expect("读取 workspace Cargo.toml");
    let parsed: toml::Value = toml::from_str(&content).expect("解析 workspace Cargo.toml");
    parsed["workspace"]["package"]["version"]
        .as_str()
        .expect("workspace.package.version 应是字符串")
        .to_string()
}

#[test]
fn version_matches_workspace_manifest() {
    let sandbox = Sandbox::new("version");
    let output = run(&sandbox, &["--version"]);
    assert!(output.status.success(), "stderr={}", stderr_of(&output));
    let expected = workspace_version();
    assert_eq!(
        expected,
        env!("CARGO_PKG_VERSION"),
        "编译进二进制的版本必须等于 workspace.package.version"
    );
    assert_eq!(stdout_of(&output).trim(), format!("ssh-bridge {expected}"));
    assert!(stderr_of(&output).is_empty());
}

#[test]
fn check_config_passes_with_empty_config_and_writes_nothing() {
    let sandbox = Sandbox::new("check-ok");
    sandbox.write("policy.toml", "");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.is_empty(), "成功时 stderr 应保持安静：{stderr}");
    assert!(
        stdout.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))),
        "首行应是版本：{stdout}"
    );
    for area in [
        "ssh-config",
        "policy",
        "audit",
        "scrollback",
        "web",
        "credentials",
    ] {
        assert!(
            stdout
                .lines()
                .any(|line| line.starts_with("[ok]") && line.contains(area)),
            "缺少 {area} 的检查结论：{stdout}"
        );
    }
    assert!(
        stdout.contains("result: ok errors=0 warnings=0"),
        "末行应是可解析的结论：{stdout}"
    );
    assert!(
        stdout.contains("retention_days=30") && stdout.contains("max_total_bytes=52428800"),
        "自检应展示审计保留策略：{stdout}"
    );
    // 只读：不启动观察页、不写审计、不建落盘目录。
    assert!(!sandbox.path("audit.jsonl").exists(), "自检不能写审计文件");
    assert!(!sandbox.path("scrollback").exists(), "自检不能创建落盘目录");
}

fn run_with_home(sandbox: &Sandbox, home: &Path, args: &[&str]) -> Output {
    let mut command = sandbox.command();
    command.env_remove("SSH_BRIDGE_AUDIT").env("HOME", home);
    command
        .args(args)
        .output()
        .expect("运行隔离 home 的 ssh-bridge 子进程")
}

fn set_old_mtime(path: &Path, seconds_ago: u64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("打开待设置时间文件");
    let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
    file.set_modified(modified).expect("设置旧修改时间");
}

#[test]
fn gc_help_and_argument_errors_are_explicit() {
    let sandbox = Sandbox::new("gc-args");
    let help = run(&sandbox, &["gc", "--help"]);
    assert!(help.status.success(), "stderr={}", stderr_of(&help));
    assert!(stdout_of(&help).contains("用法: ssh-bridge gc"));
    assert!(stderr_of(&help).is_empty());

    for args in [
        vec!["gc", "--bogus"],
        vec!["gc", "--audit-dir"],
        vec!["gc", "--dry-run", "--dry-run"],
        vec!["gc", "--audit-dir", "a", "--audit-dir", "b"],
    ] {
        let output = run(&sandbox, &args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args={args:?} stdout={}\nstderr={}",
            stdout_of(&output),
            stderr_of(&output)
        );
        assert!(!stderr_of(&output).is_empty(), "args={args:?}");
    }

    let missing = run(
        &sandbox,
        &[
            "gc",
            "--audit-dir",
            sandbox.path("no-such-dir").to_str().unwrap(),
        ],
    );
    assert!(!missing.status.success());
    assert!(
        stderr_of(&missing).contains("清理失败") && stderr_of(&missing).contains("不可用"),
        "stderr={}",
        stderr_of(&missing)
    );
}

#[test]
fn gc_rejects_invalid_policy_config_before_touching_files() {
    let sandbox = Sandbox::new("gc-bad-policy");
    sandbox.write("policy.toml", "[audit]\nretention_days = 4000\n");
    let dir = sandbox.path("audit-dir");
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("audit-123.jsonl");
    std::fs::write(&old, b"old").unwrap();
    set_old_mtime(&old, 40 * 86_400);
    let output = run(&sandbox, &["gc", "--audit-dir", dir.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr_of(&output).contains("策略配置无法加载")
            && stderr_of(&output).contains("retention_days"),
        "stderr={}",
        stderr_of(&output)
    );
    assert!(old.exists(), "非法策略不应清理任何文件");
}

#[test]
fn gc_audit_dir_dry_run_then_prunes_only_generated_old_files() {
    let sandbox = Sandbox::new("gc-audit-dir");
    sandbox.write(
        "policy.toml",
        "[audit]\nretention_days = 30\nmax_total_bytes = 0\n",
    );
    let dir = sandbox.path("custom-audit");
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("audit-123.jsonl");
    let rotated_old = dir.join("audit-456.jsonl.1");
    let recent = dir.join("audit-789.jsonl");
    let unrelated = dir.join("notes.txt");
    std::fs::write(&old, b"old").unwrap();
    std::fs::write(&rotated_old, b"old rotated").unwrap();
    std::fs::write(&recent, b"recent").unwrap();
    std::fs::write(&unrelated, b"keep").unwrap();
    set_old_mtime(&old, 40 * 86_400);
    set_old_mtime(&rotated_old, 40 * 86_400);

    let dry = run(
        &sandbox,
        &["gc", "--dry-run", "--audit-dir", dir.to_str().unwrap()],
    );
    let dry_out = stdout_of(&dry);
    assert!(dry.status.success(), "stderr={}", stderr_of(&dry));
    assert!(dry_out.contains("dry-run"));
    assert!(dry_out.contains("计划删除审计文件: 2 个"));
    assert!(dry_out.contains("audit-123.jsonl"));
    assert!(dry_out.contains("audit-456.jsonl.1"));
    assert!(old.exists() && rotated_old.exists(), "dry-run 不得删除文件");

    let apply = run(&sandbox, &["gc", "--audit-dir", dir.to_str().unwrap()]);
    let apply_out = stdout_of(&apply);
    assert!(apply.status.success(), "stderr={}", stderr_of(&apply));
    assert!(apply_out.contains("删除审计文件: 2 个"), "{apply_out}");
    assert!(!old.exists());
    assert!(!rotated_old.exists());
    assert!(recent.exists(), "未过期文件应保留");
    assert!(unrelated.exists(), "非生成文件不得触碰");
}

#[test]
fn gc_default_migrates_legacy_audit_and_archives_single_file() {
    let sandbox = Sandbox::new("gc-default-migrate");
    let home = sandbox.path("home");
    let state_root = home.join(".ssh_bridge");
    std::fs::create_dir_all(&state_root).unwrap();
    let legacy_root_audit = state_root.join("audit-321.jsonl");
    let legacy_single = state_root.join("audit.jsonl");
    std::fs::write(&legacy_root_audit, b"legacy process audit\n").unwrap();
    std::fs::write(&legacy_single, b"legacy single audit\n").unwrap();

    let dry = run_with_home(&sandbox, &home, &["gc", "--dry-run"]);
    let dry_out = stdout_of(&dry);
    assert!(dry.status.success(), "stderr={}", stderr_of(&dry));
    assert!(dry_out.contains("迁移: 2 个"), "{dry_out}");
    assert!(legacy_root_audit.exists(), "dry-run 不应移动旧审计");
    assert!(legacy_single.exists(), "dry-run 不应移动旧单文件");

    let apply = run_with_home(&sandbox, &home, &["gc"]);
    let apply_out = stdout_of(&apply);
    assert!(apply.status.success(), "stderr={}", stderr_of(&apply));
    assert!(apply_out.contains("清理完成"), "{apply_out}");
    assert!(!legacy_root_audit.exists());
    assert!(!legacy_single.exists());
    assert!(state_root.join("audit").join("audit-321.jsonl").exists());
    assert!(state_root.join("legacy").join("audit.jsonl").exists());
}

#[test]
fn serve_startup_migrates_legacy_state_before_mcp_session() {
    let sandbox = Sandbox::new("serve-startup-migrate");
    let home = sandbox.path("home");
    let state_root = home.join(".ssh_bridge");
    std::fs::create_dir_all(&state_root).unwrap();
    std::fs::write(state_root.join("audit-44.jsonl"), b"legacy\n").unwrap();
    std::fs::write(state_root.join("audit.jsonl"), b"single\n").unwrap();

    let mut command = sandbox.command();
    command
        .env_remove("SSH_BRIDGE_AUDIT")
        .env("HOME", &home)
        .env("SSH_BRIDGE_WEB_PORT", "0")
        .stdin(Stdio::null());
    let output = command.output().expect("启动 serve 子进程");
    assert!(
        !stderr_of(&output).contains("维护警告"),
        "迁移不应产生警告：{}",
        stderr_of(&output)
    );
    assert!(state_root.join("audit").join("audit-44.jsonl").exists());
    assert!(state_root.join("legacy").join("audit.jsonl").exists());
    assert!(!state_root.join("audit-44.jsonl").exists());
    // stdin EOF 会让 MCP 初始化失败退出，但维护已在会话读取前执行完。
    assert!(
        !output.status.success(),
        "无初始化请求时 MCP 服务应退出失败：stderr={}",
        stderr_of(&output)
    );
}

#[test]
fn serve_startup_with_invalid_policy_skips_legacy_migration_and_cleanup() {
    let sandbox = Sandbox::new("serve-invalid-policy-skip");
    sandbox.write("policy.toml", "[audit]\nretention_days = 4000\n");
    let home = sandbox.path("home");
    let state_root = home.join(".ssh_bridge");
    std::fs::create_dir_all(state_root.join("audit")).unwrap();
    let expired = state_root.join("audit").join("audit-11.jsonl");
    let legacy_root = state_root.join("audit-12.jsonl");
    std::fs::write(&expired, b"expired\n").unwrap();
    std::fs::write(&legacy_root, b"legacy\n").unwrap();
    set_old_mtime(&expired, 40 * 86_400);

    let mut command = sandbox.command();
    command
        .env_remove("SSH_BRIDGE_AUDIT")
        .env("HOME", &home)
        .env("SSH_BRIDGE_WEB_PORT", "0")
        .stdin(Stdio::null());
    let output = command.output().expect("启动 serve 子进程");
    assert!(
        stderr_of(&output).contains("跳过启动迁移与审计保留清理"),
        "stderr={}",
        stderr_of(&output)
    );
    assert!(expired.exists(), "策略非法时不得按默认规则删除审计");
    assert!(legacy_root.exists(), "策略非法时不得迁移旧审计");
}

#[test]
fn serve_startup_prunes_expired_default_audit_files() {
    let sandbox = Sandbox::new("serve-startup-prune");
    sandbox.write(
        "policy.toml",
        "[audit]\nretention_days = 30\nmax_total_bytes = 0\n",
    );
    let home = sandbox.path("home");
    let audit_dir = home.join(".ssh_bridge").join("audit");
    std::fs::create_dir_all(&audit_dir).unwrap();
    let expired = audit_dir.join("audit-11.jsonl");
    let recent = audit_dir.join("audit-22.jsonl");
    std::fs::write(&expired, b"expired\n").unwrap();
    std::fs::write(&recent, b"recent\n").unwrap();
    set_old_mtime(&expired, 40 * 86_400);

    let mut command = sandbox.command();
    command
        .env_remove("SSH_BRIDGE_AUDIT")
        .env("HOME", &home)
        .env("SSH_BRIDGE_WEB_PORT", "0")
        .stdin(Stdio::null());
    let output = command.output().expect("启动 serve 子进程");
    assert!(
        !stderr_of(&output).contains("维护警告"),
        "stderr={}",
        stderr_of(&output)
    );
    assert!(!expired.exists(), "启动应清理过期默认审计文件");
    assert!(recent.exists(), "未过期审计文件应保留");
}

#[test]
fn gc_audit_dir_respects_zero_retention_switches() {
    let sandbox = Sandbox::new("gc-zero-retention");
    sandbox.write(
        "policy.toml",
        "[audit]\nretention_days = 0\nmax_total_bytes = 0\n",
    );
    let dir = sandbox.path("audit");
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("audit-123.jsonl");
    std::fs::write(&old, b"old\n").unwrap();
    set_old_mtime(&old, 400 * 86_400);
    let output = run(&sandbox, &["gc", "--audit-dir", dir.to_str().unwrap()]);
    assert!(output.status.success(), "stderr={}", stderr_of(&output));
    assert!(stdout_of(&output).contains("删除审计文件: 0 个"));
    assert!(old.exists(), "0/0 应关闭全部保留清理");
}

#[test]
fn check_config_does_not_migrate_legacy_state() {
    let sandbox = Sandbox::new("check-readonly-state");
    let home = sandbox.path("home");
    let state_root = home.join(".ssh_bridge");
    std::fs::create_dir_all(&state_root).unwrap();
    let legacy = state_root.join("audit-9.jsonl");
    std::fs::write(&legacy, b"keep").unwrap();
    let output = run_with_home(&sandbox, &home, &["--check-config"]);
    assert!(output.status.success(), "stderr={}", stderr_of(&output));
    assert!(legacy.exists(), "--check-config 不得迁移或删除旧状态");
    assert!(
        !state_root.join("audit").exists(),
        "--check-config 不得建目录"
    );
}

#[test]
fn check_config_accepts_missing_config_files() {
    let sandbox = Sandbox::new("check-missing");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "stderr={}", stderr_of(&output));
    assert!(
        stdout.contains("不存在，按默认配置") && stdout.contains("不存在，按没有本地凭据处理"),
        "缺失文件应按默认值处理并说明：{stdout}"
    );
}

#[test]
fn check_config_rejects_invalid_scrollback_max_lines() {
    let sandbox = Sandbox::new("check-scrollback");
    let policy = sandbox.write("policy.toml", "[scrollback]\nmax_lines = 0\n");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "配置写错必须非零退出：{stdout}");
    assert!(stderr.contains("max_lines"), "stderr 应说明原因：{stderr}");
    assert!(
        stderr.contains(&policy.display().to_string()),
        "stderr 应指明文件：{stderr}"
    );
    assert!(
        stdout.contains("result: failed errors=1"),
        "stdout 仍应有可解析结论：{stdout}"
    );
}

#[test]
fn check_config_rejects_out_of_range_web_port_in_file() {
    let sandbox = Sandbox::new("check-web-port");
    let policy = sandbox.write("policy.toml", "[web]\nport = 70000\n");
    let output = run(&sandbox, &["--check-config"]);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "stderr={stderr}");
    assert!(stderr.contains("70000"), "stderr 应指出非法值：{stderr}");
    assert!(
        stderr.contains(&policy.display().to_string()),
        "stderr 应指明文件：{stderr}"
    );
}

#[test]
fn check_config_rejects_out_of_range_host_status_interval() {
    let sandbox = Sandbox::new("check-host-status-interval");
    sandbox.write("policy.toml", "[web]\nhost_status_interval_ms = 100\n");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("host_status_interval_ms") && stderr.contains("500"),
        "stderr 应指出字段与合法范围：{stderr}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("[error]") && line.contains("policy")),
        "检查报告应标出 policy 错误：{stdout}"
    );
}

#[test]
fn check_config_rejects_non_numeric_web_port_env() {
    let sandbox = Sandbox::new("check-web-env");
    let output = sandbox
        .command()
        .arg("--check-config")
        .env("SSH_BRIDGE_WEB_PORT", "not-a-port")
        .output()
        .expect("运行 ssh-bridge 子进程");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "stdout={stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("[error]") && line.contains("web")),
        "环境变量错误应归到 web 段：{stdout}"
    );
    assert!(
        stderr.contains("SSH_BRIDGE_WEB_PORT") && stderr.contains("not-a-port"),
        "stderr 应指出变量与取值：{stderr}"
    );
}

#[test]
fn check_config_rejects_unknown_policy_field() {
    let sandbox = Sandbox::new("check-unknown");
    let policy = sandbox.write("policy.toml", "unknown_key = true\n");
    let output = run(&sandbox, &["--check-config"]);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "stderr={stderr}");
    assert!(
        stderr.contains("unknown field") && stderr.contains("unknown_key"),
        "stderr 应指出未知字段：{stderr}"
    );
    assert!(
        stderr.contains(&policy.display().to_string()),
        "stderr 应指明文件：{stderr}"
    );
}

#[test]
fn check_config_rejects_broken_credentials_file() {
    let sandbox = Sandbox::new("check-credentials");
    let credentials = sandbox.write("credentials.toml", "[hosts.dev]\npasswrod = \"x\"\n");
    let output = run(&sandbox, &["--check-config"]);
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "stderr={stderr}");
    assert!(
        stderr.contains("credentials"),
        "错误应来自凭据文件段：{stderr}"
    );
    assert!(
        stderr.contains(&credentials.display().to_string()) && stderr.contains("unknown field"),
        "stderr 应指明文件与原因：{stderr}"
    );
}

#[test]
fn check_config_reports_credential_hosts_without_secrets() {
    let sandbox = Sandbox::new("check-secrets");
    sandbox.write("policy.toml", "");
    sandbox.write(
        "credentials.toml",
        "[hosts.dev]\npassword = \"super-secret-value\"\n",
    );
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("1 台主机"), "应报告凭据条数：{stdout}");
    assert!(
        !stdout.contains("super-secret-value") && !stderr.contains("super-secret-value"),
        "自检输出绝不允许回显口令"
    );
}

#[test]
fn serve_refuses_public_web_bind_without_explicit_opt_in() {
    let sandbox = Sandbox::new("serve-public-bind");
    sandbox.write("policy.toml", "[web]\nbind = \"0.0.0.0\"\nport = 0\n");
    let mut child = sandbox
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动桥进程");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("等待桥进程") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("非回环 bind 应立即失败退出，而不是继续等 stdin");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        pipe.read_to_string(&mut stderr).expect("读取 stderr");
    }
    assert!(!status.success(), "非回环 bind 应让进程失败退出：{stderr}");
    assert!(
        stderr.contains("SSH_BRIDGE_WEB_ALLOW_REMOTE"),
        "错误应说明放行方式：{stderr}"
    );
}

#[test]
fn serve_allows_public_web_bind_when_explicitly_opted_in() {
    let sandbox = Sandbox::new("serve-public-allowed");
    sandbox.write("policy.toml", "[web]\nbind = \"0.0.0.0\"\nport = 0\n");
    let mut child = sandbox
        .command()
        .env("SSH_BRIDGE_WEB_ALLOW_REMOTE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动桥进程");
    // stdin 保持打开：MCP 服务不会因为读到 EOF 而退出。
    std::thread::sleep(std::time::Duration::from_millis(800));
    assert!(
        child.try_wait().expect("查询进程状态").is_none(),
        "显式放行非回环 bind 后应继续运行"
    );
    let _ = child.kill();
    let _ = child.wait();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        pipe.read_to_string(&mut stderr).expect("读取 stderr");
    }
    assert!(
        stderr.contains("警告") && stderr.contains("0.0.0.0"),
        "放行时应输出警告：{stderr}"
    );
}

#[test]
fn check_config_warns_when_audit_path_is_explicitly_shared() {
    let sandbox = Sandbox::new("check-shared-audit");
    let shared = sandbox
        .path("shared-audit.jsonl")
        .to_string_lossy()
        .replace('\\', "/");
    sandbox.write("policy.toml", &format!("[audit]\npath = \"{shared}\"\n"));
    let mut command = sandbox.command();
    // 去掉测试沙箱默认的 SSH_BRIDGE_AUDIT，让配置里的 path 真正生效。
    command.env_remove("SSH_BRIDGE_AUDIT");
    let output = command
        .arg("--check-config")
        .output()
        .expect("运行 --check-config");
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "警告不应导致失败：{stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("[warn]") && line.contains("审计路径被显式指定")),
        "显式共享审计路径应提示并发丢行：{stdout}"
    );
}

#[test]
fn check_config_warns_but_passes_when_web_bind_is_public() {
    let sandbox = Sandbox::new("check-public-bind");
    sandbox.write("policy.toml", "[web]\nbind = \"0.0.0.0\"\n");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "警告不应导致失败：{stdout}");
    assert!(
        stdout.lines().any(|line| line.starts_with("[warn]")
            && line.contains("web")
            && line.contains("不是回环地址")),
        "应提示暴露风险：{stdout}"
    );
    assert!(
        stdout.contains("result: ok errors=0 warnings=1"),
        "结论应统计警告：{stdout}"
    );
}

#[test]
fn check_config_warns_about_ignored_ssh_config_lines() {
    let sandbox = Sandbox::new("check-ssh-config");
    sandbox.write("policy.toml", "");
    sandbox.write("ssh_config", "Host dev\n    Port nope\n");
    let output = run(&sandbox, &["--check-config"]);
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "容错项不应导致失败：{stdout}");
    assert!(
        stdout.lines().any(|line| line.starts_with("[warn]")
            && line.contains("ssh-config")
            && line.contains("Port")),
        "非法 Port 应作为警告列出：{stdout}"
    );
}

#[test]
fn update_help_and_argument_errors_are_readable() {
    let sandbox = Sandbox::new("update-help");
    let help = run(&sandbox, &["--help"]);
    assert!(help.status.success(), "stderr={}", stderr_of(&help));
    assert!(
        stdout_of(&help).contains("ssh-bridge update"),
        "全局帮助应列出 update 子命令：{}",
        stdout_of(&help)
    );
    let update_help = run(&sandbox, &["update", "--help"]);
    assert!(
        update_help.status.success(),
        "stderr={}",
        stderr_of(&update_help)
    );
    let text = stdout_of(&update_help);
    assert!(text.contains("ssh-bridge update"), "{text}");
    assert!(
        text.contains("SHA-256") && text.contains("不修改配置"),
        "{text}"
    );
    assert!(
        text.contains("HTTPS_PROXY") && text.contains("系统代理"),
        "{text}"
    );
    let bad = run(&sandbox, &["update", "extra"]);
    assert!(!bad.status.success(), "额外参数应非零退出");
    assert!(
        stderr_of(&bad).contains("update 不接受参数"),
        "stderr 应说明参数错误：{}",
        stderr_of(&bad)
    );
}

#[test]
fn update_failure_exits_nonzero_with_readable_error() {
    let sandbox = Sandbox::new("update-404");
    let server = TestServer::start(std::collections::HashMap::new());
    let output = sandbox
        .command()
        .arg("update")
        .env("SSH_BRIDGE_UPDATE_BASE_URL", &server.base_url)
        .output()
        .expect("运行 update 子进程");
    assert!(!output.status.success(), "网络失败应非零退出");
    assert!(stdout_of(&output).is_empty(), "失败时 stdout 应保持安静");
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("更新失败") && stderr.contains("404"),
        "{stderr}"
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|line| line.contains("ssh-bridge-") && line.contains(".zip")),
        "应请求当前平台发布资产：{:?}",
        server.requests()
    );
}

#[test]
fn update_uses_https_proxy_env_for_https_base() {
    let sandbox = Sandbox::new("update-env-proxy");
    let server = TestServer::start(std::collections::HashMap::new());
    let mut command = sandbox.command();
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
    ] {
        command.env_remove(key);
    }
    let output = command
        .arg("update")
        .env("SSH_BRIDGE_UPDATE_BASE_URL", "https://updates.invalid")
        .env("HTTPS_PROXY", &server.base_url)
        .output()
        .expect("运行 update 子进程");
    assert!(!output.status.success(), "代理返回 404 时应非零退出");
    let requests = server.requests();
    assert!(
        requests
            .iter()
            .any(|line| line.starts_with("CONNECT updates.invalid:443 ")),
        "HTTPS 请求应通过 HTTPS_PROXY 发起 CONNECT：{requests:?}"
    );
    let stderr = stderr_of(&output);
    assert!(stderr.contains("更新失败"), "{stderr}");
}

#[test]
fn update_command_downloads_checks_and_reports_up_to_date() {
    let sandbox = Sandbox::new("update-up-to-date");
    let platform = ssh_bridge::update::Platform::detect().expect("当前测试平台应受支持");
    let source = PathBuf::from(env!("CARGO_BIN_EXE_ssh-bridge"));
    let target = sandbox.path(if cfg!(windows) {
        "ssh-bridge.exe"
    } else {
        "ssh-bridge"
    });
    std::fs::copy(&source, &target).expect("复制当前二进制");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("设置可执行权限");
    }

    // Unix 用同版本的小脚本当发布包二进制，避免把带调试信息的 ELF（可达数百 MB）塞进 zip；
    // Windows 仍用复制的当前 exe（体积在下载上限内），两边都真实执行 `--version` 探测。
    #[cfg(unix)]
    let binary = format!(
        "#!/bin/sh\necho 'ssh-bridge {}'\n",
        env!("CARGO_PKG_VERSION")
    )
    .into_bytes();
    #[cfg(not(unix))]
    let binary = std::fs::read(&source).expect("读取当前二进制");
    let archive = {
        use std::io::Write as _;
        let mut output = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut output);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer
            .start_file(platform.binary_name(), options)
            .expect("写入 zip 条目");
        writer.write_all(&binary).expect("写入当前二进制");
        writer.finish().expect("完成 zip");
        output.into_inner()
    };
    let hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&archive);
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let manifest = format!("{hash}  {}\n", platform.asset_name());
    let server = TestServer::start(std::collections::HashMap::from([
        ("/SHA256SUMS.txt".to_string(), (200, manifest.into_bytes())),
        (format!("/{}", platform.asset_name()), (200, archive)),
    ]));

    let mut command = Command::new(&target);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("SSH_BRIDGE_") {
            command.env_remove(key);
        }
    }
    let output = command
        .arg("update")
        .env("SSH_BRIDGE_UPDATE_BASE_URL", &server.base_url)
        .output()
        .expect("运行复制后的 ssh-bridge update");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已是最新版本") && stdout.contains(env!("CARGO_PKG_VERSION")),
        "同版本应报告最新且不替换：{stdout}"
    );
    assert!(
        stderr.is_empty(),
        "校验通过且同版本时 stderr 应安静：{stderr}"
    );
    let names: Vec<String> = std::fs::read_dir(&sandbox.dir)
        .expect("列出沙箱目录")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "不应留下临时文件：{names:?}");
}

struct TestServer {
    base_url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl TestServer {
    fn start(responses: std::collections::HashMap<String, (u16, Vec<u8>)>) -> Self {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地发布源");
        listener.set_nonblocking(true).expect("设置非阻塞");
        let addr = listener.local_addr().expect("读取端口");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = requests.clone();
        let join = std::thread::spawn(move || {
            while !stop_thread.load(AtomicOrdering::Relaxed) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                handle_test_http(stream, &responses, &requests_thread);
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            stop,
            join: Some(join),
            requests,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("读取请求记录").clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn handle_test_http(
    mut stream: std::net::TcpStream,
    responses: &std::collections::HashMap<String, (u16, Vec<u8>)>,
    requests: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let first_line = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    requests.lock().expect("记录请求").push(first_line.clone());
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let (status, body) = responses
        .get(&path)
        .map(|(status, body)| (*status, body.as_slice()))
        .unwrap_or((404, &[]));
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}
