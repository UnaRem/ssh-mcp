# 02: 连接内核与单终端 exec

**What to build:** MCP 以 stdio 起服务，暴露第一个可用工具：对一台远端主机执行命令并返回可判定的结果。
连接复用、host key 校验（tofu/strict）、密码与公钥认证在这一票里定型；命令边界由哨兵判定，超时只表示桥停止等待。

**Blocked by:** 01

**Status:** ready-for-agent

- [ ] MCP 客户端能列出工具并调用执行，返回 `[terminal | state | pwd | last_exit_code]` 状态头
- [ ] stdout 与 stderr 分离；`exit_code != 0`、`timed_out`、`truncated` 都是数据而不是工具错误
- [ ] 超时后返回已到达输出与真实总量，文案不声称「命令已终止」
- [ ] 同一主机两次调用复用同一条连接，结果回报 `connection: new | reused`
- [ ] 未知主机返回可用主机清单；host key 不匹配返回指纹与已记录条目
- [ ] 契约测试锁死工具名与参数集合，未知参数被拒绝
