# 08: 凭据管理（静默提权拆分到 16）

**What to build:** 账号与密钥口令只在 Daemon 进程内存在，来源可配置、可被环境变量覆盖，销毁时擦除；
任何返回体、屏幕文本、错误文案与日志里都不出现明文。自动提权依赖输入通道，**注入逻辑在票 16** 实现。

**Blocked by:** 03

**Status:** resolved

- [x] 凭据来源：环境变量（`SSH_BRIDGE_PASSWORD_<HOST>` → `SSH_BRIDGE_PASSWORD`）优先，其次本地凭据文件
- [x] 本地凭据文件 `~/.ssh_bridge/config.local.toml`（`SSH_BRIDGE_LOCAL_CONFIG` 覆盖）支持按 host 配口令与提权口令，且已加入 `.gitignore`
- [x] 凭据在内存中 `zeroize`，`Secret` 手写 `Debug` 只输出 `<redacted>`，不实现 `Clone`/`Display`/`Serialize`
- [x] 返回体、错误文案与结构化结果零出现口令（认证失败用例断言搜索不到原串）
- [x] 按 host 的「允许自动提权」开关可配置，默认关；`SshPool::sudo_credentials` 暴露给票 16

## 验证记录

真实靶机：81 单元 + 46 集成全绿（22s）；fmt/clippy 干净。新增 11 条凭据单元测试与 1 条认证失败零泄露集成用例。
主机键归一化（大小写、`-`/`@`/`:`/`.` 差异）在环境变量与文件两处一致。

## 已知限制（诚实记录）

- 进程环境变量由操作系统持有，本进程无法擦除。
- `russh::authenticate_password` 接受 `String`，协议层内部存在一份本模块无法擦除的副本。
- 无法防御 core dump、休眠文件、调试器或有权限读进程内存的攻击者。
- sudo 提示符监听、注入与屏幕屏蔽见票 16。
