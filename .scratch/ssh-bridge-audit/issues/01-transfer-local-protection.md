# 01: 传输本机保护

**What to build:** `transfer` 在 put 与 get 两个方向上，本机路径命中受保护清单（桥配置目录、审计文件、凭据文件、`~/.ssh`）时拒绝该条目并返回 `policy_denied`；普通工作目录与临时目录不受影响。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] put 的 local 为受保护路径时，该条返回 `policy_denied`，消息含被拒路径与原因
- [ ] get 的 local 为受保护路径时同样被拒
- [ ] `~/.ssh` 下任意文件（含私钥）在两个方向都被拒
- [ ] 未命中保护的路径，put/get 行为与现在一致
- [ ] 多条目传输里，被拒条目不影响其余条目
- [ ] 集成测试覆盖两个方向，且不依赖真实远端内容（用临时文件）
