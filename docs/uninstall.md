# 完整卸载 ssh-bridge

MCP 没有统一卸载器；`ssh-bridge` 的自更新也不删除用户数据。彻底移除需要手工覆盖四处：

1. **客户端 MCP 配置**：从所有启动 ssh-bridge 的客户端配置中删除对应条目（例如 magpie library 的 `ssh-bridge` MCP、Claude Code/VS Code 等 MCP 配置），并重启客户端/MCP 宿主。
2. **可执行文件**：删除 `C:\Users\<you>\tools\ssh-bridge.exe`（Linux/macOS 为安装时选择的路径），以及同目录中可能残留的 `ssh-bridge.old-<12位hex>.exe` / `ssh-bridge.update-<12位hex>.exe` 瞬态文件。
3. **状态目录**：确认不再需要审计与凭据后，删除 `~/.ssh_bridge`。其中可能包含：
   - `config.toml` / `config.local.toml`（策略与凭据）
   - `audit/`（审计日志，先备份需要的文件）
   - `scrollback/`（终端回看落盘）
   - `legacy/`（旧布局归档）
4. **SSH known_hosts**：删除 `~/.ssh/ssh_bridge_known_hosts`（或 `SSH_BRIDGE_KNOWN_HOSTS` 指向的文件）。

清理运行产物但不卸载时，使用 `ssh-bridge gc --dry-run` 预览，再用 `ssh-bridge gc` 执行；`gc` 不会删除客户端配置、凭据、known_hosts 或手工 `.bak` 文件，也不会删除 `~/.ssh_bridge` 根目录下的配置文件。
