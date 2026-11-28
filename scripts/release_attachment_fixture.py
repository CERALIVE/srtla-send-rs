"""Real dual-architecture ELF and Debian inputs for the release contract tests."""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import Final

ROOT: Final = Path(__file__).resolve().parents[1]
SOURCE: Final = "1234567890abcdef1234567890abcdef12345678"
VERSION: Final = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
TAG: Final = f"v{VERSION}"


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(*args: str, data: bytes | None = None) -> bytes:
    out = subprocess.run(args, input=data, capture_output=True, timeout=30, check=False)
    if out.returncode:
        raise RuntimeError(f"{args!r}: exit {out.returncode}: {out.stderr.decode()}")
    return out.stdout


def checksum(deb: Path, sidecar: Path) -> None:
    sidecar.write_text(f"{digest(deb)}  {deb.name}\n")


def make_triplet(where: Path, arch: str, result: int = 0) -> Path:
    compiler = (
        os.environ.get("CC", "cc")
        if arch == "amd64"
        else os.environ.get("CC_ARM64", "aarch64-linux-gnu-gcc")
    )
    objdump = "objdump" if arch == "amd64" else "aarch64-linux-gnu-objdump"
    extras = (
        ["/usr/lib", "/lib64"] if arch == "amd64" else ["/usr/aarch64-linux-gnu/lib"]
    )
    library_dirs = [
        str(Path(run(compiler, "-print-file-name=libc.so.6").decode().strip()).parent),
        *extras,
    ]
    where.mkdir(parents=True)
    binary = where.parent.parent / f"elf-{arch}-{result}" / "srtla_send"
    binary.parent.mkdir()
    run(
        compiler,
        "-x",
        "c",
        "-",
        "-o",
        str(binary),
        data=f"int main(void) {{ return {result}; }}\n".encode(),
    )
    imports = set(
        re.findall(rb"\bGLIBC_[0-9]+(?:\.[0-9]+)+\b", run(objdump, "-T", str(binary)))
    )
    abi = max(
        imports, key=lambda v: tuple(map(int, v.split(b"_")[1].split(b".")))
    ).decode()
    run("bash", str(ROOT / "ci/build-deb.sh"), arch, str(binary), str(where))
    deb, check, manifest = asset_paths(where, arch)
    checksum(deb, check)
    manifest.write_bytes(
        run(
            sys.executable,
            str(ROOT / "ci/release-artifact-manifest.py"),
            arch,
            str(binary),
            str(where),
            SOURCE,
            TAG,
            abi,
            *library_dirs,
        )
    )
    print(
        f"fixture {arch} exit 0: payload={digest(binary)} deb={digest(deb)} manifest={digest(manifest)}",
        flush=True,
    )
    return binary


def asset_paths(root: Path, arch: str) -> tuple[Path, Path, Path]:
    return (
        root / f"srtla_{VERSION}_{arch}.deb",
        root / f"srtla_{arch}.deb.sha256",
        root / f"srtla_{arch}.manifest.json",
    )


def versioned_package(deb: Path, scratch: Path, version: str) -> None:
    run("dpkg-deb", "--raw-extract", str(deb), str(scratch))
    control = scratch / "DEBIAN/control"
    control.write_text(
        control.read_text().replace(
            f"\nVersion: {VERSION}\n", f"\nVersion: {version}\n"
        )
    )
    run("dpkg-deb", "--root-owner-group", "--build", str(scratch), str(deb))


def update_package_claim(manifest: Path, deb: Path, binary: Path) -> None:
    document = json.loads(manifest.read_bytes())
    document["deb"]["sha256"] = digest(deb)
    document["binary"]["sha256"] = digest(binary)
    manifest.write_text(json.dumps(document))
