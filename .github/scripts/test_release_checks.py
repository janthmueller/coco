"""Local tests for the shared Cargo gate and the public snapshot release gate."""

import importlib.util
import os
from pathlib import Path
import unittest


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


if __name__ == "__main__":
    unittest.main()
