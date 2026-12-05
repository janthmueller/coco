"""Check shared version metadata and qualify an exact public release snapshot."""

import os
import re
import subprocess
import sys
import tomllib
from datetime import date
from pathlib import Path

_NUMBER = r"(?:0|[1-9][0-9]*)"
_NORMAL_VERSION = rf"{_NUMBER}\.{_NUMBER}\.{_NUMBER}"
_CHANNEL_VERSIONS = {
    "alpha": re.compile(rf"{_NORMAL_VERSION}-alpha\.{_NUMBER}"),
    "stable": re.compile(_NORMAL_VERSION),
}
_OID = re.compile(r"[0-9a-f]{40}")
_SNAPSHOT = re.compile(
    rf"Publish snapshot ([0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}})\n\n"
    rf"Snapshot-Export: v1\nPublic-Release-Version: ({_NORMAL_VERSION})"
)


def check_version(channel, version, tag, manifest, lock):
    pattern = _CHANNEL_VERSIONS.get(channel)
    if pattern is None or not isinstance(version, str) or pattern.fullmatch(version) is None:
        raise ValueError("the proposed version does not match the selected release channel")
    if tag != f"v{version}":
        raise ValueError("the proposed release tag does not match its version")
    package = manifest.get("package", {})
    roots = [
        item for item in lock.get("package", [])
        if item.get("name") == "codex-coordinator" and "source" not in item
    ]
    if (
        package.get("name") != "codex-coordinator"
        or package.get("version") != version
        or len(roots) != 1
        or roots[0].get("version") != version
    ):
        raise ValueError("the proposed version is not synchronized in Cargo.toml and Cargo.lock")


def release_notes(changelog, tag):
    # Only an exact, authored section is eligible. Dates, version suffixes and
    # look-alike headings cannot stand in for the selected release.
    sections = re.split(r"(?m)^## ([^\r\n]+)\r?\n", changelog)
    matches = [body.strip() for title, body in zip(sections[1::2], sections[2::2]) if title == tag]
    if len(matches) > 1:
        raise ValueError("the public changelog contains duplicate release sections")
    return matches[0] if matches and matches[0] else None


def check_snapshot(requested, dispatched, checked_out, current_main, message, manifest, lock, changelog):
    if _OID.fullmatch(requested) is None or not requested == dispatched == checked_out == current_main:
        raise ValueError("the selected snapshot is no longer the exact public main tip")
    match = _SNAPSHOT.fullmatch(message.rstrip("\n"))
    if not match:
        raise ValueError("the selected snapshot is not marked as a release of the stamped package")
    date.fromisoformat(match[1])
    version = match[2]
    tag = f"v{version}"
    check_version("stable", version, tag, manifest, lock)
    notes = release_notes(changelog, tag)
    if notes is None:
        raise ValueError("the selected version has no public release notes")
    return version, tag, notes


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True, timeout=30).stdout.strip()


def main():
    if os.environ.get("GITHUB_REPOSITORY") != "janthmueller/coco" or os.environ.get("GITHUB_REF") != "refs/heads/main":
        raise ValueError("release requires public CoCo main")
    if os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch":
        raise ValueError("release requires a manual dispatch")
    tip, separator, ref = git("ls-remote", "--exit-code", "--heads", "origin", "refs/heads/main").partition("\t")
    if not separator or ref != "refs/heads/main":
        raise ValueError("could not establish the public main tip")
    requested = os.environ.get("RELEASE_SNAPSHOT", "")
    version, tag, notes = check_snapshot(
        requested, os.environ.get("GITHUB_SHA", ""), git("rev-parse", "HEAD"), tip,
        git("show", "-s", "--format=%B", "HEAD"),
        tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8")),
        tomllib.loads(Path("Cargo.lock").read_text(encoding="utf-8")),
        Path("CHANGELOG.md").read_text(encoding="utf-8"),
    )
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(f"sha={requested}\nversion={version}\ntag={tag}", file=output)
    Path(os.environ["RELEASE_NOTES_FILE"]).write_text(notes + "\n", encoding="utf-8")


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        sys.exit(f"Release verification failed: {error}")
    except (OSError, KeyError, subprocess.SubprocessError):
        sys.exit("Release verification could not read the public tip or its metadata.")
