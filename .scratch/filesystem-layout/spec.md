# ssh-bridge 文件系统布局与运行产物保留

## Problem Statement

ssh-bridge 的安装目录与状态目录长期使用后变乱：可执行文件目录 `C:\Users\UnaRem\tools` 累积多份手工 `.bak.exe` 备份，同时运行产物与用户入口混在一起；状态目录 `C:\Users\UnaRem\.ssh_bridge` 根目录直接堆放了每个 MCP 进程一份的审计日志，跨进程没有数量/总量/时间上限，旧单文件日志与旧配置也留在原地。用户需要一套符合独立二进制 MCP 服务器实际约束、长期可维护的文件系统设计，避免日志与备份无限增长，并保证升级、清理、迁移不破坏配置、凭据或终端功能。

## Solution

固定可执行入口与状态目录分离：`tools` 只保留当前 `ssh-bridge.exe`；`~/.ssh_bridge` 根目录只留配置文件，运行产物按用途放入 `audit\`、`scrollback\`、`legacy\`。审计日志默认迁到 `~/.ssh_bridge/audit/audit-<pid>.jsonl`，新增 `[audit] retention_days`（默认 30 天）与 `max_total_bytes`（默认 50 MiB）保留策略。MCP 服务启动时自动做无覆盖迁移和尽力而为零清理；新增 `ssh-bridge gc` 子命令支持预览和显式指定审计目录。Windows 上被占用/无权限文件跳过并留待下次重试，不影响启动与工具执行；完整卸载以文档说明，不提供自动删除全部状态的命令。现有旧 `.bak` 与遗留文件在本次一次性整理中处理，运行时永远不会自动删除用户 `.bak` 或其他非生成文件。

## User Stories

1. As a 使用 ssh-bridge 的用户, I want to `tools` 目录只保留当前可执行文件，so that 入口目录不再被多份历史备份占据。
2. As a 排查问题的用户, I want to 在 `~/.ssh_bridge` 根目录只看到配置文件，so that 状态目录结构一眼清楚。
3. As a 使用多个 MCP 客户端的用户, I want to 每个进程审计日志仍单独一份并位于 `audit\` 子目录，so that 多进程并发不会互相轮转覆盖。
4. As a 长期使用用户, I want to 旧审计文件按默认 30 天保留且总量不超过 50 MiB，so that 日志不会无限增长。
5. As a 合规敏感用户, I want to 可以通过 `[audit] retention_days` 与 `max_total_bytes` 调整保留策略，并把任一项设为 `0` 关闭对应清理，so that 我能自行决定保留时长与容量。
6. As a 配置自定义审计路径的用户, I want to 自动清理只作用于默认审计目录中的生成文件，so that 我不会误删自定义目录中的文件。
7. As a 用户升级到新布局, I want to 启动时旧 `audit-*.jsonl` 自动移入 `audit\` 且不覆盖已有文件，so that 历史审计不丢失。
8. As a 用户升级到新布局, I want to 旧单文件 `audit.jsonl` 与 `tools\config.local.json` 自动归档到 `legacy\`，so that 遗留文件不污染主目录且仍可找回。
9. As a 需要迁移或清理的用户, I want to 运行 `ssh-bridge gc` 立即执行同一套清理并看到摘要，so that 不用等待下次启动。
10. As to 谨慎的维护者, I want to `ssh-bridge gc --dry-run` 只报告计划动作、不创建目录、不移动或删除文件，so that 我能在真正清理前确认影响范围。
11. As a 自定义审计目录的用户, I want to 用 `gc --audit-dir <dir>` 显式清理指定目录中的生成审计文件，so that 我不会被迫依赖默认目录。
12. As a Windows 用户, I want to 被旧 MCP 进程占用的审计/瞬态文件被跳过并记录原因，so that 启动和工具调用不被清理失败阻断。
13. As a 运维人员, I want to 启动清理失败时只在 stderr 输出可读警告，so that 正常运行时保持安静且错误可发现。
14. As a 使用 `--check-config` 的用户, I want to 看到当前审计路径、单文件阈值与保留策略，so that 配置生效情况可验证。
15. As a 运行 `--version` 或 `--check-config` 的用户, I want to 这些只读命令不触发迁移、不创建目录、不删除文件，so that 检查命令没有副作用。
16. As a 用户, I want to 更新器瞬态 `old-*` / `update-*` 文件由启动维护与 `gc` 一起清理，so that 中断更新残留不会累积。
17. As a 用户, I want to `gc` 不自动删除 `ssh-bridge-*.bak.exe`、旧版备份或其他用户文件，so that 我的手工文件不会被程序误删。
18. As a 用户, I want to 本次一次性整理删除本机现有旧 `.bak.exe`，并把旧审计/旧配置归档，so that 现有目录立即变整洁。
19. As a 旧客户端/模型用户, I want to 文件系统维护不改变 MCP 工具、观察页或 SSH 会话行为，so that 功能契约保持不变。
20. As a 维护者, I want to 清理选择逻辑为可单测的纯函数并使用临时目录验证迁移与文件操作，so that 回归可稳定覆盖。
21. As a 维护者, I want to 冲突迁移使用唯一后缀而不覆盖已有文件，so that 多进程日志与归档不会互相覆盖。
22. As a 用户, I want to `gc` 遇到无效参数、缺失的显式审计目录或非法配置时明确报错并非零退出，so that 脚本调用能发现失败。
23. As a 用户, I want to `gc` 摘要明确列出迁移、删除、跳过与字节数，so that 我能核对实际动作。
24. As a 用户, I want to 审计文件仍按单文件 `max_bytes` 轮转，so that 单个长期进程的审计文件不会无限大。
25. As a 用户, I want to 完整卸载步骤说明要删除客户端配置、可执行文件、`~/.ssh_bridge` 与 `~/.ssh/ssh_bridge_known_hosts`，so that 我能彻底清理而不依赖不存在的自动卸载命令。
26. As a 用户, I want to 维护引擎不读取/修改凭据与 known_hosts，so that 清理迁移不影响 SSH 认证。
27. As a 用户, I want to `scrollback\` 保持在 `~/.ssh_bridge` 下的默认布局不变，so that 现有落盘行为与配置覆盖继续有效。
28. As a 用户, I want to 旧版备份目录不再作为长期规划的一部分，so that tools/状态目录职责长期清晰。

## Implementation Decisions

- `tools` 只保留当前可执行文件；不保留版本化备份。旧 `ssh-bridge-*.bak.exe` 在本次一次性迁移中删除；运行时维护只匹配更新器生成的 `old-<12hex>` / `update-<12hex>` 文件。
- `~/.ssh_bridge` 根目录保留配置文件；运行产物目录为 `audit\`、`scrollback\`、`legacy\`。不新增 `backups\` 目录。
- 默认审计路径改为 `~/.ssh_bridge/audit/audit-<pid>.jsonl`；轮转后的 `.1` 仍在同目录。
- `AuditSettings` 新增 `retention_days` 与 `max_total_bytes`，默认 30 天 / 52,428,800 字节（50 MiB）；`retention_days` 合法 `0..=3650`，`max_total_bytes` 合法 `0..=1_099_511_627_776`（1 TiB），`0` 表示关闭对应维度清理；非法、负数、非整数值返回包含字段名与范围的错误。
- 保留策略仅作用于默认审计目录中匹配 `audit-<十进制pid>.jsonl` 与 `audit-<十进制pid>.jsonl.1` 的普通文件；跳过当前 PID；非匹配文件、目录不删除。显式 `[audit] path` 或 `SSH_BRIDGE_AUDIT` 使有效审计路径不等于默认路径时，自动清理和自动旧文件迁移跳过，仅保留单文件按大小轮转。
- 过期判定使用文件修改时间；先按 `retention_days` 淘汰过期文件，再对剩余文件按修改时间从旧到新淘汰直到总量不超过 `max_total_bytes`；当前 PID 文件始终保留。单文件大于总量上限时也不会删除当前进程文件。
- 迁移：旧根目录生成审计文件移动到 `audit\`；若目标存在则移动到 `legacy\audit\` 并使用唯一后缀不覆盖。旧根目录 `audit.jsonl` 与可执行文件旁的旧 `config.local.json` 移动到 `legacy\`（后者的归档名区分来源）。迁移只处理已存在普通文件，不跟随/删除目录，不触碰凭据与 known_hosts。
- 清理触发：MCP `serve` 启动时在创建审计日志前执行一次启动维护；`ssh-bridge gc` 默认执行同一套维护；`ssh-bridge gc --audit-dir <dir>` 只对指定目录执行审计保留策略与清理，不执行默认状态迁移；`gc --dry-run` 不创建目录、不移动、不删除。
- 启动维护与 `gc` 均为尽力而为：单个文件移动/删除失败记录 skipped 与原因并继续；启动时把 skipped/warnings 以可读警告写到 stderr，不导致进程失败；`gc` 输出完整摘要素并成功退出（参数/配置/显式目录不存在等调用错误非零退出）。`--version` 与 `--check-config` 保持只读，不触发维护。
- `gc` 参数：`ssh-bridge gc [--dry-run] [--audit-dir <dir>] [--help]`；不接受未知参数、重复参数或缺值 `--audit-dir`。默认 `gc` 使用策略配置（含环境覆盖）中的审计保留配置；策略无法加载时拒绝清理并非零退出，避免使用错误保留规则。
- `--check-config` 的 audit 行展示有效路径、`max_bytes`、`retention_days` 与 `max_total_bytes`，保持只读。
- 报告结构包含迁移（from/to）、审计删除（path/bytes/reason）、瞬态更新文件删除、跳过项（path/action/reason）、说明与警告；CLI 摘要必须可读且稳定可断言。
- 文档更新 ADR、GLOSSARY、策略注释、CLI usage 与完整卸载步骤；不修改运行时命令策略/MCP 工具/观察页/SSH 语义。

## Testing Decisions

- 纯函数测试：生成审计文件名识别、按时间/总量淘汰选择、当前 PID 跳过、`0` 关闭维度、相等边界、当前文件超限仍保留、排序稳定性。
- 临时目录文件操作测试：迁移旧根审计与冲突唯一命名、旧 `audit.jsonl`/旧 `config.local.json` 归档、dry-run 无副作用、迁移后执行保留清理、自定义审计路径跳过自动清理、`gc --audit-dir` 只处理指定目录、跳过非普通文件、单个失败继续并进入报告。
- 配置测试：`AuditSettings::from_section` 默认值/边界/0 语义/非法值；策略配置解析与 `--check-config` 输出；非数字/范围错误包含字段名。
- CLI 进程测试：`gc --help`、未知参数、缺值、缺失显式目录、配置非法时非零退出；`--dry-run` 不修改；实际清理指定目录；默认启动/`gc` 对临时 HOME 的迁移与清理；`--version`/`--check-config` 不产生文件变化。
- 现有审计写入/轮转测试更新默认路径断言，并保留原行为；现有全量 workspace 测试、`cargo clippy -D warnings`、fmt 检查必须通过。
- 本机验收：运行新的 `gc`/启动路径验证 `C:\Users\UnaRem\tools` 只余当前 exe，`.ssh_bridge` 旧审计归入 `audit\`、旧文件归档 `legacy\`、根目录只余配置文件/目录；输出摘要与最终目录清单留存。

## Out of Scope

- 不做跨平台 XDG/AppData 根目录迁移；不改变 `tools\ssh-bridge.exe` 路径。
- 不支持自动卸载命令或自动删除用户 `.bak`/凭据。
- 不改审计 JSON 记录格式、单文件 `max_bytes` 轮转语义、策略/红线、MCP 工具与观察页。
- 不做备份目录/版本回滚管理。
- 不清理 `scrollback\` 历史落盘（保留现有行为）。
- 不新增服务/定时器；只在启动与显式命令触发清理。

## Further Notes

- 术语见 `GLOSSARY.md` 的**运行产物**、**审计保留策略**、**清理 (`gc`)**、**旧版备份**；架构决策见 ADR-0008；一手调研见 `.scratch/filesystem-layout/research-mcp-server-filesystem-conventions.md`。
- 现有本机数据一次性整理属于迁移任务的一部分，运行时不会重复扫描或删除 `tools` 中的手工备份。
