//! `--version` 与 `--check-config` 的进程级契约：真实二进制、隔离的配置路径。
//!
//! 每个用例把全部 `SSH_BRIDGE_*` 覆盖指向自己的临时目录，既不读开发机的
//! `~/.ssh_bridge`，也不会在 home 里留下审计或落盘文件。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
    // 只读：不启动观察页、不写审计、不建落盘目录。
    assert!(!sandbox.path("audit.jsonl").exists(), "自检不能写审计文件");
    assert!(!sandbox.path("scrollback").exists(), "自检不能创建落盘目录");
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
