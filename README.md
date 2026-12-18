# ssh-bridge

给桌面编码 agent（Claude Code、Codex、pi、omp 等）用的常驻 SSH 桥：一条 SSH 连接撑起同主机多个逻辑终端，
状态跨调用保留；命令发往远端前过策略闸门；人类可在浏览器里旁观并按终端接管。

对外 6 个工具：`terminal`、`terminal_exec`、`terminal_screen`、`terminal_wait`、`terminal_input`、`transfer`。

## 为什么不是"再包一层 ssh"

真实调用记录（144 次）显示：桥自己的执行只占墙钟 0.12%，慢的是**轮次与上下文**——47% 的命令在重复 `cd`、
35% 用 `sleep` 轮询、24% 的传输因参数形状失败。所以这个桥的重点是：

- **默认终端**：省略终端参数就落在该主机的 `main`，cwd / export / 退出码跨调用保留；
- **增量读屏**：`terminal_screen` 带单调游标，只给新增行；
- **服务端等待**：`terminal_wait` 等模式/退出/空闲，等待不占模型轮次；
- **批量传输**：一次调用多个条目，两端 sha256 可核对；
- **策略闸门**：复合命令拆成原子单元，命中红线或白名单外直接拒绝，请求不出本机。

## 安装

### 从源码构建

```sh
cargo build --release -p ssh-bridge
# 产物：target/release/ssh-bridge.exe（Windows）/ target/release/ssh-bridge（Linux）
```

把产物放到一个固定路径，例如 `C:\Users\<you>\tools\ssh-bridge.exe`。

### 发布包

CI 在版本号变化时产出 `ssh-bridge-windows-x64.zip` 与 `ssh-bridge-linux-x64.zip`；
`https://github.com/<owner>/<repo>/releases/latest/download/ssh-bridge-windows-x64.zip` 永远指向最新版。

### 用 magpie 管理 MCP（推荐）

```sh
magpie library mcp here ssh-bridge C:/Users/<you>/tools/ssh-bridge.exe   # 本机命令覆盖
magpie library sync
```

`here` 只改这台电脑，其它电脑仍用库里同步的命令；`magpie library mcp here ssh-bridge off` 恢复。

## 配置

主机名、端口、用户、私钥仍然以 `~/.ssh/config` 为准——桥不复制第二份真值。

### `~/.ssh_bridge/config.toml`

```toml
# 命令策略：blacklist（默认，红线熔断）或 whitelist（默认拒绝）
mode = "blacklist"
# whitelist 模式下的路径沙箱；同时作为 transfer 的远端沙箱
sandbox = ["/srv/app", "/var/log"]

[[allow]]                      # 仅 whitelist 模式生效
command = "systemctl"
args_prefix = ["status"]

[[redlines]]                   # 两种模式都生效
name = "no-nginx-stop"
command = "systemctl"
args_prefix = ["stop", "nginx"]

[[redlines]]                   # 受保护路径：命令 + 参数前缀匹配后，argv 里的绝对路径落在其下即拒绝
name = "no-data-delete"
command = "rm"
args_prefix = ["-rf"]
path_prefixes = ["/data"]

[audit]                        # 默认 ~/.ssh_bridge/audit-<pid>.jsonl，8 MiB 轮转；显式共享路径自行承担并发丢行风险
max_bytes = 8388608

[scrollback]                   # 每终端每流内存保留行数，溢出落盘
max_lines = 10000
spill_dir = "~/.ssh_bridge/scrollback"

[web]                          # 观察页与 CDP
enabled = true
bind = "127.0.0.1"             # 非回环需 SSH_BRIDGE_WEB_ALLOW_REMOTE=1，否则拒绝启动
port = 9527
cdp = false

[transfer]                     # 可选：大小上限与沙箱
max_entry_bytes = 67108864
remote_sandbox = ["/srv/app"]
```

配置写错时桥仍会启动，但策略加载失败会让执行与传输调用返回 `bad_input` 并带上文件与原因，不退回默认策略；
启动前用 `--check-config` 校验，有错时非零退出：

```sh
ssh-bridge.exe --check-config
```

### `~/.ssh_bridge/config.local.toml`（凭据，勿入库）

```toml
[hosts.lan]
password = "…"
sudo_password = "…"            # 可选
allow_sudo_injection = true    # 默认 false
```

优先级：`SSH_BRIDGE_PASSWORD_<HOST>` > `SSH_BRIDGE_PASSWORD` > 本地凭据文件。
口令只在进程内存里，`Debug`/错误/日志/返回体都不出现。

### host key 与路径覆盖

桥不复用 `~/.ssh/known_hosts`：默认 `tofu`，首次连接即信任并记到 `~/.ssh/ssh_bridge_known_hosts`；
`--host-key strict` 只接受已记录的指纹。

