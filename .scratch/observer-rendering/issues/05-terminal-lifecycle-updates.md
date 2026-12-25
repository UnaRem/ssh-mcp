# 05: 观察页即时反映连接中、就绪与关闭的终端

Status: resolved

**What to build:** 观察页在终端开始建连/启动远端 shell 时立即显示带连接中状态的 Tab，就绪后转为可用；终端关闭、启动失败、shell 自行退出或 SSH 连接换代时立即移除 Tab，不等待网络关闭或重连完成。活动终端被移除时切到剩余终端并重建屏幕；最后一个终端消失时清屏显示空态。

**Blocked by:** None

- [x] 终端开始建连即在观察页出现，`state=CONNECTING`；就绪后转 `IDLE`/`RUNNING`；连接中不能接管（页面禁用按钮，协议层也拒绝 `takeover`）
- [x] `close` / 启动失败 / shell 自行退出 / 断线换代时同步注销观察页登记，不等网络关闭或重连完成；重连中的旧一代终端立即从池与观察页移除
- [x] 观察页处理 `terminals` 列表时移除已不在列表里的 Tab；活动终端被移除时自动切到剩余终端并重建屏幕；全部移除时清屏显示等待空态
- [x] 建连占位在提前失败或 future 被取消时清理，不留下幽灵 Tab
- [x] 建连期间快照/增量帧不再把已有标签的自定义标签或状态写丢
- [x] 文件传输内部重连、建连内部重连等其它换代路径也会清理旧一代终端：终端调用前对齐连接代次，传输返回后立即对齐

## 验证记录

- `terminal::tests::spawn_registers_connecting_terminal_immediately_and_cleans_up_on_cancel`：本地挂起 TCP 握手验证建连占位立即登记为 `CONNECTING`、拒绝接管、取消后移除。
- `web_observer::registry_changes_push_connecting_and_removal`：验证 `CONNECTING` 状态、就绪状态切换与注销后空列表都即时推送。
- 无头 Chromium 对真实 `GET /` 页面 + 模拟 WS 帧走查 4 个场景：关闭非活动终端、连接中状态与禁用接管、就绪后状态清除与输出渲染（含自定义标签保留）、关闭活动终端/最后一个终端后的切换与空态；截图存于 `%TEMP%/obs-fix-*.png`（`obs-fix-connecting.png`、`obs-fix-empty.png`、`obs-fix-narrow.png`）。
- 窄屏 420×760：两个 Tab 与禁用接管按钮完整可见，无重叠或截断。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全部通过（lib 150、cdp 6、cli 14、integration 76、web_observer 11）。

## Comments

- 先写失败循环：页面在旧代码上 `worker 未移除`、`无 connecting 状态`、`接管按钮未禁用` 三项失败；终端占位测试在 3 秒内失败。
- ponytail-review / code-review 后修复：
  - reader 收尾先更新终止状态并同步注销观察页，再关闭输入泵，标签移除不再等待网络关闭。
  - `recover`、`ensure_healthy`、建连与传输路径按连接代次清理旧终端；只按 `<` 比较，避免误删并发重连后的新终端。
  - 抽取 `HostState::remove_where` 与统一收尾/注销辅助，消除 `recover` 中重复摘除代码；`ensureTerminal` 保留已有标签与状态并去掉重复赋值。
  - 修正 `web.rs` / `cdp.rs` 协议文档：补 `CONNECTING`、连接中拒绝接管，并说明就绪状态走 `state` 帧而非 `terminals` 列表。

