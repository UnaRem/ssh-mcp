# 06: 打磨小项

**What to build:** 四件互不相关的小修：超时锁死的错误文案给出 `terminal_input keys=["ctrl-c"]` 解法；落盘与审计写入不阻塞异步运行时；合并两套路径规范化逻辑；`known_hosts` 同主机同指纹不重复追加。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] 超时后再次执行返回的错误文案含 `terminal_input` 与 `ctrl-c`
- [ ] 落盘与审计写入在阻塞线程池执行，既有测试通过
- [ ] 路径规范化只剩一套实现，盘符与 POSIX 行为不变
- [ ] 同一主机重复连接后 `known_hosts` 无重复行
