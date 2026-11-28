"""Machine-consumed wiring for the two-architecture release handoff."""

from __future__ import annotations

import json
import unittest
from pathlib import Path
from typing import Final

import yaml

WORKFLOWS: Final = Path(__file__).resolve().parents[1] / ".github/workflows"
RELEASE: Final = WORKFLOWS / "release.yml"


class ReleaseAssetWorkflowContractTests(unittest.TestCase):
    def test_release_publishes_the_srtla_package_artifacts(self) -> None:
        workflow = yaml.safe_load(RELEASE.read_text(encoding="utf-8"))
        build = workflow["jobs"]["build-deb"]
        self.assertEqual(
            build["outputs"],
            {
                arch: "${{ steps.manifest.outputs." + arch + " }}"
                for arch in ("arm64", "amd64")
            },
        )
        by_name = {step["name"]: step for step in build["steps"]}
        gate = by_name["Verify binary and Debian package identity and runtime closure"]
        upload = by_name["Upload .deb artifact"]
        self.assertEqual(gate["id"], "manifest")
        self.assertTrue(upload["uses"].startswith("actions/upload-artifact@"))
        self.assertTrue({"if", "continue-on-error"}.isdisjoint(gate))
        self.assertLess(build["steps"].index(gate), build["steps"].index(upload))
        self.assertEqual(upload["with"]["name"], "srtla-${{ matrix.arch }}-deb")
        self.assertEqual(
            upload["with"]["path"].splitlines(),
            [
                "dist/${{ steps.manifest.outputs.deb }}",
                "dist/srtla_${{ matrix.arch }}.deb.sha256",
                "dist/srtla_${{ matrix.arch }}.manifest.json",
            ],
        )
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        checkout, download, attach, index = workflow["jobs"]["release"]["steps"]
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertEqual(
            checkout["with"], {"ref": "${{ github.sha }}", "persist-credentials": False}
        )
        self.assertTrue(download["uses"].startswith("actions/download-artifact@"))
        self.assertEqual(
            download["with"],
            {
                "path": "${{ runner.temp }}/srtla-artifacts",
                "merge-multiple": False,
                "digest-mismatch": "error",
            },
        )
        self.assertIn(
            'python3 ci/publish_release.py "$RUNNER_TEMP/srtla-artifacts"',
            attach["run"],
        )
        for arch in ("arm64", "amd64"):
            self.assertEqual(
                attach["env"][f"EXPECTED_{arch.upper()}"],
                "${{ needs.build-deb.outputs." + arch + " }}",
            )

        self.assertEqual(attach["shell"], "bash")
        self.assertEqual(attach["env"]["GH_TOKEN"], "${{ secrets.GITHUB_TOKEN }}")
        self.assertRegex(attach["run"], r'"\$EXPECTED_ARM64" "\$EXPECTED_AMD64"\s*\Z')

        dispatch = index["with"]
        self.assertEqual(dispatch["token"], "${{ secrets.CERALIVE_DISPATCH_TOKEN }}")
        self.assertEqual(dispatch["repository"], "CERALIVE/apt-worker")
        self.assertEqual(dispatch["event-type"], "apt-reindex")
        self.assertTrue(index["uses"].startswith("peter-evans/repository-dispatch@"))
        self.assertEqual(
            json.loads(dispatch["client-payload"]),
            {
                "component": "srtla",
                "repo": "srtla-send-rs",
                "channel": "stable",
                "tag": "${{ github.ref_name }}",
                "version": "${{ github.ref_name }}",
            },
        )

    def test_dual_arch_fixtures_run_after_cross_toolchain_without_write_authority(
        self,
    ) -> None:
        workflow = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
        build = workflow["jobs"]["build-deb"]
        install, fixtures = (
            next(step for step in build["steps"] if step["name"] == name)
            for name in (
                "Install aarch64 cross toolchain",
                "Verify both architecture release handoffs",
            )
        )
        self.assertLess(build["steps"].index(install), build["steps"].index(fixtures))
        self.assertEqual(
            (install["if"], fixtures["if"]), ("matrix.cross", "matrix.cross")
        )
        self.assertEqual(fixtures["env"], {"PYTHONPATH": "ci"})
        self.assertNotIn("continue-on-error", fixtures)
        self.assertEqual(
            fixtures["run"].splitlines(),
            [
                "python3 scripts/release_attachment_contract_test.py",
                "python3 scripts/release_readback_contract_test.py",
            ],
        )

    def test_failed_release_or_readback_cannot_be_overridden_to_dispatch(self) -> None:
        workflow = yaml.safe_load(RELEASE.read_text(encoding="utf-8"))
        release = workflow["jobs"]["release"]
        checkout, download, attach, dispatch = release["steps"]
        # Actions supplies success() when no step condition overrides it.
        # In particular a failed create or any failed readback in the release
        # command must stop dispatch, even if creation already left a release.
        for step in (checkout, download, attach, dispatch):
            self.assertTrue({"if", "continue-on-error"}.isdisjoint(step), step["name"])
