# 07: 传输：批量、双形状、哈希与沙箱

**What to build:** 本机与远端之间搬文件：一次调用可传多个条目，扁平的单条参数也被接受；
两端字节数与 sha256 可核对；路径限定在配置的沙箱目录内；参数写错时返回可直接复制的正确示例。

**Blocked by:** 06

**Status:** resolved

- [x] `entries[]` 与扁平 `op/local/remote` 两种形状都接受，单条结果逐条回报
- [x] 一次调用传 10 个文件只建一条 SFTP 通道，逐条给两端字节数与 sha256
- [x] 含二进制与特殊字符的文件传输后哈希一致，主终端不被污染
- [x] 沙箱外的路径被拒并返回 `policy_denied`；超过大小上限的文件被拒且原因明确
- [x] 参数形状错误时错误体附带一条可直接复制的正确参数示例

## 验证记录

真实靶机：71 单元 + 45 集成全绿（19s）；fmt/clippy 干净。新增 7 组靶机用例：批量 10 文件、跨 64 KiB 边界的
二进制往返、`exists`/`overwrite`、`not_found`、沙箱越界、形状错误带示例、单条与总大小上限。

配置（`~/.ssh_bridge/config.toml`）：

```toml
[transfer]
max_entry_bytes = 67108864
max_total_bytes = 268435456
local_sandbox = ["C:/work"]
remote_sandbox = ["/srv/app"]
```

`remote_sandbox` 与当前 host 的全局 `sandbox` 取并集；黑名单/白名单模式都会执行路径检查。

## 已知限制

- 沙箱是词法检查，不解析符号链接；符号链接仍可能指向沙箱外。
- 不自动创建父目录。
- `overwrite=true` 就地截断，传输中断可能留下部分文件。
- sha256 对账要多读一遍远端文件（下载场景两遍），以换取不污染终端。
- Windows 上远端 POSIX 路径不会被当成本机路径，本机侧必须配 `local_sandbox`。
