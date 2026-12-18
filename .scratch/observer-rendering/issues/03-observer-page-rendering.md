# 03: 观察页渲染命令段、样式、stderr 与导航

Status: resolved

**What to build:** 观察页不再用纯文本拼屏：按命令段分组渲染粘性段头（状态、命令、pwd、耗时、退出码，运行中实时计时），按样式段渲染 SGR 与 OSC 8 链接，stderr 行带左侧色条与浅底纹且悬停说明；支持底部自动跟随/上滚暂停/「跳到最新」、Ctrl/Cmd+F 查找高亮全部与当前匹配、段头与右侧概览标记跳转、段间键盘跳转；窄屏布局不重叠不截断；页面保持零依赖内联、不使用 innerHTML。

**Blocked by:** 02

- [x] 命令段头显示命令原文、状态图标+文字、pwd、耗时与失败退出码；长输出滚动时段头粘在顶部；点击段头/概览标记/Alt+方向键可跳转
- [x] 运行中段头耗时实时更新；未完成段头显示对应状态；超时仍在运行时保持运行中
- [x] SGR 颜色与属性按样式段渲染，文本通过 textContent/DOM API 写入；OSC 8 链接仅悬停显示 URL 且 Ctrl/Cmd 点击打开
- [x] stderr 行有左侧色条 + 浅底纹 + 悬停说明，不覆盖原有 SGR 前景
- [x] 底部自动跟随；上滚暂停并出现「跳到最新」；Ctrl/Cmd+F 查找显示计数、高亮全部与当前匹配并支持上下跳；接管时在查找框输入不转发给终端
- [x] 窄屏（约 420px）与空数据状态可用，无重叠与关键内容截断

## 验证记录

headless Chromium 对 `GET /` 实际页面走查，截图存于 `%TEMP%`（`obs-final-top.png`、`obs-final-bottom.png`、`obs-final-search.png`、`obs-final-narrow.png`、`obs-final-empty.png`、`obs-final-drop.png`、`obs-final-autofollow.png`、`obs-final-search2.png`、`obs-final-narrow2.png`、`obs-final-order.png`、`obs-final-narrow3.png`）：

1. 正常主流程（1200×800，模拟 4 命令段：成功/失败/零输出成功/运行中）：粘性段头、右侧概览标记、stderr 色条+底纹、SGR 16/256/真彩/属性、OSC 8 链接悬停 URL 且普通点击不导航、自动跟随、跳到最新、Ctrl/Cmd+F 计数与全部/当前高亮（当前匹配亮琥珀色）、纯命令段更新由运行中变成功、零输出命令段到达时自动跟随显示。
2. 空数据与断线（1000×600）：`等待终端…` + `已连接`；断线显示 `连接断开，2 秒后重连…`；无 console error。
3. 窄屏 420×760：`scrollWidth == innerWidth == 420`，段头换行 47px 无重叠，查找栏不溢出。
4. 接管输入隔离：查找打开且焦点在按钮上按键 `y` 不产生 `input` 帧；关闭查找后按键 `y` 产生 `input: "y"` 帧。
5. 视觉自检修复：滚动时粘性段头与滚动容器 padding-top 之间出现 6px 缝隙漏出底行；去掉 padding-top 并改首段 margin-top 后以 `obs-narrow-find2.png` 复验无缝。
6. 顺序与跟随自检：未知归属行按出现位置渲染（早于/晚于命令段不会颠倒，早段「更早输出」、晚段「其他输出」）；短内容点击段头不错误关闭自动跟随；零输出纯元数据帧触发客户端 256 段裁剪。

## Comments

- ponytail-review 修复：查找打开时增量帧不再抢滚动、查找打开时所有键盘输入不转发终端、blocksOnly 帧触发自动跟随、客户端行长/段数上限、纯元数据帧也执行段裁剪、段头跳转不强制关闭自动跟随、未知归属输出按实际位置分组。
- 页面 HTML/CSS/JS 通过 `include_str!("web_page.html")` 编译进二进制，仍为单页零外部依赖。
