# 03: 配置开关、间隔与校验

**What to build:** 用户可以在 `[web]` 中通过 `host_status` 与 `host_status_interval_ms` 控制机器状态采集；非法值在配置解析与 `ssh-bridge --check-config` 中明确报错；关闭后服务端不轮询、不推送 `host_status`，观察页不显示浮窗和重开入口。

**Blocked by:** 01

**Status:** resolved

- [x] `[web]` 支持 `host_status`（默认 `true`）与 `host_status_interval_ms`（默认 `2000`，合法范围 `500..=60000`）；关闭开关时不启动机器状态轮询。
- [x] 非法间隔（如 `0`、`499`、`60001`、非数字）返回包含字段名与合法范围的错误；`--check-config` 与正常启动路径均显式暴露该错误。
- [x] 关闭 `host_status` 后观察页不收到机器状态帧，不显示浮窗及重开入口。
- [x] 现有配置与测试同步更新；新增解析/默认值/边界/关闭行为的自动化测试。

## 验证记录

- `web_section_defaults_and_overrides` 与 `web_host_status_interval_is_range_checked` 通过，覆盖默认值、自定义、0/499/60001 与非数字拒绝。
- CLI `check_config_rejects_out_of_range_host_status_interval` 通过，`--check-config` 在 stderr 指出字段与范围并在 stdout 标记 policy error。
- `web_observer::host_status_disabled_sends_no_status_and_does_not_probe` 通过：关闭时无 `host_status` 帧且探测调用数为 0。
- 审查后加固：`RawWeb.host_status_interval_ms` 改为 `toml::Value` 解析，非数字/负数/布尔值也返回带 `web.host_status_interval_ms` 与 `500..=60000` 范围的可读错误；页面在 WebSocket 断开/重连时清空缓存机器状态，关闭开关后不会残留浮窗或重开入口。
