"""Generate the public release body. Older Pockets clients display every bullet."""

import os
import re
import subprocess

CATEGORIES = {
    "feat": "Features",
    "fix": "Fixes",
    "perf": "Performance",
    "security": "Security",
    "sec": "Security",
}
INTERNAL_SCOPES = {
    "ci", "cd", "infra", "workflow", "workflows", "release", "releases",
    "repo", "deps", "dev", "lint", "test", "tests", "docs", "tooling",
    "runner", "runners", "actions", "devops", "internal",
}
SUBJECT = re.compile(r"([a-zA-Z]+)(?:\(([^)]*)\))?!?:\s*(.+)")


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def highlight(subject, note):
    match = SUBJECT.fullmatch(subject)
    if not match or note.lower() == "none":
        return None
    kind, scope, text = match.groups()
    category = CATEGORIES.get(kind.lower())
    scopes = {part.strip().lower() for part in (scope or "").split(",")}
    if not category or scopes & INTERNAL_SCOPES:
        return None
    text = re.sub(r"\s*\[skip ci\]\s*", " ", note or text, flags=re.I).strip()
    if not text:
        return None
    return category, text[0].upper() + text[1:]


def generated_highlights(ref, previous):
    revision = f"refs/tags/{previous}..{ref}" if previous else ref
    # Keep internal changes in the linked comparison, even if labelled as fixes.
    entries = git(
        "log", "--no-merges",
        "--format=%s%x09%(trailers:key=Release-note,valueonly,unfold,separator=%x20)",
        revision, "--", ".", ":(exclude).github", ":(exclude).githooks",
        ":(exclude)scripts", ":(exclude)CONTRIBUTING.md",
    )
    groups = {name: [] for name in CATEGORIES.values()}
    for line in entries.splitlines():
        subject, _, note = line.partition("\t")
        result = highlight(subject, note.strip())
        if result:
            category, text = result
            groups[category].append(f"- {text}")

    lines = ["## What's Changed", ""]
    for category, items in groups.items():
        if items:
            lines.extend([f"### {category}", *items, ""])
    if not any(groups.values()):
        lines.extend(["- Improvements and fixes.", ""])
    return lines


def generate(tag, repo):
    ref = f"refs/tags/{tag}"
    previous = subprocess.run(
        ["git", "describe", "--tags", "--abbrev=0", f"{ref}^"],
        capture_output=True, text=True,
    ).stdout.strip()
    intro = ""
    # Lightweight tags expose the commit message through %(contents).
    if git("cat-file", "-t", ref) == "tag":
        intro = git("tag", "-l", "--format=%(contents)", tag)
        if intro.lower() == f"release {tag}".lower() or SUBJECT.fullmatch(intro.partition("\n")[0]):
            intro = ""
    lines = [intro, ""] if intro else []
    # Curated tag bullets already supply the highlights read by the app.
    if not re.search(r"^\s*[-*•] ", intro, re.M):
        lines.extend(generated_highlights(ref, previous))

    lines.extend([
        "## Install or Upgrade",
        "",
        "**macOS (Homebrew):**",
        "```sh",
        "brew update && brew upgrade runpockets/tap/pockets",
        "```",
        "",
        "**Linux / WSL2:**",
        "```sh",
        f"curl -fsSL https://raw.githubusercontent.com/{repo}/main/packaging/install.sh | sh",
        "```",
        "",
    ])
    if previous:
        lines.append(f"**Full Changelog**: https://github.com/{repo}/compare/{previous}...{tag}")
    return "\n".join(lines).rstrip()


if __name__ == "__main__":
    print(generate(os.environ["GITHUB_REF_NAME"], os.environ["GITHUB_REPOSITORY"]))
