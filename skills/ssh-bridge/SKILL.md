---
name: ssh-bridge
description: "在远端 Linux 上做事时用这套桥：常驻终端、执行命令、增量读屏、阻塞等待、发送输入、批量传输。涉及远端/服务器/SSH/部署/日志/进程/文件搬运的任务优先用它，而不是本地 bash 或手写 ssh/scp。Keywords: ssh remote terminal exec screen wait transfer sftp sudo log tail server deploy."
---

# ssh-bridge：远端终端、执行、读屏、等待、传输

工具名可能带客户端前缀（如 `mcp__ssh_bridge_terminal_exec`）。本文一律写短名。

## 六个工具

| 工具 | 用途 | 关键参数 |
| --- | --- | --- |
| `terminal` | 管理终端：`create` / `list` / `close` | `host`、`op`、`label?`、`terminal?` |
| `terminal_exec` | 在终端里跑一条命令 | `host`、`command`、`terminal?`、`timeout_ms?` |
| `terminal_screen` | 读屏幕，增量 | `host`、`terminal?`、`since_cursor?`、`lines?` |
| `terminal_wait` | 等服务端条件成立 | `host`、`kind=pattern\|exit\|idle`、`arg?`、`timeout_ms?` |
| `terminal_input` | 给运行中的命令送输入 | `host`、`terminal?`、`data?`、`keys?`（`ctrl-c`/`ctrl-d`） |
| `transfer` | 本机↔远端搬文件 | `host`、`entries[]` 或扁平 `op/local/remote` |

## 主机：先拿清单，别猜

不确定有哪些主机、或不确定某台机器用哪个用户时：**先不传 `host` 调一次 `terminal_exec`**，返回里是 `~/.ssh/config` 的别名清单；
然后写别名（如 `lan`）。不要自己拼 `user@ip` 猜用户名——审计里两次失败都是这么来的（`host="x"`、`user@ip` 猜错用户）。

## 默认终端：不要每条命令都 cd

`terminal_exec` 省略 `terminal` 就落在该主机的默认终端 `main`，**cwd、export、退出码跨调用保留**。

```
✅ terminal_exec(host="lan", command="cd /srv/app && git status")
✅ terminal_exec(host="lan", command="pwd")          # 仍是 /srv/app
❌ terminal_exec(host="lan", command="cd /srv/app")  # 再单独跑 git status 也不会丢，但多一次往返
```

需要并行做两件事（编译 + 看日志）时用 `terminal(op="create", label="log_watcher")` 派生新终端；各终端互相隔离。

## 每次返回都有状态头

`[terminal | state | pwd | last_exit_code]`，另有 `stdout`/`stderr` 分离、`timed_out`、`truncated`、真实字节数。
命令失败、超时、截断都是**数据**，不是工具错误；只有桥自身问题才带 `error_code`。

## 5 秒上限：不要 sleep 轮询，用 wait

`terminal_exec` 的 `timeout_ms` 默认与上限都是 5000，超出只截断并回报。长任务不要占着调用干等：

```
❌ exec("sleep 30 && tail job.log")
✅ exec("nohup 长命令 > /srv/app/job.log 2>&1 & echo $!")   # 立刻拿 pid
✅ terminal_wait(host="lan", kind="pattern", arg="BUILD OK", timeout_ms=120000)
✅ terminal_wait(host="lan", kind="exit", timeout_ms=60000)
```

`terminal_wait` 的等待上限独立（默认 30s、最大 120s），等待期间不占模型轮次。

## 读屏用游标，不要反复拉全量

```
r1 = terminal_screen(host="lan")                    # cursor=42
… 一段时间后 …
r2 = terminal_screen(host="lan", since_cursor=42)   # 只返回新增行
```

屏幕已做 `\r` 覆写折叠与 ANSI 剥离，返回的是人眼可见文本。

## 输入：Ctrl+C 与交互确认

- 命令卡在 `y/n` 或 `read`：`terminal_input(host="lan", data="y\n")`。
- 命令跑太久：`terminal_input(host="lan", keys=["ctrl-c"])`，被中断命令退出码 130。
- 终端 IDLE 时输入会返回 `bad_input`（不排队、也不会变成下一条命令）。

## 传输：批量优先，哈希可验

```
✅ transfer(host="lan", entries=[{op:"put", local:"a.py", remote:"~/m0/a.py"},
                                 {op:"put", local:"b.py", remote:"~/m0/b.py"}])
✅ transfer(host="lan", op="put", local="a.py", remote="~/m0/a.py")   # 单条扁平形状也接受
```

每条回报两端字节数与 sha256；`overwrite` 默认 false，目标已存在返回 `exists`。
大文件走这里，不要 `cat <<EOF` 或把内容塞进命令。

## 策略与接管

- 命中红线（`mkfs`、`rm -rf /`、断网、读影子文件等）或白名单外 → `policy_denied`，请求**不发往远端**；换合规写法，不要原样重试。
- 黑名单模式**不做**路径沙箱检查，别把它当隔离。
- 终端被人接管时，模型指令返回 `locked_by_human`；等人类交还，不要重试。

## 出错先看 error_code

`unknown_host` 先空参调用 `terminal_exec`（不传 host）拿主机清单；`unknown_terminal` 看返回的活动终端；
`connect_failed` 会说明是否已尝试重连；重连成功后第一条返回带 `environment_reset=true`，此时目录与变量已丢，重新确认位置。
