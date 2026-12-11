# Rust 重写：单主机常驻守护进程 + 多逻辑终端

现状是 Bun/TS 的 MCP 桥（`src/` 3205 行、10 个测试文件，对外只有 `exec`/`transfer` 两个工具，见 `docs/domain.md`）。
2026-12-11 决定用 Rust 重写，形态改为常驻守护进程：复用一条 SSH 物理连接维护多个逻辑终端，补上指令策略引擎、
断线重连后的环境重置提醒、Web 观察/人类接管，并保留原子文件传输。选 Rust 而非在 TS 上扩展，依据是
russh + tokio 的单二进制分发、不依赖系统 ssh、常驻内存可控；TS 版的会话常驻、超时快照、SFTP、host key
行为作为参考实现保留，业务验收以 T01–T13 矩阵为准。

**Consequences**：`docs/domain.md` 中「对外只有两个工具」「不做 Web UI」「不做凭据托管」三条不变量对 Rust 版
不再成立，需各自出 ADR 重开；Bun 版的去留另定。
