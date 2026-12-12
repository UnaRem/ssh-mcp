# 02: 审计行补可复盘字段

**What to build:** 每次调用的审计行能回答「超时了吗、被截断了吗、连接复用了吗、终端当时什么状态、走的哪种策略」。

**Blocked by:** None (can start immediately)

**Status:** resolved

- [x] `terminal_exec` 行带 `timed_out`、`truncated`、`connection`、`state`
- [x] 所有行带 `policy_mode`；拒绝时仍带 `policy_rule`
- [x] 不适用的字段整字段省略，不写 `null`
- [x] 超时调用的审计行断言 `timed_out=true`；普通调用断言 `connection` 与 `state` 存在
- [x] 现有字段与 transfer 的条目/sha256 不变

## 验证记录

- 单元：`AuditRecord::new` 新字段默认省略；既有 122 条单测全绿。
- 集成（真实靶机）：`audit_records_one_complete_line_per_exec` 断言 `policy_mode=blacklist`、`connection=new`、
  `state=IDLE`、`timed_out=false`、`truncated=false`；新增 `audit_records_timeout_and_terminal_state`
  断言 `sleep 3` 超时后 `timed_out=true`、`state=RUNNING`、`connection` 存在。
- 全量：122 单元 + 6 CDP + 11 CLI + 72 集成 + 9 Web 全绿；fmt/clippy 干净。
