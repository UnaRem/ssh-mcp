# 自更新走本地 CLI 与带校验和的固定名 Release 资产

`ssh-bridge update` 是本地 CLI 子命令，不新增 MCP 工具，也不操作远端主机。它直接请求
`https://github.com/UnaRem/ssh-mcp/releases/latest/download/` 下的固定名平台 zip，不查询
GitHub API；发布流水线同时生成 `SHA256SUMS.txt`，下载后先校验 SHA-256 再解包，并运行
新二进制的 `--version` 与当前版本比较，只升不降。运行中的旧 Release 若缺少清单，允许带警告
跳过校验以完成首次过渡；平台只支持流水线产出的 `windows-x64` 与 `linux-x64`。

**Considered Options**：
- 新增第 7 个 MCP 工具：否决。`docs/adr/0004-six-tools.md` 锁死 6 个工具，且模型直接替换二进制风险过高。
- 查询 GitHub API `releases/latest`：否决。固定名资产直链已承诺永远指向最新版，省去 API 配额与认证失败路径。
- 调用系统 `curl`/`unzip` 或 PowerShell：否决。自更新不应依赖机器上恰好存在的工具。
- 自动杀死/重启 MCP 进程：否决。进程由宿主管理，更新命令只替换当前可执行文件并提示重启。

**Consequences**：新增 `ureq`（rustls/ring、socks-proxy）与 `zip` 依赖；Windows 侧读取系统代理需 `winreg`。下载优先读取 `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` / `NO_PROXY`，否则回退 Windows 系统代理，回环地址直连；`NO_PROXY` / `ProxyOverride` 按发布入口主机匹配，GitHub 重定向沿用同一代理。默认先直连官方固定名资产地址，失败后依次尝试内置公共 GitHub 加速前缀，单个候选失败自动换下一个；第三方镜像可接触甚至替换下载内容，同源 `SHA256SUMS.txt` 只防传输损坏，不提供发布者签名，因此镜像仅作为直连不可用时的可用性兜底。Linux 用原子重命名覆盖，Windows 先把运行中的旧 exe 改名为备份再放入新文件。候选文件与旧备份在下次启动或更新时按严格文件名清理；测试/镜像可通过 `SSH_BRIDGE_UPDATE_BASE_URL` 覆盖为 HTTPS 或回环 HTTP 地址。发布流水线必须继续维护固定名 zip 与 `SHA256SUMS.txt`，否则 `update` 会失败或告警。清单与资产同源，只防下载损坏，不提供签名或发布者认证。当前版本高于发布版时保持不降级。
