"""Select the release's exact six files and verify their build provenance."""

from __future__ import annotations

import hashlib
import json
import re
import stat
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Final

from release_payload import (
    TARGETS,
    ArtifactError,
    Elf,
    Json,
    Release,
    deb_payload,
    sha256,
    verify_checksum,
    verify_executable,
)

SHA256: Final = re.compile(r"[0-9a-f]{64}")
SONAME: Final = re.compile(r"[A-Za-z0-9_+-][A-Za-z0-9_.+-]*")


@dataclass(frozen=True, slots=True)
class Asset:
    path: Path
    digest: str


def exact_entries(directory: Path, expected: set[str]) -> None:
    if not stat.S_ISDIR(directory.lstat().st_mode):
        raise ArtifactError(f"{directory}: expected a real artifact directory")
    actual = {entry.name for entry in directory.iterdir()}
    if actual != expected:
        raise ArtifactError(
            f"{directory}: unexpected artifact entries: "
            f"extra={sorted(actual - expected)}, missing={sorted(expected - actual)}"
        )


def select(root: Path, release: Release) -> dict[str, tuple[Path, Path, Path]]:
    roots = {arch: f"srtla-{arch}-deb" for arch in TARGETS}
    exact_entries(root, set(roots.values()))
    selected: dict[str, tuple[Path, Path, Path]] = {}
    for arch, dirname in roots.items():
        directory = root / dirname
        deb, checksum, manifest = release.filenames(arch)
        exact_entries(directory, {deb, checksum, manifest})
        paths = (directory / deb, directory / checksum, directory / manifest)
        for path in paths:
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise ArtifactError(
                    f"{path}: expected a regular, unlinked artifact file"
                )
        selected[arch] = paths
    return selected


def unique_fields(pairs: list[tuple[str, Json]]) -> dict[str, Json]:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ArtifactError("duplicate JSON field")
    return result


def validate_runtime(runtime: Json, elf: Elf) -> None:
    if elf.interpreter is None or not isinstance(runtime, dict):
        raise ArtifactError("missing runtime closure")
    loader = Path(elf.interpreter).name
    libraries = runtime.get("libraries")
    if (
        set(runtime) != {"interpreter", "libraries"}
        or runtime.get("interpreter") != loader
        or not isinstance(libraries, list)
    ):
        raise ArtifactError("invalid runtime interpreter or closure")
    graph: dict[str, list[str]] = {}
    for entry in libraries:
        if not isinstance(entry, dict) or set(entry) != {"soname", "sha256", "needed"}:
            raise ArtifactError("invalid runtime library record")
        name, digest, needed = entry["soname"], entry["sha256"], entry["needed"]
        if (
            not isinstance(name, str)
            or SONAME.fullmatch(name) is None
            or name in graph
            or not isinstance(digest, str)
            or SHA256.fullmatch(digest) is None
            or not isinstance(needed, list)
            or not all(isinstance(dep, str) and SONAME.fullmatch(dep) for dep in needed)
        ):
            raise ArtifactError("invalid runtime library identity or dependencies")
        graph[name] = needed
    seen: set[str] = set()
    queue = [loader, *elf.needed]
    while queue:
        name = queue.pop()
        if name in seen:
            continue
        if name not in graph:
            raise ArtifactError(f"incomplete runtime closure: {name}")
        seen.add(name)
        queue.extend(graph[name])
    if seen != graph.keys():
        raise ArtifactError("runtime closure contains unreachable libraries")


def verify_triplet(
    paths: tuple[Path, Path, Path], release: Release, arch: str, expected: str
) -> tuple[Asset, Asset, Asset]:
    deb, checksum, manifest = paths
    content = manifest.read_bytes()
    if (
        SHA256.fullmatch(expected) is None
        or hashlib.sha256(content).hexdigest() != expected
    ):
        raise ArtifactError(f"{arch}: manifest differs from independent build output")
    data = json.loads(content, object_pairs_hook=unique_fields)
    if (
        not isinstance(data, dict)
        or set(data)
        != {
            "schema_version",
            "release_tag",
            "source_revision",
            "binary",
            "deb",
            "runtime",
        }
        or type(data["schema_version"]) is not int
        or data["schema_version"] != 1
    ):
        raise ArtifactError(f"{manifest}: unsupported manifest schema")
    if data["release_tag"] != release.tag or data["source_revision"] != release.source:
        raise ArtifactError(
            f"{manifest}: manifest tag or source revision differs from trigger"
        )
    digest = verify_checksum(deb, checksum)
    if data["deb"] != {"file": deb.name, "sha256": digest}:
        raise ArtifactError(
            f"{manifest}: manifest Debian identity differs from package"
        )
    payload = deb_payload(deb, arch, release.version)
    with tempfile.TemporaryDirectory(prefix="srtla-payload-") as scratch:
        binary = Path(scratch) / "srtla_send"
        binary.write_bytes(payload)
        elf = verify_executable(binary, arch)
    if data["binary"] != {
        "file": "srtla_send",
        "version": release.version,
        "target": TARGETS[arch][1],
        "sha256": hashlib.sha256(payload).hexdigest(),
        "glibc_required": f"GLIBC_{elf.glibc}",
    }:
        raise ArtifactError(
            f"{manifest}: manifest binary target, version, ABI or payload digest mismatch"
        )
    validate_runtime(data["runtime"], elf)
    return (
        Asset(deb, digest),
        Asset(checksum, sha256(checksum)),
        Asset(manifest, expected),
    )


def verified_assets(
    root: Path, release: Release, arm64: str, amd64: str
) -> tuple[Asset, ...]:
    selected = select(root, release)
    return (
        *verify_triplet(selected["arm64"], release, "arm64", arm64),
        *verify_triplet(selected["amd64"], release, "amd64", amd64),
    )
