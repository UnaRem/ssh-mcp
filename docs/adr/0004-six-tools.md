# 对外 6 个工具：等待与增量读屏进入契约

Bun 版契约是「只有 `exec` 与 `transfer`，多一个工具即契约漂移」。Rust 版改为 6 个：`terminal`（`op=create|list|close`）、
`terminal_exec`、`terminal_input`、`terminal_screen`、`terminal_wait`、`transfer`。`terminal_wait` 独立成工具而不是
`exec` 的 `wait_for` 参数：命令一旦可省略，schema 就出现「二选一必填」的歧义面，而模型自造参数的失败率远高于写错 shell。
依据：5 秒上限下 50 条命令用 `sleep 4` 轮询；全量重发屏幕导致 20 次重复正文（证据见 `.scratch/rust-daemon/evidence-ssh-usage.md`）。
`transfer` 同时接受条目数组与扁平单条——Bun 版只收 `entries[]`，24% 的传输调用因此失败。

**Consequences**：契约测试锁死这 6 个名字与参数集合；任何新增工具必须同时更新 SKILL 与契约测试。
