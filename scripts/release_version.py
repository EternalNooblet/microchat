#!/usr/bin/env python3
"""Compute the next semantic version from conventional commits and update version files.

Machine-readable output is written to stdout (for GitHub Actions), human-readable
diagnostics go to stderr.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
CONVENTIONAL_HEADER_RE = re.compile(
    r"^(?P<type>[A-Za-z][A-Za-z0-9_-]*)(?:\((?P<scope>[^)]*)\))?(?P<breaking>!)?:\s*(?P<desc>.+)$"
)
BREAKING_LINE_RE = re.compile(r"^BREAKING[ -]CHANGE:")

BUMP_NONE = 0
BUMP_PATCH = 1
BUMP_MINOR = 2
BUMP_MAJOR = 3
BUMP_NAMES = {
    BUMP_NONE: "none",
    BUMP_PATCH: "patch",
    BUMP_MINOR: "minor",
    BUMP_MAJOR: "major",
}


def eprint(*args: object) -> None:
    print(*args, file=sys.stderr)


def read_text_preserve(path: Path) -> str:
    with path.open("r", encoding="utf-8", newline="") as handle:
        return handle.read()


def write_text_preserve(path: Path, text: str) -> None:
    with path.open("w", encoding="utf-8", newline="") as handle:
        handle.write(text)


def run_git(root: Path, args: list[str]) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode != 0:
        err = result.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {err}")
    return result.stdout.decode("utf-8", errors="replace")


def latest_version_tag(root: Path) -> tuple[str, tuple[int, int, int]] | None:
    tags = run_git(root, ["tag", "--merged", "HEAD"]).splitlines()
    candidates: list[tuple[tuple[int, int, int], str]] = []
    for tag in tags:
        tag = tag.strip()
        match = SEMVER_TAG_RE.fullmatch(tag)
        if match:
            candidates.append((tuple(int(part) for part in match.groups()), tag))
    if not candidates:
        return None
    version, tag = max(candidates, key=lambda item: item[0])
    return tag, version


def collect_commit_messages(root: Path, tag: str) -> list[str]:
    output = run_git(root, ["log", "--format=%B%x00", f"{tag}..HEAD"])
    messages = []
    for chunk in output.split("\x00"):
        if chunk.strip():
            messages.append(chunk)
    return messages


def classify_commits(messages: list[str]) -> int:
    highest = BUMP_NONE
    for message in messages:
        lines = message.splitlines()
        header = next((line.strip() for line in lines if line.strip()), "")
        match = CONVENTIONAL_HEADER_RE.match(header)
        if not match:
            continue

        commit_type = match.group("type").lower()
        breaking = bool(match.group("breaking")) or any(
            BREAKING_LINE_RE.match(line.lstrip()) for line in lines[1:]
        )

        if breaking:
            bump = BUMP_MAJOR
        elif commit_type == "feat":
            bump = BUMP_MINOR
        elif commit_type in ("fix", "perf"):
            bump = BUMP_PATCH
        else:
            bump = BUMP_NONE

        if bump > highest:
            highest = bump
    return highest


def compute_next(version: tuple[int, int, int], bump: int) -> tuple[int, int, int]:
    major, minor, patch = version
    if bump == BUMP_MAJOR:
        return (major + 1, 0, 0)
    if bump == BUMP_MINOR:
        return (major, minor + 1, 0)
    if bump == BUMP_PATCH:
        return (major, minor, patch + 1)
    return version


def update_root_cargo_toml(text: str, old: str, new: str) -> str:
    lines = text.splitlines(keepends=True)
    section = None
    replaced = 0
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("[") and not stripped.startswith("[["):
            section_match = re.match(r"^\[([^\]]+)\]", stripped)
            section = section_match.group(1).strip() if section_match else None
            continue
        if section != "workspace.package":
            continue
        version_match = re.match(r'^(\s*version\s*=\s*")([^"]*)(")', line)
        if version_match and version_match.group(2) == old:
            lines[index] = (
                version_match.group(1)
                + new
                + version_match.group(3)
                + line[version_match.end() :]
            )
            replaced += 1
    if replaced != 1:
        raise RuntimeError(
            f"expected exactly one version = \"{old}\" in [workspace.package], found {replaced}"
        )
    return "".join(lines)


def inherited_member_names(root: Path, root_toml: dict) -> list[str]:
    members = root_toml.get("workspace", {}).get("members", [])
    names: list[str] = []
    for member in members:
        manifest_path = root / member / "Cargo.toml"
        if not manifest_path.is_file():
            raise RuntimeError(f"workspace member manifest not found: {manifest_path}")
        with manifest_path.open("rb") as handle:
            data = tomllib.load(handle)
        package = data.get("package", {})
        version = package.get("version")
        if isinstance(version, dict) and version.get("workspace") is True:
            name = package.get("name")
            if not name:
                raise RuntimeError(f"member {manifest_path} has no package.name")
            names.append(name)
    return names


def update_cargo_lock(text: str, member_names: list[str], new: str) -> str:
    selected = set(member_names)
    lines = text.splitlines(keepends=True)
    block_starts = [
        index for index, line in enumerate(lines) if line.strip() == "[[package]]"
    ]
    found: set[str] = set()

    for position, start in enumerate(block_starts):
        end = block_starts[position + 1] if position + 1 < len(block_starts) else len(lines)
        name = None
        has_source = False
        version_index = None
        for index in range(start, end):
            line = lines[index]
            name_match = re.match(r'^\s*name\s*=\s*"([^"]*)"', line)
            if name_match:
                name = name_match.group(1)
            if re.match(r"^\s*source\s*=", line):
                has_source = True
            if re.match(r'^\s*version\s*=\s*"', line):
                version_index = index
        if name not in selected or has_source:
            continue
        if version_index is None:
            raise RuntimeError(f"Cargo.lock package {name} has no version line")
        line = lines[version_index]
        version_match = re.match(r'^(\s*version\s*=\s*")([^"]*)(")', line)
        if not version_match:
            raise RuntimeError(f"Cargo.lock package {name} has an unsupported version line")
        lines[version_index] = (
            version_match.group(1)
            + new
            + version_match.group(3)
            + line[version_match.end() :]
        )
        found.add(name)

    missing = sorted(selected - found)
    if missing:
        raise RuntimeError(
            "Cargo.lock is missing local package entries for: " + ", ".join(missing)
        )
    return "".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="repository root (default: current directory)")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="compute and validate the bump without modifying files",
    )
    args = parser.parse_args()

    root = Path(args.root).resolve()

    latest = latest_version_tag(root)
    if latest is None:
        eprint(
            "No reachable semver tag matching vMAJOR.MINOR.PATCH found; "
            "a baseline tag (for example v0.1.0) is needed before releases can be computed."
        )
        print("release=false")
        return 0

    tag, version = latest
    tag_version = ".".join(str(part) for part in version)
    eprint(f"Latest version tag: {tag} ({tag_version})")

    messages = collect_commit_messages(root, tag)
    bump = classify_commits(messages)
    if bump == BUMP_NONE:
        eprint("No conventional commits requiring a version bump since latest tag.")
        print("release=false")
        return 0

    new_triplet = compute_next(version, bump)
    new_version = ".".join(str(part) for part in new_triplet)
    new_tag = f"v{new_version}"
    eprint(f"Bump: {BUMP_NAMES[bump]} ({tag_version} -> {new_version})")

    cargo_toml_path = root / "Cargo.toml"
    if not cargo_toml_path.is_file():
        raise RuntimeError(f"root Cargo.toml not found: {cargo_toml_path}")
    cargo_toml_text = read_text_preserve(cargo_toml_path)
    cargo_toml_data = tomllib.loads(cargo_toml_text)
    workspace_version = (
        cargo_toml_data.get("workspace", {})
        .get("package", {})
        .get("version")
    )
    if workspace_version != tag_version:
        eprint(
            f"Error: root Cargo.toml [workspace.package].version is "
            f"{workspace_version!r}, expected {tag_version!r} to match latest tag {tag}."
        )
        return 1

    new_cargo_toml_text = update_root_cargo_toml(
        cargo_toml_text, tag_version, new_version
    )

    member_names = inherited_member_names(root, cargo_toml_data)
    lock_path = root / "Cargo.lock"
    if not lock_path.is_file():
        raise RuntimeError(f"Cargo.lock not found: {lock_path}")
    lock_text = read_text_preserve(lock_path)
    new_lock_text = update_cargo_lock(lock_text, member_names, new_version)

    if not args.dry_run:
        write_text_preserve(cargo_toml_path, new_cargo_toml_text)
        write_text_preserve(lock_path, new_lock_text)
        eprint(f"Updated Cargo.toml [workspace.package].version and Cargo.lock ({len(member_names)} local packages).")
    else:
        eprint("Dry run: no files modified.")

    print("release=true")
    print(f"version={new_version}")
    print(f"tag={new_tag}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:  # noqa: BLE001 - report cleanly on stderr
        eprint(f"Error: {exc}")
        raise SystemExit(1)
