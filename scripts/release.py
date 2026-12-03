#!/usr/bin/env python3
"""Cut a release from main: bump the versions, commit, tag, optionally push.

The tag starts `.github/workflows/release.yml`, which checks the versions
again, tests, builds the static arm64 `.deb` and creates the GitHub Release.

    python3 scripts/release.py 0.1.1 --push
    python3 scripts/release.py 0.1.0-dev.1 --push
    python3 scripts/release.py v0.1.1          # commit and tag locally only

A `-suffix` tag (dev, rc) is a pre-release: its base version goes in the three
files, and the Release workflow marks the GitHub release as a prerelease.
Without `--push` nothing leaves the machine. With it, main is pushed first,
then the annotated tag; the tag is what the Release workflow listens for.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION_RE = re.compile(r"^(\d+\.\d+\.\d+)(?:-[0-9A-Za-z][0-9A-Za-z.-]*)?$")
FILES = ("Cargo.toml", "Cargo.lock", "DEBIAN/control", "app-builder.json")


def die(message: str) -> None:
    print(f"release: {message}", file=sys.stderr)
    sys.exit(1)


def run(args: list[str], capture: bool = True) -> str:
    result = subprocess.run(
        args,
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        check=False,
    )
    if result.returncode != 0:
        if capture:
            detail = (result.stderr or result.stdout or "").strip()
            print(f"release: {' '.join(args)} failed: {detail}", file=sys.stderr)
        sys.exit(1)
    return (result.stdout or "").strip() if capture else ""


def git(*args: str) -> str:
    return run(["git", *args])


def version_tuple(text: str) -> tuple[int, int, int]:
    major, minor, patch = (int(part) for part in text.split("."))
    return major, minor, patch


def cargo_version() -> str:
    text = (ROOT / "Cargo.toml").read_text()
    match = re.search(r'(?m)^version = "([^"]+)"', text)
    return match.group(1) if match else ""


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "version", help="X.Y.Z or X.Y.Z-dev.N, with or without a leading v"
    )
    parser.add_argument(
        "--push",
        action="store_true",
        help="push main and the tag, which starts the Release workflow",
    )
    args = parser.parse_args()

    version = args.version.removeprefix("v")
    match = VERSION_RE.fullmatch(version)
    if not match:
        die("the version must be X.Y.Z or X.Y.Z-dev.N")
    base = match.group(1)
    if not (ROOT / "Cargo.toml").is_file():
        die("run this from the repository")

    if git("status", "--porcelain"):
        die("the working tree is not clean; commit or stash first")
    branch = git("rev-parse", "--abbrev-ref", "HEAD")
    if branch != "main":
        die(f"release from main, not {branch}")

    current = cargo_version()
    if not current:
        die("no workspace version in Cargo.toml")
    if version_tuple(base) < version_tuple(current):
        die(f"{base} must not be older than the current {current}")

    git("fetch", "--quiet", "origin", "main")
    head = git("rev-parse", "HEAD")
    upstream = git("rev-parse", "origin/main")
    if head != upstream:
        die("local main is not origin/main; pull or push first")

    tag = f"v{version}"
    if git("tag", "--list", tag):
        die(f"tag {tag} already exists")
    if git("ls-remote", "--tags", "origin", f"refs/tags/{tag}"):
        die(f"tag {tag} already exists on origin")

    cargo = ROOT / "Cargo.toml"
    text, count = re.subn(
        r'(?m)^version = "[^"]+"', f'version = "{base}"', cargo.read_text(), count=1
    )
    if count != 1:
        die("Cargo.toml has no workspace version")
    cargo.write_text(text)

    control = ROOT / "DEBIAN/control"
    text, count = re.subn(r"(?m)^Version: .*$", f"Version: {base}", control.read_text(), count=1)
    if count != 1:
        die("DEBIAN/control has no Version")
    control.write_text(text)

    builder = ROOT / "app-builder.json"
    data = json.loads(builder.read_text())
    data["version"] = base
    builder.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n")

    # The workspace packages carry their version in Cargo.lock too. Updating
    # without this means the release build's --locked fails.
    run(["cargo", "update", "--workspace", "--quiet"])

    if cargo_version() != base:
        die("Cargo.toml did not take the new base version")

    if git("diff", "--name-only", "--", *FILES):
        git("add", *FILES)
        git("commit", "-m", f"Release {version}")
        print(f"release: committed Release {version}")
    else:
        # The first release of the version already in the tree only needs
        # the tag; the files and Cargo.lock are current.
        print(f"release: base {base} is already in the tree; tagging {head[:7]}")

    git("tag", "-a", tag, "-m", f"Soulseek {version}")
    print(f"release: tagged {tag}")
    if args.push:
        git("push", "origin", "main")
        git("push", "origin", tag)
        print("release: pushed; the tag starts the Release workflow")
        print(
            "         https://github.com/jmas/gh0st-soulseek-app/actions/workflows/release.yml"
        )
    else:
        print("release: not pushed. To publish:")
        print("  git push origin main")
        print(f"  git push origin {tag}")


if __name__ == "__main__":
    main()
