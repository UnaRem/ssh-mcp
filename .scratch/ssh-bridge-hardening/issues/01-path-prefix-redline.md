# 01: 红线的路径前缀匹配

**What to build:** 红线规则能表达「命令 + 参数前缀 + 受保护路径」：`rm -rf` 命中 `/data` 下的任何绝对路径时整条拒绝，
返回规则名；`/tmp` 与项目目录下的删除照常执行。

**Blocked by:** None (can start immediately)

**Status:** resolved

- [x] 红线规则新增可选 `path_prefixes`；未配置时行为与现在完全一致
- [x] argv 中的绝对路径按段比较（`/datax` 不命中 `/data`），`.`/`..` 先折叠
- [x] 相对路径不在词法判定范围内（不跟踪 `cd` 之后的 cwd）；带绝对路径的删除必须命中
- [x] 拒绝返回 `policy_denied` + 规则名，请求不发往远端、无副作用
- [x] `~/.ssh_bridge/config.toml` 加入 `no-data-delete` 规则，README 配置示例同步

## 验证记录

- 单元：`redline_path_prefixes_protect_a_directory`、`redline_path_prefixes_fold_dot_segments`、
  `redline_path_prefixes_must_be_absolute`；policy 单测 45 条全绿。
- 集成（真实靶机）：`redline_path_prefixes_block_protected_deletes_without_side_effects`——
  `/home/bridge/protected/...` 的 `rm -rf` 被 `policy_denied`（规则名 `no-data-delete`），文件仍在；
  同一命令在 `/tmp` 下放行。
- 全量：122 单元 + 6 CDP + 11 CLI + 71 集成 + 9 Web 全绿；fmt/clippy 干净。
- 本机 `--check-config` 显示 `redlines=1`，配置解析通过。

## 已知限制

- 只做词法判定：不解析符号链接，不跟踪 `cd` 后的相对路径（`cd /data && rm -rf x` 拦不住）。
