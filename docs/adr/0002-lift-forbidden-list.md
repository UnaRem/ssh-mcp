# 作废「不做凭据托管 / Web UI / 常驻进程」三条禁令

`docs/domain.md` §6 明确不做 sudo 自动应答与 Web UI，并把常驻进程列为与边界冲突。Rust 版把这三项做成产品能力：
凭据只存在于 Daemon 内存、sudo 提示由 Daemon 静默填充、本地 Web 观察页支持人类接管、Daemon 常驻。
判据来自真实使用证据（`.scratch/rust-daemon/evidence-ssh-usage.md`）：一次会话 144 次调用里 `session` 零采用、
47% 的命令重复 `cd`、50 条命令靠 `sleep` 轮询、墙钟 21.7 小时跨四个时段。

**Consequences**：`docs/domain.md` 的这三条只对 `legacy/` 下的 Bun 实现成立。约束一并生效：策略规则外置且模型不可写；
审计文件 append-only；sudo 注入仅对配置中显式标注的主机启用，默认关。
