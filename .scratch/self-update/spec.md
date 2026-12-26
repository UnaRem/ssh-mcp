# 自更新规格

**目标**：让本机已安装的 `ssh-bridge` 能通过 `ssh-bridge update` 直接获取 GitHub Releases 上的最新版本，无需手工下载 zip 或重新编译。

## 用户故事

1. 作为使用者，我运行 `ssh-bridge update` 就能检查并安装最新发布版；成功后提示我重启 MCP 客户端/agent。
2. 作为使用者，下载内容损坏或清单不匹配时更新失败且不破坏当前可执行文件；版本相同或当前更高时不替换。
3. 作为使用者，更新不会改我的配置、凭据或 known_hosts，也不会杀掉正在运行的 MCP 进程。
4. 作为维护者，发布新版本时流水线自动生成校验和清单，供 `update` 校验。

## 约束与决策

- 入口只有本地 CLI 子命令 `ssh-bridge update`；不新增 MCP 工具（见 ADR-0004）。
- 更新源固定为 `UnaRem/ssh-mcp` 的固定名 Release 资产直链；不查询 GitHub API；仅支持 `windows-x64` 与 `linux-x64`。
- 发布资产：`ssh-bridge-windows-x64.zip`、`ssh-bridge-linux-x64.zip`、`SHA256SUMS.txt`。
- 先校验 SHA-256（缺失清单的旧 Release 带警告跳过以完成首次过渡），解包后运行新二进制 `--version` 做冒烟与版本比较；只升不降。
- 只替换 `current_exe()`；不修改配置与 `config.example.toml`；不自动重启或杀进程。
- 内置 HTTPS 客户端（ureq + rustls/ring）与 zip 解压依赖；不依赖系统 curl/unzip。
- 测试/镜像可用 `SSH_BRIDGE_UPDATE_BASE_URL` 覆盖发布通道，仅允许 HTTPS 或回环 HTTP；覆盖时只尝试该地址。
- 默认下载候选：官方直连优先，失败后依次尝试内置公共 GitHub 加速前缀（`gh-proxy.com`、`gh-proxy.org`、`edgeone.gh-proxy.org`、`github.tbap.top`、`gh.dpik.top`、`cdn.gh-proxy.com`、`ghfast.top`）。单个候选网络失败、404、清单无效、SHA-256 不匹配或解包失败时自动换下一个；全部失败汇总报错。第三方镜像可接触下载内容，清单与资产同源，只防损坏，不提供发布者签名。
- 下载自动读取 `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` / `NO_PROXY`（含小写），未配置代理时回退 Windows 系统代理（WinINET）；回环地址始终直连。`NO_PROXY` / `ProxyOverride` 按发布入口地址主机匹配，GitHub 重定向沿用同一代理。支持 HTTP 与 SOCKS 代理，IPv6 代理地址会明确报错。
- 只做 `ssh-bridge update`，不做 `--check` / `--force`。
- 验收条目见 [issue 01](issues/01-self-update.md)。
