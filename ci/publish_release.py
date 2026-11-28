#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# ─── How to run ───
# Called by the tagged release workflow after the build jobs.
"""Attach a new GitHub release only after validating this run's artifacts."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tarfile
from collections.abc import Iterator
from pathlib import Path
from urllib.parse import quote

from release_attachment import Asset, verified_assets
from release_payload import ArtifactError, Json, Release, command


def api(path: str, *, paginate: bool = False) -> Json:
    pages = ("--paginate", "--slurp") if paginate else ()
    return json.loads(
        command("gh", "api", "-H", "X-GitHub-Api-Version: 2022-11-28", *pages, path)
    )


def entries(pages: Json) -> Iterator[dict[str, Json]]:
    if not isinstance(pages, list) or not pages:
        raise ArtifactError("invalid paginated GitHub response")
    for page in pages:
        if not isinstance(page, list):
            raise ArtifactError("invalid GitHub response page")
        for entry in page:
            if not isinstance(entry, dict):
                raise ArtifactError("invalid GitHub response entry")
            yield entry


def require_new_release(pages: Json, tag: str) -> None:
    for entry in entries(pages):
        if not isinstance(entry.get("tag_name"), str):
            raise ArtifactError("invalid GitHub release tag")
        if entry["tag_name"] == tag:
            raise ArtifactError(
                f"{tag}: a GitHub release or draft already exists; refusing to update it"
            )


def verify_published_assets(assets: tuple[Asset, ...], pages: Json) -> None:
    remaining = {asset.path.name: f"sha256:{asset.digest}" for asset in assets}
    for entry in entries(pages):
        name = entry.get("name")
        if not isinstance(name, str) or name not in remaining:
            raise ArtifactError(f"unexpected or duplicate published asset: {name!r}")
        if entry.get("state") != "uploaded" or entry.get("digest") != remaining.pop(
            name
        ):
            raise ArtifactError(
                f"published asset not uploaded or digest mismatch: {name}"
            )
    if remaining:
        raise ArtifactError(f"missing published assets: {sorted(remaining)}")


def verify_tag_listing(release: Release, listing: bytes) -> None:
    ref = f"refs/tags/{release.tag}"
    peeled = f"{ref}^{{}}"
    rows = [line.split(b"\t") for line in listing.splitlines()]
    if any(len(row) != 2 for row in rows):
        raise ArtifactError("invalid Git tag listing")
    observed = {name.decode("ascii"): revision for revision, name in rows}
    if (
        len(rows) != len(observed)
        or set(observed) not in ({ref}, {ref, peeled})
        or observed.get(peeled, observed.get(ref)) != release.source.encode("ascii")
    ):
        raise ArtifactError(
            f"{release.tag}: remote tag no longer resolves to the triggering commit"
        )


def verify_remote_tag(release: Release) -> None:
    ref = f"refs/tags/{release.tag}"
    listing = command("git", "ls-remote", "--exit-code", "origin", ref, f"{ref}^{{}}")
    verify_tag_listing(release, listing)


def finalized_release_id(published: Json, tag: str) -> int:
    if (
        not isinstance(published, dict)
        or published.get("tag_name") != tag
        or published.get("draft") is not False
        or published.get("prerelease") is not False
        or type(published.get("id")) is not int
        or published["id"] < 1
    ):
        raise ArtifactError(f"{tag}: no finalized stable release")
    return published["id"]


def main(args: list[str]) -> None:
    if len(args) != 5:
        raise ArtifactError(
            "expected ARTIFACT_ROOT TAG SOURCE_SHA ARM64_SHA256 AMD64_SHA256"
        )
    root, tag, source, arm64, amd64 = args
    release = Release.from_checkout(tag, source)
    assets = verified_assets(Path(root), release, arm64, amd64)

    repo = os.environ["GITHUB_REPOSITORY"]
    releases = f"repos/{repo}/releases"
    verify_remote_tag(release)
    require_new_release(api(f"{releases}?per_page=100", paginate=True), tag)
    subprocess.run(
        [
            "gh",
            "release",
            "create",
            "--repo",
            repo,
            "--verify-tag",
            "--generate-notes",
            "--",
            tag,
            *(str(asset.path) for asset in assets),
        ],
        check=True,
        timeout=180,
    )

    release_id = finalized_release_id(
        api(f"{releases}/tags/{quote(tag, safe='')}"), tag
    )
    verify_published_assets(
        assets, api(f"{releases}/{release_id}/assets?per_page=100", paginate=True)
    )
    verify_remote_tag(release)
    print(
        f"{tag}: verified all six published asset digests and the tagged source commit"
    )


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (
        ArtifactError,
        OSError,
        ValueError,
        subprocess.SubprocessError,
        tarfile.TarError,
    ) as err:
        sys.exit(f"publish-release: {err}")
