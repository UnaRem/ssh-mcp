# 14: 双平台发布与离线自检

**What to build:** 版本号变更即产出 windows-x64 与 linux-x64 两个自包含二进制，打包上传 Release；
产物在无网络条件下能通过 `--check-config` 与内建自检；保留「固定名资产永远指向最新版」的稳定直链。

**Blocked by:** 02, 03, 04, 05, 06, 07, 08, 09, 10, 11, 12, 13

**Status:** resolved

- [x] 版本号只来自一处（workspace `Cargo.toml`），`--version` 与之逐字一致，并有测试锁定
- [ ] 推送到主干且版本号变化时自动建 tag、构建两平台产物并挂 Release（**待 CI 首次推送确认**）
- [ ] 产物在离线环境跑 `--check-config` 与自检通过（Windows release 产物本地已验证；Linux 产物待 CI）
- [ ] 固定名资产直链指向最新版本（**待 CI 首次发布确认**）

## 验证记录

本地：119 单元 + 11 CLI + 70 集成 + 9 Web 测试全绿（43s）；fmt/clippy 干净。

- `cargo build --release -p ssh-bridge` 成功（约 12 MiB），`--version` → `ssh-bridge 0.1.0`。
- release 二进制在临时空配置上 `--check-config`：七项检查全部 `[ok]`，`result: ok errors=0 warnings=0`，退出 0，未创建任何目录。
- 两个 workflow 经 PyYAML 解析；agent 另做了 `bash -n`、PowerShell AST 解析与本地 `Compress-Archive` 打包实测。

`--check-config` 覆盖：ssh-config 别名、策略、审计、落盘、Web（非回环 bind 只 warn）、凭据（不回显口令）、生效的环境覆盖项；
有 error 时退出 1 并把原因写 stderr。

## 已知限制

- Linux 产物为 glibc 动态链接（ubuntu-22.04 构建 → 目标机需 glibc ≥ 2.35），未做 musl 静态产物；Windows 上无法本地验证。
- 自检不探测网络、不验证口令与目标可达性（离线自检的边界）。
- 审计/落盘目录不存在只提示，首次写入时创建；Web 端口占用不检测（自检不绑定）。
- 固定名直链与 tag 创建依赖 GitHub Actions，本地无观测。
