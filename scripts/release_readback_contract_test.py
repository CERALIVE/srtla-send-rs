#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# ─── How to run ───
# PYTHONPATH=ci python3 scripts/release_readback_contract_test.py

"""Offline inputs to the release CLI's mandatory readback guards."""

from __future__ import annotations

import unittest
from pathlib import Path

from publish_release import (
    finalized_release_id,
    require_new_release,
    verify_published_assets,
    verify_tag_listing,
)
from release_attachment import Asset
from release_attachment_fixture import SOURCE, TAG, asset_paths
from release_payload import ArtifactError, Json, Release


class ReleaseReadbackTests(unittest.TestCase):
    def test_existing_release_or_draft_on_any_page_is_refused(self) -> None:
        require_new_release([[{"tag_name": "v0.1.0"}]], TAG)
        for draft in (True, False):
            with (
                self.subTest(draft=draft),
                self.assertRaisesRegex(ArtifactError, "already exists"),
            ):
                require_new_release([[], [{"tag_name": TAG, "draft": draft}]], TAG)

    def test_readback_requires_finalized_stable_release_for_requested_tag(self) -> None:
        row: dict[str, Json] = {
            "tag_name": TAG,
            "draft": False,
            "prerelease": False,
            "id": 19,
        }
        self.assertEqual(finalized_release_id(row, TAG), 19)
        for key, value in (
            ("tag_name", "v0.1.0"),
            ("draft", True),
            ("prerelease", True),
            ("id", True),
            ("id", 0),
        ):
            with (
                self.subTest(key=key, value=value),
                self.assertRaisesRegex(ArtifactError, "no finalized stable release"),
            ):
                finalized_release_id({**row, key: value}, TAG)

    def test_readback_requires_exact_uploaded_roster_and_all_six_digests(self) -> None:
        paths = asset_paths(Path("arm64"), "arm64") + asset_paths(
            Path("amd64"), "amd64"
        )
        assets = tuple(
            Asset(path, f"{i:064x}") for i, path in enumerate(paths, start=1)
        )
        rows = [
            {"name": path.name, "state": "uploaded", "digest": f"sha256:{i:064x}"}
            for i, path in enumerate(paths, start=1)
        ]
        verify_published_assets(assets, [rows[:3], rows[3:]])
        negatives: tuple[tuple[Json, str], ...] = (
            ([rows, [{"name": "extra.deb"}]], "unexpected or duplicate"),
            ([rows, [rows[0]]], "unexpected or duplicate"),
            ([rows[1:]], "missing published"),
            ([[dict(rows[0], digest=rows[1]["digest"]), *rows[1:]]], "digest mismatch"),
            ([[dict(rows[0], digest=None), *rows[1:]]], "digest mismatch"),
            ([[dict(rows[0], state="starter"), *rows[1:]]], "not uploaded"),
            (
                [rows, {"message": "incomplete readback"}],
                "invalid GitHub response page",
            ),
        )
        for fixture, reason in negatives:
            with (
                self.subTest(reason=reason),
                self.assertRaisesRegex(ArtifactError, reason),
            ):
                verify_published_assets(assets, fixture)

    def test_final_tag_must_still_resolve_to_triggering_commit(self) -> None:
        release = Release.from_checkout(TAG, SOURCE)
        ref = f"refs/tags/{TAG}"
        annotated = f"{'e' * 40}\t{ref}\n"
        matching = f"{SOURCE}\t{ref}"
        verify_tag_listing(release, f"{matching}\n".encode())
        verify_tag_listing(release, f"{annotated}{matching}^{{}}\n".encode())
        for listing in (
            "",
            annotated,
            f"{annotated}{'f' * 40}\t{ref}^{{}}\n",
            f"{matching}\n{matching}\n",
        ):
            with (
                self.subTest(listing=listing),
                self.assertRaisesRegex(ArtifactError, "no longer resolves"),
            ):
                verify_tag_listing(release, listing.encode())


if __name__ == "__main__":
    unittest.main(verbosity=2)
