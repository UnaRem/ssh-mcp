# 05: CI 靶机集成

**What to build:** CI 的 ubuntu job 起一个容器 sshd，导出 `SSH_BRIDGE_TEST_*` 后执行完整测试，集成用例真实运行；windows job 维持跳过。

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] ubuntu job 中集成用例实际执行（输出显示运行数量，而非跳过）
- [ ] 靶机参数（端口、用户、口令或密钥）通过环境变量传入，不写死凭据
- [ ] windows job 仍通过（集成用例跳过）
- [ ] 同一套容器配置在本地可复现一次
