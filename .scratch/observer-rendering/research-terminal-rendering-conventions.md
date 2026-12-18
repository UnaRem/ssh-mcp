# 终端渲染如何“明显区分内容”：标准、产品外壳与本项目落点

- 调研日期：2026-12-18
- 目标：为 ssh-bridge 观察页选择终端渲染约定，回答「哪些照搬标准、哪些产品定制、哪些不适用」。
- 取证原则：优先规范、官方文档、维护者源码与官方博客；未找到一手依据的推测明确标注为「未见一手依据」，不写成事实。

## 0. 结论摘要

1. **真正由标准规定的是控制序列的容器和 SGR 语义**：ECMA-48 定义了 `CSI ... m`（SGR）的属性取值，以及 `OSC` 作为控制字符串的格式；ECMA-48 明说 OSC 内容的解释“取决于相关操作系统”，并不定义 OSC 7/8/133/9;4 这些编号。([ECMA-48 5th](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [Ecma 介绍页](https://ecma-international.org/publications-and-standards/standards/ecma-48/))
2. **256/真彩、OSC 8、OSC 133、OSC 7、OSC 9;4 属于事实标准/厂商协议，不是 ECMA-48 标准能力**：它们靠 xterm、FinalTerm/iTerm2、VTE、VS Code、Windows Terminal、WezTerm 等实现逐步对齐，且仍有语义分歧（尤其 OSC 9;4 的状态 4）。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [iTerm2 FinalTerm](https://iterm2.com/documentation-escape-codes.html), [WT OSC 9;4](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences))
3. **主流终端“区分命令与输出”的现代做法，本质上是产品级外壳**：VS Code / Windows Terminal / WezTerm / iTerm2 / Ghostty / kitty / Warp 都要依赖 shell 在提示符前后注入标记，或注入脚本/环境变量；终端仅凭 PTY 字节流不知道哪里是命令边界。([Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WezTerm](https://wezterm.org/shell-integration.html))
4. **传统终端无法知道某个字节来自 stdout 还是 stderr**：PTY 把 slave 端写出的所有数据汇成一条主端字节流。所见的一手文档中没有终端把 stderr 来源当作内建渲染维度；这通常是普通终端模拟器的能力边界，只有像本项目这样持有分开的管道/通道才能做。([pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
5. **“非 tty 不上色”是程序行为而非终端行为**：GNU grep 的 `--color=auto` 明确只在标准输出连到终端且 `TERM` 支持颜色时上色；GNU ls 也只是在标准输出是终端时切列格式。因此服务器端无 PTY 时，ANSI 样式会稀疏，产品级结构必须独立于颜色存在。([GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html), [GNU ls](https://www.gnu.org/software/coreutils/manual/html_node/ls-invocation.html), [NO_COLOR](https://no-color.org/))
6. **对本项目**：应保留并正确渲染 SGR（含 16/256/真彩）、安全实现 OSC 8 链接和搜索/导航；但**不能依赖 OSC 133 分段**，命令边界应直接使用服务端已知的 `terminal_exec` 元数据。命令段头、stderr 标记、退出码+时长+cwd 的组合属于必要的产品定制；全屏 TUI/光标寻址/鼠标报告不适用。

---

## 1. 标准控制序列逐项核对

### 1.1 先划清“标准”与“事实标准”

- **ECMA-48 第 5 版（1991）**规范控制功能的编码表示：SGR 是 `CSI Ps... m`，用于建立后续文本的图形呈现属性；OSC 是 `C1` 或 `ESC ]` 引导的控制字符串，其“命令字符串的解释取决于相关操作系统”。([ECMA-48 5th PDF](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), 8.3.89 与 8.3.117；[Ecma 标准页](https://ecma-international.org/publications-and-standards/standards/ecma-48/))
- **xterm** 在此之上实现了大量扩展，并把它们记录在 *XTerm Control Sequences*；其中许多后来成为事实标准（aixterm 亮色、ISO 8613-6 扩展色、OSC 0/2 标题等）。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html))
- **OSC 8/7/133/9;4**不是 ECMA-48 分配的编号。OSC 8 是 VTE 与 iTerm2 2017 年提出的规范草案，由社区维护；OSC 133 是已停产的 FinalTerm 的“专有转义序列”，由 iTerm2 文档化；OSC 7 被 WezTerm 文档称为源自 macOS Terminal；OSC 9;4 是 ConEmu 进度条协议。([OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda), [iTerm2 FinalTerm 段](https://iterm2.com/documentation-escape-codes.html), [WezTerm OSC 7](https://wezterm.org/shell-integration.html), [WT progress](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences))
- **标题控制也不在 ECMA-48 中**：xterm FAQ 明确说 ECMA-48 没有描述设置标题这一控制，只规定了它作为 OSC 的格式；ECMA-48 标准本身使用 `ST`，而 xterm 从 X11R4 起用 BEL，后来才兼收 `ST`。([xterm FAQ](https://invisible-island.net/xterm/xterm.faq.html), [xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html))

### 1.2 SGR（Select Graphic Rendition，`CSI Pm m`）

- **基础属性**：ECMA-48 8.3.117 定义 `0` 默认、`1` 加粗/增强、`2` 变淡/降低强度、`3` 斜体、`4` 单下划线、`5/6` 慢/快闪、`7` 反显（negative image）、`8` 隐藏、`9` 删除线、`21` 双下划线、`22–29` 对应关闭，以及 `30–37` 前景、`40–47` 背景、`39/49` 恢复默认。ECMA-48 对 `38/48` 写明“保留给将来标准化，意图按 ISO 8613-6 指定前景/背景色”；`58` 等也留作保留。([ECMA-48 5th PDF](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), 8.3.117)
- **xterm 的实现清单**：`1` bold、`2` faint、`3` italic、`4` underline、`7` inverse、`8` invisible、`9` crossed-out、`21` doubly-underlined、`22–29` 关闭对应属性等；其文档按 ECMA 版本注明各项来源。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), “Character Attributes (SGR)”)
- **上划线与下划线色等扩展**：ECMA-48 列有 `51` framed、`52` encircled、`53` overlined、`55` not overlined 等（xterm.js 实现 `53/55`、`4:x` 下划线样式和 `58` 下划线色，并支持 `90–97/100–107` 亮色）。([ECMA-48 8.3.117](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))
- **16 色**：`30–37` / `40–47` 是 ECMA-48 的 8 色；`90–97` / `100–107` 是 xterm 采用的 aixterm 亮色扩展，作为 8 色的 bright 版本。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html))
- **256 色与真彩**：xterm 支持 `38:2:Pi:Pr:Pg:Pb`、`48:2:...` 真彩和 `38:5:Ps`、`48:5:Ps` 索引色，并兼容分号写法；它说明索引/直接色使用 ISO-8613-6 的子参数语法（标准用冒号，xterm 兼容历史分号），且 xterm 允许冒号或分号分隔子参数（首个冒号后必须继续用冒号）。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html))
- **xterm.js 的渲染侧实现**：支持核心 SGR（`0–4`、`7–9`、`21–29`、`30–49`、`53/55`、`90–97`、`100–107`、`4:x` 下划线样式、`58` 下划线色），扩展色支持 RGB (`Ps;2;R;G;B` / `Ps:2::R:G:B`) 和 256 索引 (`Ps;5;INDEX` / `Ps:5:INDEX`)；闪烁 `5/6` 不支持。([xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))
- **xterm.js 的 cell 数据模型**把属性存成每格标志（inverse、bold、underline、italic、dim、strikethrough、overline 等）和颜色模式（16/256 palette、RGB、default），DOM/WebGL 渲染器据此绘制，而非把 SGR 当 HTML 直接拼接。([AttributeData.ts](https://github.com/xtermjs/xterm.js/blob/master/src/common/buffer/AttributeData.ts), [DomRendererRowFactory.ts](https://github.com/xtermjs/xterm.js/blob/master/src/browser/renderer/dom/DomRendererRowFactory.ts), [xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md))
- **注意**：ECMA-48 的 `0` 是“implementation-defined”的默认呈现，`39/49` 也是实现定义；所以“恢复默认色”应按当前主题/默认前景背景解释，不能硬编码成黑/白。([ECMA-48 5th PDF](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), 8.3.117)

### 1.3 OSC 8（超链接）

- **格式**：`OSC 8 ; params ; URI ST`，关闭用 `OSC 8 ; ; ST`；`params` 是 `:` 分隔的 `key=value`，目前定义 `id`，相同 `id` 且相同 URI 的多个单元在悬停时一起高亮；终端把链接当作与颜色/粗体同级的“单元格属性”，允许随时切换、允许关闭未打开的链接。([OSC 8 规范 gist](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))
- **终止符**：规范建议 `ST` (`ESC \`)，但承认 xterm 习惯的 `BEL` 被几乎所有终端采用；`OSC` 也有 8 位 C1 形式，但在 UTF-8 模式下支持不普遍，作者不鼓励使用 C1。([OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))
- **实现**：iTerm2 支持 OSC 8（`params` 中 `id`，缺失 URL 关闭链接，按住 Command 点击）；xterm.js 支持 OSC 8，并通过 `linkHandler` 暴露激活/悬停/离开回调，文档提醒 `javascript:` 等 URI 的风险，建议至少校验 `http(s)://`。([iTerm2 escape codes](https://iterm2.com/documentation-escape-codes.html), [xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/), [xterm.js link handling](https://xtermjs.org/docs/guides/link-handling/), [ITerminalOptions.linkHandler](https://xtermjs.org/docs/api/terminal/interfaces/iterminaloptions/#optional-linkhandler))
- **安全与交互**：xterm.js 指导要求 OSC 8 默认显示完整 URL 悬停提示，并建议用修饰键点击（macOS Cmd / 其他 Ctrl）避免误开；`file://` 主机名必须与本地主机匹配，不能把远端路径误开成本地文件。([xterm.js link handling](https://xtermjs.org/docs/guides/link-handling/), [OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))

### 1.4 OSC 133（FinalTerm 语义提示符 / 命令边界 / 退出码）

这是**厂商起源、多终端采用的事实协议**，不是 ECMA-48 标准。iTerm2 文档说其 Shell Integration 由 FinalTerm 首创的“专有转义序列”实现，并逐条记录语义；Windows Terminal 的规范也直接把 OSC 133 的 A/B/C/D 称为 FinalTerm prompt markup sequences。([iTerm2 FinalTerm 段](https://iterm2.com/documentation-escape-codes.html), [WT Marks 规范](https://github.com/microsoft/terminal/blob/main/doc/specs/%2311000%20-%20Marks/Shell-Integration-Marks.md))

| 段 | 序列 | 语义（iTerm2 一手文档 + WT 规范） |
|---|---|---|
| A | `OSC 133 ; A ST` | `FTCS_PROMPT`：提示符开始，终端在当前位置记录 prompt 起点/添加 mark。iTerm2 文档：紧贴 shell prompt 开始之前发出。([iTerm2](https://iterm2.com/documentation-escape-codes.html)) |
| B | `OSC 133 ; B ST` | `FTCS_COMMAND_START`：提示符结束、用户命令输入开始；终端后来在 B 与 C 之间截取用户输入作为命令文本（去尾部空白）。([iTerm2](https://iterm2.com/documentation-escape-codes.html), [WT 规范](https://github.com/microsoft/terminal/blob/main/doc/specs/%2311000%20-%20Marks/Shell-Integration-Marks.md)) |
| C | `OSC 133 ; C ST` | `FTCS_COMMAND_EXECUTED`：命令输入结束、命令输出开始；iTerm2 把 B 到 C 的屏幕内容（忽略交互编辑过程）当作用户输入的命令。([iTerm2](https://iterm2.com/documentation-escape-codes.html)) |
| D | `OSC 133 ; D [; Ps] ST` | `FTCS_COMMAND_FINISHED`：若紧跟在 **B 后**，表示命令被中止，删除前面 prompt/命令状态；若跟在 **C 后**，表示输出结束，`Ps` 是退出状态（0–255 十进制 ASCII），`0` 成功，非 `0` 失败，终端可视觉标示。([iTerm2](https://iterm2.com/documentation-escape-codes.html)) |

- **各终端扩展**：iTerm2 还接受 `OSC 133 ; A ; k=<kind> ; aid=<id> ST`、`N`、`P` 以及 `k=i/s/c/r` 等语义 prompt 扩展（如右提示符 `k=r`）。Ghostty 的解析器实现 `L/A/N/P/B/I/C/D` 以及 `k`、`aid`、`err`、`cmdline`、`click_events`、`exit_code` 等选项。([iTerm2 FinalTerm 段](https://iterm2.com/documentation-escape-codes.html), [Ghostty semantic_prompt.zig](https://github.com/ghostty-org/ghostty/blob/main/src/terminal/osc/parsers/semantic_prompt.zig))
- **VS Code 的私有变体**：VS Code 自定义 `OSC 633 ; ... ST`：`A` 提示符开始、`B` 提示符结束、`C` 执行前、`D [; exitcode]` 执行结束、`E ; commandline [; nonce]` 显式设置命令行、`P ; Cwd=...` 等属性；并兼容 `OSC 133` 的 A–D，但功能较少。([VS Code shell integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **采用者**：iTerm2、Windows Terminal、VS Code、WezTerm、Ghostty、kitty 都使用或识别这套语义提示符/边界。([iTerm2](https://iterm2.com/documentation-shell-integration.html), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [WezTerm](https://wezterm.org/config/lua/keyassignment/ScrollToPrompt.html), [Ghostty 源码](https://github.com/ghostty-org/ghostty/blob/main/src/terminal/osc/parsers/semantic_prompt.zig), [kitty](https://sw.kovidgoyal.net/kitty/shell-integration/))

### 1.5 OSC 7（当前工作目录）

- **格式与语义**：`OSC 7 ; file://HOST/PATH ST`，shell 用它告诉终端当前目录；WezTerm 文档说它源自 macOS Terminal，并给出 `printf "\033]7;file://HOSTNAME/CURRENT/DIR\033\\"` 示例。([WezTerm shell integration](https://wezterm.org/shell-integration.html))
- **iTerm2 的同义写法**：iTerm2 把 `OSC 7 ; <file URL with hostname and path> ST` 记录为 RemoteHost + CurrentDir 的组合同义词；另外也支持私有 `OSC 1337 ; CurrentDir=... ST`。([iTerm2 FinalTerm 段](https://iterm2.com/documentation-escape-codes.html))
- **Windows Terminal 现状**：微软文档列出的当前目录报告是 ConEmu 的 `OSC 9 ; 9 ; <CWD> ST`，并注明 CWD 必须是 Windows 路径（WSL/Cygwin 要转换）；文档没有把 OSC 7 列为其 CIS 序列。([WT shell integration](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration))

### 1.6 OSC 9;4（进度）

- **来源与格式**：Windows Terminal 文档明确称其为 ConEmu 的 “Progress Bar” 序列，`ESC ] 9 ; 4 ; <state> ; <progress> BEL`；状态：`0` 隐藏/清除、`1` 普通进度、`2` Error、`3` 不确定、`4` Warning；`progress` 0–100。WT 在标签页显示进度环，并在 Windows 任务栏显示。([WT progress](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences))
- **实现分歧**：iTerm2 也支持 `OSC 9;4`，但状态 `4` 被定义为 **paused**（暂停）而非 Windows Terminal 的 Warning；`2` 在 iTerm2 为 error；iTerm2 还规定超过 15 秒无更新就隐藏进度条，防止程序异常退出后残留。([iTerm2 escape codes](https://iterm2.com/documentation-escape-codes.html), [WT progress](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences))
- **交叉验证**：xterm.js README 把 `OSC 9;4` 支持列为独立 addon `@xterm/addon-progress`，说明它不是核心 VT 标准，而是按需加载的扩展。([xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md))

### 1.7 OSC 0 / OSC 2（窗口标题）

- **xterm 定义**：`Ps = 0` 同时改图标名和窗口标题；`Ps = 2` 只改窗口标题；xterm 接受 `OSC Ps ; Pt BEL` 或 `OSC Ps ; Pt ST`，并说明 BEL 是历史兼容、ST 是 ECMA-48 的方式。([xterm ctlseqs](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), “Set Text Parameters”)
- **xterm FAQ 的边界说明**：标题控制本身不是 ECMA-48 定义的控制功能，只是借用了 OSC 的格式；ECMA-48 不使用 BEL 终止。([xterm FAQ](https://invisible-island.net/xterm/xterm.faq.html))
- **xterm.js 行为**：`OSC 0/2` 的标题不会直接篡改页面，而是通过 `Terminal.onTitleChange` 事件暴露给宿主；xterm.js 文档把 `OSC 2` 标为支持，`OSC 1` 不支持。([xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))

---

## 2. 主流终端/渲染器的内容区分做法

### 2.1 VS Code 集成终端

- **机制**：VS Code 通过自动注入或手动安装 shell integration 脚本，让 shell 用转义序列报告“提示符开始/结束、命令执行前、命令结束、退出码、命令原文、cwd”。自动注入在受支持 shell 启动时注入参数/环境变量；普通 `ssh` 会话若不用 Remote-SSH，需要手动安装，说明它并非终端模拟器天然能力。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **命令装饰与 overview ruler**：根据退出码在命令行左侧加装饰（文档图例：成功为蓝色圆圈，失败为红色圆圈带叉），并在滚动条 overview ruler 同步显示；装饰可交互（复制输出、重跑等）。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **命令导航**：Ctrl/Cmd+Up/Down 在检测到的命令间跳转，Shift 可选中到命令边界。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **Command guide**：悬停时在命令及其输出旁显示竖条，帮助确认边界；颜色可跟随主题，可开关。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **Sticky scroll**：输出滚到顶部时，把部分可见的命令“钉”在终端顶部；点击该组件会滚到命令在缓冲中的位置。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- **自定义序列**：`OSC 633` 为 VS Code 私有；它支持 `E ; <commandline> [; <nonce>]` 显式传命令，支持 nonce 校验减少 spoofing。它同时兼容 FinalTerm `OSC 133` A–D 以及 iTerm2 的 `CurrentDir`、`SetMark`。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))

### 2.2 Windows Terminal（marks / shell integration）

- **机制**：shell（或任意应用）写转义序列，终端不打印它们，只消费元数据；文档列出 `OSC 133 A/B/C/D` 与 ConEmu `OSC 9;9` cwd。([Windows Terminal Shell Integration](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration))
- **退出码**：`133;D;<ExitCode>` 中 `0` 视为 success，其他视为 error；省略 exit code 时 mark 保持默认颜色。([Windows Terminal Shell Integration](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration))
- **marks 用法**：滚动条显示 prompt 位置；`scrollToMark`/`selectOutput`/`selectCommand` 动作和教程中的 Ctrl+Up/Down 绑定用于跳转/整段选择命令与输出；`autoMarkPrompts` 用于按 Enter 自动标 mark。([Windows Terminal Shell Integration](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [Advanced profile settings](https://learn.microsoft.com/en-us/windows/terminal/customize-settings/profile-advanced))
- **规范中的能力边界**：WT 的 Marks 设计规范列出 prompt/command/output 三类区域，mark 带 success/error 分类，可显示在滚动条或 gutter；规范的未来项还列了“折叠两个 mark 之间内容”和“sticky header”，但当前 shell-integration 教程只确认了 marks/导航/选择等稳定能力，未把普通输出折叠列为现成功能。([WT Marks 规范](https://github.com/microsoft/terminal/blob/main/doc/specs/%2311000%20-%20Marks/Shell-Integration-Marks.md))
- **搜索**：独立搜索对话框从缓冲区底部向上查找，支持大小写匹配和按 pane 限定；默认快捷键 Ctrl+Shift+F。([Windows Terminal Search](https://learn.microsoft.com/en-us/windows/terminal/search))

### 2.3 WezTerm

- **机制**：支持 `OSC 7` 报告 cwd、`OSC 133` 定义 Input/Output/Prompt zones、`OSC 1337` 设置 user vars；shell integration 脚本需由用户/shell 配置发出对应序列。([WezTerm Shell Integration](https://wezterm.org/shell-integration.html))
- **语义分区**：`pane:get_semantic_zones()` 返回 `Prompt`、`Input`、`Output` 三类 zone；`ScrollToPrompt` 明确说明它操作 OSC 133 语义提示符，可跳到上/下一个 Prompt，默认不绑定快捷键。区分的依据是 shell 发序列，不是字节来源。([WezTerm get_semantic_zones](https://wezterm.org/config/lua/pane/get_semantic_zones.html), [WezTerm ScrollToPrompt](https://wezterm.org/config/lua/keyassignment/ScrollToPrompt.html))

### 2.4 iTerm2

- **机制**：Shell Integration 脚本在每个远端 shell 配置中发送转义码，告知提示符起止、命令输入结束/输出开始、最后退出码、用户名、主机名、当前目录等；也可用触发器规则识别提示符。([iTerm2 Shell Integration](https://iterm2.com/documentation-shell-integration.html))
- **marks**：每个命令提示符自动加 mark，左缘显示小蓝三角；失败命令的 mark 变红，右键可看返回码；Cmd-Shift-Up/Down 在 marks 间跳转。([iTerm2 Shell Integration](https://iterm2.com/documentation-shell-integration.html))
- **命令信息与选择**：可查看历史命令的返回状态码、工作目录、运行时间等；点击命令可选中其输出，Find/Filter/Select All 可限制在该命令输出范围内。([iTerm2 Shell Integration](https://iterm2.com/documentation-shell-integration.html))
- **时间戳**：`View > Show Timestamps` 是显式视图开关，显示每行最后修改时间；不是默认常驻列。([iTerm2 one-page docs](https://iterm2.com/documentation-one-page.html))
- **FinalTerm 扩展**：iTerm2 文档逐条描述 OSC 133 A–D 的边界/退出码语义，并扩展 prompt kinds、右提示符与 `OSC 1337` 的 CurrentDir/SetMark/SetUserVar 等。([iTerm2 escape codes](https://iterm2.com/documentation-escape-codes.html))

### 2.5 Warp（command blocks）

- **机制**：shell bootstrap script 挂 `precmd`/`preexec`（bash 用 bash-preexec），把带 JSON 的事件包在转义序列里发给 Warp；Warp 的 ANSI parser 解码成 `DProtoHook`（`Precmd`/`Preexec`/`CommandFinished` 等），从而知道 block 边界、pwd、git 状态和退出码。2026 官方博客明确说：终端本来看不到 prompt/输入/输出边界，“all arrive as bytes on the same stream”，必须由 shell 告知。([Warp Block Model 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- **数据模型**：不是单一网格，而是按块组织的 `BlockList`；每个 terminal block 内逻辑上分为 command-side grid（prompt+输入）与 output grid（命令输出），根据 preexec 切换写入目标，命令结束后块基本不可变；全屏 alt-screen 程序放在 BlockList 之外，不映射成“命令+输出”。([Warp Block Model 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- **块外观与错误**：命令和输出分组为 Block；非零退出的块使用红色背景和红色侧边条；blocks 可复制、搜索、过滤、书签、分享、导航；可整块选择或用快捷键在块间移动。([Warp Block Basics](https://docs.warp.dev/terminal/blocks/block-basics), [Warp Blocks overview](https://docs.warp.dev/terminal/blocks/), [Warp Block Actions](https://docs.warp.dev/terminal/blocks/block-actions))
- **粘性块头**：长输出滚动时，Sticky Command Header 固定在顶部显示对应命令；点击可回到块开头，默认开启。([Warp Sticky Command Header](https://docs.warp.dev/terminal/blocks/sticky-command-header/))
- **搜索与过滤**：Find 从底部向上搜索所有块，支持 regex、大小写、限定到选中块；Block Filtering 支持纯文本/regex/反转/大小写并保留上下文行，且过滤不删除原始输出。([Warp Find](https://docs.warp.dev/terminal/blocks/find/), [Warp Block Filtering](https://docs.warp.dev/terminal/blocks/block-filtering))
- **折叠**：官方 2026 博客描述 Warp 视图层会按上下文过滤和折叠 blocks，并可将 agent 代表用户运行的 terminal blocks 以 compact summaries 展示、按需展开；没查到“任意普通命令块一键折叠输出”的独立官方文档（此细节未见一手依据）。([Warp Block Model 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))

### 2.6 Ghostty

- **机制**：Ghostty 自动为 bash、elvish、fish、nushell、zsh 注入 shell integration 脚本（或手动 source）；源码 README 记录各 shell 的注入方式（如 bash 以 POSIX 模式用 ENV 加载、zsh 临时设置 ZDOTDIR、fish 用 XDG_DATA_DIRS）。([Ghostty Shell Integration](https://ghostty.org/docs/features/shell-integration), [Ghostty shell-integration README](https://github.com/ghostty-org/ghostty/blob/main/src/shell-integration/README.md))
- **功能**：在提示符处不询问关闭、新终端继承上次 cwd、复杂 prompt 由 shell 重绘避免 reflow、按住 Ctrl/Cmd 三击选择整条命令输出、`jump_to_prompt` 在提示符间前后跳、Alt/Option+点按移动提示符光标。([Ghostty Shell Integration](https://ghostty.org/docs/features/shell-integration))
- **协议**：Ghostty 源码明确按 semantic prompts 规范解析 OSC 133 的多种动作（`A/B/C/D` 及 `N/P/L/I`）与选项（`k`、`aid`、`exit_code` 等），不是按行文本猜测。([Ghostty semantic_prompt.zig](https://github.com/ghostty-org/ghostty/blob/main/src/terminal/osc/parsers/semantic_prompt.zig))

### 2.7 xterm.js（浏览器渲染器）

- **职责划分**：xterm.js 是前端组件，不是终端应用；典型连接方式是 `pty.onData(data => term.write(data))`，它从写入字节流解析 VT 状态，而不是接触进程 fd。([xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md))
- **SGR 渲染**：核心 parser 把 SGR 变换为每格属性；DOM renderer 的 row factory 对 cell 的 `isBold()/isItalic()/isDim()/isUnderline()/isInverse()/isStrikethrough()` 和 fg/bg 颜色模式分别生成样式；另有可选 WebGL2 renderer（`@xterm/addon-webgl`）。([DomRendererRowFactory.ts](https://github.com/xtermjs/xterm.js/blob/master/src/browser/renderer/dom/DomRendererRowFactory.ts), [xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md), [vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))
- **装饰（decorations）**：公共 API 允许基于 marker 注册 decoration，在单元格位置/宽度上画前景/背景/边框，提供 `overviewRulerOptions` 把标记画到右侧 overview ruler；search addon 就使用这一机制。([IDecorationOptions](https://xtermjs.org/docs/api/terminal/interfaces/idecorationoptions/), [IDecoration](https://xtermjs.org/docs/api/terminal/interfaces/idecoration/))
- **搜索高亮**：`@xterm/addon-search` 在缓冲中搜索，`findNext` 支持选择与（通过 decorations 选项）为所有匹配项创建 highlight decorations；`DecorationManager` 为每个匹配建立 decoration，跨行拆成多个范围，并用 overview ruler 标出命中行；当前结果使用独立 active 样式。([SearchAddon.ts](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-search/src/SearchAddon.ts), [DecorationManager.ts](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-search/src/DecorationManager.ts))
- **链接**：OSC 8 由核心解析并交给 `linkHandler`；纯文本 URL 的隐式识别由 `@xterm/addon-web-links` 提供，两者可同时使用。([xterm.js Link Handling](https://xtermjs.org/docs/guides/link-handling/), [addon-web-links](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-web-links/README.md))
- **搜索/滚动 API**：`Terminal` 暴露 `scrollToBottom()`、`scrollToLine()`、`scrollLines()`、`onScroll`，宿主可据滚动位置实现自动跟随/跳转 UI。([xterm.js Terminal API](https://xtermjs.org/docs/api/terminal/classes/terminal/))

### 2.8 kitty（补充）

- **shell integration**：支持 zsh/fish/bash，功能包括跳上/下一个 prompt、把上一条命令输出交给 `less` 等分页器、Hold Ctrl+Shift 右键把命令输出在 pager 打开、按鼠标选择命令输出、窗口标题显示 cwd/当前命令。([kitty Shell Integration](https://sw.kovidgoyal.net/kitty/shell-integration/))
- **提示符标记**：shell integration 的源码说明用 OSC 133 做 semantic prompt 标记（fish 脚本中明确注释 “Enable prompt marking with OSC 133”，zsh 写 `133;D` 退出码与 `133;A` prompt mark）。([kitty fish integration](https://github.com/kovidgoyal/kitty/blob/master/shell-integration/fish/vendor_conf.d/kitty-shell-integration.fish), [kitty zsh integration](https://github.com/kovidgoyal/kitty/blob/master/shell-integration/zsh/kitty-integration))
- **文本标记高亮**：另有与命令边界无关的 regex marker 功能，可高亮 ERROR/WARNING 等并用 `scroll_to_mark` 在命中行间跳转，属于用户配置/产品功能。([kitty Marks](https://sw.kovidgoyal.net/kitty/marks/))

> 说明：未把 foot、tmux 等列入正文，因为它们对本项目要解决的「命令分段 + stderr 区分 + 非 PTY」没有新增的一手机制；为避免凑数不展开。

---

## 3. 终端如何对待 stdout 与 stderr

### 3.1 传统 PTY 终端：单字节流，不知道来源

- `pty(7)` 描述：PTY 是 master 与 slave 之间的双向字符设备；进程打开 slave 后表现得像连接了传统终端；**任何写到 slave 端的数据都可以被连接 master 的进程读取**。也就是说，shell 和它启动的命令通常把 fd 1 (stdout) 与 fd 2 (stderr) 都指向同一个 slave 终端，master 端只看到合并后的字节。([pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html))
- Warp 2026 官方技术博客直接说明终端模拟器的处境：终端与 shell 之间是 PTY 双向字节流，绝大多数字节是字符，夹着控制序列；“prompts, typed commands, and command output all arrive as bytes on the same stream”，终端无法仅凭字节知道哪段来自 shell、哪段来自命令。([Warp Block Model 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- Warp 2021 博客同样总结：“Given all the terminal sees is characters in and characters out, trying to determine when a command is run is next to impossible using just the characters from the pseudoterminal.” 因而它必须让 shell 用 `precmd`/`preexec` 主动发自定义 DCS。([Warp How Warp Works](https://www.warp.dev/blog/how-warp-works))
- xterm.js 的输入接口也是 `term.write(data)` 的字节/字符串流，没有 fd 来源参数；官方示例就是 `pty.onData(data => term.write(data))`。([xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md))
- **由此可推（工程结论）**：在普通 PTY 终端里，如果程序不主动用不同的样式/前缀标识 stderr，终端无法自动把 stderr 标成另一种颜色或 gutter。查看上述 VS Code / Windows Terminal / WezTerm / iTerm2 / Ghostty 的 shell integration 文档，它们传递的是位置、退出码、cwd、命令文本，**没有发现“stderr 标记”字段或能力**；这属于“核查范围内未见一手依据”，也是 PTY 架构的直接结果。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [iTerm2](https://iterm2.com/documentation-shell-integration.html), [WezTerm](https://wezterm.org/shell-integration.html))

### 3.2 为什么非 tty 下程序常常不上色

- GNU grep `--color[=WHEN]`：`auto` 的含义是“standard output is associated with a terminal device and the TERM environment variable's value suggests that the terminal supports colors”；`always` 才强制上色；缺省是 `never`。([GNU Grep 手册](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html))
- GNU ls：只有当标准输出是终端时，输出才按列排版并把控制字符显示为问号；否则每行一个文件名且控制字符原样输出。这证明许多 CLI 工具会按 stdout 是否为终端切换输出模式。([GNU Coreutils 手册](https://www.gnu.org/software/coreutils/manual/html_node/ls-invocation.html))
- `NO_COLOR` 非正式标准：如果命令行软件默认加 ANSI 颜色，应检查 `NO_COLOR` 是否非空并在存在时禁止加色；这是用户侧“关色”约定，不是终端决定。([NO_COLOR](https://no-color.org/))
- 因此无 PTY 的 SSH exec 通道里：
  - 绝大多数程序默认不输出 SGR，观察页不能把“错误/警告”完全寄托在程序颜色上；
  - 用户显式 `--color=always`、`CLICOLOR_FORCE`/`FORCE_COLOR` 或程序本身不看 isatty 时，仍可能收到 SGR/OSC，观察页必须正确解析而不是原样显示转义符；
  - 程序颜色语义由程序定义（比如 diff 的红绿、ls 的目录色），终端渲染器不应重解释或覆盖，除非用户要求主题化。([GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html), [xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))

---

## 4. 可读性与导航约定

### 4.1 行号 / 时间戳

- **行号**：在本次核查的 VS Code、Windows Terminal、WezTerm、iTerm2、Ghostty、Warp、kitty、xterm.js 一手文档中，**未见任何终端默认把行号作为每行左栏显示**；终端普遍用 “line/grid” 作内部坐标，而把 gutter 留给命令装饰、mark、折叠等。若需要逐行定位，行号更像日志查看器/编辑器的产品选择，而非终端默认约定（此项为“未见一手依据”的否定性结论；核查对象如 [iTerm2](https://iterm2.com/documentation-one-page.html)、[VS Code](https://code.visualstudio.com/docs/terminal/shell-integration)、[xterm.js](https://xtermjs.org/docs/api/terminal/interfaces/idecorationoptions/)）。
- **时间戳**：iTerm2 提供 `View > Show Timestamps`，显示每行最后修改时间，是显式开关；其他终端的一手文档未把每行时间戳列为默认行为（核查范围内未见）。Warp 的 Sticky Command Header 显示的是命令文本，不是每行时间戳；本项目不要把时间戳当终端标准默认，建议作为可选列。([iTerm2 one-page docs](https://iterm2.com/documentation-one-page.html), [Warp Sticky Command Header](https://docs.warp.dev/terminal/blocks/sticky-command-header/))

### 4.2 自动跟随输出 / 暂停

- xterm 的资源 `scrollTtyOutput` 默认 `"true"`：终端输出会自动把滚动条带到滚动区域底部；`-si` 选项可关闭这个“输出时自动 reposition 到 scroll region bottom”的行为。([xterm manpage](https://invisible-island.net/xterm/manpage/xterm.html))
- Warp 在长块输出中提供 “Jump to the bottom of this block”、块选择与书签；VS Code 用 sticky scroll + 命令导航处理长输出定位。([Warp Block Basics](https://docs.warp.dev/terminal/blocks/block-basics), [VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- 主流交互约定可总结为：**位于底部时自动跟随；用户上滚阅读旧输出时暂停跟随；提供显式“跳到最新/底部”入口**。其中 xterm 的默认自动跟随和 Warp 的 jump-to-bottom 是直接来源；“滚动离开底部即暂停”在现代产品中是常见行为，但本次未找到覆盖所有终端的规范条文，作为设计选择而非标准断言。([xterm manpage](https://invisible-island.net/xterm/manpage/xterm.html), [Warp Block Basics](https://docs.warp.dev/terminal/blocks/block-basics), [xterm.js Terminal.scrollToBottom](https://xtermjs.org/docs/api/terminal/classes/terminal/))

### 4.3 搜索 / 高亮

- Windows Terminal：Ctrl+Shift+F 打开搜索框，默认从缓冲区底部向上搜，可切换方向、大小写、限定当前 pane。([WT Search](https://learn.microsoft.com/en-us/windows/terminal/search))
- Warp：Find 从底部向上跨块搜索，支持 regex、大小写、限定 block；Block Filtering 进一步按行筛选并保留上下文行，不删除原输出。([Warp Find](https://docs.warp.dev/terminal/blocks/find/), [Warp Block Filtering](https://docs.warp.dev/terminal/blocks/block-filtering))
- xterm.js：搜索由 addon 完成，匹配项用 decoration 做背景/边框高亮，当前匹配单独高亮，并在 overview ruler 标记命中位置；搜索高亮是产品/插件能力，不是 VT 序列能力。([DecorationManager.ts](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-search/src/DecorationManager.ts))
- kitty：用户可定义 regex marker 高亮 ERROR 等，并用 `scroll_to_mark` 跳转；支持最多 3 个 mark 组。([kitty Marks](https://sw.kovidgoyal.net/kitty/marks/))

### 4.4 标记跳转 / 命令导航

- iTerm2：mark 在左缘，Cmd-Shift-Up/Down 在 marks 间跳转；失败 mark 变红并可看退出码。([iTerm2 Shell Integration](https://iterm2.com/documentation-shell-integration.html))
- Windows Terminal：Marks 显示在滚动条，`scrollToMark` 在 mark 间滚动，教程绑定 Ctrl+Up/Down，并提供 `selectOutput`/`selectCommand`。([WT Shell Integration](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration))
- VS Code：Ctrl/Cmd+Up/Down 在检测到的命令间导航；sticky scroll 显示当前输出所属命令，点击跳回。([VS Code Shell Integration](https://code.visualstudio.com/docs/terminal/shell-integration))
- WezTerm：`ScrollToPrompt` 在 Prompt zone 间跳，默认不绑定。([WezTerm ScrollToPrompt](https://wezterm.org/config/lua/keyassignment/ScrollToPrompt.html))
- Warp：块间键盘导航、书签跳转、块选择；Sticky Command Header 点击回到块头。([Warp Block Basics](https://docs.warp.dev/terminal/blocks/block-basics), [Warp Block Actions](https://docs.warp.dev/terminal/blocks/block-actions), [Warp Sticky Command Header](https://docs.warp.dev/terminal/blocks/sticky-command-header/))
- kitty：Ctrl+Shift+Z/X 跳上/下一个 prompt；`scroll_to_mark` 跳到 marker 命中行。([kitty Shell Integration](https://sw.kovidgoyal.net/kitty/shell-integration/), [kitty Marks](https://sw.kovidgoyal.net/kitty/marks/))

### 4.5 超链接

- xterm.js 同时支持显式 OSC 8 和隐式 URL 模式匹配（web-links addon）；激活前建议显示完整 URL 悬停提示，并要求修饰键点击（Ctrl/Cmd）。([xterm.js Link Handling](https://xtermjs.org/docs/guides/link-handling/))
- OSC 8 规范提醒：终端应只对明确用户动作打开链接，向用户展示目标 URI，可确认或禁用；对 `file://` 远端主机名要校验，避免把远端路径当本地文件打开。([OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))
- xterm.js 的 `linkHandler` 文档还特别提醒 `javascript:` 之类 URI 的风险，建议至少校验 `http(s)://`。([xterm.js ITerminalOptions](https://xtermjs.org/docs/api/terminal/interfaces/iterminaloptions/#optional-linkhandler))

### 4.6 折行与横向滚动

- 终端默认在视口宽度处软折行，而不是把换行写进数据；长行重排是渲染层/缓冲区行为。xterm.js 源码有 `BufferReflow.ts` 用于 resize 补行/重排；Warp 博客也明确说窗口 resize 可 reflow 块的 grids。([xterm.js BufferReflow.ts](https://github.com/xtermjs/xterm.js/blob/master/src/common/buffer/BufferReflow.ts), [Warp Block Model 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- 分页器 `less` 默认长行 wrap；`-S/--chop-long-lines` 才改为截断并在按右箭头时横向滚动，说明“横向滚动”更多是 pager/固定列宽应用的选项而非终端默认视口模式。([less(1)](https://man7.org/linux/man-pages/man1/less.1.html))
- 结论：终端风格 = **默认软折行，复制时保留逻辑行，不重写原始换行**；对表格/宽行可提供 wrap 开关或横向滚动作为可选产品功能。

---

## 5. 对照表（特性 | 谁在做 | 依赖什么机制 | 对本项目是否适用）

| 特性 | 谁在做 | 依赖什么机制 | 对本项目是否适用 |
|---|---|---|---|
| SGR 基础样式（bold/dim/italic/underline/inverse/strikethrough 等） | ECMA-48、xterm、xterm.js、所有终端 ([ECMA-48](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/)) | `CSI Pm m` + 每格属性模型 ([xterm.js AttributeData](https://github.com/xtermjs/xterm.js/blob/master/src/common/buffer/AttributeData.ts)) | **直接采用**：保留并渲染属性，不当原始文本丢/显示 |
| 16/256/真彩色 | xterm（aixterm 亮色、ISO 8613-6 扩展）、xterm.js、现代终端 ([xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/)) | SGR `30–37/90–97/40–47/100–107`、`38/48/58` 的 5/2 子参数 | **直接采用**：16 色可主题化，256 索引与真彩按标准语义 |
| OSC 8 超链接 | VTE/iTerm2 提出，xterm.js、Windows Terminal 等支持 ([OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/)) | OSC 8 解析 + 单元链接属性 + 宿主点击/悬停 UI | **直接采用 + 安全限制**：allowlist、悬停显示 URL、Ctrl/Cmd 点击 |
| OSC 133 A–D 语义提示符 | iTerm2、VS Code、Windows Terminal、WezTerm、Ghostty、kitty ([iTerm2](https://iterm2.com/documentation-escape-codes.html), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration)) | 交互式 shell 在 prompt/precmd/preexec 注入序列 + PTY 流 | **不依赖/不采用为主边界**：服务端已有 `terminal_exec` 的原文/退出码/pwd，粒度更准；不做 prompt 解析 |
| OSC 7 当前目录 | WezTerm、iTerm2、macOS Terminal 等 ([WezTerm](https://wezterm.org/shell-integration.html), [iTerm2](https://iterm2.com/documentation-escape-codes.html)) | ssh/shell 主动发 `file://host/path` | **已有服务端 pwd，可忽略**；若未来展示外部程序输出可作为可选元数据解析 |
| OSC 9;4 进度 | Windows Terminal、iTerm2（语义 4 不同） ([WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences), [iTerm2](https://iTerm2.com/documentation-escape-codes.html)) | 程序主动发进度序列 | **可选/低优先**：只影响 tab/任务栏，不用于正文分段；注意状态 4 分歧 |
| OSC 0/2 窗口标题 | xterm、xterm.js 等 ([xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/)) | OSC 解析 + `onTitleChange` 宿主事件 | **可作元数据**：仅当 tab 标题需要覆盖时；不把不可信标题拼 HTML |
| 退出码装饰（成功/失败） | VS Code、Windows Terminal、Warp、iTerm2 ([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [Warp](https://docs.warp.dev/terminal/blocks/block-basics)) | 已知退出码（shell 注入或 runner 返回） | **直接采用**：0=成功、非 0=失败；用图标/文字+颜色，不只靠颜色 |
| 命令块头 / sticky header / 命令导航 | Warp、VS Code、WezTerm、iTerm2、kitty ([Warp](https://docs.warp.dev/terminal/blocks/sticky-command-header/), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration)) | shell hooks/OSC 标记，或服务端已知命令边界 | **需要产品定制**：服务端已知命令元数据，直接做段头/粘性头/跳转 |
| stderr 来源区分 | 传统 PTY 终端无此内建能力；本项目管道可区分 ([pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment)) | 分开的 stdout/stderr 通道 + 每字节来源标签 | **需要产品定制**：gutter/背景/标签，不覆盖程序 SGR |
| 搜索/高亮与 overview ruler | xterm.js search addon、Windows Terminal、Warp、kitty ([xterm.js](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-search/src/DecorationManager.ts), [WT](https://learn.microsoft.com/en-us/windows/terminal/search)) | 缓冲区文本索引 + decoration/marker | **直接采用**：实现浏览器查找、命中高亮、命令段内搜索 |
| 时间戳 / 行号 | iTerm2 时间戳显式可开；主流文档未见默认行号 ([iTerm2](https://iterm2.com/documentation-one-page.html)) | 视图选项/每行元数据 | **时间戳可选；行号不做默认** |
| 折行 / 横向滚动 | 所有终端默认软折行；less `-S` 横向滚动 ([less](https://man7.org/linux/man-pages/man1/less.1.html), [Warp](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment)) | 视口宽度重排或截断 | **采用软折行**；宽表可给 no-wrap/横向滚动开关 |
| 全屏 TUI / alt screen / 光标寻址 / 鼠标报告 | 传统终端、xterm.js、Warp 等 ([xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment)) | PTY + 双向交互 + 完整 VT 屏幕模型 | **不适用**：无 PTY、归约器已知限制、不模拟全屏交互 |

---

## 6. 针对本项目的落点建议

### 6.1 约束回顾与本项目优势

- 无 PTY，因此没有交互式 shell 的 prompt/precmd/preexec 可注入；不适合做 OSC 133 的 prompt 导航。
- 每次 `terminal_exec` 在服务端已有命令原文、退出码、pwd 与超时等可靠元数据；这比从终端流里截取 B–C 文本或 `133;D` 退出码更可信。
- 服务端能记录每个字节来自 stdout 还是 stderr；这是普通 PTY 终端没有的信息，本项目的差异化能力。
- 非 tty 下程序往往不上色（GNU grep `--color=auto` 仅 stdout 为终端时生效），所以不能假设「错误一定是红色、警告一定是黄色」。([GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html))

### 6.2 三个关键设计问题的直接回答

#### 问题 A：是否保留 ANSI 样式？——保留并解析，不做“剥光后纯文本”

- **要**：按 SGR 生成每格/每 span 属性，覆盖 ECMA-48/xterm 的常用属性与 16/256/真彩；这样 `--color=always`、带色测试输出、git diff、编译器等仍能保留原意。([ECMA-48](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))
- **但不要依赖它**：非 tty 下大部分程序不输出颜色，且程序颜色语义不统一；命令段头、退出码、stderr 标记必须由服务端数据和产品样式独立提供。([GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html), [NO_COLOR](https://no-color.org/))
- **建议支持范围**：`0` 重置、`1/2` 强弱、`3` 斜体、`4` 及 `4:x` 下划线、`7` 反显、`8` 隐藏、`9` 删除线、`21–29` 关闭、`30–37/90–97` 前景、`40–47/100–107` 背景、`39/49` 默认、`38/48/58` 的 `5;n` 与 `2;r;g;b`（同时兼容冒号/分号写法）、`53/55` 上划线。闪烁 `5/6` 在静态观察页可忽略或做轻微闪烁，不阻断阅读；不要把 SGR 直接转成 `innerHTML`。([ECMA-48](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/))
- **调色板**：16 色允许主题化（默认前景/背景、ANSI 0–15 可随主题变化）；256 索引色和真彩直出。xterm.js 的数据模型也区分 16/256 palette 与 RGB/default 模式，可借鉴。([xterm.js AttributeData](https://github.com/xtermjs/xterm.js/blob/master/src/common/buffer/AttributeData.ts))
- **复制/导出**：建议保留纯文本复制（不含控制字符），另提供“复制带 ANSI”时保留原始序列；不要把渲染后的 DOM 当原文复制。xterm.js serialize addon 同时支持 VT sequences 或 HTML 导出，说明这是成熟产品会考虑的双路径。([xterm.js README](https://github.com/xtermjs/xterm.js/blob/master/README.md))

#### 问题 B：是否按 OSC 133 语义分段？——不作为主方案，服务端命令边界优先

- 不采用 OSC 133 作为命令边界来源：OSC 133 设计给交互式 shell 标记 prompt/输入/输出，需要 shell 在正确时机发 A/B/C/D；本项目没有 PTY、没有 prompt，且服务端筛出的原文/退出码/pwd 更完整可靠。([iTerm2 FinalTerm](https://iterm2.com/documentation-escape-codes.html), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration))
- 可选：如果用户跑的程序自行发出 OSC 133/OSC 7/OSC 9;4，可以安全解析它们做辅助提示（例如进度/工作目录），但**不覆盖**服务端元数据；默认忽略未知 OSC，避免复杂状态机和伪造边界。
- 真正要解析的 OSC 限定为：`OSC 8`（链接）、`OSC 0/2`（标题，转义后当纯文本）、可选 `OSC 9;4`（进度）；其他 OSC（尤其 `OSC 52` 剪贴板写入）不执行。xterm.js 对 `OSC 52` 这类能力也是显式暴露/由宿主决定，而不是页面自动执行。([xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/), [OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))

#### 问题 C：命令段头放什么信息？——以“看清是哪条命令、结果如何、在哪执行”为最小集

建议段头（产品定制，参考 Warp/VS Code/iTerm2 的信息架构）：

1. **命令原文**：始终显示，长命令可截断但悬停/展开可看全；它是定位输出的第一线索。Warp、VS Code、iTerm2 都把命令文本与输出绑定，VS Code sticky scroll 直接固定命令文本。([Warp Blocks](https://docs.warp.dev/terminal/blocks/), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration))
2. **退出状态**：`exit 0`（成功）或 `exit N`（失败）+ 语义图标/文字；超时、被信号中断单独标出，不要假装普通非零。VS Code 用蓝/红装饰，Windows Terminal 把 0 当成功其他当错误，iTerm2 失败 mark 变红并可看返回码。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
3. **cwd**：显示执行时 pwd（可截断，悬停看全）；iTerm2/VS Code 都把 cwd 作为 shell integration 的核心元数据。([iTerm2](https://iterm2.com/documentation-shell-integration.html), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration))
4. **耗时**：本次执行时长（`duration_ms`），便于扫长命令；iTerm2 命令信息中包含运行时间。([iTerm2](https://iterm2.com/documentation-shell-integration.html))
5. **状态/异常标记**：运行中、超时、输出截断、字节数（可选）。VS Code/Warp/iTerm2 都有运行/失败/长任务相关的视觉提示。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [Warp](https://docs.warp.dev/terminal/blocks/sticky-command-header/), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
6. **可选**：开始/结束时间戳（iTerm2 时间戳是显式开关，不是默认，建议放悬停或设置项）；**不建议**默认加每行行号（未见主流终端默认行号的一手依据）。(iTerm2 one-page docs)
7. **粘性头**：长输出滚动时把当前命令段头固定在顶部（VS Code sticky scroll、Warp sticky command header 的共同模式）；点击回段首。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [Warp](https://docs.warp.dev/terminal/blocks/sticky-command-header/))
8. **颜色之外要有形状/文字**：避免只靠红绿；VS Code 的失败图标带叉，iTerm2 三角变红并带右键返回码，本项目可同时提供 icon + 文本，兼顾色觉障碍与打印/截图。

### 6.3 stderr 标记（本项目独有，必须定制）

- **不要用“整行变红”表达 stderr**：程序自己的 SGR 可能已经用红色表达错误/删除/强调，覆盖前景会破坏语义；而且非 tty 时程序本来也可能没颜色，红色应当留给产品级“失败”状态而非流来源。
- **推荐**：在行/段左侧 gutter 显示 `stderr` 标签或小色条，配合很浅的背景 tint；保留原有 SGR 前景/粗体；同一行若同时混有 stdout 和 stderr，按字节 span 画底纹/边条，不重写文本。
- **复制**：纯文本复制可附带或剥离 stderr 标记（用户可选）；保证从页面选中复制仍是可读原文。
- **依据边界**：这是产品级可视化，普通 PTY 终端没有内建 stderr 标签可照搬（见 §3.1）；其价值来自本项目能分离两条 SSH 通道/流。实现时需以服务端已记录的字节来源为准，不要通过正则猜 `ERROR`。

### 6.4 其他界面约定

- **自动跟随**：用户处于底部时跟随新输出；向上滚动后暂停并显示“跳到最新”按钮；复用当前 `nearBottom` 思路即可，行为与 xterm 的默认自动跟随 / Warp jump-to-bottom 相符。([xterm manpage](https://invisible-island.net/xterm/manpage/xterm.html), [Warp Block Basics](https://docs.warp.dev/terminal/blocks/block-basics))
- **搜索**：Ctrl/Cmd+F 打开页面内搜索；高亮全部匹配 + 当前匹配，展示命中数/上下跳；可选限制在当前命令段（Warp/iTerm2 都支持按块/命令限定）。([Warp Find](https://docs.warp.dev/terminal/blocks/find/), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
- **命令导航**：为每个命令段生成稳定 id，提供上一/下一段快捷键和段头点击跳转；侧栏或 overview ruler 显示成功/失败 mark。参考 VS Code/Windows Terminal/Warp/iTerm2。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
- **链接**：仅允许安全 scheme（至少 `http://`/`https://`；`file://` 按需并校验主机）；悬停显示完整 URL，Ctrl/Cmd+点击打开；不执行 `javascript:`。([xterm.js Link Handling](https://xtermjs.org/docs/guides/link-handling/), [OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))
- **折行**：默认软折行，不把折行写回原始行；复制保持逻辑行；提供 wrap 开关或对超宽输出横向滚动（less `-S` 模式作为可选）。([less(1)](https://man7.org/linux/man-pages/man1/less.1.html), [xterm.js BufferReflow.ts](https://github.com/xtermjs/xterm.js/blob/master/src/common/buffer/BufferReflow.ts))

---

## 7. 清单：直接采用 / 需要定制 / 不适用

### 7.1 直接采用（标准或主流事实约定）

- **SGR 渲染**：ECMA-48 基础属性 + xterm 16 色（含 bright）+ 256/真彩（ISO 8613-6 子参数，兼容冒号/分号）+ 常见 reset；每格/每 span 属性模型。([ECMA-48](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/))
- **OSC 8 超链接**：解析 params/URI/id、空 URI 关闭；悬停显示 URL、修饰键点击、scheme 白名单。([OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda), [xterm.js](https://xtermjs.org/docs/guides/link-handling/))
- **OSC 0/2 标题**：按纯文本元数据处理，绝不拼 HTML；只在需要更新标签时采用。([xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/))
- **搜索/高亮**：文内查找、全部匹配高亮、当前匹配高亮、上下跳、可选 overview ruler。([xterm.js DecorationManager](https://github.com/xtermjs/xterm.js/blob/master/addons/addon-search/src/DecorationManager.ts), [WT Search](https://learn.microsoft.com/en-us/windows/terminal/search))
- **自动跟随 + 上滚暂停 + 跳到最新**：终端默认跟随输出，用户在底部时跟随，离开底部暂停。([xterm manpage](https://invisible-island.net/xterm/manpage/xterm.html), [Warp](https://docs.warp.dev/terminal/blocks/block-basics))
- **退出码语义**：`0` 成功、非 `0` 失败；同时显示数字，不只显示颜色。([WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [iTerm2](https://iterm2.com/documentation-escape-codes.html))
- **软折行**：默认在视口宽度折行、保留逻辑行；宽表可选 no-wrap/横向滚动。([less(1)](https://man7.org/linux/man-pages/man1/less.1.html), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))

### 7.2 需要产品级定制（标准不提供 / 普通终端做不到）

- **命令段头/命令块**：命令原文、退出码+状态、cwd、耗时、超时/截断、运行中、可选时间戳；长输出固定粘性头；命令段间视觉分隔。参考 Warp Block、VS Code sticky scroll/command guide、iTerm2 mark。([Warp](https://docs.warp.dev/terminal/blocks/), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
- **stderr 标记**：基于服务端每字节 stdout/stderr 来源，在 gutter/背景/边条标示，保留原始 SGR；不靠猜文本。这是普通 PTY 终端没有的能力。([pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- **命令导航/跳转与 overview ruler**：命令段列表、上一/下一命令快捷键、失败 mark、点击段头回跳。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [Warp](https://docs.warp.dev/terminal/blocks/block-actions))
- **搜索范围按命令段限定**：类似 Warp Find 限定 block、iTerm2 Find 限定当前命令输出。([Warp Find](https://docs.warp.dev/terminal/blocks/find/), [iTerm2](https://iterm2.com/documentation-shell-integration.html))
- **安全策略**：OSC 8 scheme 白名单、URL 悬停、修饰键点击；忽略/屏蔽 OSC 52、未知 OSC 不执行；OSC/DCS 长度上限。([xterm.js](https://xtermjs.org/docs/guides/link-handling/), [OSC 8 规范](https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda))

### 7.3 不适用（不要做，或不要依赖）

- **全屏 TUI / alternate screen / 光标绝对寻址 / 清屏/滚动区域 / 鼠标报告**：没有 PTY，观察页只是输出归约；不模拟交互式全屏程序。xterm.js 和 Warp 都说明 alt screen 是独立交互模型，不适合命令块。([xterm.js vtfeatures](https://xtermjs.org/docs/api/vtfeatures/), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment))
- **以 OSC 133 为唯一分段依据**：这是交互式 shell 的 prompt 标记，依赖 PTY/shell 钩子；本项目服务端 `terminal_exec` 元数据更权威。([iTerm2](https://iterm2.com/documentation-escape-codes.html), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration))
- **VS Code `OSC 633` / iTerm2 `OSC 1337` 私有协议**：只对特定终端/脚本有意义，不是通用标准，本项目无需实现。([VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [iTerm2](https://iterm2.com/documentation-escape-codes.html))
- **依赖程序颜色表达 stdout/stderr/成功失败**：非 tty 程序常关闭颜色（grep auto、NO_COLOR），且程序颜色语义多种多样；流来源与退出状态必须由服务端/产品 UI 提供。([GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html), [NO_COLOR](https://no-color.org/))
- **默认每行行号**：未见主流终端把行号作为默认显示的一手依据；如需要可作为可开关的日志查看器增强，不应当作终端标准。([iTerm2 one-page](https://iterm2.com/documentation-one-page.html))
- **OSC 7 / 9;4 / 133 的强语义依赖**：已有服务端 pwd/退出码/耗时；OSC 9;4 的 state 4 在 WT/iTerm2 之间甚至含义不一致（Warning vs Paused），不宜让核心 UI 依赖。([WT progress](https://learn.microsoft.com/en-us/windows/terminal/tutorials/progress-bar-sequences), [iTerm2](https://iterm2.com/documentation-escape-codes.html))

---

## 8. 对本项目后续设计问题的直接答案

| 设计问题 | 建议答案 | 依据 |
|---|---|---|
| 是否保留 ANSI 样式？ | **保留并解析 SGR**（核心属性、16/256/真彩、常用 reset），作为 span/cell 属性渲染；但产品结构（段头、退出码、stderr、搜索）不依赖程序颜色。 | [ECMA-48 8.3.117](https://ecma-international.org/wp-content/uploads/ECMA-48_5th_edition_june_1991.pdf), [xterm](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/), [GNU grep](https://www.gnu.org/software/grep/manual/html_node/General-Output-Control.html) |
| 是否按 OSC 133 语义分段？ | **否**，主边界用服务端 `terminal_exec` 记录；OSC 133 可选解析但不作为真值。 | [iTerm2 FinalTerm](https://iterm2.com/documentation-escape-codes.html), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration) |
| 命令段头放什么？ | 命令原文、退出码+成功/失败/超时状态、cwd、耗时、运行中/截断提示；可选时间戳；长输出 sticky 段头；不用默认行号。 | [Warp Block](https://docs.warp.dev/terminal/blocks/), [VS Code sticky](https://code.visualstudio.com/docs/terminal/shell-integration), [iTerm2](https://iterm2.com/documentation-shell-integration.html), [iTerm2 timestamp](https://iterm2.com/documentation-one-page.html) |
| stderr 如何明显区分？ | 用**产品级 gutter/边条/浅背景 + 可选文字标签**标每行/span，保留原 SGR；不要整行改红或靠程序颜色。 | [pty(7)](https://man7.org/linux/man-pages/man7/pty.7.html), [Warp 2026](https://www.warp.dev/blog/block-model-behind-warps-agentic-development-environment) |
| 终端导航怎么对齐主流？ | 底部自动跟随、上滚暂停、跳到最新；命令段间快捷键/书签/overview marks；查找高亮与段内限定；OSC 8 安全链接；默认软折行。 | [xterm](https://invisible-island.net/xterm/manpage/xterm.html), [VS Code](https://code.visualstudio.com/docs/terminal/shell-integration), [WT](https://learn.microsoft.com/en-us/windows/terminal/tutorials/shell-integration), [Warp](https://docs.warp.dev/terminal/blocks/), [xterm.js](https://xtermjs.org/docs/api/vtfeatures/) |
