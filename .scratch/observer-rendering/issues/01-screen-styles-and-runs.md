# 01: 屏幕归约器保留样式与流来源并按行下发样式段

Status: resolved

**What to build:** 程序输出的 SGR 颜色/属性与 stdout/stderr 来源在屏幕归约时不再被丢弃；观察协议在保留 `lines: [String]` 的同时按行给出可渲染的样式段 `runs`，每行最多 128 段，超限后余下字符沿用当前段属性，文本不丢；OSC 8 链接只接受 `http/https`；模型读屏仍返回纯文本。

**Blocked by:** None (can start immediately)

- [x] SGR 基础属性与 16/256/真彩（兼容冒号/分号写法）、下划线色被解析并按 UTF-16 长度生成 run；整行默认样式不下发 runs
- [x] `\r`/`\b`/`CSI K/J` 覆写或擦除时同步更新样式与流来源
- [x] stdout 与 stderr 来源逐段记录，同一行混合时文本不变、来源按 span 保留
- [x] OSC 8 链接仅接受 `http/https` 且空 URI 关闭；其他 OSC 与危险 scheme 被忽略
- [x] 每行 runs 数不超过 128，超限后拼接长度等于行文本；现有屏幕文本行为与测试保持通过

## 验证记录

`cargo test -p ssh-bridge --lib screen::` 25 项通过：SGR 16/256/真彩与冒号/分号写法、私有 CSI `m`（如 `>4;2m`）不误判为 SGR、SGR 关闭码与链接保留、CR/退格/清行样式同步、混合流与 UTF-16 长度、OSC 8 白名单/超长 URI/超长 OSC 忽略、样式表上限回退仍保留 stderr 来源、128 段上限、快照预算计入 runs 且对齐。

## Comments

- ponytail-review 后加固：SGR 私有前缀防护、样式段元数据计入快照字节预算、URI 与每行链接字节上限、样式 id 改为 `u16`、补边界测试。
- code-review Spec 轴指出协议字段命名与 GLOSSARY 的冲突；已在 spec 记明 `runs`/`blocks` 为固定线格式字段名。
