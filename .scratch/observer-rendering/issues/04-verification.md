# 04: 验收：自动化检查与浏览器三场景视觉自检

Status: resolved

**What to build:** 对前三个票做端到端验收：运行构建、格式/静态检查与相关测试；用浏览器对真实观察页走正常主流程、空数据/异常态、窄屏三场景并截图自检；按仓库要求完成双检闭环并记录证据。

**Blocked by:** 03

- [x] `cargo test` 相关套件与 `cargo fmt --check` / `cargo clippy` 通过
- [x] 浏览器验证正常主流程（命令段成功/失败/运行中、stderr、SGR、OSC 8 链接、粘性段头、自动跟随、查找高亮）并留存截图
- [x] 浏览器验证空数据/连接断开局与 420px 窄屏布局并留存截图
- [x] 视觉自检发现的重叠/截断/对齐/对比度问题已修复并复验
- [x] ponytail-review 与 code-review 闭环完成，仅修复 Blocker/Major

## 验证记录

- 自动化：`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 全绿（149 单元 + 6 cdp + 14 cli + 76 integration + 10 web_observer）。
- 浏览器验收见 issue 03 验证记录与 `%TEMP%/obs-final-*.png` 截图。
- 双检闭环第 1 轮 ponytail-review：6 项 Must fix（样式段帧预算、隐藏段行归属竞态、查找打开抢滚动、查找打开键盘转发、零输出段不跟随、私有 CSI `m` 误判）全部修复；同时处理客户端上限、查找期间 blocksOnly 不整屏重绘、`u16` 样式存储、补充边界测试。
- 双检闭环第 1 轮 code-review：
  - Standards 轴：无代码红线；报告领域术语与协议字段名冲突、issue Status 行格式；已更新 GLOSSARY/spec 说明并修正 issue 格式。
  - Spec 轴：报告客户端段裁剪漏纯元数据帧、段头跳转误关自动跟随、晚到未知输出被置顶、满缓冲/清屏快照段过滤边界；全部修复并补测试复验。其余为现有遗留限制或建议项。
  - 修复后复跑 fmt/clippy/test 与浏览器复验通过，未进入第 2 轮。
