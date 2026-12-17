#!/usr/bin/env python3
"""Deterministic release preparation and artifact verification helpers."""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import re
import subprocess
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
CORE_MANIFEST = "Cargo.toml"
# The root lock is stamped in lockstep so the release branch commits the
# exact resolution its --locked packaging and publication require.
LOCKSTEP_LOCKFILES = (
    "Cargo.lock",
    "tests/godot-compat-min/Cargo.lock",
    "tests/godot-web-smoke/Cargo.lock",
)
# Publishable members that a lockstep lock does not reach. The Godot fixtures
# lock the core and the adapter, and nothing in their graph depends on the
# game-data codec crate until the core adopts it (#319), so their locks have
# no entry for it. An exempt member must then be absent: one entry at the old
# version is stamped like any other, and any other entry fails closed.
LOCKSTEP_ABSENT_MEMBERS: dict[str, frozenset[str]] = {
    "tests/godot-compat-min/Cargo.lock": frozenset({"signal-fish-codec"}),
    "tests/godot-web-smoke/Cargo.lock": frozenset({"signal-fish-codec"}),
}
# Locks that need not contain every publishable member: each member's
# recorded version is stamped when present, absence of a member is fine, and
# a duplicate entry still fails closed. fuzz/Cargo.lock records only the
# path-depended core (the fuzz graph never reaches the Godot adapter), and
# its stale recorded version would fail the Deep Safety lane's
# `cargo metadata --locked` freshness verify after a bump. The Emscripten
# harness lock has the same shape (core only, `--locked` build lane), and a
# stale recorded version fails the required WASM workflow's Emscripten job
# on every release branch.
PARTIAL_LOCKFILES = (
    "fuzz/Cargo.lock",
    "tests/emscripten-harness/Cargo.lock",
)
# Files carrying the lockstep version outside TOML dependency snippets
# (badges, sdk_version literals, docs.rs links, context headers). Versioned
# dependency snippets under docs/ that no entry covers are discovered from
# the tree and appended by [`release_version_files`]: an explicit-only
# inventory drifted from docs reality once (docs/fortress.md and
# docs/token-binding.md were missing, so the 0.13.0 preparation failed
# closed in mandatory verification), and additive discovery closes that gap
# for future docs.
VERSION_FILES = (
    "README.md",
    "crates/signal-fish-client-godot/README.md",
    "docs/client.md",
    "docs/getting-started.md",
    "docs/index.md",
    "docs/mesh-guide.md",
    "docs/protocol.md",
    "docs/wasm.md",
    "llms.txt",
    ".llm/context.md",
    ".llm/skills/crate-publishing/SKILL.md",
)
CHANGELOG_CATEGORIES = (
    "Added",
    "Changed",
    "Deprecated",
    "Removed",
    "Fixed",
    "Security",
)
MINOR_CATEGORIES = frozenset(("Added", "Changed", "Deprecated", "Removed"))


class ReleaseError(RuntimeError):
    """A release invariant was not satisfied."""


