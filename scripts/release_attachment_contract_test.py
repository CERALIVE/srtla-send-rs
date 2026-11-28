#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# ─── How to run ───
# PYTHONPATH=ci python3 scripts/release_attachment_contract_test.py

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from release_attachment_fixture import (
    ROOT,
    SOURCE,
    TAG,
    asset_paths,
    checksum,
    digest,
    make_triplet,
    run,
    update_package_claim,
    versioned_package,
)

from release_attachment import Asset, verified_assets
from release_payload import ArtifactError, Release


class ReleaseAttachmentTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="srtla-attachment-")
        cls.addClassCleanup(tmp.cleanup)
        cls.work = Path(tmp.name)
        cls.original = cls.work / "good" / "artifacts"
        cls.release = Release.from_checkout(TAG, SOURCE)
        cls.arm64_binary = make_triplet(cls.original / "srtla-arm64-deb", "arm64")
        cls.amd64_binary = make_triplet(cls.original / "srtla-amd64-deb", "amd64")
        # Keep trusted build outputs outside the mutable download roots.
        cls.expected = tuple(
            digest(asset_paths(cls.original / f"srtla-{arch}-deb", arch)[2])
            for arch in ("arm64", "amd64")
        )
        cls.alternate = cls.work / "replacement" / "srtla-arm64-deb"
        make_triplet(cls.alternate, "arm64", 7)

    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory(dir=self.work)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "artifacts"
        shutil.copytree(self.original, self.root)
        self.arm = self.root / "srtla-arm64-deb"
        self.amd = self.root / "srtla-amd64-deb"
        self.deb, self.check, self.manifest = asset_paths(self.arm, "arm64")
        self.amd_deb, self.amd_check, self.amd_manifest = asset_paths(self.amd, "amd64")

    def select(self, *expected: str) -> tuple[Asset, ...]:
        arm, amd = expected or self.expected
        return verified_assets(self.root, self.release, arm, amd)

    def missing_or_unexpected(self) -> None:
        with self.assertRaisesRegex(ArtifactError, "unexpected artifact entries"):
            self.select()

    def test_exact_paths_and_bytes_survive_selection(self) -> None:
        paths = asset_paths(self.arm, "arm64") + asset_paths(self.amd, "amd64")
        self.assertEqual(
            [(asset.path, asset.digest) for asset in self.select()],
            [(path, digest(path)) for path in paths],
        )

    def test_duplicate_basename_across_roots(self) -> None:
        shutil.copyfile(self.deb, self.amd / self.deb.name)
        self.missing_or_unexpected()

    def test_no_extra_sidecar_or_file(self) -> None:
        for name in (
            "srtla_extra.manifest.json",
            "srtla_extra.deb.sha256",
            "unexpected.txt",
        ):
            with self.subTest(name=name):
                entry = self.arm / name
                entry.write_bytes(b"unexpected")
                self.missing_or_unexpected()
                entry.unlink()

    def test_a_nested_artifact_is_not_flattened(self) -> None:
        nested = self.arm / "nested"
        nested.mkdir()
        shutil.copyfile(self.deb, nested / self.deb.name)
        self.missing_or_unexpected()

    def test_wrong_missing_and_ambiguous_roots_or_files(self) -> None:
        self.arm.rename(self.root / "srtla-decoy-deb")
        self.missing_or_unexpected()
        (self.root / "srtla-decoy-deb").rename(self.arm)
        (self.root / "srtla-third-deb").mkdir()
        self.missing_or_unexpected()
        (self.root / "srtla-third-deb").rmdir()
        self.manifest.unlink()
        self.missing_or_unexpected()
        shutil.rmtree(self.arm)
        self.missing_or_unexpected()

    def test_only_real_roots_and_regular_unlinked_files(self) -> None:
        backup = self.root.parent / "away"
        self.arm.rename(backup)
        self.arm.symlink_to(backup, target_is_directory=True)
        with self.assertRaisesRegex(ArtifactError, "real artifact directory"):
            self.select()
        self.arm.unlink()
        backup.rename(self.arm)
        self.manifest.unlink()
        self.manifest.symlink_to(asset_paths(self.original / self.arm.name, "arm64")[2])
        with self.assertRaisesRegex(ArtifactError, "regular, unlinked artifact"):
            self.select()
        self.manifest.unlink()
        self.manifest.hardlink_to(
            asset_paths(self.original / self.arm.name, "arm64")[2]
        )
        with self.assertRaisesRegex(ArtifactError, "regular, unlinked artifact"):
            self.select()
        self.manifest.unlink()
        os.mkfifo(self.manifest)
        with self.assertRaisesRegex(ArtifactError, "regular, unlinked artifact"):
            self.select()

    def test_older_trigger_and_package_name_are_rejected(self) -> None:
        with self.assertRaisesRegex(ArtifactError, "triggering tag"):
            Release.from_checkout("v0.1.0", SOURCE)
        versioned_package(self.deb, self.root.parent / "repack", "0.1.0")
        checksum(self.deb, self.check)
        update_package_claim(self.manifest, self.deb, self.arm64_binary)
        with self.assertRaisesRegex(
            ArtifactError, "unexpected Debian package metadata"
        ):
            self.select(digest(self.manifest), self.expected[1])
        older = self.arm / "srtla_0.1.0_arm64.deb"
        self.deb.rename(older)
        checksum(older, self.check)
        self.missing_or_unexpected()

    def test_swapped_packages_and_regenerated_checksums(self) -> None:
        one, two = self.deb.read_bytes(), self.amd_deb.read_bytes()
        self.deb.write_bytes(two)
        self.amd_deb.write_bytes(one)
        checksum(self.deb, self.check)
        checksum(self.amd_deb, self.amd_check)
        with self.assertRaisesRegex(ArtifactError, "Debian identity"):
            self.select()
        update_package_claim(self.manifest, self.deb, self.amd64_binary)
        with self.assertRaisesRegex(
            ArtifactError, "unexpected Debian package metadata"
        ):
            self.select(digest(self.manifest), self.expected[1])

    def test_wrong_elf_even_with_right_debian_metadata(self) -> None:
        run(
            "bash",
            str(ROOT / "ci/build-deb.sh"),
            "arm64",
            str(self.amd64_binary),
            str(self.arm),
        )
        checksum(self.deb, self.check)
        update_package_claim(self.manifest, self.deb, self.amd64_binary)
        with self.assertRaisesRegex(
            ArtifactError, "ELF architecture does not match target"
        ):
            self.select(digest(self.manifest), self.expected[1])

    def test_bad_empty_and_swapped_manifests(self) -> None:
        original = self.manifest.read_bytes()
        for raw in (b"NOT JSON", b"", self.amd_manifest.read_bytes()):
            with self.subTest(variant=raw[:15]):
                self.manifest.write_bytes(raw)
                with self.assertRaisesRegex(ArtifactError, "independent build output"):
                    self.select()
                with self.assertRaises((json.JSONDecodeError, ArtifactError)):
                    self.select(digest(self.manifest), self.expected[1])
        self.manifest.write_bytes(original)
        with self.assertRaisesRegex(ArtifactError, "independent build output"):
            self.select(self.expected[1], self.expected[0])
        with self.assertRaisesRegex(ArtifactError, "independent build output"):
            self.select("", self.expected[1])

    def test_stale_downgraded_or_incomplete_manifest(self) -> None:
        original = self.manifest.read_bytes()
        bad_fields = (
            ("schema_version", 0, "unsupported manifest schema"),
            ("source_revision", "0" * 40, "tag or source revision"),
            ("release_tag", "v0.1.0", "tag or source revision"),
            ("binary.version", "0.1.0", "binary target, version, ABI"),
            (
                "binary.target",
                "x86_64-unknown-linux-gnu",
                "binary target, version, ABI",
            ),
            ("binary.glibc_required", "GLIBC_2.1", "binary target, version, ABI"),
            ("runtime.libraries", [], "incomplete runtime closure"),
        )
        for field, replacement, reason in bad_fields:
            with self.subTest(field=field):
                parsed = json.loads(original)
                keys = field.split(".")
                parent = parsed if len(keys) == 1 else parsed[keys[0]]
                parent[keys[-1]] = replacement
                self.manifest.write_text(json.dumps(parsed))
                with self.assertRaisesRegex(ArtifactError, "independent build output"):
                    self.select()
                with self.assertRaisesRegex(ArtifactError, reason):
                    self.select(digest(self.manifest), self.expected[1])

    def test_self_consistent_substitution_requires_original_build_identity(
        self,
    ) -> None:
        for artifact in self.alternate.iterdir():
            shutil.copyfile(artifact, self.arm / artifact.name)
        other = digest(self.manifest)
        self.assertNotEqual(other, self.expected[0])
        self.assertEqual(
            self.select(other, self.expected[1])[0].digest, digest(self.deb)
        )
        with self.assertRaisesRegex(ArtifactError, "independent build output"):
            self.select()

    def test_actual_publish_entry_point_refuses_before_external_commands(self) -> None:
        self.manifest.unlink()
        result = subprocess.run(
            [
                sys.executable,
                str(ROOT / "ci/publish_release.py"),
                str(self.root),
                TAG,
                SOURCE,
                *self.expected,
            ],
            env={"PATH": "/nonexistent"},
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("unexpected artifact entries", result.stderr)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    os.umask(0o022)
    os.environ["LC_ALL"] = "C"
    unittest.main(verbosity=2)
