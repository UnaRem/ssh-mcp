# MCP 服务器文件系统惯例：安装、配置、日志、状态、卸载与升级备份

- 调研日期：2026-12-27
- 目标：回答本地（stdio）MCP server 的安装位置、可执行文件管理、配置存放、日志约束与去向、状态/缓存/审计目录、删除清理、升级备份与目录嵌套的社区/官方约定；结论直接服务于 ssh-bridge 的两个目录（`C:/Users/UnaRem/tools` 放可执行文件与手工 `.bak`，`C:/Users/UnaRem/.ssh_bridge` 放配置与每进程 audit 日志）的设计讨论。
- 取证原则：只采用一手来源（MCP 规范与官方文档、客户端官方文档、操作系统/包管理器/自更新库官方文档与源码、本项目源码）；未找到明确约定处写「未见一手依据/无统一标准」，不把第三方博客当事实。

**证据等级标记**

- **[规范要求]**：MCP 规范、XDG 规范或操作系统厂商文档给出的 MUST/SHOULD/默认行为。
- **[主流产品实践]**：主流 MCP 客户端、包管理器或自更新组件官方文档描述的实际行为（是产品选择，不一定是跨产品标准）。
- **[单个项目习惯]**：某一个项目的自定义布局或策略，不能外推为社区标准。
- **[无统一约定] / 未见一手依据**：在本次核查范围内没有规范或多数产品共同约定。

---

## 0. 六问结论摘要

