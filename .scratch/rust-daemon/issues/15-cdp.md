# 15: CDP 北向（二期）

**What to build:** 在既有终端层之上增开 JSON-RPC over WebSocket 的北向，事件信封与观察页使用同一套类型；
自研运行时可以订阅终端输出、状态与接管状态，不需要改动终端实现。

**Blocked by:** 12

**Status:** resolved

- [x] WS 客户端可订阅指定终端的事件流，事件顺序与观察页一致（同一 feed、同一 cursor）
- [ ] 事件信封覆盖：输出增量、状态变化、策略拦截、接管与交还——**策略拦截没有独立事件源**，见已知限制
- [x] 关闭 CDP 时 MCP 与观察页行为不变（未开启时 `/cdp` 返回 404，路由不注册）
- [x] 终端层代码在引入 CDP 时没有改动（`terminal.rs`/`screen.rs` 零 diff）

## 验证记录

全量：119 单元 + 6 CDP + 11 CLI + 70 集成 + 9 Web 全绿（42s）；fmt/clippy 干净。

协议：`[web] cdp = true` 时挂载 `/cdp`；`terminal.subscribe` / `terminal.list`，通知 `terminal.snapshot` / `terminal.output` /
`terminal.state` / `terminal.takeover`；错误码 `-32700/-32600/-32601/-32602`。每连接独立 cursor，snapshot 与 result 同源。

测试覆盖：关闭时 404、握手与清单、订阅后 snapshot 与增量顺序、非法方法与参数、订阅全部自动纳入新终端、
观察页 WS 与 CDP 同时订阅时行内容与 cursor 一致。

## 已知限制

- 无鉴权；开启 `cdp` 等于把只读事件流暴露给绑定网段。
- 只支持订阅类方法；接管与输入仍走观察页 `/ws`。
- 策略拦截不单发事件（终端层没有该事件源），只体现为模型侧工具错误与终端状态。
- 不同终端之间不保证全局顺序（同终端内保证）。
