# 16: 输入通道与静默提权（terminal_input）

**What to build:** 向运行中的终端注入输入：控制符（Ctrl+C、Ctrl+D）、交互确认文本（`y\n`）与 sudo 口令。
模型能从交互式阻塞里脱身；遇到 sudo 提示符时由 Daemon 填充口令且不在屏幕/返回体里留下明文；人也能在接管时敲键盘。

**Blocked by:** 04

**Status:** resolved

- [x] 新增工具 `terminal_input`，参数 `{ host, terminal?, data?, keys? }`，`keys` 支持 `ctrl-c`/`ctrl-d`，与 `data` 互斥
- [x] 对运行中的命令发送 Ctrl+C 能中断它，终端回到 `IDLE`，后续命令可执行（被中断命令退出码 130）
- [x] 交互确认：命令读 stdin 时发送 `y\n`，命令继续并给出预期退出码
- [x] 输入不会被当作下一条命令解析（写入的是命令的 stdin，不是命令流）
- [x] sudo 提示符出现时，按 host 开关（票 08 提供）自动注入提权口令并回车
- [x] 注入的口令不出现在屏幕缓冲、工具返回与日志里；关闭开关的主机不会被自动填充
- [x] 契约测试把工具面更新为 6 个（`terminal_input` 落位）

## 实现要点

- 命令流仍走 shell 的 stdin；每条命令的 stdin 接远端 FIFO，`terminal_input` 向该 FIFO 写入——因此两流分离与哨兵边界不变。
- `ctrl-c` 走一条短控制通道，向远端 shell 所在进程组发 SIGINT（shell 装了 INT 陷阱，自己存活），命令以 130 结束。
- `ctrl-d` 关闭 FIFO 写端，让命令读到 EOF。
- sudo 提示符在输出流中匹配，命中且该 host 允许提权时把口令写入同一 FIFO；口令不进屏幕、返回体与审计。

## 验证记录

真实靶机：112 单元 + 69 集成 + 8 条 Web 协议测试全绿（39s + 0.3s）；fmt/clippy 干净。
覆盖：`read` 收到 `y\n` 后继续、`sleep 30` 被 Ctrl+C 中断且退出码 130、Ctrl+D 结束 `cat`、
sudo 注入成功且全链路搜不到口令、关闭开关时不注入、IDLE 时输入返回 `bad_input`。

## 已知限制

- 非 TTY 下部分程序行为与真实终端不同（无行缓冲、无回显）；全屏 TUI 仍不支持。
- FIFO 依赖远端 `mkfifo`；极端只读文件系统上不可用（会在建终端时报错）。
- SIGINT 只作用于当前命令的进程组；自行 daemon 化的子进程不受影响。
