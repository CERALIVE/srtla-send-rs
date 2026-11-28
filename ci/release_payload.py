"""Shared sender ELF, Debian and release identity checks."""

from __future__ import annotations

import hashlib
import io
import re
import subprocess
import tarfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Final, TypeAlias

Json: TypeAlias = None | bool | int | float | str | list["Json"] | dict[str, "Json"]

TARGETS: Final = {
    "arm64": (183, "aarch64-unknown-linux-gnu", "/lib/ld-linux-aarch64.so.1"),
    "amd64": (62, "x86_64-unknown-linux-gnu", "/lib64/ld-linux-x86-64.so.2"),
}
ROOT: Final = Path(__file__).resolve().parents[1]


class ArtifactError(RuntimeError):
    """The artifact cannot be tied to the release inputs."""


@dataclass(frozen=True, slots=True)
class Elf:
    interpreter: str | None
    needed: tuple[str, ...]
    glibc: str | None


def command(*args: str) -> bytes:
    return subprocess.check_output(args, timeout=30)


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inspect_elf(path: Path, machine: int) -> Elf:
    with path.open("rb") as stream:
        header = stream.read(20)
    if (
        len(header) != 20
        or header[:6] != b"\x7fELF\x02\x01"
        or int.from_bytes(header[18:20], "little") != machine
    ):
        raise ArtifactError(f"{path}: ELF architecture does not match target")
    report = command(
        "readelf",
        "--wide",
        "--program-headers",
        "--dynamic",
        "--version-info",
        str(path),
    )
    if re.search(rb"\((?:RPATH|RUNPATH)\)", report):
        raise ArtifactError(f"{path}: ELF search path overrides release library dirs")
    interpreter = re.search(rb"\[Requesting program interpreter: ([^\]]+)\]", report)
    needed = re.findall(rb"\(NEEDED\).*Shared library: \[([^\]]+)\]", report)
    needs = report.partition(b"Version needs section")[2]
    glibc = re.findall(rb"\bName: GLIBC_([0-9]+(?:\.[0-9]+)+)\b", needs)
    newest = max(
        glibc, key=lambda value: tuple(map(int, value.split(b"."))), default=None
    )
    return Elf(
        None if interpreter is None else interpreter[1].decode(),
        tuple(name.decode() for name in needed),
        None if newest is None else newest.decode(),
    )


def deb_payload(deb: Path, arch: str, version: str) -> bytes:
    fields = {
        "Package": "srtla",
        "Version": version,
        "Architecture": arch,
        "Depends": "libc6",
        "Conflicts": "srtla-send-rs",
        "Replaces": "srtla-send-rs",
    }
    control = command("dpkg-deb", "-f", str(deb), *fields, "Provides").decode()
    if sorted(control.splitlines()) != sorted(f"{k}: {v}" for k, v in fields.items()):
        detail = control.strip()
        raise ArtifactError(f"{deb}: unexpected Debian package metadata: {detail}")
    archive = command("dpkg-deb", "--fsys-tarfile", str(deb))
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as payload:
        members = [
            member
            for member in payload.getmembers()
            if Path(member.name) == Path("usr/bin/srtla_send")
        ]
        if len(members) != 1:
            raise ArtifactError(f"{deb}: expected one /usr/bin/srtla_send")
        member = members[0]
        if not member.isfile() or (member.mode, member.uid, member.gid) != (
            0o755,
            0,
            0,
        ):
            raise ArtifactError(
                f"{deb}: invalid /usr/bin/srtla_send type or permissions"
            )
        stream = payload.extractfile(member)
        if stream is None:
            raise ArtifactError(f"{deb}: cannot read /usr/bin/srtla_send")
        with stream:
            return stream.read()


@dataclass(frozen=True, slots=True)
class Release:
    tag: str
    source: str
    version: str

    @classmethod
    def from_checkout(cls, tag: str, source: str) -> Release:
        if re.fullmatch(r"[0-9a-f]{40}", source) is None:
            raise ArtifactError("expected a full source commit SHA")
        with (ROOT / "Cargo.toml").open("rb") as cargo:
            version = tomllib.load(cargo)["package"]["version"]
        if (
            re.fullmatch(
                r"[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?(?:\+[A-Za-z0-9.-]+)?",
                version,
            )
            is None
            or tag != f"v{version}"
        ):
            raise ArtifactError("triggering tag must match Cargo.toml version")
        return cls(tag, source, version)

    def filenames(self, arch: str) -> tuple[str, str, str]:
        return (
            f"srtla_{self.version}_{arch}.deb",
            f"srtla_{arch}.deb.sha256",
            f"srtla_{arch}.manifest.json",
        )


def verify_executable(binary: Path, arch: str) -> Elf:
    machine, _, interpreter = TARGETS[arch]
    elf = inspect_elf(binary, machine)
    if elf.interpreter != interpreter:
        raise ArtifactError(f"{binary}: expected ELF interpreter {interpreter}")
    if elf.glibc is None or tuple(map(int, elf.glibc.split("."))) > (2, 36):
        raise ArtifactError(
            f"{binary}: missing GLIBC requirements or exceeds GLIBC_2.36"
        )
    return elf


def verify_checksum(deb: Path, checksum: Path) -> str:
    digest = sha256(deb)
    if checksum.read_bytes() != f"{digest}  {deb.name}\n".encode("ascii"):
        raise ArtifactError(f"{checksum}: published checksum does not match the .deb")
    return digest
