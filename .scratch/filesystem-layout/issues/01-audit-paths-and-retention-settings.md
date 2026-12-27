# 01: 审计默认路径与保留配置

**What to build:** 默认审计日志写入 `~/.ssh_bridge/audit/audit-<pid>.jsonl`；`[audit]` 新增 `retention_days`（默认 30，合法 `0..=3650`，0 关闭时间清理）与 `max_total_bytes`（默认 50 MiB，合法 `0..=1 TiB`，0 关闭总量清理）；非法值在配置解析中报错并包含字段名与范围；`--check-config` 展示生效路径、单文件阈值与保留配置；现有审计追加与 `max_bytes` 轮转保持正常。

**Blocked by:** None (can start immediately)

**Status:** resolved

- [x] 默认审计路径及默认值常量更新，自定义 `[audit] path` / `SSH_BRIDGE_AUDIT` 仍按绝对路径覆盖。
- [x] `AuditSettings` 与策略 `[audit]` 解析支持两个新字段；默认/上下界/0 关闭/非法值测试通过。
- [x] 审计写入、轮转与现有集成测试适配新默认路径，`--check-config` 输出包含新配置且保持只读。

## 验证记录

- `audit::tests`：默认路径含 `audit/` 子目录；`from_section` 默认、0 关闭、上界与越界错误通过。
- `policy::tests::audit_section_is_validated`：默认 30/52428800、正值解析与 3651/-1/字符串/1.5/超上界拒绝通过。
- `--check-config` CLI 测试输出：`...\audit\audit-<pid>.jsonl max_bytes=8388608 retention_days=30 max_total_bytes=52428800`，仍只读不建目录。
