# Rust 版总体规划（v0.1）

目标：给 Windows / Linux 桌面上的编码 agent（Claude Code、Codex、pi 等）一个常驻 SSH 桥，
一条 SSH 物理连接、多台主机、每主机多终端，状态跨调用保留；内置指令策略、静默提权、增量读屏、
超时快照、原子传输、本地 Web 观察与人类接管；二期补 CDP 北向。

裁决记录：`docs/adr/0001`–`0004`。效率判据：`.scratch/rust-daemon/evidence-ssh-usage.md`（144 次真实调用）。

## 1. 非目标

- 不做远端 Windows、不做多用户、不做公网暴露（Web 只绑 127.0.0.1 或配置的隔离网网卡）。
- 不做 OS keychain：凭据仍是 `config.local.toml` 明文 + `SSH_*` 环境变量，按已定威胁模型。
- 不在本期做 CDP：一期只做 MCP + Web(WS)，CDP 作为独立票链尾段。
- 不保留 Bun 版的实现演进：`legacy/` 只作行为参考。

## 2. 架构

进程模型：一个 Daemon（stdio 挂 MCP 客户端），内部三块并发单元——
SSH 会话池（每 host 一条主连接 + N 条 PTY 通道 + 一条 SFTP 通道）、
屏幕/状态中心（每终端一份环形缓冲 + 状态机）、
北向网关（MCP stdio，绿色线程式任务；二期加 Web WS / CDP）。

数据流：工具调用 → 参数校验 → 策略引擎（发送前拦截）→ 终端选择（显式 id 或 host 默认）
→ 哨兵包裹下发 → 读通道累积 → 屏幕缓冲 → 增量/快照返回。
所有终端的返回都带状态头：`[term | state | pwd | exit]`，state ∈ IDLE / RUNNING / WAITING_INPUT / LOCKED_BY_HUMAN / RESET。

## 3. crate 结构

```
Cargo.toml                     workspace
crates/ssh-bridge/
  src/main.rs                  CLI：serve（stdio MCP）、--check-config
  src/config.rs                config.toml + ~/.ssh/config 解析、凭据注入
  src/ssh/{connect,known_hosts,auth}.rs
  src/terminal/{pool,session,sentinel,screen,state}.rs
  src/policy/{parse,rules}.rs
  src/sftp/{transfer,verify}.rs
  src/elevate.rs               sudo 提示监听与静默注入
  src/audit.rs                 append-only 审计
  src/mcp/{mod,tools}.rs
  src/web/{mod,ws}.rs          一期：观察页 + 接管
  src/cdp/                     二期（空目录不建，等票）
  tests/{t01..t18}.rs          集成测试，共用 tests/common/target.rs 起靶机
```

依赖（开工时锁版本）：`russh 0.66`（客户端）、`russh-sftp 4`、`tokio`、`rmcp 3`（features: `server`,`macros`,`transport-io`,`schemars`）、
`axum`（WS）、`toml`/`serde`、`shell-words`（语法拆解的第 0 层）、`zeroize`、`tracing` + `tracing-appender`、`sha2`。
单 crate 起步，需要拆 `core` 时再拆——现在拆只增加编译面。

## 4. 对外契约（6 工具）

| 工具 | 关键参数 | 返回要点 |
| --- | --- | --- |
| `terminal` | `op=create|list|close`、`host`、`label` | 终端 id/标签/状态/pwd/是否被接管 |
| `terminal_exec` | `host?`、`terminal?`、`command`、`timeout_ms?` | 状态头 + stdout/stderr 分离 + exit_code + timed_out + 截断前的真实总量 |
| `terminal_input` | `terminal`、`data`、`keys?` | 注入后的状态头；密码绝不回显 |
| `terminal_screen` | `terminal`、`since_cursor?`、`lines?` | 增量文本 + 单调 cursor + 总行数 |
| `terminal_wait` | `terminal`、`kind=pattern|exit|idle`、`arg`、`timeout_ms` | 命中事实 + 截至命中的输出游标 |
| `transfer` | `entries[]` 或扁平 `op/local/remote`、`overwrite?` | 每条两端字节数 + sha256 + 错误码 |

硬约束：只这 6 个；描述带 ASCII `Keywords:`；单段描述 ≤800 字符；契约测试断言名字集合与参数集合。
`terminal_wait` 与 5 秒上限并存：上限约束「返回给模型」，不约束「服务端能不能等」。

## 5. 配置、凭据、策略、审计

- 配置：`config.toml`（主机覆盖、策略、Web 端口、缓冲行数、TTL），用户级 + 项目级 `config.local.toml`（gitignore）。
  主机名与端口仍以 `~/.ssh/config` 为准，不复制成第二份真值（沿用 Bun 版判据）。
