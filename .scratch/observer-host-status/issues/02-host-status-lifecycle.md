# 02: 连接与异常生命周期

**What to build:** 当前活动主机的终端仍在连接、探测超时/失败、远端非 Linux，或之后恢复时，机器状态浮窗准确展示 `connecting`、`stale`、`unavailable`、`live` 状态；过期时保留上次成功指标并显示已过期时长与原因，不因为状态采集失败影响终端。

**Blocked by:** 01

**Status:** resolved

- [x] 主机所有活动终端均为 `CONNECTING` 时浮窗显示连接中且服务端不发起探测；出现就绪终端后才开始探测。
- [x] 单次探测超时 3 秒、失败或非 Linux 时，首次失败为 `unavailable` 并带错误原因；曾成功过则为 `stale`，保留上次 `metrics`/`sampled_ms`，带 `stale_ms` 与 `error`。
- [x] 同一主机同时最多一个在飞探测，失败后按轮询间隔重试；恢复成功后自动回到 `live`，过期内容清除。
- [x] 页面在 `connecting`/`stale`/`unavailable` 显示明确占位与原因，`stale` 指标置灰并显示过期时间；终端操作与页面其他功能不受影响。
- [x] 测试：假探测源覆盖连接中抑制、超时/失败/不可用、保留旧值、过期时长增长、恢复与新主机读数；无观察者时停止任务。

## 验证记录

- 单测 `hub_probe_timeout_marks_unavailable` 以 40ms 超时覆盖探测超时与无成功采样时的 unavailable。
- `web_observer` 覆盖 CONNECTING 时探测调用数为 0、错误 unavailable/stale 保持旧指标与 `stale_ms`、恢复 live 后清除 error。
- 浏览器实测 `u@beta:22` 显示连接中占位、`u@gamma:22` 显示状态不可用与原因、`u@delta:22` 显示灰化过期值与过期时间。
- 审查后加固：探测内部按 3 秒超时并在所有路径显式关闭 SSH 通道；hub 以 3.5 秒外层宽限兜底未按时的自定义探测源。`ssh::tests` 验证无连接探测不会登记连接槽或触发重连。
