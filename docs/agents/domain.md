# Domain Docs

工程技能探查代码库时如何消费本仓库的领域文档。

## 探查之前先读

- **`docs/domain.md`**：本仓库自有的权威契约文档——「统一语言」术语表（§2）、不变量（§3）、
  错误码语义（§5）。改 `src/tools/*`、`src/schema.ts`、`src/envelope.ts` 前必读，
  `test/contract.test.ts` 锁的就是这里的结论。
- **`GLOSSARY.md`**（根目录，若存在）：纯术语表，不含实现细节。
- **`docs/adr/`**：读与你即将改动的区域相关的决策。

文件不存在就静默跳过：不要提示缺失，不要提前建议创建。由 `/domain-modeling`（经
`/grill-with-docs`、`/improve-codebase-architecture`）在术语或决策真正落定时懒创建。

## 文件结构：单上下文

```
/
├── docs/domain.md        ← 现有：领域契约与不变量
├── GLOSSARY.md           ← 懒创建：纯术语
├── docs/adr/             ← 懒创建：决策记录
├── AGENTS.md
└── src/
```

本仓库无 workspace、无 `packages/*`，是单上下文；出现 `GLOSSARY-MAP.md` 才转为多上下文
（根 `GLOSSARY-MAP.md` 指向各上下文的 `GLOSSARY.md` + `docs/adr/`）。

## 使用术语表的词汇

输出里命名领域概念（issue 标题、重构提案、假设、测试名）时，用 `GLOSSARY.md` 定义的说法；
不要漂移到术语表明确避开的同义词。需要的概念还没进表，说明要么你在发明项目不用的语言
（回头改），要么是真缺口（记下来交给 `/domain-modeling`）。

## 标出 ADR 冲突

输出与既有 ADR 相矛盾时显式指出，不要悄悄覆盖：

> _与 ADR-0007 冲突，但值得重开，因为……_
