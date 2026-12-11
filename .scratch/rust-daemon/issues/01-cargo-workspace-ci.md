# 01: Cargo workspace 与 CI 骨架

**What to build:** 仓库根有 Rust workspace，`crates/ssh-bridge` 能编译并跑测试；CI 在 ubuntu 与 windows 上执行
fmt / clippy / test，作为后续所有票的闸门。Bun 实现已归档到 `legacy/`，不再参与构建。

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] `cargo build`、`cargo test` 在仓库根通过（workspace 成员为 `crates/ssh-bridge`）
- [ ] `cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 无输出
- [ ] CI 在 ubuntu-latest 与 windows-latest 两个矩阵上都跑通
- [ ] `target/` 不入库；仓库内没有指向已移走的 `src/`、`package.json` 的失效指引
