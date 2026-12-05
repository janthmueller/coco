"""Local tests for the shared Cargo gate and the public snapshot release gate."""

import importlib.util
import io
import os
import runpy
import sys
from contextlib import redirect_stdout
from pathlib import Path
import unittest
from unittest.mock import patch


script = Path(os.environ.get("COCO_RELEASE_CHECKS", Path(__file__).with_name("release_checks.py")))
spec = importlib.util.spec_from_file_location("release_checks", script)
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)

SHA = "a" * 40
OTHER = "b" * 40
VER = "0.15.0"
TAG = f"v{VER}"
MESSAGE = f"Publish snapshot 2026-12-06\n\nSnapshot-Export: v1\nPublic-Release-Version: {VER}"
CHANGELOG = f"# Changelog\n\n## {TAG}\n\n- A public change.\n\n## Earlier releases\n\nOther changes.\n"
PUSH_ENV = {
    "GITHUB_REPOSITORY": "janthmueller/coco", "GITHUB_REF": "refs/heads/main",
    "GITHUB_EVENT_NAME": "push", "GITHUB_SHA": SHA, "COCO_AUTO_RELEASE_ENABLED": "true",
}
PUSH = {"ref": "refs/heads/main", "before": OTHER, "after": SHA,
        "forced": False, "created": False, "deleted": False}


def manifest(version=VER):
    return {"package": {"name": "codex-coordinator", "version": version}}


def lock(version=VER):
    return {"package": [{"name": "codex-coordinator", "version": version}]}


class ReleaseGateTests(unittest.TestCase):
    def test_exact_stamped_public_snapshot(self):
        version, tag, notes = checks.check_snapshot(SHA, SHA, SHA, SHA, MESSAGE, manifest(), lock(), CHANGELOG)
        self.assertEqual((version, tag, notes), (VER, TAG, "- A public change."))

    def test_ref_mismatch_or_malformed_request(self):
        for revisions in [(OTHER, SHA, SHA, SHA), (SHA, OTHER, SHA, SHA), (SHA, SHA, OTHER, SHA),
                          (SHA, SHA, SHA, OTHER), ("main",) * 4]:
            with self.subTest(revisions=revisions), self.assertRaisesRegex(ValueError, "exact public main"):
                checks.check_snapshot(*revisions, MESSAGE, manifest(), lock(), CHANGELOG)

    def test_plain_snapshots_and_old_private_messages_are_not_releasable(self):
        for message in ("chore(release): 0.15.0 [skip ci]", MESSAGE.partition("\nPublic-Release")[0],
                        MESSAGE + "\nPublic-Release-Version: 0.14.0", MESSAGE.replace("2026-12-06", "2026-88-00")):
            with self.subTest(message=message), self.assertRaises(ValueError):
                checks.check_snapshot(SHA, SHA, SHA, SHA, message, manifest(), lock(), CHANGELOG)

    def test_version_marker_must_match_both_cargo_files(self):
        for actual_manifest, actual_lock in ((manifest("0.14.0"), lock()), (manifest(), lock("0.14.0"))):
            with self.assertRaisesRegex(ValueError, "not synchronized"):
                checks.check_snapshot(SHA, SHA, SHA, SHA, MESSAGE, actual_manifest, actual_lock, CHANGELOG)

    def test_release_notes_must_have_one_exact_nonempty_section(self):
        for invalid in (CHANGELOG.replace(TAG, "v0.15.00"), f"## {TAG}\n\n## Earlier\n\nEarlier notes.",
                        CHANGELOG + f"\n## {TAG}\n\nDuplicated notes.\n"):
            with self.subTest(changelog=invalid), self.assertRaisesRegex(ValueError, "release notes|duplicate release"):
                checks.check_snapshot(SHA, SHA, SHA, SHA, MESSAGE, manifest(), lock(), invalid)

    def test_shared_version_check_requires_one_root_and_expected_channel(self):
        alpha = "0.16.0-alpha.1"
        checks.check_version("alpha", alpha, f"v{alpha}", manifest(alpha), lock(alpha))
        for channel, version, tag, manifest_data, lock_data in (
            ("stable", alpha, f"v{alpha}", manifest(alpha), lock(alpha)),
            ("stable", VER, "v0.14.0", manifest(), lock()),
            ("stable", VER, TAG, manifest(), {"package": lock()["package"] * 2}),
            ("stable", VER, TAG, manifest(), {"package": [{"name": "codex-coordinator", "version": VER, "source": "registry"}]}),
        ):
            with self.assertRaises(ValueError):
                checks.check_version(channel, version, tag, manifest_data, lock_data)