1. **安装位置与可执行文件：MCP 规范不规定目录；官方生态靠包注册表 + 客户端启动命令，独立二进制由用户自选固定路径。** MCP 只规定 stdio 客户端把 server 作为子进程启动、通过 `stdin`/`stdout` 传 JSON-RPC；注册表（MCP Registry）只是元数据，指向 npm/PyPI/NuGet/Cargo/OCI/MCPB 包，不定义本地安装目录。官方快速上手用 `npx`（可加精确版本）或绝对路径的 `command`，并明确建议配置里使用绝对路径；各客户端把配置放在自己的应用数据目录，配置之间互不共享。[规范要求（传输/配置语义）] + [主流产品实践（分发方式）] + [无统一约定（安装目录）]（[stdio](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio), [Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging), [Connect local servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Registry](https://modelcontextprotocol.io/registry/about), [Package types](https://modelcontextprotocol.io/registry/package-types)）

2. **日志：规范只硬性约束 stdout，允许 stderr 自由写日志；客户端捕获方式与落盘位置是实现差异，持久日志与轮转没有 MCP 标准。** stdio server **MUST NOT** 向 stdout 写任何非 MCP 消息，**MAY** 向 stderr 写任意 UTF-8 日志；客户端 **MAY** 捕获、转发或忽略 stderr，且 **SHOULD NOT** 把 stderr 输出当错误条件。官方调试文档说 stdio 的 stderr 会被 host 自动捕获，而 Streamable HTTP 下 stderr 不被客户端捕获；协议内 Logging（`notifications/message`）自 `2026-07-28` 起已 deprecated，官方建议 stdio 迁到 stderr、全部传输可迁到 OpenTelemetry。主流客户端有的把 stderr 写成 `mcp-server-<name>.log`（Claude Desktop），有的只提供调试日志文件（Claude Code `~/.claude/debug/<session-id>.txt`）或输出面板（VS Code、Cursor/Grok Build）；轮转策略未见统一文档。[规范要求] + [主流产品实践] + [无统一约定]（[stdio spec](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio), [Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging), [Logging deprecated](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging), [Claude Desktop logs](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Claude Code debug](https://code.claude.com/docs/en/env-vars), [VS Code output](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers)）

3. **目录标准：Linux 有 XDG、macOS 有 Library、Windows 有 Known Folders；MCP 没有自己的状态/缓存/日志/审计目录标准，单隐藏目录 `~/.<app>` 是产品习惯而非规范。** XDG 把配置、数据、状态（含日志/历史）、缓存、运行时和用户可执行文件分开；macOS 用 `~/Library/Application Support`、`Caches`、`Logs`；Windows 用 `%APPDATA%`（Roaming）、`%LOCALAPPDATA%`（Local）和 `%LOCALAPPDATA%\Programs`（每用户程序）。跨平台工具采用哪种布局是产品决策：uv/pipx 显式映射 XDG/Known Folders，Claude Code 则用 `~/.claude`（Windows `%USERPROFILE%\.claude`）这样的单隐藏目录。审计日志按各平台分类都属于「状态/日志」而非配置，但没有独立 `audit/` 标准。[规范要求（XDG/OS）] + [主流产品实践] + [无统一约定（MCP/审计）]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [Apple Library archive](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/FileSystemProgrammingGuide/MacOSXDirectories/MacOSXDirectories.html), [Known folders](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid), [uv storage](https://docs.astral.sh/uv/reference/storage/), [pipx paths](https://pipx.pypa.io/latest/how-to/configure-paths.html), [Claude Code dir](https://code.claude.com/docs/en/claude-directory)）

4. **删除/卸载：包管理器和客户端只清自己管理的层；缓存、日志、卷、服务端状态不会因为卸载包或删除客户端配置条目而自动消失。** `npm uninstall` 卸载包但不代表清 npx/npm 缓存，npx 缓存有专门 `npm cache npx rm`；`uv cache clean` 才清 uvx 临时环境，`uv tool install` 安装的环境只有卸载工具才移除；`pipx uninstall` 删 venv 并解除 app/man/completion 链接，日志/缓存/回收站要用 `pipx reset` 才清；Docker 删除容器不删命名卷，需要 `docker volume prune`；Claude Code 的 `claude mcp remove` 只删配置和它自己存的 OAuth 令牌/客户端注册，不涉及 server 自己的文件；VS Code 对非受管 server 只让用户删除配置源里的条目。独立二进制的卸载在所有生态里都是手工删除。[主流产品实践] + [无统一约定]（[npm cache](https://docs.npmjs.com/cli/v12/commands/npm-cache), [npm uninstall](https://docs.npmjs.com/cli/v12/commands/npm-uninstall), [uv cache](https://docs.astral.sh/uv/concepts/cache/), [pipx reset](https://pipx.pypa.io/latest/how-to/troubleshoot.html), [Docker volumes](https://docs.docker.com/engine/storage/volumes/), [Claude Code mcp](https://code.claude.com/docs/en/mcp), [VS Code manage](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers)）

5. **升级与备份：没有「升级前必须备份」或「最多保留 N 个」的通用结论；常见做法是原子替换、保留 0/1/3 个版本或只清自己的瞬态文件，配置通常不动，回滚不是默认能力。** Homebrew 升级时自动卸载旧版本并周期清理（默认只留当前版本，保留旧版需显式关闭 cleanup）；Squirrel.Windows 每个版本一个 `app-<version>` 目录，清理时保留当前版与紧邻上一版，更早删除，且没有内建回滚；`paccache` 默认保留最近 3 个包版本；pipx 只在被中断的升级/重装中从备份恢复旧环境，成功后不保留旧版本；Linux 用 `rename(2)` 原子替换，Windows 运行中的 exe 不能删除、需改名让位或用 `MoveFileEx(MOVEFILE_DELAY_UNTIL_REBOOT)`；uv 与 Claude Code 都展示了对目标/配置加文件锁的做法。[主流产品实践] + [无统一约定]（[Homebrew FAQ](https://docs.brew.sh/FAQ), [Squirrel FAQ](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/faq.md), [Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md), [paccache(8)](https://man.archlinux.org/man/paccache.8.en), [rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html), [MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw), [self-replace](https://github.com/mitsuhiko/self-replace), [uv cache safety](https://docs.astral.sh/uv/concepts/cache/), [Claude Code env](https://code.claude.com/docs/en/env-vars)）

6. **目录嵌套：平台原生是「按类别分根 + 应用子目录」，不是强制每个应用一个专用目录；单二进制工具用一个应用目录加子目录也有先例，但没有统一的 `bin/ config/ logs/ cache/ backups/ state/` 标准。** XDG、macOS Library、Windows Known Folders 都先按 config/data/state/cache/可执行文件分根；uv、pipx 照此拆分（venv/数据、缓存、日志、bin 链接各在不同根），Homebrew 用 `Cellar/<formula>/<version>` + `opt` 软链 + `bin` 软链支持多版本。反例是把可变日志/缓存和可执行文件或配置混在一个清理单元里：包管理器都按类别清理，混放后无法安全地「只清缓存」或「只清日志」。对单二进制、当前规模小的 MCP server，一个状态根内按需分 `logs/`、`cache/`、`backups/`、`state/` 是符合类别语义又不过度拆散的做法；是否采用由产品在平台惯例与部署简单性之间决定。[规范要求（XDG/OS）] + [主流产品实践] + [单个项目习惯]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [uv storage](https://docs.astral.sh/uv/reference/storage/), [pipx works](https://pipx.pypa.io/latest/explanation/how-pipx-works.html), [brew(1)](https://docs.brew.sh/Manpage), [Claude Code dir](https://code.claude.com/docs/en/claude-directory)）

---

## 1. 社区/官方生态对安装位置、可执行文件与配置存放的实际约定

### 1.1 MCP 规范只定义传输，不定义本地安装布局

- stdio 传输中，**客户端把 MCP server 作为子进程启动**，server 从 `stdin` 读 JSON-RPC、向 `stdout` 写 JSON-RPC；这条规范没有规定 server 二进制应放在哪个目录、用什么包管理器安装、状态写到哪里。[规范要求]（[MCP stdio transport](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio)）
- 官方「构建 MCP server」指南只讲如何写 server 并连到客户端；官方「连接本地 MCP server」用 `claude_desktop_config.json` 里的 `mcpServers.<name>.command/args/env` 指定启动方式，示例用 `npx -y @modelcontextprotocol/server-filesystem@2.4.1`，并建议**精确固定版本**。[主流产品实践]（[Connect local MCP servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Build an MCP server](https://modelcontextprotocol.io/docs/2026-07-28/develop/build-server)）
- 官方调试文档提醒：stdio server 由客户端启动时工作目录可能未定义（例如 macOS 上的 `/`），**配置和 `.env` 中应始终使用绝对路径**；启动故障排查也列出「尝试给 `command` 用绝对路径」。[主流产品实践]（[Debugging § Working directory / Server startup](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging)）
- 官方 MCP Registry **是元数据仓库，不是安装器**：它保存 `server.json`（名称、npm/PyPI 等包位置、执行参数、环境变量等），并明确说注册表「不打算被 host 应用直接消费」，host 应通过下游聚合器/市场读取。它支持的包类型包括 npm、PyPI、NuGet、Cargo、OCI 镜像和 MCPB，不包含「Windows/Linux 独立二进制该装到哪个目录」这类规则。[主流产品实践]（[MCP Registry](https://modelcontextprotocol.io/registry/about), [Package Types](https://modelcontextprotocol.io/registry/package-types)）

### 1.2 官方生态中的几种「安装/运行」形态

| 形态 | 实际约定 | 证据等级与来源 |
|---|---|---|
| `npx` 运行 npm 包 | 客户端配置 `command: "npx", args: ["-y", "<pkg>@<version>"]`；不在项目依赖里的包被安装到 npm 缓存中的一个目录并加入执行进程的 PATH；包缓存不是永久安装 | [主流产品实践]（[Claude Desktop 示例](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [npx](https://docs.npmjs.com/cli/v12/commands/npx)） |
| `uvx` 运行 PyPI 包 | `uvx`（`uv tool run`）把临时虚拟环境放在 uv 缓存目录，视为可丢弃；`uv cache clean` 会删掉它，下次自动重建 | [主流产品实践]（[uv Tools § Tool environments](https://docs.astral.sh/uv/concepts/tools/), [uv Storage](https://docs.astral.sh/uv/reference/storage/)） |
| `cargo install` | MCP Registry 页面明确：`cargo install <crate>` 把编译产物放到 `~/.cargo/bin`，之后客户端按二进制名调用；没有类似 `npx`/`uvx` 的每次运行器 | [主流产品实践]（[Package Types § Cargo](https://modelcontextprotocol.io/registry/package-types)） |
| Docker/OCI 镜像 | 客户端配置 `docker run -i --rm ...` 等，镜像由 Docker 管理；不需要注意 `-d`（stdio 必须前台） | [主流产品实践]（[Windsurf MCP 示例](https://docs.devin.ai/windsurf/plugins/cascade/mcp), [VS Code 配置参考](https://code.visualstudio.com/docs/agents/reference/mcp-configuration)） |
| MCPB（`.mcpb` 包） | zip 内含 `manifest.json` + 服务器文件（Node/Python/二进制）；Claude Desktop 等应用单 click 安装并可由应用负责自动更新；README 建议二进制尽量静态链接、随包携带所需文件 | [主流产品实践]（[MCPB README](https://github.com/anthropics/mcpb), [Claude Desktop 本地 MCP 帮助](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop)） |
| 独立二进制 | 用户把可执行文件放在固定路径，客户端配置 `command` 为其绝对路径；规范/文档没有约定目录（README 示例是 `C:\Users\<you>\tools\ssh-bridge.exe`） | [无统一约定]（[Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging)；本项目 [README](../../README.md)） |

### 1.3 主流客户端的 MCP 配置位置（各自为政，无共享标准）

| 客户端 | 用户/全局配置 | 项目/工作区配置 | 备注与来源 |
|---|---|---|---|
| Claude Desktop | macOS `~/Library/Application Support/Claude/claude_desktop_config.json`；Windows `%APPDATA%\Claude\claude_desktop_config.json`；Linux `~/.config/Claude/claude_desktop_config.json` | 无（JSON 文件） | 官方文档给出三种系统路径；也可用 Desktop Extensions（`.mcpb`）通过界面安装。[Connect local servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop) |
| Claude Code | `~/.claude.json`（`local` 和 `user` scope）；另支持 `--mcp-config` 与 managed 配置 | 项目根 `.mcp.json`（`project` scope） | `claude mcp add/remove/list` 管理；项目 `.mcp.json` 需交互式批准；插件也可在自身目录用 `.mcp.json` 提供 server。[Claude Code MCP](https://code.claude.com/docs/en/mcp), [.claude 目录](https://code.claude.com/docs/en/claude-directory) |
| VS Code（Copilot 原生配置） | `$COPILOT_HOME/mcp-config.json`，未设则为 `~/.copilot/mcp-config.json` | 工作区根 `.mcp.json` | 旧 Local harness 的 `.vscode/mcp.json` / profile `mcp.json` 格式（`servers` 键）被标记为 editor-managed / 兼容路径，不是新 Copilot 配置的推荐位置。[MCP configuration reference](https://code.visualstudio.com/docs/agents/reference/mcp-configuration) |
| Cursor（官方文档现落到 Grok Build 页面） | `~/.cursor/mcp.json` | `.cursor/mcp.json` | 也支持 Extension API 动态注册；CLI/TUI 另有 `config.toml` 的 `[mcp_servers]`（页面注释提到兼容读取 `.cursor/mcp.json`）。[cursor.com/docs/mcp](https://cursor.com/docs/mcp) |
| Windsurf / Devin | macOS/Linux `~/.config/devin/mcp_config.json`（或 `$XDG_CONFIG_HOME/devin/mcp_config.json`）；Windows `%AppData%/devin/mcp_config.json` | 该页面未给出项目级文件 | 编辑器 MCP discovery 仍单独读 `~/.codeium/windsurf/mcp_config.json`（stable）或 `~/.codeium/windsurf-next/mcp_config.json`（Next）。[Windsurf Cascade MCP](https://docs.devin.ai/windsurf/plugins/cascade/mcp) |

- 观察：客户端配置目录以各自应用名放在平台应用数据/配置根下（Claude Desktop 用 `Application Support` / `%APPDATA%` / `.config`；Devin 用 `$XDG_CONFIG_HOME` / `%AppData%`；Claude Code 用 `~/.claude.json` 与项目 `.mcp.json`），**没有一个跨客户端共享的 MCP server 目录**。同一产品跨版本也可能迁移路径（Windsurf → Devin 的配置路径变化是最直接的例子）。[主流产品实践]（同上）
- 客户端接受 `command` 为包运行器（`npx`/`uvx`/`docker`）或二进制路径；Windsurf/Cursor 示例与 VS Code/Claude Code 文档都展示这两种用法。`command` 为二进制时用绝对路径最稳。[主流产品实践]（[Windsurf](https://docs.devin.ai/windsurf/plugins/cascade/mcp), [Cursor](https://cursor.com/docs/mcp), [VS Code](https://code.visualstudio.com/docs/agents/reference/mcp-configuration), [Claude Code](https://code.claude.com/docs/en/mcp)）

### 1.4 可执行文件放在哪里：包管理器前缀与平台程序目录

- **npm**：全局 prefix 默认是 Node 安装位置（Windows `%AppData%\npm`，Unix `/usr/local`）；缓存默认 Windows `%LocalAppData%\npm-cache`、POSIX `~/.npm`。[主流产品实践]（[npm Folders](https://docs.npmjs.com/cli/v12/configuring-npm/folders), [npm Config § cache](https://docs.npmjs.com/cli/v12/using-npm/config#cache)）
- **uv**：可执行目录按 `$XDG_BIN_HOME` → `$XDG_DATA_HOME/../bin` → `$HOME/.local/bin`（Unix）；Windows 为 `%XDG_BIN_HOME%` → `%XDG_DATA_HOME%\..\bin` → `%USERPROFILE%\.local\bin`。`uv tool install` 的工具环境在数据目录 `.../uv/tools`，可执行文件链接到上述 PATH 目录。[主流产品实践]（[uv Storage](https://docs.astral.sh/uv/reference/storage/)）
- **pipx**：环境/共享库在 `PIPX_HOME`（默认 `~/.local/share/pipx`，macOS `~/Library/Application Support/pipx`，Windows `%USERPROFILE%\AppData\Local\pipx\pipx`）；app 链接在 `PIPX_BIN_DIR`（默认 `~/.local/bin`）。pipx 1.16.0 起从旧的 `~/.local/pipx` 迁到 platformdirs 平台目录，但检测到旧目录仍兼容使用。[主流产品实践]（[pipx Configure paths](https://pipx.pypa.io/latest/how-to/configure-paths.html)）
- **Windows 每用户程序目录**：`FOLDERID_UserProgramFiles` 默认路径是 `%LOCALAPPDATA%\Programs`；这是 Windows Known Folder 提供的用户级程序位置。[平台规范/官方]（[KNOWNFOLDERID](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)）
- **Squirrel.Windows**：每个版本解到 `%LocalAppData%\<App>\app-<version>`，由 `Update.exe` 管理快捷方式指向当前版本；它明确说已加载的 DLL/exe 无法被替换，所以用「新版本目录 + 重写快捷方式」。[主流产品实践]（[Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md), [Squirrel FAQ](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/faq.md)）
- **MCPB 包内的二进制**：打包在 `.mcpb` 内（示例 `server/my-server` 与 `server/my-server.exe`），由宿主应用负责安装/更新，不需要用户自选全局路径。[主流产品实践]（[MCPB README](https://github.com/anthropics/mcpb)）

**小结**：没有跨生态的安装目录标准。`~/.local/bin`（Linux/XDG）、`%LOCALAPPDATA%\Programs`（Windows 每用户程序）、各包管理器 prefix（npm、cargo、uv/pipx）是「可执行文件放哪里」的既有惯例；对不分发到包管理器、仅靠 MCP 客户端配置启动的独立二进制，社区做法就是用户选一个稳定路径并在配置里写绝对路径。

---

## 2. 日志：stdout/stderr 约束、客户端捕获、持久文件与轮转

### 2.1 协议与官方指南

- **stdio 传输的硬约束**（[MCP stdio spec](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio)）：
  - 消息以换行分隔，每条是单行 JSON-RPC，**MUST NOT** 含内嵌换行。
  - server **MUST NOT** 向 stdout 写任何不是有效 MCP 消息的内容；客户端也 **MUST NOT** 向 server stdin 写非 MCP 消息。
  - server **MAY** 向 stderr 写 UTF-8 字符串，用于任何日志目的（信息、调试、错误）。
  - 客户端 **MAY** 捕获、转发或忽略 server 的 stderr，并且 **SHOULD NOT** 假设 stderr 输出表示错误条件。
  - 客户端应通过关闭 stdin 启动优雅退出；server 读到 EOF/关闭时应尽快退出。这与日志无关，但说明客户端以子进程生命周期管理 server。
- **官方调试指南**（[Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging)）：stdio server 的 stderr 会被宿主应用自动捕获；不要向 stdout 写日志，否则会干扰协议；对 Streamable HTTP，stderr **不被客户端捕获**，应使用自己的日志聚合或 OpenTelemetry。指导里把「启动步骤、资源访问、工具执行、错误、性能指标」列为需要记录的关键事件。
- **协议内 Logging 已弃用**（[Logging spec](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging)）：`notifications/message` / `logging` capability 在协议版本 `2026-07-28` 标记为 deprecated（SEP-2577），新实现 **SHOULD NOT** 采用，已有实现 **SHOULD** 迁移到 stdio 的 stderr 或 OpenTelemetry。该页同时保留旧规则：日志级别沿用 RFC 5424（debug…emergency），server 必须声明 `logging` capability，日志不得含凭据/秘密等。
- **构建指南的实践建议**（[Build an MCP server § Logging](https://modelcontextprotocol.io/docs/2026-07-28/develop/build-server)）：stdio server 永不写 stdout（`print()` 都不行），使用写 stderr 的标准日志库；HTTP server 输出到 stdout 不干扰协议。

### 2.2 客户端如何捕获与落盘（实现差异）

| 客户端 | 对 server stderr/日志的处理 | 持久化位置 | 轮转/保留 | 来源 |
|---|---|---|---|---|
| Claude Desktop | 每个 stdio server 的 stderr 写到按 server 命名的日志；MCP 连接通用日志另存 | macOS `~/Library/Logs/Claude`；Linux `~/.config/Claude/logs`；Windows 官方文档两处不一致：MCP 调试页写 `%APPDATA%\Claude\logs`，Claude 帮助中心写 `%LOCALAPPDATA%\Claude\logs`。文件：`mcp.log`（连接/失败）、`mcp-server-SERVERNAME.log`（该 server 的 stderr） | 未见一手依据 | [MCP Debugging / Connect local servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Claude Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop) |
| Claude Code | `--debug` 把调试日志写入文件而不是终端；server 启动时打印的错误在调试日志中可读；`--debug-file` 可指定文件 | 默认 `~/.claude/debug/<session-id>.txt`，`CLAUDE_CODE_DEBUG_LOGS_DIR` 或 `--debug-file` 可覆盖 | 未见一手依据 | [env-vars](https://code.claude.com/docs/en/env-vars), [插件排错](https://code.claude.com/docs/en/plugins/troubleshooting) |
| VS Code | 每个 server 的输出在 Output 视图的专属 output channel（MCP Servers → Show Output） | 文档未给出落盘路径 | 未见一手依据 | [Manage MCP servers § View server output](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers) |
| Cursor（Grok Build） | 打开 Output 面板 (`Cmd/Ctrl+Shift+U`) → 选择 `MCP Logs`，显示 server 初始化、工具调用与错误 | 文档未给出落盘路径 | 未见一手依据 | [cursor.com/docs/mcp § FAQ](https://cursor.com/docs/mcp) |
| Windsurf / Devin | 该 MCP 配置文档未给出日志路径/面板行为 | 未见一手依据 | 未见一手依据 | [Windsurf Cascade MCP](https://docs.devin.ai/windsurf/plugins/cascade/mcp) |

- 结论：**「客户端捕获 stderr」是规范允许且官方指南描述的行为，但捕获后放哪里、是否落盘、是否轮转完全是客户端实现差异**。Windows 上 Claude Desktop 的两个官方页面给出不同的日志根目录，说明连同一产品的文档也会漂移；写集成/排错文档时不能假设某个固定路径。[主流产品实践 + 文档差异]（同上）
- 客户端文档没有说明会为 server 的日志做轮转；MCP 规范也没有这项要求。[未见一手依据]（[MCP spec transports](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio), [Claude Desktop docs](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers)）

### 2.3 持久日志与轮转的社区做法

- **MCP 层面没有持久日志目录/轮转标准**；只有「stdout 是协议通道、stderr 可写日志」这一条。若 server 需要可审计的持久日志，目录、命名、轮转、保留都得由 server 自己定义。[无统一约定]（[stdio spec](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio)）
- 可作为主流工具实践参考的日志策略：
  - **pipx**：在平台日志目录写日志（Linux `~/.local/state/pipx/log` 或 `$XDG_STATE_HOME/pipx/log`；macOS `~/Library/Logs/pipx`；Windows `%LOCALAPPDATA%\pipx\pipx\Logs`；或 `$PIPX_HOME/logs`）。保留最近 **10** 条命令日志（`PIPX_MAX_LOGS` 可调），另有最近 10 条错误日志；不会删除仍在运行的其他 pipx 进程日志；POSIX 上目录 `0700`、文件 `0600`。[主流产品实践]（[pipx Troubleshoot § Log files](https://pipx.pypa.io/latest/how-to/troubleshoot.html)）
  - **npm**：调试日志写在 npm 缓存目录下的 `_logs`（可用 `logs-dir` 改位置）；缓存本身可通过 `npm cache clean`/`npm cache verify` 管理。[主流产品实践]（[npm Logging](https://docs.npmjs.com/cli/v10/using-npm/logging), [npm cache](https://docs.npmjs.com/cli/v12/commands/npm-cache)）
  - **本项目 ssh-bridge**：默认每进程一个 `~/.ssh_bridge/audit-<pid>.jsonl`，单文件 8 MiB 轮转（README 的 `[audit] max_bytes`）；这是项目已选策略。[单个项目习惯]（[README](../../README.md)）
- 因此：**「日志放应用状态目录、按大小或条数轮转、默认保留 N 条」是各产品自定，不是 MCP 的约定**；常见实现会把日志放进平台的 state/log 目录，而不是 executable 目录或 config 目录。

---

## 3. 配置/状态/缓存/日志/审计的目录标准与跨平台对比

### 3.1 Linux：XDG Base Directory Specification（版本 0.8，2021-05-08）

来源：[XDG Base Directory Specification](https://specifications.freedesktop.org/basedir-spec/latest/)。这是规范的明确定义：

| 类别 | 环境变量 | 未设/空时默认 | 规范说明 |
|---|---|---|---|
| 配置 | `$XDG_CONFIG_HOME` | `~/.config` | 用户特定配置文件；写入时目录不存在则创建并设 `0700` |
| 数据 | `$XDG_DATA_HOME` | `~/.local/share` | 用户特定数据文件 |
| 状态 | `$XDG_STATE_HOME` | `~/.local/state` | 跨重启保留、但不值得/不适合放进 data home 的状态；**可包含日志、历史、最近使用文件、可复用重启状态** |
| 缓存 | `$XDG_CACHE_HOME` | `~/.cache` | 非必要的缓存数据，可丢弃 |
| 运行时 | `$XDG_RUNTIME_DIR` | 由登录会话提供 | 生命周期绑定登录；目录必须属用户且权限 `0700`；不可跨重启/完整登出登录保留，不应放大文件 |
| 用户可执行文件 | （规范正文给出约定） | `$HOME/.local/bin` | 「用户特定的可执行文件可放在 `$HOME/.local/bin`；发行版应确保它在 `PATH` 中」 |

- 规范明确「每条路径都必须为绝对路径」；环境变量为空/未设时使用默认值；环境变量指向相对路径时视为无效并忽略。[规范要求]（同上）
- 日志/历史没有单独的 XDG 变量：规范把「logs, history, recently used files」列在 `$XDG_STATE_HOME` 的典型内容里；**审计日志因此属于 state，而不是 config 或 cache**。[规范要求]（同上）
- 规范没有要求把某应用的所有文件放进同一个应用目录；标准做法是每个应用在各 base 下放自己的子目录（如 `~/.config/<app>`、`~/.local/state/<app>`）。uv 的文档直接按这一模式列出 `$XDG_CONFIG_HOME/uv`、`$XDG_DATA_HOME/uv`、`$XDG_CACHE_HOME/uv` 和 `$HOME/.local/bin`。[主流产品实践]（[uv Storage](https://docs.astral.sh/uv/reference/storage/)）

### 3.2 macOS：Library 子目录与沙盒容器

- 当前 Apple 文档（[Using the file system effectively](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively)）：
  - `ApplicationSupport`（非沙盒 macOS 为 `~/Library/Application Support`）：存放应用运行所需的支持文件、配置、模板等「不想公开可见」的文件；系统将其纳入常规备份；可重新生成的大文件应从备份排除。
  - `Caches`（`~/Library/Caches`）：比临时文件长寿但仍可清除的缓存；系统可在应用不运行时 purge；系统不备份；应用必须能在缓存缺失时运行。
  - `temporaryDirectory`：短命文件，系统可能随时清理。
- Apple 归档文档（[macOS Library Directory Details](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/FileSystemProgrammingGuide/MacOSXDirectories/MacOSXDirectories.html)）给出更细分类：`Application Support` 按 bundle identifier 建子目录存放应用特定数据；`Caches` 按 bundle id 放可重建缓存；`Logs` 存放控制台与系统服务日志，用户可用 Console 查看；`Preferences` 由系统 API 管理、不应手写文件。
- 沙盒应用使用容器内对应目录；非沙盒 CLI 工具通常直接写 `~/Library/Application Support/<name>`、`~/Library/Logs/<name>`、`~/Library/Caches/<name>`。[平台规范/官方]（同上）
- 对独立 CLI/MCP server 的适用性：macOS 没有给「单可执行文件且无 bundle id」的独立二进制指定强制的目录名；用 app 名建子目录是文档惯例，不是 MCP 标准。[平台惯例 + 无 MCP 标准]

### 3.3 Windows：Known Folders 与打包/未打包应用

- Known Folder ID（[KNOWNFOLDERID](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)）给出默认路径：
  - `FOLDERID_RoamingAppData` = `%APPDATA%`（`%USERPROFILE%\AppData\Roaming`）
  - `FOLDERID_LocalAppData` = `%LOCALAPPDATA%`（`%USERPROFILE%\AppData\Local`）
  - `FOLDERID_LocalAppDataLow` = `%USERPROFILE%\AppData\LocalLow`
  - `FOLDERID_UserProgramFiles` = `%LOCALAPPDATA%\Programs`（每用户程序目录）
  - `FOLDERID_ProgramData` = `%ALLUSERSPROFILE%`（机器级公共数据）
  - `FOLDERID_ProgramFiles` = `%ProgramFiles%`（机器级程序目录）
- Microsoft 对应用数据建议（[Store and retrieve settings and other app data](https://learn.microsoft.com/en-us/windows/apps/develop/data/store-and-retrieve-app-data)）：
  - 该文档描述的 `ApplicationData` API 面向**打包应用（packaged apps）**；**未打包应用（unpackaged apps）没有系统管理的 app data store，应使用直接文件 I/O 或注册表等替代方式**。
  - 打包应用的本地数据应放「不适合漫游、与设备相关或体积大」的数据；临时数据可被系统/磁盘清理随时删除；打包应用卸载时系统会完整清理其 app data store。
- Microsoft 的恢复指南（[Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore)）建议：**机器相关数据放 `FOLDERID_LocalAppData`（通常在其子目录）**，用户生成内容放 Documents/Pictures 等 Known Folders；未打包应用的安装器应把 `InstallLocation` 指向产品专属目录，通常是 `C:\Program Files\<Publisher>\<Application>` 下的子目录。它没有为未打包应用的每用户安装给出不同于 `%LOCALAPPDATA%\Programs` 的通用目录。
- 实际产品中选择不总是一致：Claude Desktop MCP 调试文档把日志放在 Roaming `%APPDATA%\Claude\logs`，Claude 帮助中心写 `%LOCALAPPDATA%\Claude\logs`；uv 则把 cache 放 `%LOCALAPPDATA%\uv\cache`、data 放 `%APPDATA%\uv\data`、config 放 `%APPDATA%\uv`、可执行文件放 `%USERPROFILE%\.local\bin` 或 `%XDG_BIN_HOME%`。[主流产品实践]（[Claude Desktop logs](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Claude Help](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop), [uv Storage](https://docs.astral.sh/uv/reference/storage/)）

### 3.4 三类平台对照（针对应用文件的类别）

| 文件类别 | Linux（XDG） | macOS（Library） | Windows（Known Folders / 常见做法） | 说明 |
|---|---|---|---|---|
| 配置（用户可改） | `$XDG_CONFIG_HOME/<app>` = `~/.config/<app>` | `~/Library/Application Support/<app>`（或 `~/Library/Preferences` 由 API 管理） | `%APPDATA%\<app>`（Roaming）或 `%LOCALAPPDATA%\<app>` | XDG 为规范；macOS/Windows 为官方建议/惯例；Windows 未打包应用无系统强制位置 |
| 凭据/密钥 | 同样在 config/data 下，但 XDG 要求创建目录时 `0700`；第三方实践常用受限权限 | `Application Support` 或系统钥匙串/安全存储 | `%APPDATA%`/`%LOCALAPPDATA%`，或用 Credential Manager/DPAPI | 没有跨平台凭据文件目录标准；Claude Desktop MCPB 的敏感配置用系统安全存储（Keychain/Credential Manager/keychain），是产品做法（[Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop)） |
| 数据/持久内容 | `$XDG_DATA_HOME/<app>` = `~/.local/share/<app>`（跨重启、可移植性够高） | `Application Support/<app>`（纳入备份） | `%APPDATA%\<app>`（可漫游）或 `%LOCALAPPDATA%\<app>`（设备相关） | uv 用 data 目录放 tool 环境；pipx 用 data 放 venv/shared |
| 状态/历史/日志/审计 | `$XDG_STATE_HOME/<app>` = `~/.local/state/<app>` | `~/Library/Logs/<app>`（日志）；状态数据可放 Application Support | `%LOCALAPPDATA%\<app>\...`（设备相关）；日志无专门 Known Folder，常见放 LocalAppData 子目录 | XDG 明确把 logs/history 列为 state 内容；macOS 有 Logs；Windows 没有 Logs Known Folder，放 LocalAppData 是推断/产品惯例（uv 用 Local 放 cache，Microsoft 建议机器数据放 Local） |
| 缓存/可丢弃 | `$XDG_CACHE_HOME/<app>` = `~/.cache/<app>` | `~/Library/Caches/<app>`（系统可 purge，不备份） | `%LOCALAPPDATA%\<app>\cache`（uv 的做法；TemporaryFolder 用于临时） | 缓存不应与配置/密钥混在一起，才能安全清理 |
| 用户可执行文件 | `~/.local/bin`（XDG 规范正文），或包管理器 prefix/venv 的 bin | 应用包/Homebrew prefix/Cellar 等 | `%LOCALAPPDATA%\Programs`（FOLDERID_UserProgramFiles）或包管理器 prefix（如 `%AppData%\npm`） | 无统一目录；原则是与可变数据分离，并位于 PATH 或由宿主指向绝对路径 |
| 运行时（套接字/锁） | `$XDG_RUNTIME_DIR`（0700，登录周期） | 容器临时目录/临时目录 | 临时目录或命名管道/锁文件 | XDG 明确规范；Windows 无对应 Known Folder |
| 审计 | 属 state（`$XDG_STATE_HOME`，可含 logs/history） | 属 Logs 或 Application Support | 属 LocalAppData 子目录（按机器相关数据） | **未见任何官方文档把 `audit` 列为独立标准目录**；按日志/状态处理 |

### 3.5 「项目单隐藏目录」（如 `~/.ssh_bridge`）的惯例位置

- 没有任何规范要求或禁止 `~/.<app>`：它是大量跨平台 CLI/开发工具采用的**单个项目习惯**，把该工具的所有文件收在一个隐藏名目录里，便于备份/删除/迁移，也避免在 home 下散落多目录。项目级一手证据：Claude Code 明确把配置、会话数据、插件、技能、调试日志等放在 `~/.claude`，Windows 上对应 `%USERPROFILE%\.claude`，另有 `~/.claude.json` 放在目录外；其目录内含 `plugins/`、`projects/`、`themes/`、`skills/`、`agents/` 等子目录。[单个项目习惯]（[Explore the .claude directory](https://code.claude.com/docs/en/claude-directory)）
- 反过来，也有工具从单目录迁移到平台目录：pipx 1.16.0 把默认路径从 `~/.local/pipx` 迁到 platformdirs 的 user data/cache/log 目录，并保留对旧 `~/.local/pipx` 的兼容；它同时说明在 Linux/macOS 读取 `XDG_DATA_HOME`/`XDG_CACHE_HOME`（Linux 还读 `XDG_STATE_HOME` 放日志）。[主流产品实践]（[pipx Configure paths § platformdirs migration](https://pipx.pypa.io/latest/how-to/configure-paths.html)）
- uv 明确写「在 Linux/macOS 遵循 XDG，在 Windows 遵循 Known Folder 方案」，并把缓存、数据、配置、可执行文件分别映射（见 §1.4/§3.1）。[主流产品实践]（[uv Storage](https://docs.astral.sh/uv/reference/storage/)）
- 结论：**单隐藏目录是合法且常见的开发者工具习惯，但不是 XDG/Known Folder 意义上的「平台标准」；它把多个类别放在同一根下，代价是与平台原生目录不一致且无法按缓存/日志类别做统一清理。** 是否接受这个代价是产品选择。[证据综合]

### 3.6 直接适用于「Windows + Linux 跨平台独立二进制」的结论

1. **不存在一个标准答案**：MCP 不规定 server 的目录；Linux XDG 与 Windows Known Folders 各自定义「类别」，但都允许应用在各类别根下自建 `<app>` 子目录，也没有给无安装器的独立二进制一份强制清单。[规范/平台文档]
2. **两种可自洽的布局**：
   - **A. 平台原生分离**：Linux `~/.local/bin/ssh-bridge` + `~/.config/ssh-bridge/config.toml` + `~/.local/state/ssh-bridge/*.jsonl`（+ 可选 `~/.cache/ssh-bridge`、`~/.local/share/ssh-bridge`）；Windows `%LOCALAPPDATA%\Programs\ssh-bridge\ssh-bridge.exe` + `%APPDATA%\ssh-bridge\config.toml` + `%LOCALAPPDATA%\ssh-bridge\Logs\...`。符合 XDG/Known Folders 类别语义，但跨平台路径逻辑分叉多、文档与用户心智成本高。[证据综合]
   - **B. 单一状态根 + PATH 中的可执行文件**：可执行文件放用户自选 PATH 目录（Linux 常见 `~/.local/bin`；Windows `tools` 或 `%LOCALAPPDATA%\Programs`），运行时数据统一放 `~/.ssh_bridge`（Windows `%USERPROFILE%\.ssh_bridge`）。与 Claude Code 等工具的单隐藏目录习惯一致，跨平台实现单一根最简单；代价是配置/凭据/日志/缓存/状态在同一个根里，不符合「按类别清理」的平台惯例，且 Windows 原生用户可能预期在 `%APPDATA%`/`%LOCALAPPDATA%` 找它。[单个项目习惯 + 平台对照]
   - 现有 ssh-bridge 方案（`tools/` 放 exe 与手工 `.bak`，`~/.ssh_bridge` 放配置与 audit 日志/scrollback）是 B 的变体：可执行文件与状态已分离，状态根内部仍扁平。它的合规性取决于你更看重「平台原生惯例」还是「单根简单」。
3. 若采用单根方案，至少应让需要独立清理/保留策略的类别有可区分的子目录或命名模式（例如配置 vs 凭据 vs 每进程审计日志 vs 回看落盘），否则未来想「清日志不删配置」或「清缓存不删审计」只能按文件名猜，容易误删。[规范依据：XDG 对 config/state/cache 的区分 + pipx/uv 的分离实现]

---

## 4. 删除、卸载、清理的常见做法

### 4.1 包管理器/运行器各自的清理边界

| 工具/载体 | 安装产物 | 卸载/删除动作 | 是否自动清缓存/日志/状态 | 来源 |
|---|---|---|---|---|
| npx（npm exec） | 不在项目依赖中的包被装到 npm 缓存下的目录 | 本身是运行器，不提供「卸载 npx 包」；缓存有独立管理命令 | 否；`npm cache npx ls` 查看、`npm cache npx rm [key]` 删除；`npm cache clean` 清整个缓存；`npm cache verify` 回收无用数据 | [npx](https://docs.npmjs.com/cli/v12/commands/npx), [npm cache](https://docs.npmjs.com/cli/v12/commands/npm-cache) |
| npm 安装的包 | `node_modules` / 全局 prefix | `npm uninstall <pkg>` 移除 npm 为该包安装的内容并更新 `package.json`/lock（`--no-save` 可只删文件） | 否；文档未说卸载会清 npm 缓存 | [npm uninstall](https://docs.npmjs.com/cli/v12/commands/npm-uninstall) |
| uvx / uv tool | `uvx` 环境在 uv 缓存（可丢弃）；`uv tool install` 环境在数据目录，可执行文件在 PATH 目录 | `uv tool uninstall` 移除已安装工具环境（文档：安装的环境不会被移除除非卸载工具）；`uv cache clean` / `uv cache prune` 清缓存/未用项 | 缓存清理独立；uv 明确 「缓存绝不能手工修改」；有文件锁和 5 分钟默认等待（`UV_LOCK_TIMEOUT`） | [uv Tools](https://docs.astral.sh/uv/concepts/tools/), [uv Caching](https://docs.astral.sh/uv/concepts/cache/), [uv Storage](https://docs.astral.sh/uv/reference/storage/) |
| pipx | `PIPX_HOME/venvs/<pkg>`、shared libs、bin/man/completion 链接 | `pipx uninstall <pkg>` 删除环境并解除该包的 apps/man/completion 链接 | 普通卸载不清日志/缓存/trash；`pipx reset` 才会卸载所有包并删除 shared libraries、caches、standalone interpreters、logs、trash（支持 `--dry-run`/`--yes`） | [pipx manage](https://pipx.pypa.io/stable/how-to/manage-installed-apps.html), [pipx troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html) |
| Docker/OCI | 镜像/容器；命名或匿名卷 | `docker rm` 删除容器；`docker volume rm` 删卷 | 命名卷在删容器后仍存在，`docker volume prune` 才清未用卷；匿名卷仅在创建容器时用了 `--rm` 才随容器销毁 | [Docker volumes](https://docs.docker.com/engine/storage/volumes/) |
| Homebrew | keg 在 `Cellar/<formula>/<version>`，链接到 prefix | `brew uninstall`；`brew cleanup` 清旧版本与过期下载 | 升级时自动卸载旧版本，周期（30 天）自动 cleanup；保留旧版需 `HOMEBREW_NO_INSTALL_CLEANUP=1` 等 | [brew FAQ](https://docs.brew.sh/FAQ), [brew manpage](https://docs.brew.sh/Manpage) |
| 独立单二进制 | 用户自选路径 | 无包管理器卸载；用户手工删（自更新库可提供 `self_delete`，但那不是 MCP 标准） | 无自动清理；配置/日志/状态全部要单独处理 | [self-replace](https://github.com/mitsuhiko/self-replace)；[无统一约定] |

### 4.2 从 MCP 客户端删除 server

- **Claude Code**：`claude mcp remove <name>` 删除配置；官方明确说删除远程 server 时也会删除它为 OAuth 存的令牌与客户端注册，但不能在授权服务器撤销令牌（需先 `claude mcp logout`，若服务端支持）。文档没有说会删除 server 自己的二进制、日志或工作数据。[主流产品实践]（[Claude Code MCP § Managing your servers](https://code.claude.com/docs/en/mcp)）
- **VS Code**：移除取决于配置来源。若 server 是手动配置且没有 **Uninstall** 动作，官方说「只删除它在源配置里的条目，不要删整个文件」；已安装的 server 可从 Extensions 视图的 **MCP SERVERS - INSTALLED** 卸载。未说明会清理 server 自有状态/日志。[主流产品实践]（[Manage MCP servers § Control or remove a server](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers)）
- **Claude Desktop**：手工配置 server 通过编辑 `claude_desktop_config.json` 移除；Desktop Extensions 在 Settings > Extensions 管理/卸载。官方文档未说明卸载/移除时是否删除该 server 的外部文件或日志。[主流产品实践 + 未见一手依据]（[Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop), [Connect local servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers)）
- **Cursor / Windsurf**：通过配置或 UI 移除条目，文档未定义对 server 自有状态的清理。[未见一手依据]（[Cursor MCP](https://cursor.com/docs/mcp), [Windsurf MCP](https://docs.devin.ai/windsurf/plugins/cascade/mcp)）
- **结论**：删除客户端配置条目 ≠ 卸载 server；没有 MCP 层面的「卸载钩子」或清理协议，server 的二进制、配置、日志、audit 是否残留取决于它自己的文档与用户操作。[无统一约定]

### 4.3 Windows 打包应用与未打包独立二进制的差异

- Microsoft 的打包应用（UWP/MSIX）模型下，卸载应用会清理系统管理的 app data stores；[Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore) 也把 MSIX 打包列为避免残留配置/文件的方式之一。但同一套文档明确说**未打包应用没有这些系统管理的 store**，应直接操作文件系统/注册表。[平台规范]（[Store and retrieve app data](https://learn.microsoft.com/en-us/windows/apps/develop/data/store-and-retrieve-app-data), [Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore)）
- 因此对独立 `ssh-bridge.exe`：Windows 不提供「卸载时自动删除 AppData 状态」的机制；也没有安装包/卸载器，所以 exe、`~/.ssh_bridge`、`~/.ssh/ssh_bridge_known_hosts` 与客户端配置项都靠用户或显式清理命令处理。

---

## 5. 升级是否需要备份、版本保留、瞬态 old 文件与文件锁

### 5.1 升级前备份是不是社区/包管理器默认？

- 没有找到 MCP 规范或任一官方客户端对「升级 MCP server 前备份配置/二进制」的要求。[未见一手依据]
- 包管理器的默认行为是**替换当前版本、不保留用户配置备份**：
  - Homebrew：`brew upgrade` 自动卸载被升级 formula 的旧版本并周期性清理；要保留旧版本需显式设 `HOMEBREW_NO_INSTALL_CLEANUP=1`（或按 formula 设 `HOMEBREW_NO_CLEANUP_FORMULAE`）。关闭自动 cleanup 时，`brew uninstall` 默认也只移除最新版，需 `brew uninstall --force` 才移除所有版本。[主流产品实践]（[Homebrew FAQ](https://docs.brew.sh/FAQ)）
  - pipx：正常升级不留旧版本；只有升级/重装被中断时，`pipx reinstall` 会从备份恢复旧环境。`pipx reset` 才清缓存、日志等。[主流产品实践]（[pipx manage installed apps](https://pipx.pypa.io/stable/how-to/manage-installed-apps.html), [pipx troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html)）
  - uv：工具升级重装工具环境/可执行文件；缓存可 `uv cache prune`/`clean`，没有旧版本保留承诺。[主流产品实践]（[uv Tools § Upgrading tools](https://docs.astral.sh/uv/concepts/tools/), [uv Caching](https://docs.astral.sh/uv/concepts/cache/)）
- 自更新库的视角：`self-replace` 提供的是「替换/自删除」原语，不是备份管理器；它指出 Windows 上临时文件可能因断电残留，且**不建议在启动时自动清理**这些位置不确定的临时文件（原文：location of those temporary files placed is left undefined）。[单个项目实现]（[self-replace src/lib.rs](https://github.com/mitsuhiko/self-replace/blob/main/src/lib.rs)）
- 结论：**「升级前备份用户配置/数据」不是主流默认；配置与二进制分别管理，升级工具通常只动自己管理的二进制/包文件**。手工 `.bak` 属于用户习惯，没有统一命名/保留标准。[无统一约定 + 主流产品实践]

### 5.2 保留几个旧版本：是否存在「最多 N 个」的常见结论？

| 来源 | 保留策略 | 可配置性 |
|---|---|---|
| Homebrew | 升级后自动卸载旧版本；周期 cleanup 再清旧版本，**默认保留当前安装版本（即旧版本 0 个）** | `HOMEBREW_NO_INSTALL_CLEANUP=1` 或 `HOMEBREW_NO_CLEANUP_FORMULAE` 可保留；`brew cleanup` 也可手动控制 |
| Squirrel.Windows | 每个版本独立目录 `app-<version>`；**保留当前版 + 紧邻上一版，删除更早版本**（在下次启动时清理）；页面明确说当前没有内置回滚 | 未见公开配置项文档 |
| `paccache`（Arch pacman-contrib） | 包缓存默认**保留每个包最后 3 个版本**；可按 `--keep <num>` 调整，也支持 `--min-atime/--min-mtime` 按时间多保留；有可选 `paccache.timer` 每周按默认选项清理 | `-k/--keep`，默认 3 |
| pipx | 不保留旧版本；日志保留最近 10 条命令日志（及 10 条错误日志） | `PIPX_MAX_LOGS` 可调 |
| uv | 不保留旧工具版本；缓存 `prune` 移除未使用项；`uv cache clean` 全清 | 手工命令 |
| self-replace（Rust 库） | 只做替换/删除，不保留历史版本；断电可能留下临时文件 | 不适用 |

来源：[Homebrew FAQ](https://docs.brew.sh/FAQ)、[Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md)、[Squirrel FAQ](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/faq.md)、[paccache(8)](https://man.archlinux.org/man/paccache.8.en)、[pipx Troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html)、[uv Caching](https://docs.astral.sh/uv/concepts/cache/)、[self-replace](https://github.com/mitsuhiko/self-replace/blob/main/src/lib.rs)。

- **结论**：**不存在跨生态的「最多保留 N 个」标准**。已观察到的策略覆盖 0 个（Homebrew 默认）、1 个上一版（Squirrel，等于共留 2）、3 个包缓存版本（paccache 默认）、10 条日志（pipx）。任何 N 都应由产品明确选择并写入文档/配置，而不是声称遵循了行业统一数字。[无统一约定]

### 5.3 瞬态 old 文件、原子替换与文件锁

- **POSIX/Linux**：
  - `rename(2)`：如果 `newpath` 已存在会被**原子替换**，访问 `newpath` 的其他进程不会看到缺失窗口；旧路径的打开文件描述符不受影响；跨文件系统返回 `EXDEV`；对目录有 `EBUSY` 等限制。[平台规范]（[rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html)）
  - `self-replace` 在 Unix 上把新文件放在当前可执行文件旁边然后 `rename` 原子替换；对自删除是直接 unlink。[单个项目实现]（[self-replace lib.rs](https://github.com/mitsuhiko/self-replace/blob/main/src/lib.rs)）
- **Windows**：
  - 运行中的 exe 可以被改名，但不能被 unlink；已加载的 DLL 不能替换。Squirrel 的官方说法是「You can't [replace DLLs while loaded]」，因此它把新版本放到新的 `app-<version>` 目录，最后改写快捷方式。[主流产品实践]（[Squirrel FAQ](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/faq.md), [Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md)）
  - `self-replace` 的 Windows 方案：先把当前 exe 移到一边让出名字，再复制新 exe；删除/替换时复制自身并重新启动副本，用检测逻辑在父进程退出后删除旧文件（`FILE_FLAG_DELETE_ON_CLOSE`），并指出另一种「官方」方案是 `MoveFileEx` 的 `MOVEFILE_DELAY_UNTIL_REBOOT`：需要管理员权限、写入 `PendingFileRenameOperations`、只在机器重启时执行；跨卷移动/目录限制等见文档。[平台接口 + 单个项目实现]（[self-replace lib.rs](https://github.com/mitsuhiko/self-replace/blob/main/src/lib.rs), [MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw)）
  - `MoveFileExW` 还支持 `MOVEFILE_REPLACE_EXISTING`（替换已存在文件）与 `MOVEFILE_WRITE_THROUGH`（等落盘）；`MOVEFILE_DELAY_UNTIL_REBOOT` 仅管理员/LocalSystem，且会注册表登记。[平台规范]（[MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw)）
- **文件锁与并发**：
  - uv：对目标虚拟环境和缓存使用**基于文件的锁**；安装时锁目标环境以防并发修改；缓存修改命令在其他 uv 进程运行时会阻塞，默认等待 5 分钟（`UV_LOCK_TIMEOUT`），确认无读写时可 `--force` 忽略锁；缓存清理保持目录和锁文件以便其他进程安全共享。[主流产品实践]（[uv Caching § Cache safety / Clearing the cache](https://docs.astral.sh/uv/concepts/cache/)）
  - pipx：升级/重装被中断后 `pipx list` 会标记，下一次 upgrade/reinstall 可重装或从备份恢复；`pipx upgrade-all` 对已完成和中断的环境分别处理。[主流产品实践]（[pipx manage installed apps](https://pipx.pypa.io/stable/how-to/manage-installed-apps.html)）
  - Claude Code：增删 `user`/`local` scope MCP server 时会给 `~/.claude.json` 取锁并重试约 10–20 秒（`CLAUDE_CODE_CONFIG_LOCK_WAIT_MS` 可调）。[主流产品实践]（[Claude Code env vars](https://code.claude.com/docs/en/env-vars)）
- **对本项目的直接映射**：ssh-bridge 的自更新已采用「Linux 原子重命名；Windows 替换运行中 exe 时先备份为 `.old-<12hex>`，失败回滚，下次启动/更新清理 `.old-*`/`.update-*`，不碰用户自己的同前缀旧文件」（见 §7 与仓库源码）。这与 self-replace/Squirrel 处理 Windows 运行中 exe 的思路一致，但清理策略比 self-replace 更保守（只清自己严格命名模式的文件，而不是启动时自动清任意临时文件）。[单个项目实现]

---

## 6. 目录嵌套：扁平 `bin/ + state dir`，还是专用子目录？

### 6.1 平台原生倾向：先按「类别根」分，再放应用子目录

- Linux XDG：配置、数据、状态、缓存、运行时各自有独立 base；用户可执行文件另有 `~/.local/bin`。规范要求应用在各自 base 下写文件，没有把「全部放一个 app 目录」作为默认；XDG 明说 `$XDG_STATE_HOME` 放日志/历史等「不如 data 重要/可移植」的持久状态，`$XDG_CACHE_HOME` 放非必要缓存。[规范要求]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/)）
- macOS：`Application Support`（支持文件/配置/数据、纳入备份）、`Caches`（可清、不备份）、`Logs` 分开；有 bundle id 的应用按 bundle id 建子目录。[平台规范/官方]（[Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [Apple Library archive](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/FileSystemProgrammingGuide/MacOSXDirectories/MacOSXDirectories.html)）
- Windows：Roaming/Local/LocalLow、UserProgramFiles、ProgramData、ProgramFiles 各司其职；机器相关数据放 LocalAppData，程序放 Programs/Program Files，用户内容放 Known Folders。[平台规范/官方]（[KNOWNFOLDERID](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid), [Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore)）
- 显式照此拆分的工具示例：
  - **uv**：缓存 `$XDG_CACHE_HOME/uv` 或 `%LOCALAPPDATA%\uv\cache`；持久数据 `$XDG_DATA_HOME/uv` 或 `%APPDATA%\uv\data`（内含 `python/`、`tools/`）；配置 `$XDG_CONFIG_HOME/uv` 或 `%APPDATA%\uv`；可执行目录 `~/.local/bin`/`%USERPROFILE%\.local\bin` 或 `$XDG_BIN_HOME`。[主流产品实践]（[uv Storage](https://docs.astral.sh/uv/reference/storage/)）
  - **pipx**：`PIPX_HOME`（venv/shared/trash，默认 `~/.local/share/pipx`）与 `PIPX_BIN_DIR`、`PIPX_MAN_DIR`、`PIPX_COMPLETION_DIR` 分开；运行缓存和日志在 platformdirs 的 cache/log 目录（或 `$PIPX_HOME` 被显式设置时的 `logs`）；1.16.0 从旧的 `~/.local/pipx` 迁移过去。[主流产品实践]（[pipx Configure paths](https://pipx.pypa.io/latest/how-to/configure-paths.html), [pipx Troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html)）
  - **工具环境与可执行链接分离**：uv/pipx 把工具环境放在数据目录、把可执行链接放在 PATH 目录，卸载/升级不需要动 PATH 目录里的其他文件。[主流产品实践]（[uv Storage](https://docs.astral.sh/uv/reference/storage/), [pipx How it works](https://pipx.pypa.io/latest/explanation/how-pipx-works.html)）

### 6.2 单应用目录内用子目录管理的先例

- **Claude Code**：`~/.claude/` 一个根下含 `plugins/`、`projects/`（记忆）、`themes/`、`rules/`、`skills/`、`agents/`、`workflows/`、`commands/`、`output-styles/`、`agent-memory/` 等；调试日志走 `~/.claude/debug/`；全局配置文件 `~/.claude.json` 放在根旁。[单个项目习惯]（[Explore the .claude directory](https://code.claude.com/docs/en/claude-directory), [env-vars](https://code.claude.com/docs/en/env-vars)）
- **Squirrel.Windows 应用**：`%LocalAppData%\<App>\app-<version>` 为每个版本一个目录，另有 `Update.exe` 管理快捷方式；版本化子目录用于替换运行中的程序集。[主流产品实践]（[Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md)）
- **Homebrew**：`Cellar/<formula>/<version>` 是 keg，rack 是 `Cellar/<formula>`，`opt/<formula>` 是指向当前版本的 symlink，命令 symlink 到 prefix 的 `bin`；这是「版本化子目录 + 稳定入口」的成熟做法，兼容多版本与回滚/切版本。[主流产品实践]（[brew(1) Terminology](https://docs.brew.sh/Manpage)）
- **pipx 环境布局**：`PIPX_HOME/venvs/<app>` + `shared/` + `trash/`，与 `bin` 链接分离；`pipx uninstall` 只删目标 env，`pipx reset` 才一起清 logs/cache/trash。[主流产品实践]（[pipx How it works](https://pipx.pypa.io/latest/explanation/how-pipx-works.html), [pipx Troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html)）

### 6.3 反例与代价

- **把可执行文件与可变状态放同一目录**（例如把 audit/日志/缓存放进 `tools/`）：Homebrew/uv/pipx/Squirrel 都把程序文件或版本目录与用户数据/日志/缓存分开；包管理器按类别清理时（升级替换 binary、清 cache、清 logs），混放会让「清理」无法只针对某一类文件。Windows 权限/Program Files 也通常视为程序安装区，不应写运行状态。[主流产品实践 + 平台规范]（同上）
- **配置目录里放日志/缓存**：XDG 区分 config 与 state/cache；macOS 区分 Application Support 与 Caches/Logs；Windows 文档也把 local/cache/temp 分开。把日志放 config 会导致无法按「清缓存/清日志」安全操作（只能按文件名猜测），也容易把包含敏感信息的审计日志放进会被用户备份/同步的配置目录。[规范/平台依据]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore)）
- **扁平 `bin/ + state dir` 并不天然错误**：对无非版本回滚需求、单一可执行文件且状态可通过环境变量重定向的 CLI，这是最小可行布局；但一旦出现多版本保留、按类别清理、跨平台原生目录期待，扁平根会迫使后续迁移。没有标准强制必须采用 `bin/ config/ logs/ cache/ backups/ state/` 这套名字；它只是 XDG/macOS/Windows 类别语义在产品内的组合。[证据综合 + 无统一命名标准]

### 6.4 基于证据的倾向（非替用户决定）

- 如果目标是**平台合规/清理粒度/长期演进**：采用「可执行文件在 PATH 目录 + 状态根内按类别分子目录（config、logs/audit、cache、backups、scrollback/data）」，或在各平台直接使用平台原生目录映射。依据：XDG/macOS/Windows 文档 + uv/pipx 实践。
- 如果目标是**最小跨平台足迹、单根迁移/删除**：采用单状态根 + 子目录；与 Claude Code 等工具的单隐藏目录习惯一致，但需接受它不符合 XDG/Windows 原生目录布局，并应显式定义每类的保留/删除策略（否则「整个目录删除」是唯一安全的清理单元）。
- 如果目标是**多版本/回滚**：参考 Homebrew（版本化目录 + `opt`/入口链接）或 Squirrel（`app-<version>` + 只留当前与上一版）；如果只做单文件就地升级，参考 self-replace/Squirrel 的瞬态 old + 窄清理策略（本项目已采用）。
- **没有证据支持**「必须有 backups/ 目录」「必须最多保留 N 个」「必须命名为 `logs/`」这类硬规则。[无统一约定]

---

## 7. 对 ssh-bridge 的直接含义（不替用户做未确认决定）

先列出当前已确认的项目事实（来自仓库，不靠推测）：

- 可执行文件：README 推荐 `C:\Users\<you>\tools\ssh-bridge.exe`（Windows）或 `target/release/ssh-bridge`（Linux）；用户当前目录为 `C:/Users/UnaRem/tools`，手工 `.bak` 也放这里。[项目文档]（[README](../../README.md)）
- 配置与状态：默认 `~/.ssh_bridge/config.toml`（策略）、`~/.ssh_bridge/config.local.toml`（凭据）、`~/.ssh_bridge/audit-<pid>.jsonl`（每进程审计，默认 8 MiB 轮转）、`~/.ssh_bridge/scrollback/`（每终端每流回看落盘）；host key 默认不在该目录，而在 `~/.ssh/ssh_bridge_known_hosts`。多个环境变量可覆盖各路径（`SSH_BRIDGE_CONFIG`、`SSH_BRIDGE_LOCAL_CONFIG`、`SSH_BRIDGE_AUDIT`、`SSH_BRIDGE_SCROLLBACK_DIR`、`SSH_BRIDGE_KNOWN_HOSTS`）。[项目文档]（[README](../../README.md)）
- 自更新：只替换 `current_exe()`，不修改配置、凭据、known_hosts，不杀已有 MCP 进程；Linux 用原子 `fs::rename`，Windows 把旧 exe 改成 `old-<nonce>` 后放新 exe，失败尝试回滚；下次启动/更新只清理严格匹配 `{stem}.(old|update)-<12 位小写十六进制>[.<ext>]` 的残留，测试明确不碰用户自己的 `ssh-bridge.old-0.2.2.exe` 这类同前缀文件。[项目源码/规格]（[.scratch/self-update/spec.md](../self-update/spec.md), [issues/01-self-update.md](../self-update/issues/01-self-update.md), [crates/ssh-bridge/src/update.rs](../../crates/ssh-bridge/src/update.rs)）

基于以上来源的逐条含义：

1. **MCP 客户端只关心 `command` 与配置条目位置，不关心 `tools` 或 `.ssh_bridge` 叫什么。** 各客户端各自保存配置：Claude Desktop 在 `claude_desktop_config.json`，Claude Code 在 `~/.claude.json` / `.mcp.json`，VS Code（Copilot 原生）在 `~/.copilot/mcp-config.json` / `.mcp.json`，Cursor 在 `~/.cursor/mcp.json` / `.cursor/mcp.json`，Windsurf/Devin 在 `~/.config/devin/mcp_config.json`（Windows `%AppData%/devin/mcp_config.json`）。把 `ssh-bridge.exe` 放到其他路径，需要同步更新各客户端配置里的 `command`；官方文档建议 `command` 与路径使用绝对路径。[主流产品实践]（§1.3 来源）
2. **`C:/Users/UnaRem/tools` 是用户自定义 PATH 目录，不是 Windows/跨平台标准程序目录；但单独放可执行文件符合各类生态的「可执行文件与数据分离」惯例。** 对应的平台原生位置是 Linux `~/.local/bin`（XDG），Windows `%LOCALAPPDATA%\Programs`（`FOLDERID_UserProgramFiles`），包管理器生态则用各自 prefix（npm `%AppData%\npm`、cargo `~/.cargo/bin`、uv/pipx `~/.local/bin`）。选 `tools` 不影响 MCP 合规，只影响用户查找/备份习惯；没有证据要求必须改。[平台规范 + 主流产品实践 + 无统一约定]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Known folders](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid), [uv Storage](https://docs.astral.sh/uv/reference/storage/), [pipx paths](https://pipx.pypa.io/latest/how-to/configure-paths.html)）
3. **`C:/Users/UnaRem/.ssh_bridge` 一个隐藏根同时放配置、凭据、审计、scrollback，是「单项目隐藏目录」习惯，不是 XDG/Windows 标准；平台原生映射会把它们分开。** Linux XDG：配置 `~/.config/ssh-bridge/`，审计/日志属 `~/.local/state/ssh-bridge/`，回看落盘/数据可按需 `~/.local/share/ssh-bridge/`，缓存 `~/.cache/ssh-bridge/`；macOS：`Application Support`（配置/数据）、`Logs`、`Caches`；Windows：`%APPDATA%`/`%LOCALAPPDATA%`（机器相关/日志放 Local）。单隐藏目录有 Claude Code `~/.claude`（Windows `%USERPROFILE%\.claude`）这一强先例，跨平台实现最简单；代价是配置/凭据与日志在同一清理单元，且 Windows 用户不会在 `%APPDATA%`/`%LOCALAPPDATA%` 下找到它；pipx 从 `~/.local/pipx` 迁到 platformdirs 也说明现代工具常选择平台目录。[规范要求 + 主流产品实践 + 单个项目习惯]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [Apple Library archive](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/FileSystemProgrammingGuide/MacOSXDirectories/MacOSXDirectories.html), [Known folders](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid), [pipx paths](https://pipx.pypa.io/latest/how-to/configure-paths.html), [Claude Code dir](https://code.claude.com/docs/en/claude-directory)）
4. **ssh-bridge 的真实状态分布在三处，卸载/清理文档必须列全，不能只写「删除 .ssh_bridge」。** 三处为：exe 所在的 `tools` 目录（包含 `ssh-bridge.exe` 与用户手工 `.bak`）、`~/.ssh_bridge/`（配置、凭据、`audit-*.jsonl`、`scrollback/`）、`~/.ssh/ssh_bridge_known_hosts`；此外各 MCP 客户端还有各自的配置条目。客户端删除条目（Claude Code `claude mcp remove` 还会删 OAuth 令牌/客户端注册；VS Code 删除源配置条目或卸载受管 server）不会删除这些文件；独立二进制也没有包管理器卸载步骤。这是「无统一约定」下的产品文档责任。[项目文档 + 主流产品实践]（[README](../../README.md), [Claude Code MCP](https://code.claude.com/docs/en/mcp), [VS Code manage](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers)）
5. **审计日志按平台语义属于「状态/日志」，不属于配置；「每进程一个文件 + 8 MiB 轮转」只限制单文件大小，不解决崩溃残留与总占用。** XDG 把 logs/history 列入 state；macOS 有 Logs；Windows 无专用 Logs Known Folder，机器相关数据放 LocalAppData。没有 MCP 或 OS 标准规定 audit 的保留个数/天数/自动清理；可引用的同类先例是 pipx 保留最近 10 条命令日志（`PIPX_MAX_LOGS`）、paccache 保留 3 个包版本、Squirrel 保留当前+上一版。当前 `audit-<pid>.jsonl` 在进程异常终止后可能留下孤儿文件，若不实现保留/清理策略需要明确接受这一点（这是产品决定，不是规范要求）。[规范/平台 + 主流产品实践 + 单个项目习惯]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [pipx Troubleshoot](https://pipx.pypa.io/latest/how-to/troubleshoot.html), [paccache(8)](https://man.archlinux.org/man/paccache.8.en), [Squirrel update process](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/using/update-process.md)）
6. **升级不需要迁移到「先备份再替换」的通用模型；ssh-bridge 现有自更新已符合平台约束与主流自更新模式，但手工 `.bak` 不在其管理范围。** Linux `rename(2)` 原子替换；Windows 运行中 exe 只能改名、不能删除，先备份为 `old-<nonce>` 再放新 exe 并下次清理，符合 self-replace/Squirrel 的同类做法；不修改 config/credentials/known_hosts 也与 Homebrew/pipx/uv 不动用户配置的默认一致。清理只匹配 `old-`/`update-` + 12 位十六进制，因此用户手工的 `ssh-bridge.old-0.2.2.exe` 或 `.bak` 不会被更新器自动清理——若期望自动清理手工备份，需要另外定义策略/命名，否则文档应说明由用户管理。是否保留可回滚旧版本不属于标准要求：先例从 Homebrew 的 0 个旧版到 Squirrel 的保留上一版都有。[项目源码/规格 + 平台规范 + 主流产品实践]（[update.rs](../../crates/ssh-bridge/src/update.rs), [self-update spec](../self-update/spec.md), [rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html), [MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw), [self-replace](https://github.com/mitsuhiko/self-replace/blob/main/src/lib.rs), [Homebrew FAQ](https://docs.brew.sh/FAQ), [Squirrel FAQ](https://github.com/Squirrel/Squirrel.Windows/blob/develop/docs/faq.md)）
7. **若讨论 `~/.ssh_bridge` 内部是否分 `logs/`、`state/`、`cache/`、`backups/`：没有标准规定这些子目录名；按类别拆分的依据来自 XDG/macOS/Windows 对 config/state/cache/backup 的区分，以及 uv/pipx/Homebrew 的清理实践。** 当前扁平目录（`config.toml`、`config.local.toml`、`audit-*.jsonl`、`scrollback/`）是有效的单项目习惯；拆子目录的收益是能按类别定义保留/清理与权限（如 stdout/审计日志 vs 凭据 vs 回看数据），代价是路径迁移与 README/用户脚本/环境变量兼容性（当前已有多个 env 覆盖默认路径，改默认值涉及兼容策略）。项目现有环境变量覆盖机制已经允许用户自行迁移，是否改默认布局是未确认的设计决定。[规范/平台 + 主流产品实践 + 无统一命名标准]（[XDG](https://specifications.freedesktop.org/basedir-spec/latest/), [Apple](https://developer.apple.com/documentation/foundation/using-the-file-system-effectively), [Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore), [uv Storage](https://docs.astral.sh/uv/reference/storage/), [pipx Configure paths](https://pipx.pypa.io/latest/how-to/configure-paths.html), [brew(1)](https://docs.brew.sh/Manpage)）
8. **Windows 上的 `.ssh_bridge` 与 `tools` 都是非平台默认路径，但不违反任何规范；`.` 前缀目录在 Windows 上可正常使用，Claude Code 也用 `%USERPROFILE%\.claude`，因此有产品先例。** Windows 原生用户目录预期是 `%APPDATA%`/`%LOCALAPPDATA%`/`%LOCALAPPDATA%\Programs`；若保留 `.ssh_bridge`，需要在文档中明确位置，因为用户无法靠平台惯例猜出。是否接受这一点取决于是否愿意为 Windows 单独做平台路径映射（不是必须）。[主流产品实践 + 平台规范]（[Claude Code dir](https://code.claude.com/docs/en/claude-directory), [Known folders](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)）
9. **多客户端并存时的现实：** 每个客户端保存自己的 MCP 配置；没有客户端会替另一个客户端或替独立二进制升级。若希望「应用内安装/自动更新」，MCPB 是官方生态提供的通道（单文件包、宿主应用管理安装与更新）；但项目当前是独立二进制 + 各客户端绝对路径配置，MCPB 支持与否是单独的分发决定，不是上述目录设计的必需项。[主流产品实践]（[MCPB README](https://github.com/anthropics/mcpb), [Claude Desktop Help](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop), §1.3）

---

## 8. 证据缺口与未确认事项（防止把推测当结论）

- MCP 规范及官方文档**没有**规定：server 安装目录、可执行文件命名/位置、持久日志路径/轮转、状态/缓存/审计目录、卸载清理、升级备份、保留版本数。（已查 [stdio transport](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio), [Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging), [Logging](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging), [Build an MCP server](https://modelcontextprotocol.io/docs/2026-07-28/develop/build-server), [Connect local servers](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers), [Registry](https://modelcontextprotocol.io/registry/about), [Package Types](https://modelcontextprotocol.io/registry/package-types)）
- Claude Desktop 的 Windows 日志路径在官方页面之间存在 `%APPDATA%\Claude\logs` 与 `%LOCALAPPDATA%\Claude\logs` 的冲突；本文不做二选一断言。（[MCP Debugging](https://modelcontextprotocol.io/docs/2026-07-28/tools/debugging), [Claude Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop)）
- VS Code、Cursor/Grok Build、Windsurf/Devin 的 MCP server 日志持久化路径与轮转策略在已核查官方文档中未见明确说明（VS Code 只说 Output 视图；Cursor 说 Output → MCP Logs；Windsurf 页面未给日志位置）。[未见一手依据]（[VS Code manage](https://code.visualstudio.com/docs/agents/run/manage-mcp-servers), [Cursor MCP](https://cursor.com/docs/mcp), [Windsurf MCP](https://docs.devin.ai/windsurf/plugins/cascade/mcp)）
- MCP 客户端对 Desktop Extension（`.mcpb`）卸载后是否清理扩展外部状态/日志，官方文档未说明；帮助中心只描述安装/管理入口和自动更新。[未见一手依据]（[Claude Help Center](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop)）
- Windows 未打包应用的安装/卸载行为无系统级强制清理保证；Microsoft 文档把 MSIX/打包应用作为避免残留的推荐路径，但独立 exe 通常不适用。[平台文档]（[Windows app restore](https://learn.microsoft.com/en-us/windows/apps/develop/windows-app-restore)）
- 「最多保留 N 个版本/日志」没有跨生态数字；任何具体 N 都只能在产品内部定义。[无统一约定]（§5.2 来源）
- 对 ssh-bridge 的具体取舍（是否把 `tools` 换成 `%LOCALAPPDATA%\Programs` 或 `~/.local/bin`、是否把 `~/.ssh_bridge` 拆成平台原生目录或子目录、是否为 audit 日志加保留策略、是否保留可回滚旧 exe）是产品决策；本文只提供先行惯例与代价，不替用户确认。
