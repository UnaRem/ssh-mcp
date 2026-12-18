# 02: 命令段元数据随观察协议增量下发

Status: resolved

**What to build:** 每次 `terminal_exec` 在服务端形成一个命令段（id、命令原文、pwd、start_seq/end_seq、开始时间、耗时、退出码、状态、修订号），随观察协议下发到观察页；状态在哨兵到达时变为成功/失败，终端断开时为未完成，模型侧超时不改变状态；新增 `blocks`、`blocks_cursor`、`line_blocks` 可选字段，旧 `lines` 与 cursor 语义不变；模型工具与 CDP 输出不变。

**Blocked by:** 01

- [x] 命令写入成功后才产生可见命令段；发送失败不留下幽灵段；运行中命令即使尚无输出也有段头
- [x] 哨兵到达更新退出码、耗时、end_seq 与状态；无新输出时也能推送纯命令段更新帧
- [x] 命令运行中终端关闭或断线时状态变为未完成；模型侧超时后仍在运行、哨兵晚到仍正确更新
- [x] 已结束命令段最多保留 256 个；快照只带与保留行相交的已结束段与运行中段；行按服务端归属携带 block id
- [x] 旧协议字段与 CDP/模型读屏输出保持不变，WebSocket 快照与增量携带新增可选字段且多客户端一致

## 验证记录

`cargo test -p ssh-bridge --lib terminal::tests` 26 项、`cargo test -p ssh-bridge --test web_observer --test cdp` 16 项通过。覆盖：隐藏段扣住其行直到提交、写失败无幽灵段、超时保持 running 且哨兵晚到转 ok、未完成、256 段淘汰、快照过滤（满缓冲边界与清屏）、增量同帧携带 lines/runs/line_blocks/blocks 对齐、纯命令段更新帧、旧字段与 CDP 输出不变。

## Comments

- ponytail-review 修复：隐藏段与行归属竞态（`pending_block_limit` + `clip_lines_to_limit`）；Spec 轴修复：快照按实际返回最旧行过滤、清屏后不返回无行旧段。