class AutomaticReleaseTests(unittest.TestCase):
    def test_exact_normal_push_and_manual_dispatch_use_separate_authority(self):
        self.assertEqual(checks.select_request(PUSH_ENV, PUSH), (SHA, OTHER))
        manual = PUSH_ENV | {"GITHUB_EVENT_NAME": "workflow_dispatch", "RELEASE_SNAPSHOT": SHA}
        manual.pop("COCO_AUTO_RELEASE_ENABLED")
        self.assertEqual(checks.select_request(manual), (SHA, None))

    def test_unset_and_nonexact_switch_values_keep_automatic_release_off(self):
        for value in ("", "false", "TRUE", "1"):
            with self.subTest(value=value), self.assertRaisesRegex(checks.SkipRelease, "disabled"):
                checks.select_request(PUSH_ENV | {"COCO_AUTO_RELEASE_ENABLED": value}, PUSH)

    def test_forced_created_and_deleted_refs_cannot_start_automatic_release(self):
        for flag in ("forced", "created", "deleted"):
            with self.subTest(flag=flag), self.assertRaisesRegex(checks.SkipRelease, "not a normal push"):
                checks.select_request(PUSH_ENV, PUSH | {flag: True})

    def test_rejects_noncanonical_repo_ref_event_and_push_sha(self):
        for env, event in (
            (PUSH_ENV | {"GITHUB_REPOSITORY": "other/coco"}, PUSH),
            (PUSH_ENV | {"GITHUB_REF": "refs/tags/v0.15.0"}, PUSH),
            (PUSH_ENV | {"GITHUB_EVENT_NAME": "workflow_run"}, PUSH),
            (PUSH_ENV, PUSH | {"after": OTHER}),
            (PUSH_ENV, PUSH | {"before": "0" * 40}),
            (PUSH_ENV, PUSH | {"before": SHA}),
        ):
            with self.subTest(env=env, event=event), self.assertRaises(ValueError):
                checks.select_request(env, event)

    def test_automatic_shape_requires_the_exact_parent_and_release_marker(self):
        def raw_commit(parents, message):
            return f"tree {SHA}\n" + "".join(f"parent {parent}\n" for parent in parents) + f"\n{message}\n"

        checks.check_automatic_shape(OTHER, MESSAGE, raw_commit([OTHER], MESSAGE))
        for parents in ([], [SHA], [OTHER, SHA]):
            with self.subTest(parents=parents), self.assertRaisesRegex(checks.SkipRelease, "exactly one"):
                checks.check_automatic_shape(OTHER, MESSAGE, raw_commit(parents, MESSAGE))
        no_release = MESSAGE.partition("\nPublic-Release")[0]
        with self.assertRaisesRegex(checks.SkipRelease, "does not contain a release-eligible"):
            checks.check_automatic_shape(OTHER, no_release, raw_commit([OTHER], no_release))

    def test_skip_is_success_for_planning_but_failure_before_publication(self):
        with patch.dict(os.environ, PUSH_ENV | {"COCO_AUTO_RELEASE_ENABLED": "false"}, clear=True):
            stdout = io.StringIO()
            with patch.object(sys, "argv", [str(script)]), redirect_stdout(stdout):
                runpy.run_path(str(script), run_name="__main__")
            self.assertIn("Skipped:", stdout.getvalue())
            with patch.object(sys, "argv", [str(script), "--before-publish"]):
                with self.assertRaisesRegex(SystemExit, "Not publishing"):
                    runpy.run_path(str(script), run_name="__main__")

    def test_manual_dry_run_input_cannot_pass_before_publish_check(self):
        manual = PUSH_ENV | {"GITHUB_EVENT_NAME": "workflow_dispatch", "RELEASE_SNAPSHOT": SHA,
                             "RELEASE_PUBLISH_REQUESTED": "false"}
        with patch.dict(os.environ, manual, clear=True), self.assertRaisesRegex(ValueError, "explicitly requested"):
            checks.main(before_publish=True)


def release(tag=TAG, draft=False, missing_checksum=False, prerelease=False):
    names = ["Cargo.lock", "coco-linux-ubuntu-22.04-x86_64-" + tag + ".tar.gz",
             "coco-linux-ubuntu-22.04-x86_64-" + tag + ".tar.gz.sha256",
             "coco-macos-15-arm64-" + tag + ".tar.gz", "coco-macos-15-arm64-" + tag + ".tar.gz.sha256"]
    return {"tag_name": tag, "draft": draft, "prerelease": prerelease,
            "assets": [{"name": name, "state": "uploaded"} for name in (names[:-1] if missing_checksum else names)]}


class PublicationInventoryTests(unittest.TestCase):
    def test_new_and_fully_delivered_versions(self):
        self.assertEqual(checks.publication_status(VER, False, [release("v0.13.0")], {"0.13.0"}), "new")
        self.assertEqual(checks.publication_status(VER, True, [release()], {VER}), "published")
        with self.assertRaisesRegex(checks.SkipRelease, "already published"):
            checks.require_new_release("published", TAG)

    def test_incomplete_or_conflicting_published_state_fails_closed(self):
        for has_tag, releases, crate_versions in (
            (True, [], set()), (False, [], {VER}), (False, [release()], set()),
            (True, [release(draft=True)], {VER}), (True, [release(missing_checksum=True)], {VER}),
            (True, [release(prerelease=True)], {VER}), (True, [release()], set()),
        ):
            with self.subTest(has_tag=has_tag, releases=releases, crate_versions=crate_versions):
                status = checks.publication_status(VER, has_tag, releases, crate_versions)
                self.assertEqual(status, "partial")
                with self.assertRaisesRegex(ValueError, "incomplete publication state"):
                    checks.require_new_release(status, TAG)

    def test_older_version_cannot_be_automatically_published_as_latest(self):
        for releases, versions in (([release("v0.16.0")], set()), ([], {"0.16.0"})):
            with self.subTest(releases=releases, versions=versions):
                status = checks.publication_status(VER, False, releases, versions)
                self.assertEqual(status, "older")
                with self.assertRaisesRegex(checks.SkipRelease, "newer public version"):
                    checks.require_new_release(status, TAG)
        self.assertEqual(checks.publication_status(VER, False, [release("v0.16.0", draft=True)],
                                                   {"0.16.0-alpha.1"}), "new")


if __name__ == "__main__":
    unittest.main()