def parse_version(value: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(value)
    if match is None:
        raise ReleaseError(f"invalid version {value!r}; expected strict X.Y.Z")
    return tuple(int(part) for part in match.groups())  # type: ignore[return-value]


def bump_version(current: str, level: str) -> str:
    major, minor, patch = parse_version(current)
    if level == "major":
        return f"{major + 1}.0.0"
    if level == "minor":
        return f"{major}.{minor + 1}.0"
    if level == "patch":
        return f"{major}.{minor}.{patch + 1}"
    raise ReleaseError(f"invalid bump {level!r}; expected major, minor, or patch")


def release_type(base: str, target: str) -> str:
    """Classify a strict SemVer increase by its highest changed component."""
    base_parts = parse_version(base)
    target_parts = parse_version(target)
    if target_parts <= base_parts:
        raise ReleaseError(f"{base} to {target} is not a version increase")
    if target_parts[0] > base_parts[0]:
        return "major"
    if target_parts[1] > base_parts[1]:
        return "minor"
    return "patch"


def read_toml(path: Path) -> dict[str, Any]:
    with path.open("rb") as stream:
        return tomllib.load(stream)


def workspace_version(root: Path) -> str:
    value = (
        read_toml(root / CORE_MANIFEST)
        .get("workspace", {})
        .get("package", {})
        .get("version")
    )
    if not isinstance(value, str):
        raise ReleaseError("Cargo.toml has no [workspace.package] version")
    parse_version(value)
    return value


def manifest_package_version(path: Path, inherited_version: str | None = None) -> str:
    value = read_toml(path).get("package", {}).get("version")
    if isinstance(value, str):
        parse_version(value)
        return value
    if value == {"workspace": True} and inherited_version is not None:
        return inherited_version
    raise ReleaseError(f"{path} must inherit its package version from the workspace")


def package_version(root: Path) -> str:
    return workspace_version(root)


def replace_workspace_version(path: Path, old: str, new: str) -> None:
    cargo = path.read_text(encoding="utf-8")
    package = re.search(
        r"^\[workspace\.package\][ \t]*$\n(.*?)(?=^\[|\Z)",
        cargo,
        re.MULTILINE | re.DOTALL,
    )
    if package is None:
        raise ReleaseError("Cargo.toml has no [workspace.package] section")
    updated, count = re.subn(
        rf'^version = "{re.escape(old)}"$',
        f'version = "{new}"',
        package.group(1),
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise ReleaseError(
            f"Cargo.toml [workspace.package] does not contain version {old!r}"
        )
    path.write_text(
        cargo[: package.start(1)] + updated + cargo[package.end(1) :], encoding="utf-8"
    )


def replace_workspace_requirements(
    path: Path, dependency_keys: list[str], old: str, new: str
) -> None:
    cargo = path.read_text(encoding="utf-8")
    workspace_dependencies = re.search(
        r"^\[workspace\.dependencies\][ \t]*$\n(.*?)(?=^\[|\Z)",
        cargo,
        re.MULTILINE | re.DOTALL,
    )
    if workspace_dependencies is None:
        raise ReleaseError("Cargo.toml has no [workspace.dependencies] section")
    updated = workspace_dependencies.group(1)
    for key in dependency_keys:
        pattern = re.compile(
            rf'^({re.escape(key)}\s*=\s*\{{[^\n]*version\s*=\s*")='
            rf'{re.escape(old)}("[^\n]*\}})$',
            re.MULTILINE,
        )
        updated, count = pattern.subn(rf"\g<1>={new}\2", updated, count=1)
        if count != 1:
            raise ReleaseError(
                f"Cargo.toml has no exact workspace requirement for {key} ={old}"
            )
    path.write_text(
        cargo[: workspace_dependencies.start(1)]
        + updated
        + cargo[workspace_dependencies.end(1) :],
        encoding="utf-8",
    )


def replace_lockstep_package_versions(
    path: Path, package_names: list[str], old: str, new: str
) -> None:
    lock = path.read_text(encoding="utf-8")
    for package in package_names:
        pattern = re.compile(
            rf'(^\[\[package\]\]\nname = "{re.escape(package)}"\nversion = ")'
            rf'{re.escape(old)}("$)',
            re.MULTILINE,
        )
        lock, count = pattern.subn(rf"\g<1>{new}\2", lock, count=1)
        if count != 1:
            raise ReleaseError(f"{path} has no unique locked {package} {old}")
    path.write_text(lock, encoding="utf-8")


def replace_present_lockstep_package_versions(
    path: Path, package_names: list[str], old: str, new: str
) -> None:
    """Stamp every member present exactly once; absent members stay absent.

    Counterpart to [`replace_lockstep_package_versions`] for partial locks
    (see [`PARTIAL_LOCKFILES`]): prepare's validation loop has already
    rejected duplicate entries for the whole tree before any write, so
    `count=1` here caps a replacement that validation proved unique-or-absent.
    """
    lock = path.read_text(encoding="utf-8")
    for package in package_names:
        pattern = re.compile(
            rf'(^\[\[package\]\]\nname = "{re.escape(package)}"\nversion = ")'
            rf'{re.escape(old)}("$)',
            re.MULTILINE,
        )
        lock, _count = pattern.subn(rf"\g<1>{new}\2", lock, count=1)
    path.write_text(lock, encoding="utf-8")


def release_heading(version: str) -> re.Pattern[str]:
    parse_version(version)
    return re.compile(
        rf"^## \[{re.escape(version)}\](?: - [0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}})?[ \t]*$",
        re.MULTILINE,
    )


def previous_version(root: Path, version: str) -> str:
    parse_version(version)
    # Fence-stripped text keeps a fenced example quoting compare-link syntax
    # from shadowing the real footer link and silently deriving a wrong
    # semver baseline.
    changelog = strip_fenced_blocks(
        (root / "CHANGELOG.md").read_text(encoding="utf-8"), root
    )
    pattern = re.compile(
        rf"^\[{re.escape(version)}\]: .*/compare/v"
        rf"({SEMVER_RE.pattern[1:-1]})\.\.\.v{re.escape(version)}$",
        re.MULTILINE,
    )
    match = pattern.search(changelog)
    if match is None:
        raise ReleaseError(f"CHANGELOG.md has no exact compare link for {version}")
    previous = match.group(1)
    parse_version(previous)
    return previous


def unreleased_section_span(changelog: str, root: Path) -> tuple[int, int, int]:
    """Locate the Unreleased section with CommonMark fence tracking.

    Returns ``(heading_start, body_start, body_end)`` character offsets into
    the raw text: the start of the ``## [Unreleased]`` heading line, the start
    of the body after that line, and the newline immediately preceding the
    next real ``## [`` heading line (``text[body_end:]`` starts with the
    inter-section newline, mirroring the historical ``find("\n## [")`` cut
    point). A ``## [`` line inside a fenced block
    never bounds the section, so a changelog example quoting release syntax
    cannot truncate the section or fabricate a boundary; a fence still open at
    end of document fails closed. Every consumer of the section boundary
    (release intent, preparation, cutting, and policy derivation) must go
    through this helper or ``strip_fenced_blocks`` so one fence model governs
    the whole tool.
    """
    offset = 0
    heading_start: int | None = None
    body_start: int | None = None
    fence_char = ""
    fence_len = 0
    for line in changelog.splitlines(keepends=True):
        line_end = offset + len(line)
        if fence_char:
            candidate = line.strip()
            if (
                len(candidate) >= fence_len
                and candidate
                and set(candidate) == {fence_char}
            ):
                fence_char = ""
        elif line.startswith("## [Unreleased]"):
            if heading_start is None:
                heading_start = offset
                body_start = line_end
            else:
                raise ReleaseError(
                    f"{root / 'CHANGELOG.md'} has a duplicate [Unreleased] section"
                )
        elif heading_start is not None and line.startswith("## ["):
            assert body_start is not None
            return (heading_start, body_start, offset - 1)
        else:
            opened = FENCE_OPEN_RE.match(line)
            if opened is not None:
                fence_char = opened.group(1)[0]
                fence_len = len(opened.group(1))
        offset = line_end
    if fence_char:
        # A fence left open anywhere fails closed; name the root cause rather
        # than whatever boundary the scan was looking for.
        raise ReleaseError(
            f"{root / 'CHANGELOG.md'} has an unterminated fenced code block"
        )
    if heading_start is None or body_start is None:
        raise ReleaseError("CHANGELOG.md has no [Unreleased] section")
    raise ReleaseError("CHANGELOG.md has no released section after [Unreleased]")


def unreleased_changelog(root: Path) -> str:
    """Return the complete Unreleased body without matching prefix headings.

    Section boundaries are identified with the same CommonMark fence tracking
    `unreleased_section_span` applies, so a fenced example quoting a
    ``## [version] - date`` heading cannot truncate the section mid-fence and
    later fail as unterminated. A fence that is still open when the next real
    section starts (or at end of file) keeps failing closed through the
    downstream strip.
    """
    changelog = (root / "CHANGELOG.md").read_text(encoding="utf-8")
    _heading_start, body_start, body_end = unreleased_section_span(changelog, root)
    return changelog[body_start:body_end].strip()


FENCE_OPEN_RE = re.compile(r"^ {0,3}(`{3,}|~{3,})")


def strip_fenced_blocks(text: str, root: Path) -> str:
    """Remove fenced code blocks so their contents never parse as changelog.

    Follows CommonMark fence identification: a backtick or tilde fence opens
    within three leading spaces, and closes only on a line holding solely at
    least as many identical characters. A fenced snippet containing
    `### Heading` or `- **Breaking:**` lines is documentation, not release
    intent; without stripping, either could silently inflate the derived bump,
    and a balanced stray pair could swallow a real bullet into a phantom fence
    and silently deflate it. Unbalanced fences are therefore fail-closed too.
    """
    lines: list[str] = []
    fence_char = ""
    fence_len = 0
    for line in text.splitlines():
        if fence_char:
            candidate = line.strip()
            if (
                len(candidate) >= fence_len
                and candidate
                and set(candidate) == {fence_char}
            ):
                fence_char = ""
            continue
        opened = FENCE_OPEN_RE.match(line)
        if opened is None:
            lines.append(line)
            continue
        fence_char = opened.group(1)[0]
        fence_len = len(opened.group(1))
    if fence_char:
        raise ReleaseError(
            f"{root / 'CHANGELOG.md'} has an unterminated fenced code block"
        )
    return "\n".join(lines)


def release_intent(root: Path) -> dict[str, Any]:
    """Derive the next lockstep release solely from the canonical changelog."""
    body = strip_fenced_blocks(unreleased_changelog(root), root)
    if not body.strip():
        raise ReleaseError("CHANGELOG.md [Unreleased] section is empty")
    categories = re.findall(r"^### ([^\n]+)[ \t]*$", body, re.MULTILINE)
    if not categories:
        raise ReleaseError("CHANGELOG.md [Unreleased] has no Keep a Changelog category")
    unsupported = [name for name in categories if name not in CHANGELOG_CATEGORIES]
    if unsupported:
        raise ReleaseError(
            "CHANGELOG.md [Unreleased] has unsupported categories: "
            + ", ".join(unsupported)
        )
    if len(categories) != len(set(categories)):
        raise ReleaseError("CHANGELOG.md [Unreleased] has duplicate categories")
    category_headings = list(
        re.finditer(r"^### ([^\n]+)[ \t]*$", body, re.MULTILINE)
    )
    for index, heading in enumerate(category_headings):
        end = (
            category_headings[index + 1].start()
            if index + 1 < len(category_headings)
            else len(body)
        )
        category_body = body[heading.end() : end]
        if re.search(r"^-\s+\S", category_body, re.MULTILINE) is None:
            raise ReleaseError(
                f"CHANGELOG.md [Unreleased] has empty category {heading.group(1)}"
            )

    current = workspace_version(root)
    major, _minor, _patch = parse_version(current)
    breaking = bool(
        re.search(
            r"^-\s+\*\*Breaking:\*\*|^<!--\s*semver-checks:\s*major\s*-->$",
            body,
            re.MULTILINE,
        )
    )
    if breaking:
        bump = "major" if major > 0 else "minor"
        policy = "major"
    elif MINOR_CATEGORIES.intersection(categories):
        bump = "minor"
        policy = "minor"
    else:
        bump = "patch"
        policy = "patch"
    return {
        "current": current,
        "target": bump_version(current, bump),
        "bump": bump,
        "breaking": breaking,
        "semver_policy": policy,
        "categories": categories,
    }


GIT_MAIN_DEPENDENCY_URL = (
    "https://github.com/Ambiguous-Interactive/signal-fish-client-rust"
)
SNIPPET_CRATE = "signal-fish-client"


def is_canonical_git_main_dependency(line: str) -> bool:
    """Mirror of the CI detector for the exempt unreleased git-main pin.

    Keep in lockstep with `is_canonical_git_main_dependency` in
    tests/ci_config_tests.rs.
    """
    return (
        f'git = "{GIT_MAIN_DEPENDENCY_URL}"' in line
        and "version" not in line
        and "branch" not in line
        and "rev" not in line
        and "tag" not in line
    )


def docs_version_files(root: Path) -> tuple[str, ...]:
    """Discover docs/**/*.md files with a versioned dependency snippet.

    A snippet line is a trimmed line starting with `signal-fish-client`
    followed by `=`, excluding the git-main pin that intentionally carries no
    registry version. Discovery is additive to [`VERSION_FILES`]; the caller
    still validates every discovered file contains the old version, so a doc
    that lost its version reference fails closed instead of skipping the
    bump.
    """
    docs = root / "docs"
    if not docs.is_dir():
        return ()
    discovered: list[str] = []
    for path in sorted(docs.rglob("*.md")):
        for line in path.read_text(encoding="utf-8").splitlines():
            trimmed = line.strip()
            if not trimmed.startswith(SNIPPET_CRATE):
                continue
            after_name = trimmed[len(SNIPPET_CRATE) :].lstrip()
            if not after_name.startswith("="):
                continue
            if is_canonical_git_main_dependency(trimmed):
                continue
            discovered.append(path.relative_to(root).as_posix())
            break
    return tuple(discovered)


def release_version_files(root: Path) -> tuple[str, ...]:
    """Explicit inventory plus discovered snippet docs, deduplicated.

    Every entry must contain the old version and is blanket-replaced exactly
    once, so a file that is both explicit and discovered must appear only at
    its explicit position.
    """
    files = list(VERSION_FILES)
    files.extend(path for path in docs_version_files(root) if path not in files)
    return tuple(files)


def replace_required(path: Path, old: str, new: str) -> None:
    text = path.read_text(encoding="utf-8")
    if old not in text:
        raise ReleaseError(f"{path} does not contain required value {old!r}")
    path.write_text(text.replace(old, new), encoding="utf-8")


DISCOVERED_PIN_LINE_RE = re.compile(
    rf"^(?![A-Za-z0-9_.-]*{SNIPPET_CRATE})[A-Za-z0-9_.-]+\s*=\s*"
)


def replace_discovered_doc_versions(path: Path, old: str, new: str) -> None:
    """Line-aware bump for a discovered doc.

    Discovered docs are included without a human re-checking their content,
    so a dependency pin for an unrelated crate must not ride the client's
    replace: a `fortress-rollback = "=0.13.0"` pin in docs/fortress.md
    collides with the lockstep client version and would otherwise be
    silently rewritten at the next bump. A crate-pin line for another crate
    keeps its version; every other line (client snippets, prose references)
    is replaced.
    """
    text = path.read_text(encoding="utf-8")
    if old not in text:
        raise ReleaseError(f"{path} does not contain required value {old!r}")
    lines = []
    for line in text.splitlines(keepends=True):
        if old in line and DISCOVERED_PIN_LINE_RE.match(line.strip()):
            lines.append(line)
            continue
        lines.append(line.replace(old, new))
    path.write_text("".join(lines), encoding="utf-8")


def cut_changelog(
    path: Path, old: str, new: str, date: str, breaking: bool = False
) -> None:
    text = path.read_text(encoding="utf-8")
    heading = "## [Unreleased]"
    heading_start, body_start, body_end = unreleased_section_span(text, path.parent)
    unreleased = text[body_start:body_end].strip()
    if not unreleased:
        raise ReleaseError("CHANGELOG.md [Unreleased] section is empty")
    # Duplicate detection runs on fence-stripped text so a fenced example
    # quoting release syntax cannot brick the cut, and so the real heading
    # cannot hide behind one.
    if release_heading(new).search(strip_fenced_blocks(text, path.parent)) is not None:
        raise ReleaseError(f"CHANGELOG.md already contains release {new}")

    policy_marker = "\n<!-- semver-checks: major -->\n" if breaking else ""
    body = (
        text[:heading_start]
        + f"{heading}\n\n## [{new}] - {date}\n{policy_marker}\n{unreleased}\n"
        + text[body_end:]
    )
    reference_re = re.compile(r"^\[Unreleased\]:.*$", re.MULTILINE)
    release_link = (
        f"[{new}]: https://github.com/Ambiguous-Interactive/"
        f"signal-fish-client-rust/compare/v{old}...v{new}"
    )
    unreleased_link = (
        "[Unreleased]: https://github.com/Ambiguous-Interactive/"
        f"signal-fish-client-rust/compare/v{new}...HEAD"
    )
    matches = list(reference_re.finditer(body))
    if matches:
        # Rewrite the last link line: the real footer lives at the end of the
        # document, while a fenced example quoting link syntax may sit above
        # it and must never absorb the release links.
        last = matches[-1]
        body = (
            body[: last.start()]
            + f"{unreleased_link}\n{release_link}"
            + body[last.end() :]
        )
    else:
        body = body.rstrip() + f"\n\n{unreleased_link}\n{release_link}\n"
    path.write_text(body, encoding="utf-8")


def require_clean(root: Path) -> None:
    result = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    if result.stdout:
        raise ReleaseError("worktree must be clean before release preparation")


def cargo_metadata(root: Path) -> dict[str, Any]:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    value = json.loads(result.stdout)
    if not isinstance(value, dict):
        raise ReleaseError("cargo metadata did not return an object")
    return value


def manifest_dependency_spec(
    manifest: dict[str, Any], dependency: dict[str, Any]
) -> Any:
    kind = dependency.get("kind")
    section = "build-dependencies" if kind == "build" else "dependencies"
    table: Any = manifest
    target = dependency.get("target")
    if target is not None:
        if not isinstance(target, str):
            return None
        table = manifest.get("target", {}).get(target, {})
    if not isinstance(table, dict):
        return None
    dependencies = table.get(section)
    if not isinstance(dependencies, dict):
        return None
    key = dependency.get("rename") or dependency.get("name")
    return dependencies.get(key) if isinstance(key, str) else None


def workspace_plan(
    root: Path, metadata: dict[str, Any] | None = None
) -> dict[str, Any]:
    """Discover publishable crates and order them dependency-first."""
    root = root.resolve()
    metadata = cargo_metadata(root) if metadata is None else metadata
    members = set(metadata.get("workspace_members", []))
    raw_packages = metadata.get("packages")
    if not isinstance(raw_packages, list):
        raise ReleaseError("cargo metadata has no package list")

    workspace_packages: dict[str, dict[str, Any]] = {}
    package_manifests: dict[str, dict[str, Any]] = {}
    publishable: dict[str, dict[str, Any]] = {}
    expected_version = workspace_version(root)
    for package in raw_packages:
        if not isinstance(package, dict) or package.get("id") not in members:
            continue
        name = package.get("name")
        manifest_value = package.get("manifest_path")
        if not isinstance(name, str) or not isinstance(manifest_value, str):
            raise ReleaseError("cargo metadata returned an invalid workspace package")
        if name in workspace_packages:
            raise ReleaseError(f"duplicate workspace package name {name}")
        workspace_packages[name] = package
        publish = package.get("publish")
        if publish is not None and (
            not isinstance(publish, list) or "crates-io" not in publish
        ):
            continue
        if package.get("version") != expected_version:
            raise ReleaseError(
                f"publishable package {name} must use workspace version {expected_version}"
            )
        manifest = Path(manifest_value).resolve()
        try:
            manifest.relative_to(root)
        except ValueError as error:
            raise ReleaseError(
                f"workspace package {name} is outside the workspace"
            ) from error
        manifest_data = read_toml(manifest)
        package_manifests[name] = manifest_data
        if manifest_data.get("package", {}).get("version") != {"workspace": True}:
            raise ReleaseError(
                f"publishable package {name} must set version.workspace = true"
            )
        publishable[name] = package

    if not publishable:
        raise ReleaseError("workspace has no crates publishable to crates.io")

    dependencies: dict[str, set[str]] = {name: set() for name in publishable}
    workspace_requirements: set[tuple[str, str]] = set()
    for name, package in publishable.items():
        raw_dependencies = package.get("dependencies", [])
        if not isinstance(raw_dependencies, list):
            raise ReleaseError(
                f"cargo metadata returned invalid dependencies for {name}"
            )
        for dependency in raw_dependencies:
            if not isinstance(dependency, dict) or dependency.get("kind") == "dev":
                continue
            dependency_name = dependency.get("name")
            if (
                dependency.get("source") is not None
                or dependency_name not in workspace_packages
            ):
                continue
            if dependency_name not in publishable:
                raise ReleaseError(
                    f"publishable package {name} depends on non-publishable workspace package "
                    f"{dependency_name}"
                )
            expected_requirement = f"={expected_version}"
            if dependency.get("req") != expected_requirement:
                raise ReleaseError(
                    f"{name} must require workspace package {dependency_name} exactly at "
                    f"{expected_requirement}"
                )
            specification = manifest_dependency_spec(
                package_manifests[name], dependency
            )
            if (
                not isinstance(specification, dict)
                or specification.get("workspace") is not True
            ):
                raise ReleaseError(
                    f"{name} must inherit workspace package {dependency_name} with "
                    "workspace = true"
                )
            dependencies[name].add(dependency_name)
            dependency_key = dependency.get("rename") or dependency_name
            if not isinstance(dependency_key, str):
                raise ReleaseError(
                    f"cargo metadata returned an invalid dependency key for {name}"
                )
            workspace_requirements.add((dependency_key, dependency_name))

    ordered_names: list[str] = []
    remaining = {name: set(values) for name, values in dependencies.items()}
    while remaining:
        ready = sorted(name for name, values in remaining.items() if not values)
        if not ready:
            cycle = ", ".join(sorted(remaining))
            raise ReleaseError(f"publishable workspace dependency cycle: {cycle}")
        for name in ready:
            ordered_names.append(name)
            del remaining[name]
        for values in remaining.values():
            values.difference_update(ready)

    packages: list[dict[str, Any]] = []
    for name in ordered_names:
        manifest = Path(publishable[name]["manifest_path"]).resolve()
        packages.append(
            {
                "name": name,
                "version": expected_version,
                "manifest_path": manifest.relative_to(root).as_posix(),
                "artifact": f"{name}-{expected_version}.crate",
                "dependencies": sorted(dependencies[name]),
            }
        )
    return {
        "version": expected_version,
        "packages": packages,
        "workspace_requirements": [
            {"key": key, "package": package}
            for key, package in sorted(workspace_requirements)
        ],
    }


def registry_plan(
    plan: dict[str, Any],
    artifacts_dir: Path,
    checksum_fetcher: Callable[[str, str], str | None] | None = None,
) -> dict[str, Any]:
    """Classify an interrupted release without ever overwriting registry state."""
    if checksum_fetcher is None:
        checksum_fetcher = registry_checksum
    states: dict[str, str] = {}
    packages: list[dict[str, Any]] = []
    for package in plan["packages"]:
        name = package["name"]
        version = package["version"]
        artifact = artifacts_dir / package["artifact"]
        local_checksum = verify_artifact(artifact, None)
        remote_checksum = checksum_fetcher(name, version)
        if remote_checksum is None:
            state = "unpublished"
        elif remote_checksum.lower() == local_checksum:
            state = "published-matching"
        else:
            raise ReleaseError(
                f"published {name} {version} checksum does not match the local artifact"
            )
        if state == "published-matching":
            incomplete = [
                dependency
                for dependency in package["dependencies"]
                if states.get(dependency) != "published-matching"
            ]
            if incomplete:
                raise ReleaseError(
                    f"published {name} {version} has unpublished workspace dependencies: "
                    + ", ".join(incomplete)
                )
        states[name] = state
        packages.append(
            {
                **package,
                "checksum": local_checksum,
                "registry_checksum": remote_checksum,
                "state": state,
            }
        )
    return {
        "version": plan["version"],
        "packages": packages,
        "pending": [
            package["name"] for package in packages if package["state"] == "unpublished"
        ],
        "resume_requires_no_verify": any(
            package["state"] == "unpublished"
            and any(
                states.get(dependency) == "published-matching"
                for dependency in package["dependencies"]
            )
            for package in packages
        ),
    }


def prepare(
    root: Path,
    level: str,
    date: str,
    allow_dirty: bool = False,
    breaking: bool = False,
) -> str:
    if re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", date) is None:
        raise ReleaseError(f"invalid date {date!r}; expected YYYY-MM-DD")
    dt.date.fromisoformat(date)
    if not allow_dirty:
        require_clean(root)
    plan = workspace_plan(root)
    old = plan["version"]
    package_names = [package["name"] for package in plan["packages"]]
    required_workspace_keys = [
        requirement["key"] for requirement in plan["workspace_requirements"]
    ]
    new = bump_version(old, level)
    if breaking:
        policy = release_type(old, new)
        old_major = parse_version(old)[0]
        if policy != "major" and not (old_major == 0 and policy == "minor"):
            raise ReleaseError(
                "breaking releases require a major bump or a pre-1.0 minor bump"
            )

    # Validate every required source before writing any file. A stale inventory
    # must not leave a plausible-looking partial release bump behind.
    version_files = release_version_files(root)
    for relative in version_files:
        if old not in (root / relative).read_text(encoding="utf-8"):
            raise ReleaseError(f"{relative} does not contain required value {old!r}")
    lockstep_packages: dict[str, list[str]] = {}
    for relative in LOCKSTEP_LOCKFILES:
        lock = (root / relative).read_text(encoding="utf-8")
        exempt = LOCKSTEP_ABSENT_MEMBERS.get(relative, frozenset())
        lockstep_packages[relative] = []
        for package in package_names:
            marker = f'name = "{package}"\nversion = "{old}"'
            if lock.count(marker) == 1:
                lockstep_packages[relative].append(package)
            elif not (package in exempt and f'name = "{package}"\n' not in lock):
                raise ReleaseError(f"{relative} has no unique locked {package} {old}")
    for relative in PARTIAL_LOCKFILES:
        lock = (root / relative).read_text(encoding="utf-8")
        for package in package_names:
            marker = f'name = "{package}"\nversion = "{old}"'
            if lock.count(marker) > 1:
                raise ReleaseError(f"{relative} has duplicate locked {package} {old}")
    compatibility_text = (root / "tests/compatibility.toml").read_text(encoding="utf-8")
    # Only the top-level table carries the release-stamped identity. Section
    # tables ([protocol_authority] and the vendored PROVENANCE.toml files) hold
    # real upstream-refresh provenance and must never be rewritten by a release.
    compatibility_header = compatibility_text.partition("\n[")[0]
    if (
        len(
            re.findall(
                r'^client_version = "[^"]+"$',
                compatibility_header,
                re.MULTILINE,
            )
        )
        != 1
    ):
        raise ReleaseError(
            "tests/compatibility.toml has no unique top-level client_version"
        )
    if (
        len(
            re.findall(
                r'^synced = "[0-9]{4}-[0-9]{2}-[0-9]{2}"$',
                compatibility_header,
                re.MULTILINE,
            )
        )
        != 1
    ):
        raise ReleaseError(
            "tests/compatibility.toml has no unique top-level synced date"
        )
    changelog_text = (root / "CHANGELOG.md").read_text(encoding="utf-8")
    _heading_start, body_start, body_end = unreleased_section_span(
        changelog_text, root
    )
    if not changelog_text[body_start:body_end].strip():
        raise ReleaseError("CHANGELOG.md [Unreleased] section is empty")
    if (
        release_heading(new).search(strip_fenced_blocks(changelog_text, root))
        is not None
    ):
        raise ReleaseError(f"CHANGELOG.md already contains release {new}")

    replace_workspace_version(root / CORE_MANIFEST, old, new)
    replace_workspace_requirements(
        root / CORE_MANIFEST, required_workspace_keys, old, new
    )
    for relative in LOCKSTEP_LOCKFILES:
        replace_lockstep_package_versions(
            root / relative, lockstep_packages[relative], old, new
        )
    for relative in PARTIAL_LOCKFILES:
        replace_present_lockstep_package_versions(
            root / relative, package_names, old, new
        )
    explicit_inventory = frozenset(VERSION_FILES)
    for relative in version_files:
        if relative in explicit_inventory:
            replace_required(root / relative, old, new)
        else:
            replace_discovered_doc_versions(root / relative, old, new)
    compatibility = root / "tests/compatibility.toml"
    header, separator, sections = compatibility_text.partition("\n[")
    header, count = re.subn(
        r'^client_version = "[^"]+"$',
        f'client_version = "{new}"',
        header,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise ReleaseError(
            "tests/compatibility.toml has no unique top-level client_version"
        )
    header, count = re.subn(
        r'^synced = "[0-9]{4}-[0-9]{2}-[0-9]{2}"$',
        f'synced = "{date}"',
        header,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise ReleaseError("tests/compatibility.toml has no unique top-level synced date")
    compatibility.write_text(header + separator + sections, encoding="utf-8")
    cut_changelog(root / "CHANGELOG.md", old, new, date, breaking)
    return new


def semver_policy(root: Path, version: str) -> str:
    previous = previous_version(root, version)
    policy = release_type(previous, version)
    # Fence-stripped text keeps a fenced example quoting the version heading
    # from hijacking the section boundary and a fenced policy marker from
    # silently flipping the derived policy.
    changelog = strip_fenced_blocks(
        (root / "CHANGELOG.md").read_text(encoding="utf-8"), root
    )
    heading = release_heading(version).search(changelog)
    if heading is None:
        raise ReleaseError(
            f"CHANGELOG.md has no complete release section for {version}"
        )
    start = heading.start()
    end = changelog.find("\n## [", heading.end())
    if end < 0:
        raise ReleaseError(
            f"CHANGELOG.md has no complete release section for {version}"
        )
    breaking = "<!-- semver-checks: major -->" in changelog[start:end]
    if not breaking:
        return policy
    previous_major = parse_version(previous)[0]
    if policy == "major" or (previous_major == 0 and policy == "minor"):
        return "major"
    raise ReleaseError("major semver policy is invalid for this version bump")


def current_semver_policy(root: Path, baseline: str) -> str:
    """Select policy spanning the registry baseline through pending changes."""
    current = workspace_version(root)
    baseline_parts = parse_version(baseline)
    current_parts = parse_version(current)
    if baseline_parts > current_parts:
        raise ReleaseError(
            f"registry baseline {baseline} is newer than workspace version {current}"
        )
    pending = (
        str(release_intent(root)["semver_policy"])
        if unreleased_changelog(root)
        else "patch"
    )
    if baseline == current:
        return pending

    previous = previous_version(root, current)
    if baseline != previous:
        raise ReleaseError(
            f"registry baseline {baseline} is not the immediate predecessor {previous} "
            f"of workspace version {current}"
        )
    cut = semver_policy(root, current)
    rank = {"patch": 0, "minor": 1, "major": 2}
    return max((cut, pending), key=rank.__getitem__)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_artifact(crate: Path, expected_checksum: str | None) -> str:
    if not crate.is_file():
        raise ReleaseError(f"crate artifact does not exist: {crate}")
    checksum = sha256(crate)
    if expected_checksum is not None and checksum != expected_checksum.lower():
        raise ReleaseError(
            f"crate checksum mismatch: local {checksum}, registry {expected_checksum.lower()}"
        )
    return checksum


def release_section_span(changelog: str, root: Path, version: str) -> tuple[int, int]:
    """Locate one released section's body with the shared fence tracking.

    Returns ``(body_start, body_end)`` offsets of the text between the
    ``## [version]`` heading line and the next real ``## [`` heading line (or
    end of document), using the same CommonMark fence model as
    ``unreleased_section_span`` so a fenced example quoting release syntax
    cannot truncate the notes mid-example.
    """
    parse_version(version)
    heading_re = release_heading(version)
    offset = 0
    body_start: int | None = None
    fence_char = ""
    fence_len = 0
    for line in changelog.splitlines(keepends=True):
        line_end = offset + len(line)
        if fence_char:
            candidate = line.strip()
            if (
                len(candidate) >= fence_len
                and candidate
                and set(candidate) == {fence_char}
            ):
                fence_char = ""
        elif body_start is not None and line.startswith("## ["):
            return (body_start, offset - 1)
        elif body_start is None and heading_re.match(line.rstrip("\n")) is not None:
            body_start = line_end
        else:
            opened = FENCE_OPEN_RE.match(line)
            if opened is not None:
                fence_char = opened.group(1)[0]
                fence_len = len(opened.group(1))
        offset = line_end
    if body_start is None:
        raise ReleaseError(
            f"CHANGELOG.md has no complete release section for {version}"
        )
    if fence_char:
        raise ReleaseError(
            f"{root / 'CHANGELOG.md'} has an unterminated fenced code block"
        )
    return (body_start, len(changelog))


def release_notes(root: Path, version: str) -> str:
    """Extract one release's notes verbatim, fence-aware, without the heading."""
    changelog = (root / "CHANGELOG.md").read_text(encoding="utf-8")
    body_start, body_end = release_section_span(changelog, root, version)
    notes = changelog[body_start:body_end].strip()
    # Fail closed here: printing would still emit a newline, which would
    # defeat the workflow's non-empty release-notes guard.
    if not notes:
        raise ReleaseError(f"CHANGELOG.md release {version} has empty notes")
    return notes


def registry_checksum(crate_name: str, version: str) -> str | None:
    parse_version(version)
    request = urllib.request.Request(
        f"https://crates.io/api/v1/crates/{crate_name}/{version}",
        headers={"User-Agent": "signal-fish-client-release-workflow"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            payload = json.load(response)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise ReleaseError(f"crates.io query failed with HTTP {error.code}") from error
    version_payload = payload.get("version") if isinstance(payload, dict) else None
    checksum = version_payload.get("checksum") if isinstance(version_payload, dict) else None
    if not isinstance(checksum, str) or not re.fullmatch(r"[0-9a-f]{64}", checksum):
        raise ReleaseError("crates.io returned an invalid checksum")
    return checksum


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers(dest="command", required=True)
    prep = subparsers.add_parser("prepare")
    prep.add_argument("bump", choices=("major", "minor", "patch"))
    prep.add_argument("--root", type=Path, default=Path.cwd())
    prep.add_argument("--date", default=dt.date.today().isoformat())
    prep.add_argument("--allow-dirty", action="store_true", help=argparse.SUPPRESS)
    prep.add_argument("--breaking", action="store_true")

    checksum = subparsers.add_parser("checksum")
    checksum.add_argument("crate", type=Path)
    checksum.add_argument("--expected")

    package = subparsers.add_parser("package-version")
    package.add_argument("--root", type=Path, default=Path.cwd())
    package.add_argument("--manifest", type=Path, default=Path(CORE_MANIFEST))

    workspace = subparsers.add_parser("workspace-plan")
    workspace.add_argument("--root", type=Path, default=Path.cwd())

    registry_state = subparsers.add_parser("registry-plan")
    registry_state.add_argument("--root", type=Path, default=Path.cwd())
    registry_state.add_argument("--artifacts-dir", type=Path, required=True)

    registry = subparsers.add_parser("registry-checksum")
    registry.add_argument("crate_name")
    registry.add_argument("version")

    previous = subparsers.add_parser("previous-version")
    previous.add_argument("version")
    previous.add_argument("--root", type=Path, default=Path.cwd())

    policy = subparsers.add_parser("release-type")
    policy.add_argument("base")
    policy.add_argument("target")

    semver = subparsers.add_parser("semver-policy")
    semver.add_argument("version")
    semver.add_argument("--root", type=Path, default=Path.cwd())

    notes = subparsers.add_parser("release-notes")
    notes.add_argument("version")
    notes.add_argument("--root", type=Path, default=Path.cwd())

    intent = subparsers.add_parser("release-intent")
    intent.add_argument("--root", type=Path, default=Path.cwd())

    current_policy = subparsers.add_parser("current-semver-policy")
    current_policy.add_argument("baseline")
    current_policy.add_argument("--root", type=Path, default=Path.cwd())

    args = parser.parse_args(argv)
    try:
        if args.command == "prepare":
            print(
                prepare(
                    args.root.resolve(),
                    args.bump,
                    args.date,
                    args.allow_dirty,
                    args.breaking,
                )
            )
        elif args.command == "checksum":
            print(verify_artifact(args.crate, args.expected))
        elif args.command == "package-version":
            root = args.root.resolve()
            print(
                manifest_package_version(root / args.manifest, workspace_version(root))
            )
        elif args.command == "workspace-plan":
            print(json.dumps(workspace_plan(args.root.resolve()), indent=2))
        elif args.command == "registry-plan":
            root = args.root.resolve()
            print(
                json.dumps(
                    registry_plan(workspace_plan(root), args.artifacts_dir.resolve()),
                    indent=2,
                )
            )
        elif args.command == "registry-checksum":
            value = registry_checksum(args.crate_name, args.version)
            print(value or "UNPUBLISHED")
        elif args.command == "previous-version":
            print(previous_version(args.root.resolve(), args.version))
        elif args.command == "release-type":
            print(release_type(args.base, args.target))
        elif args.command == "semver-policy":
            print(semver_policy(args.root.resolve(), args.version))
        elif args.command == "release-notes":
            print(release_notes(args.root.resolve(), args.version))
        elif args.command == "release-intent":
            print(json.dumps(release_intent(args.root.resolve()), indent=2))
        else:
            print(current_semver_policy(args.root.resolve(), args.baseline))
    except (OSError, ValueError, ReleaseError, subprocess.CalledProcessError) as error:
        print(f"release error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
