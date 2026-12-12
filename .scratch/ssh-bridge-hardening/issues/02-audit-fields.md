# 02: 审计行补可复盘字段

**What to build:** 每次调用的审计行能回答「超时了吗、被截断了吗、连接复用了吗、终端当时什么状态、走的哪种策略」。

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] `terminal_exec` 行带 `timed_out`、`truncated`、`connection`、`state`
- [ ] 所有行带 `policy_mode`；拒绝时仍带 `policy_rule`
- [ ] 不适用的字段整字段省略，不写 `null`
- [ ] 超时调用的审计行断言 `timed_out=true`；普通调用断言 `connection` 与 `state` 存在
- [ ] 现有字段与 transfer 的条目/sha256 不变
