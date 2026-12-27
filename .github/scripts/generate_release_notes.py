#!/usr/bin/env python3
"""按上一个版本 tag 到当前 HEAD 的提交生成发布说明。

排除纯版本号/锁文件发布提交（`chore(release): ...`），按 conventional commit
类型分组，使 GitHub Release 页面直接展示这次更新包含的内容。
"""

from __future__ import annotations

import argparse
import re
import subprocess
from pathlib import Path

CATEGORY_ORDER = ("feat", "fix", "other")
CATEGORY_TITLES = {
    "feat": "新功能",
    "fix": "修复",
    "other": "其他变更",
}
RELEASE_COMMIT = re.compile(r"^chore\(release\):")
CONVENTIONAL = re.compile(r"^(?P<type>[A-Za-z]+)(?:\([^)]*\))?!?:")


def git(*args: str) -> str:
    result = subprocess.run(
        ["git", *args],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return result.stdout.decode("utf-8", errors="replace")


def previous_tag() -> str | None:
    result = subprocess.run(
        ["git", "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", "HEAD"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    if result.returncode != 0:
        return None
    tag = result.stdout.decode("utf-8", errors="replace").strip()
    return tag or None


def collect_commits(previous: str | None) -> list[tuple[str, str]]:
    revision_range = f"{previous}..HEAD" if previous else "HEAD"
    raw = git("log", "--no-merges", "--encoding=UTF-8", "--format=%H%x1f%s", revision_range)
    commits: list[tuple[str, str]] = []
    for line in raw.splitlines():
        if "\x1f" not in line:
            continue
        sha, subject = line.split("\x1f", 1)
        subject = subject.strip()
        if not subject or RELEASE_COMMIT.match(subject):
            continue
        commits.append((sha, subject))
    return commits


def category_for(subject: str) -> str:
    match = CONVENTIONAL.match(subject)
    if not match:
        return "other"
    kind = match.group("type").lower()
    if kind in ("feat", "fix"):
        return kind
    return "other"


def build_notes(version: str, repository: str, previous: str | None) -> str:
    groups: dict[str, list[str]] = {key: [] for key in CATEGORY_ORDER}
    for sha, subject in collect_commits(previous):
        link = f"[{sha[:7]}](https://github.com/{repository}/commit/{sha})"
        groups[category_for(subject)].append(f"- {subject} ({link})")

    lines = ["## 更新内容", ""]
    emitted = False
    for key in CATEGORY_ORDER:
        items = groups[key]
        if not items:
            continue
        emitted = True
        lines.append(f"### {CATEGORY_TITLES[key]}")
        lines.extend(items)
        lines.append("")
    if not emitted:
        lines.extend(["_本次发布仅包含版本与构建维护。_", ""])

    if previous:
        compare = (
            f"https://github.com/{repository}/compare/{previous}...v{version}"
        )
        lines.extend(["---", "", f"**完整变更对比**：{compare}", ""])
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="本次发布版本（不带 v）")
    parser.add_argument("--repository", required=True, help="GitHub owner/repo")
    parser.add_argument("--output", required=True, help="发布说明 Markdown 输出路径")
    args = parser.parse_args()

    previous = previous_tag()
    notes = build_notes(args.version, args.repository, previous)
    Path(args.output).write_text(notes, encoding="utf-8")


if __name__ == "__main__":
    main()
