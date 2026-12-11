# 16: 输入通道与静默提权（terminal_input）

**What to build:** 向运行中的终端注入输入：控制符（Ctrl+C、Ctrl+D）、交互确认文本（`y\n`）与 sudo 口令。
模型能从交互式阻塞里脱身；遇到 sudo 提示符时由 Daemon 填充口令且不在屏幕/返回体里留下明文；人也能在接管时敲键盘。

**Blocked by:** 04

**Status:** ready-for-agent

- [ ] 新增工具 `terminal_input`，参数 `{ host, terminal?, data?, keys? }`，`keys` 至少支持 `ctrl-c`/`ctrl-d`
- [ ] 对运行中的命令发送 Ctrl+C 能中断它，终端回到 `IDLE`，后续命令可执行
- [ ] 交互确认：命令读 stdin 时发送 `y\n`，命令继续并给出预期的退出码
- [ ] 输入不会被当作下一条命令解析（与命令边界哨兵互不污染）
- [ ] sudo 提示符（`[sudo] password for` 等）出现时，按 host 开关（票 08 提供）自动注入提权口令并回车
- [ ] 注入的口令不出现在屏幕缓冲、工具返回与日志里；关闭开关的主机不会被自动填充
- [ ] 契约测试把工具面更新为 6 个（本票后 `terminal_input` 落位）

## 设计前提

当前终端是 `bash --noprofile --norc -s` 的 exec 通道，stdin 被命令流占用，无法注入。
两条路线，选定后写进票内：

1. **PTY 终端**：交互与信号天然可用，但 stdout/stderr 合并、命令回显进屏幕——与既有「两流分离」的验收冲突。
2. **无 PTY + 边通道**：命令流走独立命名管道，每条命令的 stdin 另接可写 FIFO；Ctrl+C 用信号送进程组。
   保留分离，但实现复杂、依赖远端 `mkfifo`。

选 1 需要在 spec 里显式接受「分离只在非交互模式成立」；选 2 需要证明管道生命周期与断线恢复可控。
