# Triage 标签

技能用五个「状态角色」说话。本仓库每个角色的实际标签串与角色名相同（本地 tracker 即写入
issue 文件 `Status:` 行的值），无需映射。分类角色用 `bug` / `enhancement`。

| 角色              | 本仓库标签串      | 含义                       |
| ----------------- | ----------------- | -------------------------- |
| `needs-triage`    | `needs-triage`    | 待维护者评估               |
| `needs-info`      | `needs-info`      | 等待报告者补充信息         |
| `ready-for-agent` | `ready-for-agent` | 规格完整，可交给 AFK agent |
| `ready-for-human` | `ready-for-human` | 需人工实现                 |
| `wontfix`         | `wontfix`         | 不予处理                   |

技能提到某个角色（例如「打上 AFK-ready 标签」）时，用上表对应串。
