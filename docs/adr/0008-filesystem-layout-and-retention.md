# 文件系统布局与运行产物保留

前提：MCP 社区没有可执行文件、配置、日志或备份目录的统一标准；本仓库继续采用「可执行入口与用户状态分离」的单隐藏目录布局，但把运行产物的位置、保留和清理边界明确下来。调研见 `.scratch/filesystem-layout/research-mcp-server-filesystem-conventions.md`。

## 决定

- 可执行入口继续使用固定路径 `tools\ssh-bridge.exe`（Linux/macOS 为各自工具路径）；`tools` 不再保留版本备份。更新器只保留同目录的瞬态 `old-<nonce>` / `update-*` 文件并清理。
- 用户状态目录继续为 `~/.ssh_bridge`：根目录只放 `config.toml`、`config.local.toml` 等配置；运行产物按用途使用 `audit\`、`scrollback\` 与 `legacy\` 子目录。
- **审计日志**默认写入 `~/.ssh_bridge/audit/audit-<pid>.jsonl`，单文件按 `[audit] max_bytes` 轮转为 `.1`。新增 `[audit] retention_days`（默认 30，合法 `0..=3650`，`0` 关闭时间清理）与 `max_total_bytes`（默认 50 MiB，合法 `0..=1 TiB`，`0` 关闭总量清理）。
- **审计保留策略**只清理默认审计目录中匹配 `audit-<pid>.jsonl` 与 `.1` 的生成文件，跳过当前 PID；显式 `[audit] path` 或 `SSH_BRIDGE_AUDIT` 指向的位置不被自动清理。总量超限时按修改时间从旧到新淘汰，保留最近文件；无法删除的占用/权限错误跳过，不阻断启动或工具执行。
- **清理入口**：MCP 服务启动时自动执行一次迁移与清理；新增 `ssh-bridge gc`，默认执行同一套清理并打印摘要，支持 `--dry-run` 预览和 `--audit-dir <dir>` 显式处理指定审计目录。不新增自动卸载命令，完整卸载步骤以文档说明。
- **迁移**：启动时无覆盖迁移旧根目录 `audit-<pid>.jsonl*` 到 `audit\`（冲突时移入 `legacy\` 并加唯一后缀），并把旧 `audit.jsonl` 与可执行文件旁的旧 `config.local.json` 归档到 `legacy\`。`.bak.exe` 等**旧版备份**不由运行时删除；本次迁移一次性整理现有目录。
- 启动/清理失败只输出可读警告并跳过，下次清理重试；`--check-config` 与 `--version` 保持只读，不触发迁移或删除。

## Considered Options

- 迁到 `%LOCALAPPDATA%`/`%APPDATA%` 或 XDG 多根目录：更贴近平台标准，但需改所有客户端配置路径，且对独立单二进制小工具没有收益，放弃。
- 把 ssh-bridge 专用目录收进 `tools\ssh-bridge\`：会使 magpie 现有绝对路径失效且仍混放 exe 与运行产物，放弃。
- 所有进程共享单一 `audit.jsonl`：多进程追加/轮转会互相覆盖或截断，放弃。
- 清理任意配置路径所在目录、或自动删除 `.bak`：可能误删用户自定义路径或手工保留文件，放弃。
- 只做 `gc` 不自动清理：需要用户记住运行命令，日志会继续无上限累积，放弃；保留 `gc` 作为显式入口。

## Consequences

- 默认审计路径与配置项变更需要迁移旧文件并更新 `--check-config`、文档和测试；现有自定义 `[audit] path` 继续原样生效且不被自动清理。
- 新增运行产物清理模块与 `gc` 子命令；清理必须可预览、可跳过失败文件、不静默失败。
- `tools` 只保留当前可执行文件，历史备份不进入长期布局；更新安全性仍由发布包校验、探测和瞬态替换保证。
- Windows 上被占用文件无法删除时保持现状，后续启动或 `gc` 重试；清理不会阻塞 MCP 启动。
