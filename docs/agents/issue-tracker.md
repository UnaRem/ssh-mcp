# Issue tracker：本地 Markdown

本仓库的 issue 与 spec 以 markdown 文件存放在 `.scratch/` 下，不调用任何 CLI。

## 约定

- 一个功能一个目录：`.scratch/<feature-slug>/`
- spec 为 `.scratch/<feature-slug>/spec.md`
- 实施 issue 一票一文件：`.scratch/<feature-slug>/issues/<NN>-<slug>.md`，从 `01` 编号，
  禁止把所有票合并成一个文件
- 三角状态写在每个 issue 文件顶部的 `Status:` 行（角色串见 `triage-labels.md`）
- 评论与对话历史追加到文件底部 `## Comments` 标题下

`.scratch/` 当前未被 `.gitignore` 忽略，因此默认随仓库提交；要只留本地，就往 `.gitignore` 加一行。

## 技能说「发布到 issue tracker」时

在 `.scratch/<feature-slug>/` 下新建文件（目录不存在就创建）。

## 技能说「取出相关票」时

直接读引用的路径；用户通常给路径或票号。

## Wayfinding 操作

- **Map**：`.scratch/<effort>/map.md`，承载 Notes / Decisions-so-far / Fog 正文。
- **子票**：`.scratch/<effort>/issues/NN-<slug>.md`，从 `01` 编号，正文写问题。
  `Type:` 行记类型（`research`/`prototype`/`grilling`/`task`）；`Status:` 行记 `claimed`/`resolved`。
- **阻塞**：顶部 `Blocked by: NN, NN` 行；所列文件全部 `resolved` 才算解除。
- **Frontier**：扫 `.scratch/<effort>/issues/`，取未关闭、无阻塞、未认领的最小编号。
- **认领**：动手前先写 `Status: claimed` 并保存。
- **解决**：`## Answer` 标题下追加答案，`Status: resolved`，再把上下文指针（要点 + 链接）
  追加到 `map.md` 的 Decisions-so-far。
