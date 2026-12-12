# 03: skill 补主机清单用法并同步 magpie

**What to build:** agent 不再靠猜主机名或用户名：skill 明确「不确定主机时先空参调用 `terminal_exec` 取别名清单，
用别名而不是猜 `user@ip`」，并让改动真正进入 agent 读的那份 skill。

**Blocked by:** None (can start immediately)

**Status:** resolved

- [x] `skills/ssh-bridge/SKILL.md` 增加该规则与一个正反例
- [x] 同步到 `~/.config/magpie/library/skills/ssh-bridge/SKILL.md`，`magpie library sync` 成功
- [x] frontmatter 仍可被 YAML 解析（`name` + `description`）

## 验证记录

- 新增小节「主机：先拿清单，别猜」，给出证据（审计里 `host="x"` 与猜错用户的两次失败）。
- 仓库副本与 magpie library 副本内容一致；`magpie library sync` 输出 `✓ written into …`。
- PyYAML 解析 frontmatter 通过，`name`/`description` 两个键，规则文本存在。
