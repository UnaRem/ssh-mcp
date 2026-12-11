# 02: 连接内核与单终端 exec

**What to build:** MCP 以 stdio 起服务，暴露第一个可用工具：对一台远端主机执行命令并返回可判定的结果。
连接复用、host key 校验（tofu/strict）、密码与公钥认证在这一票里定型；命令边界由哨兵判定，超时只表示桥停止等待。

**Blocked by:** 01

**Status:** resolved

- [x] MCP 客户端能列出工具并调用执行，返回 `[terminal | state | pwd | last_exit_code]` 状态头
- [x] stdout 与 stderr 分离；`exit_code != 0`、`timed_out`、`truncated` 都是数据而不是工具错误
- [x] 超时后返回已到达输出与真实总量，文案不声称「命令已终止」
- [x] 同一主机两次调用复用同一条连接，结果回报 `connection: new | reused`
- [x] 未知主机返回可用主机清单；host key 不匹配返回指纹与已记录条目
- [x] 契约测试锁死工具名与参数集合，未知参数被拒绝

## 验证记录

靶机：WSL `Ubuntu-24.04` 内的 sshd，`127.0.0.1:2222`，用户 `bridge`（见 `test-target.md`）。
`cargo fmt`/`clippy -D warnings`/`cargo test`（含真实靶机的 9 条集成测试）全绿；MCP 面用 `initialize → tools/list → tools/call` 实测。

## 已知限制（后续票处理）

- `pwd` 是 exec 外层 shell 的目录，不反映命令内部 `cd`；持久 shell 属票 03。
- `state` 固定 `IDLE`；终端状态机属票 03。
- 密码只从 `SSH_BRIDGE_PASSWORD` 一处读取；多来源与擦除属票 08。
- ssh config 只认 `Host/HostName/User/Port/IdentityFile`；`Include`/`Match`/`ProxyJump`/agent 未支持。
- 远端登录 shell 必须是 POSIX shell（`bash -lc` 包裹）；fish/csh 会因语法差异失败。
- known_hosts 用桥自有格式，不兼容 OpenSSH 语法。