| 环境变量 | 覆盖 |
| --- | --- |
| `SSH_BRIDGE_CONFIG` | 策略文件（默认 `~/.ssh_bridge/config.toml`） |
| `SSH_BRIDGE_LOCAL_CONFIG` | 凭据文件（默认 `~/.ssh_bridge/config.local.toml`） |
| `SSH_BRIDGE_AUDIT` | 审计文件（默认 `~/.ssh_bridge/audit-<pid>.jsonl`） |
| `SSH_BRIDGE_SCROLLBACK_DIR` | 回看落盘目录（默认 `~/.ssh_bridge/scrollback`） |
| `SSH_BRIDGE_KNOWN_HOSTS` | host key 存储（默认 `~/.ssh/ssh_bridge_known_hosts`） |
| `SSH_BRIDGE_SSH_CONFIG` | `~/.ssh/config` 路径 |
| `SSH_BRIDGE_WEB_BIND` / `SSH_BRIDGE_WEB_PORT` | 观察页绑定 |

## 工具

| 工具 | 用途 | 关键参数 |
| --- | --- | --- |
| `terminal` | 终端管理 | `host`、`op=create\|list\|close`、`label?`、`terminal?` |
| `terminal_exec` | 执行命令 | `host`、`command`、`terminal?`、`timeout_ms?`（默认=上限 5000） |
| `terminal_screen` | 增量读屏 | `host`、`terminal?`、`since_cursor?`、`lines?` |
| `terminal_wait` | 等服务端条件 | `host`、`kind=pattern\|exit\|idle`、`arg?`、`quiet_ms?`、`timeout_ms?`（上限 120s） |
| `terminal_input` | 注入输入 | `host`、`terminal?`、`data?`、`keys?`（`ctrl-c`/`ctrl-d`） |
| `transfer` | 搬文件 | `host`、`entries[]` 或扁平 `op/local/remote`、`overwrite?` |

`terminal_exec` / `terminal_screen` / `terminal_wait` / `terminal_input` 的返回都带 `terminal` 与 `state`；`terminal_exec` 另带 `pwd` 与 `last_exit_code`。命令失败、超时、截断都是数据，不是工具错误。

## 观察与接管

- 观察页：`http://127.0.0.1:9527/`，多终端 Tab、只读、随时接入补历史；按命令段分组并显示段头（状态与退出码、命令原文、pwd、耗时），长输出滚动时段头粘在顶部；stderr 行左侧色条 + 浅底纹；还原程序输出的 SGR 颜色/属性与 OSC 8 链接（Ctrl/Cmd 点击打开）；位于底部时自动跟随新输出，上滚暂停并出现「跳到最新」；`Ctrl/Cmd+F` 页内查找高亮全部与当前匹配；右侧概览标记与 `Alt+↑/↓` 在命令段间跳转；默认软折行，窄屏自动换行。
- 多个 MCP 进程同时启动时，只有先绑到端口的实例提供页面；其余在 stderr 警告后继续提供 MCP 工具。
- 接管：页面按终端粒度锁定，锁定期间模型指令返回 `locked_by_human`，键盘直通；交还即恢复。
- 模型侧 `terminal_screen` 与 CDP 输出保持纯文本；样式段与命令段元数据仅作为观察页协议的可选扩展字段下发。
- CDP（`[web] cdp = true`）：`ws://127.0.0.1:9527/cdp`，JSON-RPC 2.0：

```json
{"jsonrpc":"2.0","id":1,"method":"terminal.subscribe","params":{"host":"lan","terminal":"main"}}
```

通知：`terminal.snapshot` / `terminal.output` / `terminal.state` / `terminal.takeover`。

### 观察页截图

![观察页：命令段头、stderr 标记、SGR 样式与链接](docs/screenshots/observer.png)

*命令段头（成功 / 失败 / 零输出 / 运行中）、stderr 色条、SGR 颜色与属性、OSC 8 链接与右侧概览标记。*

![观察页查找：Ctrl/Cmd+F 高亮全部与当前匹配](docs/screenshots/observer-search.png)

*`Ctrl/Cmd+F` 页内查找：全部匹配高亮、当前匹配单独标出、显示计数并支持上下跳。*

## 开发

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

集成测试需要一台真实 sshd 靶机，用环境变量指定；缺省时自动跳过：

```sh
SSH_BRIDGE_TEST_HOST=127.0.0.1:2222 \
SSH_BRIDGE_TEST_USER=bridge \
SSH_BRIDGE_TEST_PASSWORD=… \
cargo test --workspace
```

测试靶机的搭建与 WSL 注意事项见 `.scratch/rust-daemon/test-target.md`；设计判据见 `docs/domain.md` 与 `docs/adr/`。

## 已知限制

- 无 PTY：全屏 TUI（vi/top/less）行为异常；人类在页面按 Ctrl+C 是写字节而非 SIGINT。
- 黑名单模式不做路径沙箱；静态分析不能代替隔离。
- 半死连接靠 keepalive 或命令超时感知，超时表现为 `timed_out` 而不是立即重连。
- Web/CDP 无鉴权：非回环 `bind` 需 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1` 显式放行，且只应放在隔离网卡。

## 归档

Bun/TypeScript 旧实现完整保留在 [`legacy/`](legacy/)：不再发版，仅作行为参考（会话常驻、超时快照、SFTP 校验、host key）。
