"""Check shared version metadata and qualify an exact public release snapshot."""

import json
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
_REPO = "janthmueller/coco"
_MAIN = "refs/heads/main"
_CRATE = "codex-coordinator"
_PLATFORMS = ("coco-linux-ubuntu-22.04-x86_64", "coco-macos-15-arm64")


class SkipRelease(Exception):
    """The push does not warrant starting a new public release."""


def check_version(channel, version, tag, manifest, lock):
    pattern = _CHANNEL_VERSIONS.get(channel)
    if pattern is None or not isinstance(version, str) or pattern.fullmatch(version) is None:
        raise ValueError("the proposed version does not match the selected release channel")
    if tag != f"v{version}":
        raise ValueError("the proposed release tag does not match its version")
    package = manifest.get("package", {})
    roots = [
        item for item in lock.get("package", [])
        if item.get("name") == _CRATE and "source" not in item
    ]
    if (
        package.get("name") != _CRATE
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


def select_request(env, event=None):
    if env.get("GITHUB_REPOSITORY") != _REPO or env.get("GITHUB_REF") != _MAIN:
        raise ValueError("release requires public CoCo main")
    event_name = env.get("GITHUB_EVENT_NAME")
    if event_name == "workflow_dispatch":
        return env.get("RELEASE_SNAPSHOT", ""), None
    if event_name != "push":
        raise ValueError("release requires a manual dispatch or a public snapshot push")
    if env.get("COCO_AUTO_RELEASE_ENABLED") != "true":
        raise SkipRelease("automatic public releases are disabled")
    dispatched = env.get("GITHUB_SHA", "")
    if (not isinstance(event, dict) or event.get("ref") != _MAIN
            or event.get("after") != dispatched or _OID.fullmatch(dispatched) is None):
        raise ValueError("the push event does not match the selected public main revision")
    if any(event.get(flag) is not False for flag in ("forced", "created", "deleted")):
        raise SkipRelease("not a normal push to existing public main")
    before = event.get("before")
    if not isinstance(before, str) or _OID.fullmatch(before) is None or before in ("0" * 40, dispatched):
        raise ValueError("could not establish the previous public main tip")
    return dispatched, before


def check_automatic_shape(before, message, commit):
    # cat-file retains the parent header even when checkout is shallow.
    headers = commit.partition("\n\n")[0].splitlines()
    parents = [line.removeprefix("parent ") for line in headers if line.startswith("parent ")]
    if parents != [before]:
        raise SkipRelease("the push did not add exactly one snapshot to the previous main tip")
    if _SNAPSHOT.fullmatch(message.rstrip("\n")) is None:
        raise SkipRelease("the snapshot does not contain a release-eligible package")


def publication_status(version, has_tag, releases, crate_versions):
    tag = f"v{version}"
    matches = [release for release in releases if release["tag_name"] == tag]
    if len(matches) > 1:
        raise ValueError(f"multiple releases found for {tag}")
    has_crate = version in crate_versions
    if has_tag or matches or has_crate:
        expected_assets = {"Cargo.lock"}
        for platform in _PLATFORMS:
            archive = f"{platform}-{tag}.tar.gz"
            expected_assets.update((archive, f"{archive}.sha256"))
        if has_tag and has_crate and matches:
            release = matches[0]
            uploaded = {asset["name"] for asset in release["assets"] if asset.get("state") == "uploaded"}
            if release["draft"] is False and release["prerelease"] is False and expected_assets <= uploaded:
                return "published"
        return "partial"

    delivered = set(crate_versions)
    delivered.update(release["tag_name"][1:] for release in releases
                     if release["tag_name"].startswith("v") and release["draft"] is False
                     and release["prerelease"] is False)
    wanted = tuple(map(int, version.split(".")))
    if any(_CHANNEL_VERSIONS["stable"].fullmatch(item) and tuple(map(int, item.split("."))) > wanted
           for item in delivered):
        return "older"
    return "new"


def command(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=30).stdout.strip()


def git(*args):
    return command("git", *args)


def current_main():
    tip, separator, ref = git("ls-remote", "--exit-code", "--heads", "origin", _MAIN).partition("\t")
    if not separator or ref != _MAIN or _OID.fullmatch(tip) is None:
        raise ValueError("could not establish the public main tip")
    return tip


def read_publication_status(version, tag):
    has_tag = bool(git("ls-remote", "--refs", "origin", f"refs/tags/{tag}"))
    pages = json.loads(command("gh", "api", "--paginate", "--slurp", f"repos/{_REPO}/releases?per_page=100"))
    if not isinstance(pages, list) or not pages or not all(isinstance(page, list) for page in pages):
        raise ValueError("GitHub returned an invalid release inventory")
    releases = [entry for page in pages for entry in page]
    index = command("curl", "--fail", "--silent", "--show-error", "--max-time", "20",
                    "--user-agent", "CoCo release workflow", "https://index.crates.io/co/de/codex-coordinator")
    items = [json.loads(line) for line in index.splitlines()]
    if not items or not all(item.get("name") == _CRATE and isinstance(item.get("vers"), str) for item in items):
        raise ValueError("crates.io returned an invalid version inventory")
    return publication_status(version, has_tag, releases, {item["vers"] for item in items})


def require_new_release(status, tag):
    if status == "published":
        raise SkipRelease(f"{tag} is already published on GitHub and crates.io")
    if status == "older":
        raise SkipRelease(f"a newer public version than {tag} already exists")
    if status != "new":
        raise ValueError(f"{tag} has existing or incomplete publication state; inspect it before proceeding")


def main(before_publish):
    event = None
    if os.environ.get("GITHUB_EVENT_NAME") == "push" and os.environ.get("COCO_AUTO_RELEASE_ENABLED") == "true":
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    requested, before = select_request(os.environ, event)
    if before_publish and before is None and os.environ.get("RELEASE_PUBLISH_REQUESTED") != "true":
        raise ValueError("a manual publication must be explicitly requested")
    message = git("show", "-s", "--format=%B", "HEAD")
    if before is not None:
        check_automatic_shape(before, message, git("cat-file", "-p", "HEAD"))
    version, tag, notes = check_snapshot(
        requested, os.environ.get("GITHUB_SHA", ""), git("rev-parse", "HEAD"), current_main(), message,
        tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8")),
        tomllib.loads(Path("Cargo.lock").read_text(encoding="utf-8")),
        Path("CHANGELOG.md").read_text(encoding="utf-8"),
    )
    if before is not None or before_publish:
        require_new_release(read_publication_status(version, tag), tag)
    if before_publish and current_main() != requested:
        raise ValueError("public main changed while checking publication availability")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(f"sha={requested}\nversion={version}\ntag={tag}", file=output)
    Path(os.environ["RELEASE_NOTES_FILE"]).write_text(notes + "\n", encoding="utf-8")


if __name__ == "__main__":
    if sys.argv[1:] not in ([], ["--before-publish"]):
        sys.exit("usage: release_checks.py [--before-publish]")
    before_publish = sys.argv[1:] == ["--before-publish"]
    try:
        main(before_publish)
    except SkipRelease as skip:
        if before_publish:
            sys.exit(f"Not publishing: {skip}.")
        print(f"Skipped: {skip}.")
    except ValueError as error:
        sys.exit(f"Release verification failed: {error}")
    except (AttributeError, OSError, KeyError, TypeError, subprocess.SubprocessError):
        sys.exit("Release verification could not read the public tip, its metadata or the publication inventory.")
