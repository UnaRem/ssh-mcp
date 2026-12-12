Status: ready-for-agent

# Spec：审计发现的加固与修复

## Problem Statement

一次全仓审计（本机部署：一台桌面机，若干 agent 客户端各自拉起一个桥进程）发现 12 个问题，按后果分三类：

- **泄密**：`transfer` 不设本机路径限制，能把 `config.local.toml`、`~/.ssh` 私钥搬到远端再读回模型；
  伪造 sudo 提示能让当前命令拿到提权口令并打印出来。
- **数据完整性**：多个桥进程共用 `<host>__<terminal>__<stream>.log` 落盘文件名，历史会交错；
  审计文件跨进程轮转/追加会丢行。
- **防线与可信度**：非回环 `web.bind` 只警告不拦；黑名单红线被 `bash -c`/`eval` 绕过；
  CI 从不跑 72 条靶机集成测试；超时锁死的终端没有提示解法；读任务里做同步磁盘写；
  两套路径规范化函数；`$()` 里的 sudo 不被识别；`known_hosts` 追加不去重。

## Solution

- 传输两侧加本机受保护路径（配置、审计、凭据、`~/.ssh`），命中即拒。
- sudo 注入只对“单段 sudo 命令”生效；多段/复合命令一律不注入。
- 落盘与审计默认按进程分文件，文件名带 pid；显式配置的共享路径保持原样并写明风险。
- 非回环 `web.bind` 启动即拒，除非显式 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1`。
- 黑名单模式拒绝 `eval`、`bash -c`、`sh -c` 这类动态构造，返回 `policy_denied` 与规则名。
- CI 的 ubuntu job 起容器 sshd，跑完整集成测试。
- 超时锁死的错误文案补 `terminal_input keys=["ctrl-c"]`。
- 落盘与审计写入移到 `spawn_blocking`；合并两个路径规范化函数；`known_hosts` 写入去重。

## User Stories

1. 作为使用者，我想让 `transfer` 拒绝本机配置、审计与 `~/.ssh` 路径，这样模型不能把密码或私钥搬到远端。
2. 作为使用者，我想让 `transfer` 的两个方向（put 的源、get 的目标）都受同一份保护清单约束，这样不存在绕行方向。
3. 作为使用者，我想让被拒的传输返回 `policy_denied` 与路径，这样我知道换哪个目录。
4. 作为使用者，我想让 sudo 口令只在单段 sudo 命令上注入，这样伪造提示骗不到口令。
5. 作为使用者，我想让多段命令（`sudo …; cat`）完全不注入，这样没有命令能读到口令。
6. 作为使用者，我想让多个桥进程的落盘历史各自成文件，这样复盘不会把两次会话混在一起。
7. 作为使用者，我想让审计默认按进程分文件，这样并发写不会丢行。
8. 作为使用者，我想在显式配置共享审计路径时看到风险说明，这样我知道自己在做什么。
9. 作为使用者，我想让非回环的观察页地址在启动时被拒绝，这样我不会无意把终端广播到内网。
10. 作为安全负责人，我想让 `bash -c`/`eval` 在黑名单模式被拒，这样 `/data` 红线不是摆设。
11. 作为维护者，我想让 CI 跑真实的 sshd 集成测试，这样连接、重连、策略、传输的回归能被拦住。
12. 作为模型，我想在终端被超时命令占住时看到 `ctrl-c` 的解法，这样我不必换终端。
13. 作为维护者，我想让落盘与审计写入不阻塞异步运行时，这样慢磁盘不会拖住所有终端。
14. 作为维护者，我想只保留一套路径规范化逻辑，这样修路径 bug 只改一处。
15. 作为使用者，我想让 `known_hosts` 不重复记录同一主机，这样文件不会无限增长。

## Implementation Decisions

**传输保护（对应审计 1）**

- `transfer` 的每条条目在沙箱检查之前，先检查本机路径：
  - `PolicyConfig.protected`（配置目录、审计文件、凭据文件）；
  - `~/.ssh` 目录整体（私钥、config、known_hosts）。
- put 检查 `local`，get 检查 `local`（目标）——两个方向同一条规则。
- 命中返回该条 `policy_denied`，消息带路径与被保护的原因；其余条目照常。
- 显式 `[transfer] local_sandbox` 仍然生效，作为额外的收紧，不替代保护清单。

**sudo 注入收紧（对应审计 2）**

- 新判定 `single_sudo_command(command)`：按 `;`、`&&`、`||`、`|`、`&`、换行切分后**只有一段**，且该段 argv[0] 的 basename 是 `sudo`；
  命令替换 `$()` 与反引号视为复合，直接判否。
- 只有 `single_sudo_command` 为真时才允许注入；其余命令即使输出匹配提示也不写口令。
- 保留 `allow_sudo_injection` 开关；文档写明这是“防手滑”，不是对抗性隔离。

**落盘与审计文件（对应审计 3、4）**

- 落盘文件名改为 `<host>__<terminal>__<stream>__<pid>.log`；同进程内仍是每终端每流一个文件。
- 审计默认路径改为 `~/.ssh_bridge/audit-<pid>.jsonl`；显式 `[audit] path` 时保持用户指定路径，
  并在 `--check-config` 里提示“多进程共享同一路径可能丢行”。
- 轮转逻辑不变（每进程各自轮转自己那份）。

**观察页绑定（对应审计 5）**

- 启动时若 `web.bind` 不是回环地址且未设 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1`，直接以非零退出码失败，
  错误写明“观察页无鉴权”和放行方式。
