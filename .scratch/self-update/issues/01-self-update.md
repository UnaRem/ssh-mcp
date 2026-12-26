# 01: `ssh-bridge update` 自更新本机二进制

Status: resolved

**What to build:** 新增本地 CLI 子命令 `ssh-bridge update`：从 `UnaRem/ssh-mcp` 最新 Release 下载当前平台的固定名 zip，按 `SHA256SUMS.txt` 校验后解出二进制、用 `--version` 冒烟并与当前版本比较；仅当发布版更新时替换当前可执行文件（`current_exe()`），不修改配置/凭据/known_hosts，不自动重启已有 MCP 进程。发布流水线同时生成并上传 `SHA256SUMS.txt`。

**Blocked by:** None

- [x] `ssh-bridge update` 支持 windows-x64 与 linux-x64，其它平台明确报错；固定直链不查 GitHub API；不需要参数，`--help` 说明用法
- [x] 下载 `SHA256SUMS.txt`（缺失时带警告兼容旧 Release，存在但缺当前资产/格式错误/哈希不匹配则失败）与固定名 zip；解出二进制并运行 `--version` 解析版本
- [x] 发布版更高才替换 `current_exe()`；同版本报最新不替换；当前版本更高不降级；成功退出码 0，网络/校验/替换错误非零且 stderr 有可读原因
- [x] Linux 原子重命名替换；Windows 支持替换运行中的 exe（旧文件备份），下次启动或更新时清理遗留备份
- [x] 只替换二进制，不覆盖配置与 `config.example.toml`，不自动结束 MCP 进程；输出提示重启 MCP 客户端/agent
- [x] Release 流水线在发布 job 生成并校验 `SHA256SUMS.txt`，与 zip 一起上传 Release

## 验证记录

- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。
- `cargo test --workspace` 全绿：lib 164（其中 `update::tests` 14 项；2 个 Unix-only 探测用例另在 Unix 编译为 16 项）、cdp 6、cli 17、integration 76、web_observer 11。覆盖平台映射、覆盖地址校验、校验和解析/缺失/不匹配、zip 解包、版本解析、更新/同版本/当前更高/探测失败/超时/超限、旧备份与中断候选清理；`tests/cli.rs` 3 项覆盖帮助/参数错误、网络失败退出码、真实复制二进制的下载→校验→解包→`--version` 探测→同版本不替换全流程。
- 本地发布源替换冒烟（Windows）：把当前 `0.3.0` 复制为临时 `ssh-bridge.exe`，发布 zip 内放版本字符串改为 `9.9.9` 的同构二进制并附 `SHA256SUMS.txt`；`SSH_BRIDGE_UPDATE_BASE_URL=http://127.0.0.1:19641 ssh-bridge.exe update` 输出「已更新到 ssh-bridge 9.9.9（原 0.3.0）」，退出后目标 `--version` 为 `9.9.9`；同版本再次更新报「已是最新版本」且不替换；手动放置的 `ssh-bridge.old-0123456789ab.exe` 在下一次启动 `--version` 时清理，目录无更新残留；`http://example.com` 覆盖被拒绝。
- 真实 GitHub Release 冒烟（临时副本）：HTTPS 下载真实 `releases/latest/download/ssh-bridge-windows-x64.zip`，因当前旧 Release 无 `SHA256SUMS.txt` 按设计输出警告并继续，校验新二进制 `--version` 后报告「已是最新版本 ssh-bridge 0.3.0」并以 0 退出。
- Release 工作流经 PyYAML 解析通过；在临时 dist 复跑 `sha256sum ssh-bridge-*.zip | sort -k2 > SHA256SUMS.txt && sha256sum -c SHA256SUMS.txt` 全部 OK。

## Comments

- ponytail-review / code-review 后修复：
  - 下载加 300s 总超时，`--version` 探测加 30s 超时并杀子进程；候选文件写入后 `sync_all()` 落盘。
  - 启动清理同时回收 `.old-*` 旧备份与 `.update-*` 中断候选，严格匹配 `{stem}.(old|update)-<12 位小写十六进制>[.<ext>]`，不误删用户同前缀文件；`update_current` 与 `main` 不再重复清理。
  - `SSH_BRIDGE_UPDATE_BASE_URL` 限制为 HTTPS 或回环 HTTP（127.0.0.1/localhost/[::1]），并在 ADR/spec 中登记为测试/镜像覆盖。
  - 补齐 `.scratch/self-update/spec.md` 与 ADR-0006。
- 未处理（非阻塞）：`update.rs` 与 `tests/cli.rs` 的本地 HTTP 测试桩重复；测试桩不在生产路径，保留各自隔离实现（单元与集成测试无法共享 `cfg(test)` 模块）。
- 远程 CI / Release v0.4.0 的 Linux 失败根因：`tests/cli.rs` 把 Linux debug ELF（约 186 MB）以 Stored 方式塞进测试 zip，超过更新下载上限 128 MiB；改为 Unix 用输出同版本号的 shell 小脚本作候选（Windows 仍用真实 exe），两边都真实执行 `--version` 探测。修复后在 WSL Ubuntu 24.04 复跑 `cargo test --workspace` 全绿（lib 166、cdp 6、cli 17、integration 76、web_observer 11），目标用例从超限失败变为 0.11s 通过。

