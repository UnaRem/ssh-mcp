# 10: 审计日志

**What to build:** 每次调用追加一行 JSON，记录时间、主机、终端、命令、结果字节数、耗时、是否被策略拦截、传输哈希；
文件只追加、按大小轮转，模型没有任何写入通道。

**Blocked by:** 06

**Status:** resolved

- [x] 每次工具调用产生恰好一行可解析 JSON，字段完整
- [x] 被策略拦截的调用同样留痕，带规则名
- [x] 模型尝试用 shell 写入审计文件或配置目录时被 `policy_denied` 拒绝（`redline:audit-write` / `redline:config-write`）
- [x] 超过配置大小后轮转，旧文件保留可读

## 验证记录

真实靶机：96 单元 + 55 集成全绿（32s）；fmt/clippy 干净。新增 8 条审计单元测试、6 条策略拦截单元测试、
6 条集成用例（含 20 并发不交错、轮转可读、`echo x > audit.jsonl` 被拦）。

路径默认 `~/.ssh_bridge/audit.jsonl`，`[audit] path` / `SSH_BRIDGE_AUDIT` 覆盖；`max_bytes` 默认 8 MiB，保留一份旧文件。
写失败不阻断调用，结果体带 `audit_warning` 与累计失败次数。

## 已知限制

- 只保留一份旧文件（历史上限约 2×`max_bytes`）；单行超过阈值时不切分。
- 变量拼接路径（`$HOME/...`）、`python -c`、脚本文件、`xargs`/`find -exec` 在黑名单模式下拦不住。
- 跨进程并发写同一文件不保证原子；参数反序列化阶段被 MCP 拒绝的请求不产生审计行。