- 设置该变量后允许绑定，并在 stderr 打一条显式警告。

**黑名单动态构造（对应审计 6）**

- 黑名单模式下，原子命令的 argv[0] 是 `eval`、`bash`、`sh` 且带 `-c` 时，返回 `policy_denied`，
  规则名 `redline:dynamic-exec`；白名单模式本来就拒绝，行为不变。
- 文案说明“改用脚本文件或直接写命令”。

**CI（对应审计 7）**

- ubuntu job 用容器起 sshd（端口 2222、非 root 用户、固定口令），导出 `SSH_BRIDGE_TEST_*` 后跑 `cargo test --workspace`。
- windows job 保持现状（无容器），继续跳过集成用例。

**其余**

- 超时锁死的 `bad_input` 文案加 `terminal_input keys=["ctrl-c"]`。
- 落盘与审计写入包进 `tokio::task::spawn_blocking`；失败处理与计数不变。
- 合并 `normalize_path` 与 `normalize_local_path` 为一个带盘符开关的函数。
- `known_hosts` 写入前读一遍现有记录，同主机同指纹不重复追加。

## Testing Decisions

**什么算好测试**：只断言外部行为——工具返回的错误码与路径、文件是否存在、进程退出码、审计字段。

**接缝**

1. **MCP stdio 工具面**（既有）：传输拒绝、sudo 不注入、超时文案、动态构造拒绝都从这里断言。
2. **进程级**（既有 `tests/cli.rs`）：非回环 bind 的启动失败、审计默认路径带 pid。
3. **单元**（既有先例）：`single_sudo_command`、路径规范化合并后的边界、`known_hosts` 去重。

**用例**

- transfer：put 本机 `config.local.toml` 被拒；get 目标为本机 `~/.ssh/id_ed25519` 被拒；`/tmp` 与项目目录正常。
- sudo：`sudo id` 注入；`sudo echo '[sudo] password for x:'; cat` **不注入**，屏幕里没有口令。
- 落盘：两个进程同时溢出，文件名不同且各自可读。
- 审计：默认路径含 pid；显式共享路径时 `--check-config` 有提示。
- web：`bind = "0.0.0.0"` 启动失败；设 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1` 后启动成功并打警告。
- 策略：`bash -c 'rm -rf /data/x'` 与 `eval "..."` 被 `redline:dynamic-exec` 拒绝。
- 超时：错误文案含 `terminal_input` 与 `ctrl-c`。
- CI：ubuntu job 实际跑集成用例（本地用同一容器配置验证一次）。

**先例**：`redline_path_prefixes_block_protected_deletes_without_side_effects`、
`web_port_in_use_warns_but_keeps_mcp_alive`、`audit_records_timeout_and_terminal_state`。

## Out of Scope

- `legacy/` 下的 Bun 实现。
- 观察页鉴权与 token（本轮只做“默认拒绝非回环”）。
- 真实沙箱/容器隔离、符号链接解析。
- Windows 服务化与安装器。
- 视觉与可访问性。

## Further Notes

审计报告见本轮对话；关键证据：本机 `~/.ssh_bridge/audit.jsonl` 28 条调用、`transfer` 代码只查沙箱、
`terminal.rs` 的 sudo 门只看命令文本是否提到 sudo。相关既有裁决：`docs/adr/0002`（口令不进上下文）、
`docs/adr/0004`（六工具契约）。
