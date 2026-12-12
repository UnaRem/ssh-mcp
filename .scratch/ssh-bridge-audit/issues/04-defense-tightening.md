# 04: 防线收紧

**What to build:** 观察页默认只允许回环地址：非回环 `web.bind` 启动即失败，除非显式设置 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1`（此时打警告）。黑名单模式拒绝 `eval`、`bash -c`、`sh -c` 这类动态构造，返回 `policy_denied` 与规则名 `redline:dynamic-exec`。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] `bind = "0.0.0.0"` 启动失败，错误说明无鉴权与放行方式
- [ ] 设置 `SSH_BRIDGE_WEB_ALLOW_REMOTE=1` 后启动成功并输出警告
- [ ] 回环地址行为不变
- [ ] `bash -c 'rm -rf /data/x'` 与 `eval "…"` 被拒，规则名 `redline:dynamic-exec`
- [ ] 普通 `bash script.sh` 与白名单模式行为不变
