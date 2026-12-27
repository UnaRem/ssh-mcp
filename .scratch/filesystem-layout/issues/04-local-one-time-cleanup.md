# 04: 本机现有数据一次性整理与验收

**What to build:** 用构建后的新版本在本机完成一次性整理与验收：清理 `C:\Users\UnaRem\tools` 中手工保留的 6 个旧 `.bak.exe`，让最新可执行文件成为工具目录唯一 ssh-bridge 入口；执行维护/`gc` 后确认 `~/.ssh_bridge` 根目录只保留配置与 `audit\`、`legacy\`（以及实际存在的 `scrollback\`），旧 `audit-*.jsonl` 全部归入 `audit\`，旧 `audit.jsonl` 与 `tools\config.local.json` 归档到 `legacy\`；运行时不触碰 `.bak`，并留存最终目录清单与摘要。

**Blocked by:** 02, 03

**Status:** resolved

- [x] 构建新版本并执行 `gc`（先 dry-run 验证计划，再实际执行），本机旧审计与遗留文件迁移完成。
- [x] 一次性删除 `C:\Users\UnaRem\tools\ssh-bridge-*.bak.exe`，确认 `tools` 只余当前 `ssh-bridge.exe`。
- [x] 运行 `--version`、`--check-config`、`gc --dry-run` 验证只读语义与最终布局；记录验证结果。

## 验证记录

- 构建 release `target/release/ssh-bridge.exe`（0.4.2）并安装到 `C:\Users\UnaRem\tools\ssh-bridge.exe`；`gc --dry-run` 预览 48 项旧状态迁移（47 个 `audit-*.jsonl` + `audit.jsonl`）及 `tools\config.local.json` 归档。
- 实际 `gc` 退出 0、跳过 0；`audit\` 有 47 个文件，`legacy\` 有 `audit.jsonl` 与 `tools-config.local.json`；`tools` 中一次性删除 6 个 `ssh-bridge-*.bak.exe` 后只余 `ssh-bridge.exe`。
- 最终 `--version` 输出 `ssh-bridge 0.4.2`；`--check-config` 显示 `C:\Users\UnaRem\.ssh_bridge\audit\audit-<pid>.jsonl max_bytes=8388608 retention_days=30 max_total_bytes=52428800`；再次 `gc --dry-run`：迁移 0、删除 0、跳过 0。`.ssh_bridge` 根目录只有 `config.toml`、`config.local.toml`、`audit\`、`legacy\`。
