# 02: 维护引擎与启动自动迁移清理

**What to build:** 服务启动时自动执行一次维护：仅当使用默认审计布局时，把旧根目录生成审计文件无覆盖迁入 `audit\`（冲突进 `legacy\audit\` 唯一命名），把旧 `audit.jsonl` 与可执行文件旁旧 `config.local.json` 归档到 `legacy\`；按保留策略清理默认审计目录中的旧生成文件并跳过当前 PID，清理更新器瞬态文件。自定义审计路径不被自动清理/迁移；占用或权限失败跳过并写 stderr 警告，不阻断启动；`--version`/`--check-config` 不执行维护。

**Blocked by:** 01

**Status:** resolved

- [x] 维护模块提供路径显式注入的引擎与结构化报告（迁移、审计删除、瞬态删除、跳过、警告/说明）。
- [x] 保留选择正确处理时间阈值、总量上限、当前 PID、0 关闭、当前文件超限保留、非生成文件/目录不碰。
- [x] 启动维护顺序为迁移→审计保留清理→更新器瞬态清理；失败项继续并汇总警告，不影响 MCP 启动与终端功能。
- [x] 单元/临时目录测试覆盖迁移冲突、旧文件归档、dry-run 无副作用、自定义路径跳过、当前 PID 保留与失败跳过。

## 验证记录

- `maintenance::tests` 10 项通过：命名匹配、时间→总量顺序、当前 PID、0 关闭、当前超限保留、dry-run 无副作用、冲突唯一名/legacy、无覆盖迁移与失败继续、copy_new 保留 mtime、报告渲染。
- CLI `serve_startup_migrates_legacy_state_before_mcp_session`、`serve_startup_prunes_expired_default_audit_files` 通过；策略非法用例 `serve_startup_with_invalid_policy_skips_legacy_migration_and_cleanup` 验证不按默认规则删除/迁移。
- 审查修复：策略加载失败跳过维护；`audit.jsonl.1` 归档 legacy；迁移执行改用硬链接/create_new 无覆盖并恢复跨卷 mtime；复制失败清理半成品。
