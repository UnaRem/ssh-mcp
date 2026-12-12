# 03: 进程级文件隔离

**What to build:** 多个桥进程不再写同一个历史文件。溢出落盘文件名带进程 id；审计默认按进程分文件；显式配置共享审计路径时，`--check-config` 提示丢行风险。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] 同一 host/terminal/stream 在两个进程里产生不同落盘文件名，内容互不混杂
- [ ] 审计默认路径含进程 id，轮转只影响本进程文件
- [ ] 显式 `[audit] path` 仍被尊重，`--check-config` 输出共享风险提示
- [ ] 既有落盘与审计测试更新并通过
