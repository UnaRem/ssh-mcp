# 01: 机器状态最小闭环（Linux 主机 + 字符浮窗）

**What to build:** 打开观察页并查看一台已就绪的 Linux 远端终端时，右上角出现字符画**机器状态浮窗**，显示当前**活动终端**所属主机的 CPU、load1/5/15、内存/交换、根分区、网络速率与 uptime，并按约 2 秒刷新；切换到同主机或不同主机的终端时浮窗跟随当前活动终端。服务端仅在观察页订阅该主机时探测，首次采样的 CPU 与网络速率为空，第二次采样后给出差值；没有观察者时不启动探测。

**Blocked by:** None (can start immediately)

**Status:** resolved

- [x] Linux 固定只读采样脚本经独立 SSH session 通道执行，不经终端池、命令策略或审计；`/proc/stat`、`/proc/loadavg`、`/proc/meminfo`、`/proc/uptime`、`/proc/net/dev` 和 `df -Pk /` 解析为纯函数并有夹具测试。
- [x] 观察协议新增 `host_status` 帧，包含 `host`（连接键）、`state`、`metrics`、`sampled_ms` 等约定字段；旧页面客户端忽略该帧，`/cdp` 与模型工具无变化。
- [x] 订阅终端即按主机建立观察关系；同一主机多个终端/多个客户端共享一个轮询任务；无观察者时停止并释放状态。
- [x] 观察页右上角显示字符画浮窗，包含当前活动主机各项指标与进度条，切换活动终端时自动切换主机；无活动终端时隐藏。
- [x] 测试：假 `HostProbe` + 真实 WebSocket 覆盖订阅触发、帧字段、首次 `null`、第二次采样数值、共享与停止；解析器夹具单测通过。

## 验证记录

- `host_status` 单测 5 项通过：Linux 夹具解析、首帧差分 `null`、错误可读性、stale 保留、40ms 超时探测 unavailable。
- `web_observer` 16 项通过：新增 5 项覆盖 live/首帧字段、CONNECTING 抑制与 unavailable/stale/恢复、多客户端共享与无观察者停止、配置关闭不探测、仅订阅主机探测与旧客户端忽略未知帧继续读 lines。
- `cargo test --locked --workspace` 全量通过（lib、cdp 6、cli 19、integration 77、web_observer 16）。

## Comments

- 审查后加固：生产 `SshHostProbe` 不再用连接键重新 `resolve` 目标（避免 IPv6/别名认证信息丢失），改为只在 `SshPool` 现有健康连接上打开 session；探测失败不标记连接失效、不重连，超时/错误/输出超限均显式 `channel.close()` 并留有 500ms 宿主调度宽限。
- 主机状态同步仅在终端 `state` 变化、订阅变化、注册表变化与状态 revision 变化时触发，行输出增量不再重复同步；指定终端订阅会按 observer 当前活动终端过滤，终端注销后停止主机观察。
