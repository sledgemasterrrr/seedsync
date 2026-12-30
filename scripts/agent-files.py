#!/usr/bin/env python3
"""Keeps the agent files in step.

Codex reads skills from .agents/skills, Claude Code from .claude/skills. The
first is the one to edit; the second is a plain copy, because links in Git
don't work on every Windows setup.

    python3 scripts/agent-files.py sync    copy the skills over
    python3 scripts/agent-files.py check   what CI runs
"""

import filecmp
import json
import re
import shutil
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / ".agents/skills"
COPY = ROOT / ".claude/skills"
# Codex stops reading project instructions after 32 KiB by default.
MAX_INSTRUCTIONS = 32 * 1024


def files(folder: Path) -> set[Path]:
    return {p.relative_to(folder) for p in folder.rglob("*") if p.is_file()}


def front_matter(path: Path) -> dict[str, str]:
    match = re.match(r"---\n(.*?)\n---\n", path.read_text(encoding="utf-8"), re.S)
    if not match:
        return {}
    return dict(re.findall(r"^([\w-]+): *(.+)$", match[1], re.M))


def check() -> list[str]:
    problems = []
    source, copy = files(SOURCE), files(COPY)
    for path in sorted(source ^ copy):
        problems.append(f"skill file in only one of the two folders: {path}")
    for path in sorted(source & copy):
        if not filecmp.cmp(SOURCE / path, COPY / path, shallow=False):
            problems.append(f"skill files differ: {path}")

    skills = {p.parent.name for p in SOURCE.glob("*/SKILL.md")}
    for name in sorted(skills):
        meta = front_matter(SOURCE / name / "SKILL.md")
        if meta.get("name") != name or not meta.get("description"):
            problems.append(f"skill {name}: needs its folder's name and a description")
    for path in sorted((ROOT / ".claude/agents").glob("*.md")):
        meta = front_matter(path)
        if meta.get("name") != path.stem or not meta.get("description") or not meta.get("model"):
            problems.append(f"{path.name}: needs its file's name, a description and a model")
    for path in sorted((ROOT / ".codex/agents").glob("*.toml")):
        agent = tomllib.loads(path.read_text(encoding="utf-8"))
        for key in ("name", "description", "developer_instructions", "model"):
            if not agent.get(key):
                problems.append(f"{path.name}: {key} is missing")
    json.loads((ROOT / "t3.json").read_text(encoding="utf-8"))

    instructions = (ROOT / "AGENTS.md").read_text(encoding="utf-8")
    if len(instructions.encode()) > MAX_INSTRUCTIONS:
        problems.append("AGENTS.md is over 32 KiB, Codex would cut it off")
    if "@AGENTS.md" not in (ROOT / "CLAUDE.md").read_text(encoding="utf-8"):
        problems.append("CLAUDE.md no longer imports AGENTS.md")
    # Every skill is listed, and every skill named anywhere exists.
    for name in sorted(skills):
        if f"`{name}`" not in instructions:
            problems.append(f"AGENTS.md doesn't list the skill {name}")
    docs = [ROOT / "AGENTS.md", *(ROOT / "docs/agents").glob("*.md"), *SOURCE.glob("*/SKILL.md")]
    for path in docs:
        text = path.read_text(encoding="utf-8")
        for name in sorted(set(re.findall(r"`(seedsync-[a-z-]+)`", text))):
            if name not in skills | {"seedsync-lab"}:
                problems.append(f"{path.relative_to(ROOT)} names an unknown skill: {name}")
    return problems


def main() -> int:
    action = sys.argv[1] if len(sys.argv) == 2 else ""
    if action == "sync":
        if COPY.exists():
            shutil.rmtree(COPY)
        shutil.copytree(SOURCE, COPY)
    elif action != "check":
        print(__doc__, file=sys.stderr)
        return 2
    problems = check()
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print("Agent files are fine.")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