- 凭据：密码/私钥口令/sudo 口令三处来源——配置文件、环境变量、启动参数；入内存后 `zeroize`，永不进日志与返回体。
- 策略：`mode = "blacklist" | "whitelist"`，按 host 生效；复合命令按 `;` `&&` `||` `|` `$()` 拆成原子单元，任一命中即拒；
  路径沙箱限定可读写的绝对目录前缀；红线词典含 `mkfs`/`dd`/`rm -rf /`/网络自断/读 `/etc/shadow`。
  拦截返回 `policy_denied` + 命中的规则名，不发往远端。
- 审计：`audit.jsonl` 追加写，一条调用一行（时间、host、terminal、命令、结果字节数、耗时、拦截与否、sha256）；
  模型无权写该文件；轮转按大小。

## 6. 测试与靶机

- 靶机：CI 在 ubuntu runner 起容器化 sshd（非 root 用户 + 固定密码 + 固定 host key），Windows runner 只跑单元/契约/编译。
  本地开发用同一 compose 文件，`docker compose up -d target`。
- 断线注入：容器 `kill -9` 主进程 / `docker network disconnect` / 重启 sshd，三类都要覆盖。
- 共享夹具 `tests/common/target.rs`：起容器、等端口、注入 known_hosts、生成临时配置，测试结束回收。
- 验收：T01–T18（见证据文件 §5 与 Gemini 定稿 T01–T13）。每条先红后绿，测试名用领域词汇。

## 7. 阶段（每段都是可用的端到端切片）

| 段 | 内容 | 覆盖 |
| --- | --- | --- |
| P0 | 仓库整理：Bun 全量 `git mv legacy/`、根 Cargo workspace、`.gitignore` 加 `target/`、`.github/workflows/release.yml` 迁到 `legacy/` 并停止发版 | — |
| P1 | 连接内核：russh 连接、host key（tofu/strict）、认证、单终端 `terminal_exec` 走通 MCP | T01, T03 |
| P2 | 终端池：`terminal` 的 create/list/close、同主机多终端隔离、默认终端 | T02, T14 |
| P3 | 屏幕：环形缓冲、ANSI 清洗、`terminal_screen` 增量与 cursor | T04, T15 |
| P4 | 等待与后台：`terminal_wait`、后台任务句柄、超时快照自解释 | T03, T17 |
| P5 | 断线：心跳、指数退避重连、`ENV_RESET_DETECTED` 状态与首条响应警告 | T09 |
| P6 | 策略：语法拆解、黑/白名单、路径沙箱、`policy_denied` | T06, T07 |
| P7 | 传输：批量与扁平双形状、sha256、路径与大小上限、错误附 `example` | T08, T16, T18 |
| P8 | 凭据：sudo 提示监听、静默注入、零泄露断言 | T05 |
| P9 | 审计与落盘：append-only、1w 行缓冲上限与溢出落盘 | T10 |
| P10 | Web：观察页、多终端 Tab、WS 广播、随时挂载拉历史 | T11, T12 |
| P11 | 接管：`LOCKED_BY_HUMAN` 互斥、按终端粒度 | T13 |
| P12 | 发布：windows-x64 + linux-x64、zip 资产、`--offline` 自检、稳定直链 | — |
| P13 | CDP（二期）：同构信封、事件流、与 MCP 共用终态映射 | — |

阻塞边：P1 阻塞其余全部；P2→P3→P4 顺序；P6/P7/P8 只依赖 P1，可并行；
P10 依赖 P3；P11 依赖 P10；P12 依赖 P1–P11；P13 依赖 P10 + P12。

## 8. CI 与发布

- `ci.yml`：ubuntu（fmt、clippy、`cargo test` + 容器靶机）、windows（`cargo check` + 单元/契约测试）。
- `release.yml`：按 `Cargo.toml` 的 version 建 tag；两平台各自构建、跑离线自检、压 zip、挂 Release；
  保留「固定名资产永远指向最新」的稳定直链。
- `dist-verify` 等价物：编译产物跑一遍 `--check-config` 与内建自检（不依赖内网靶机）。

## 9. 风险

| 风险 | 处置 |
| --- | --- |
| `russh 0.66` 未到 1.0，API 会变 | 连接层收在 `ssh/connect.rs`，其余模块只见自有类型 |
| `rmcp 3` 的工具宏与 schema 细节 | P1 先用宏跑通一个工具，再批量生成 6 个 |
| PTY 哨兵在 `bash -lc` 下被 `PROMPT_COMMAND`/RC 干扰 | 哨兵放在命令尾部并校验 UUID；RC 覆盖场景进 T01 的变体 |
| Windows 上 Web 端口/防火墙 | 默认只绑 127.0.0.1；端口可配；启动打印实际监听地址 |
| 1w 行缓冲内存 | 按行存 `String` + 上限统计，默认 10k、可配；溢出立即落盘 |
| 双平台 CI 成本 | Windows 只跑不依赖容器的测试 |

## 10. 完成定义

T01–T18 全绿；6 工具契约测试通过；策略拦截与 sudo 零泄露有真实靶机断言；
Web 可多端同屏且接管互斥；两平台产物能通过离线自检；`docs/domain.md` 的适用边界已标注为 `legacy/`。
