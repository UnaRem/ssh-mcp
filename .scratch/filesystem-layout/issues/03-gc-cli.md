# 03: ssh-bridge gc 命令行

**What to build:** 新增 `ssh-bridge gc [--dry-run] [--audit-dir <dir>] [--help]`。默认执行与启动相同的维护并输出可读摘要；`--dry-run` 只报告计划不建目录/不移动/不删除；`--audit-dir <dir>` 只对显式目录中的生成审计文件执行保留清理；参数错误、缺失目录或配置非法时明确报错非零退出；逐个文件失败不影响其他项并在摘要列出跳过原因。

**Blocked by:** 02

**Status:** resolved

- [x] `main` 新增 `gc` 子命令解析，`--help` 展示用法，未知/重复/缺值参数报错并返回 2。
- [x] 默认 `gc` 复用维护引擎并输出迁移/删除/跳过/字节摘要；策略加载失败拒绝清理。
- [x] `--audit-dir` 校验目录存在且为目录，只处理其中匹配生成命名的审计文件；`--dry-run` 严格只读。
- [x] CLI 进程测试覆盖帮助、参数错误、缺失目录、dry-run、实际清理、跳过项、配置非法与配置开关。

## 验证记录

- `tests/cli.rs` 28 项通过，新增 gc 用例覆盖：`--help`/未知/重复/缺值/缺失目录；非法策略拒绝且不清文件；`--dry-run` 预览不改文件；实际清理旧 `audit-<pid>.jsonl`/`.1` 保留未过期与非生成文件；默认迁移旧审计与单文件归档；零保留开关关闭清理。
- 维护单元测试覆盖报告跳过列表与启动警告渲染；`docs/uninstall.md` 提供完整卸载步骤。
- `--version`/`--check-config` 不再触发维护，`check_config_does_not_migrate_legacy_state` 通过。
