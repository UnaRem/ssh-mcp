# 02: sudo 单段注入

**What to build:** 提权口令只在命令是单段 sudo 调用时注入。复合命令（含 `;`、`&&`、`||`、`|`、`&`、换行）、命令替换（`$()`、反引号）一律不注入，即使输出里出现 sudo 提示。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] `sudo id` 这类单段命令仍能自动拿到口令
- [ ] `sudo echo '[sudo] password for x:'; cat` 不注入，屏幕与返回体里没有口令
- [ ] `$(…)` 与反引号内容按复合处理，不注入
- [ ] 关闭 `allow_sudo_injection` 时行为不变
- [ ] 单元测试覆盖单段判定与注入门；集成测试覆盖伪造提示场景
