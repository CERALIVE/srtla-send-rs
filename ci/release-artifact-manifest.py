#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# ─── How to run ───
# python3 ci/release-artifact-manifest.py ARCH BINARY DIST SOURCE TAG GLIBC LIB_DIR...

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tarfile
from pathlib import Path

from release_payload import (
    TARGETS,
    ArtifactError,
    Elf,
    Release,
    deb_payload,
    inspect_elf,
    sha256,
    verify_checksum,
    verify_executable,
)


def runtime_closure(
    binary: Elf, machine: int, library_dirs: tuple[Path, ...]
) -> list[dict[str, str | tuple[str, ...]]]:
    if binary.interpreter is None:
        raise ArtifactError("dynamic interpreter missing")
    pending = [Path(binary.interpreter).name, *binary.needed]
    libraries: dict[str, dict[str, str | tuple[str, ...]]] = {}
    while pending:
        name = pending.pop()
        if name in libraries:
            continue
        if not name or name in (".", "..") or Path(name).name != name:
            raise ArtifactError(f"{name}: invalid ELF dependency")
        candidates = (directory / name for directory in library_dirs)
        path = next(
            (candidate for candidate in candidates if candidate.is_file()), None
        )
        if path is None:
            raise ArtifactError(f"{name}: runtime library missing")
        elf = inspect_elf(path, machine)
        libraries[name] = {"soname": name, "sha256": sha256(path), "needed": elf.needed}
        pending.extend(elf.needed)
    return [libraries[name] for name in sorted(libraries)]


def main(args: list[str]) -> None:
    if len(args) < 7:
        raise ArtifactError("expected ARCH BINARY DIST SOURCE TAG GLIBC LIB_DIR...")
    arch, binary_arg, dist_arg, source, tag, glibc, *library_args = args
    if arch not in TARGETS:
        raise ArtifactError("expected arm64/amd64")
    release = Release.from_checkout(tag, source)
    machine, target, interpreter = TARGETS[arch]
    binary, dist = Path(binary_arg), Path(dist_arg)
    deb_name, checksum_name, _ = release.filenames(arch)
    deb = dist / deb_name
    elf = verify_executable(binary, arch)
    if glibc != f"GLIBC_{elf.glibc}":
        raise ArtifactError(
            "ELF GLIBC requirements do not match the qualified build ABI"
        )
    binary_digest = sha256(binary)
    if (
        hashlib.sha256(deb_payload(deb, arch, release.version)).hexdigest()
        != binary_digest
    ):
        raise ArtifactError(f"{deb}: installed binary differs from the build binary")
    deb_digest = verify_checksum(deb, dist / checksum_name)
    print(
        json.dumps(
            {
                "schema_version": 1,
                "source_revision": release.source,
                "release_tag": release.tag,
                "binary": {
                    "file": binary.name,
                    "version": release.version,
                    "target": target,
                    "sha256": binary_digest,
                    "glibc_required": glibc,
                },
                "deb": {"file": deb.name, "sha256": deb_digest},
                "runtime": {
                    "interpreter": Path(interpreter).name,
                    "libraries": runtime_closure(
                        elf, machine, tuple(Path(path) for path in library_args)
                    ),
                },
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (
        ArtifactError,
        OSError,
        subprocess.SubprocessError,
        tarfile.TarError,
    ) as err:
        sys.exit(f"release-artifact-manifest: {err}")
