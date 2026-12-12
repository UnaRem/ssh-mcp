Status: ready-for-agent

# Spec：按审计日志暴露的问题加固（策略/审计/教学）

## Problem Statement

本机 28 次真实调用的审计暴露三类问题：

1. **破坏性命令被放行**：`rm -rf /data/strata/models/swift-iq3_s /data/strata/packs/swift-iq3_s` 成功执行。
   黑名单模式只认内置红线，红线规则只有「命令 + 参数前缀」，无法表达「这个命令可以跑，但不要碰 /data」。
2. **审计不足以复盘**：每行只有 `ts/tool/host/terminal/command/ok/duration_ms/result_bytes`，
   没有 `timed_out`、`truncated`、`connection`、`state`，无法判断哪些调用接近 5 秒上限、是否被截断、连接是否复用。
3. **调用方猜主机**：2/28 次失败是 host 写错（`x`、`unarem@192.168.1.21`），说明 agent 没先取主机清单。

## Solution

- 红线规则支持**路径前缀**：命令与参数前缀匹配后，只要 argv 里任一绝对路径落在受保护前缀下就拒绝。
  给 `lan` 加一条「`rm -rf` 不得触及 `/data`」的红线。
- 审计行补 `timed_out`、`truncated`、`connection`、`state` 与策略摘要（模式/命中规则），缺省时不出现。
- skill 增加一条通用规则：不确定主机时先空参调用 `terminal_exec` 取清单，再用别名。

## User Stories

1. 作为一个运维者，我想让 `rm -rf /data/...` 在发送前被拒并说明命中的规则，这样一次路径写错不会毁掉数据目录。
2. 作为一个运维者，我想让 `/tmp`、项目目录下的删除照常执行，这样加固不会把日常运维也挡掉。
3. 作为一个运维者，我想让红线规则能表达「命令 + 参数前缀 + 受保护路径」，这样不必为了一个目录切到白名单。
4. 作为一个复盘的人，我想在审计行里看到 `timed_out`，这样我能找出贴着 5 秒上限的调用。
5. 作为一个复盘的人，我想看到 `truncated` 与结果字节数，这样我能判断输出预算是否被撑爆。
6. 作为一个复盘的人，我想看到 `connection`（new/reused），这样我能验证连接复用是否生效。
7. 作为一个复盘的人，我想看到 `state`，这样我能区分正常结束与被中断/被接管的调用。
8. 作为一个复盘的人，我想在审计行里看到策略模式与命中的规则名，这样我能区分「命令失败」与「策略拒绝」。
9. 作为一个审计者，我想让不适用的字段整字段省略而不是写 null，这样行更短、解析更简单。
10. 作为一个模型，我想在 host 不确定时先拿到可用别名清单，这样我不会瞎猜 `x` 或错误的用户名。
11. 作为一个模型，我想在拒绝时看到规则名与受保护路径，这样我能换一个合规的写法。
12. 作为一个维护者，我想让新规则与字段都有测试锁定，这样后续改动不会悄悄放宽策略或丢字段。

## Implementation Decisions

**策略：路径前缀红线**

- 红线规则新增可选字段 `path_prefixes: string[]`（配置 `path_prefixes = [...]`）。
- 匹配顺序：命令名匹配 → `args_prefix` 逐项相等（未配置则跳过）→ 若配置了 `path_prefixes`，
  取 argv 中所有以 `/` 开头的 token，规范化（折叠 `.`/`..`、去重复分隔符）后判断是否落在任一前缀下；
  任一命中即拒绝，规则名进入 `policy_denied.rule`。
- 未配置 `path_prefixes` 的规则行为不变；白名单模式同样适用红线。
- 只做词法判定，不解析符号链接，也不跟踪 `cd` 之后的相对路径：`cd /data && rm -rf x` 无法静态拦截，
  带绝对路径的删除（`rm -rf /data/x`）必须命中。

**本机配置（非代码）**

```toml
[[redlines]]
name = "no-data-delete"
command = "rm"
args_prefix = ["-rf"]
path_prefixes = ["/data"]
```

写入 `~/.ssh_bridge/config.toml`，并同步到 README 的配置示例。

**审计字段**

- `terminal_exec` 行新增：`timed_out`（bool）、`truncated`（bool）、`connection`（`new|reused`）、`state`（`IDLE|RUNNING|...`）。
- 所有行新增策略摘要：`policy_mode`（`blacklist|whitelist`）、`policy_rule`（仅拒绝时，已有）。
- 不适用时整字段省略，不写 `null`；现有字段与顺序尽量不变（JSON 对象，顺序无契约意义）。
- 时间戳维持 RFC3339 UTC（本轮不改时区）。

**教学**

- `skills/ssh-bridge/SKILL.md` 增加：「不确定主机时，先不传 host 调一次 `terminal_exec`，返回里是别名清单；
  用别名而不是 `user@ip` 猜用户名。」同时更新 `~/.config/magpie/library/skills/ssh-bridge/SKILL.md` 并 `magpie library sync`。

## Testing Decisions

**什么算好测试**：只断言外部可观察行为——工具返回的错误码与规则名、审计行的字段；不测内部匹配函数名或日志文本。

**接缝**

1. **MCP stdio 工具面**（既有）：策略拒绝、审计字段都从这里断言，不新开接缝。
2. **纯函数单测**（既有先例 `policy.rs` 的 tests）：红线匹配的路径规范化与边界，留在单元测试里。

**用例**

- 单元：`rm -rf /data/x` 命中；`rm -rf /tmp/x` 不命中；`rm -rf /datax` 不命中（前缀按路径段比较）；
  `cd /data && rm -rf x` 命中；未配置 `path_prefixes` 的旧规则行为不变。
- 集成（真实靶机）：执行 `rm -rf /data/ssh-bridge-probe` 被 `policy_denied` 且规则名为 `no-data-delete`，
  远端未创建/未删除任何东西；执行 `rm -rf /tmp/ssh-bridge-probe` 放行。
- 集成：一条超时命令的审计行带 `timed_out=true`；普通命令带 `connection` 与 `state`；transfer 行保持现有
  条目数与 sha256。
- 回归：既有 119 单元 + 70 集成 + 9 Web + 6 CDP 全绿。

**先例**：`policy.rs` 的 `compound_commands_are_rejected_when_any_unit_hits`、`tests/integration.rs` 的
`policy_rejection_has_no_side_effect_and_creates_no_terminal`。

## Out of Scope

- 启动日志落盘（MCP stderr 持久化）——下一轮。
- 审计时间戳本地化。
- 把 `lan` 迁到白名单模式；本轮只加一条删除红线。
- 远端符号链接解析与真实沙箱（黑名单模式仍不声称路径隔离）。

## Further Notes

证据：`~/.ssh_bridge/audit.jsonl` 28 行（2026-12-11T17:48Z–2026-12-12T05:59Z），其中 2 次 host 写错、1 次
`rm -rf /data/...` 放行。设计判据见 `docs/domain.md` 与 `docs/adr/0002`、`docs/adr/0004`。
