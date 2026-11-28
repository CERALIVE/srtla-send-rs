#!/usr/bin/env bash
set -euo pipefail
umask 022
export LC_ALL=C

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
version="$(awk -F\" '/^version = /{print $2; exit}' "$repo/Cargo.toml")"
revision=1234567890abcdef1234567890abcdef12345678
name="srtla_${version}_amd64.deb"
checksum=srtla_amd64.deb.sha256
compiler="${CC:-cc}"
arch_lib="$(dirname "$("$compiler" -print-file-name=libc.so.6)")"
loader_lib="$(dirname "$("$compiler" -print-file-name=ld-linux-x86-64.so.2)")"
library_dirs=("$arch_lib" "$loader_lib" /lib/x86_64-linux-gnu /usr/lib /lib64)

# A native executable with a genuinely indirect ELF dependency. The archive
# and published checksum are emitted by the same tools as the release job.
cd "$tmp"
"$compiler" -shared -nostdlib -fPIC -Wl,-soname,libfixture-leaf.so -x c - -o libfixture-leaf.so <<<'int leaf(void) { return 42; }'
"$compiler" -shared -nostdlib -fPIC -Wl,-soname,libfixture-root.so -x c - -L. -lfixture-leaf -o libfixture-root.so <<<'extern int leaf(void); int root(void) { return leaf(); }'
"$compiler" -x c - -L. -lfixture-root -Wl,-rpath-link,. -o srtla_send <<<'extern int root(void); int main(void) { return root() != 42; }'
GITHUB_REF_TYPE=tag GITHUB_REF_NAME="v$version" \
  bash "$repo/ci/build-deb.sh" amd64 "$tmp/srtla_send" "$tmp"
sha256sum "$name" > "$checksum"

required_glibc="$(objdump -T srtla_send | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1)"

manifest() {
  local arch="$1" binary="$2" dist="$3" source="$4"
  shift 4
  python3 "$repo/ci/release-artifact-manifest.py" \
    "$arch" "$binary" "$dist" "$source" "v$version" "$required_glibc" "$@"
}

manifest amd64 "$tmp/srtla_send" "$tmp" "$revision" "$tmp" "${library_dirs[@]}" > valid.json
python3 - "$revision" "$version" "$name" "$required_glibc" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

revision, version, deb, glibc = sys.argv[1:]
manifest = json.loads(Path("valid.json").read_text())
assert set(manifest) == {"schema_version", "source_revision", "release_tag", "binary", "deb", "runtime"}
assert manifest["schema_version"] == 1
assert manifest["source_revision"] == revision
assert manifest["release_tag"] == f"v{version}"
assert manifest["binary"] == {
    "file": "srtla_send",
    "version": version,
    "target": "x86_64-unknown-linux-gnu",
    "glibc_required": glibc,
    "sha256": hashlib.sha256(Path("srtla_send").read_bytes()).hexdigest(),
}
assert manifest["deb"] == {
    "file": deb,
    "sha256": hashlib.sha256(Path(deb).read_bytes()).hexdigest(),
}
runtime = manifest["runtime"]
assert runtime["interpreter"] == "ld-linux-x86-64.so.2"
libraries = {entry["soname"]: entry for entry in runtime["libraries"]}
assert {"libc.so.6", runtime["interpreter"]} <= libraries.keys()
assert libraries["libfixture-root.so"]["needed"] == ["libfixture-leaf.so"]
assert libraries["libfixture-leaf.so"]["sha256"] == hashlib.sha256(
    Path("libfixture-leaf.so").read_bytes()
).hexdigest()
assert all(set(item["needed"]) <= libraries.keys() for item in libraries.values())
PY
echo "release-artifact-contract: accepted exact native binary, package, checksum and runtime closure"

expect_rejection() {
  local reason="$1"
  shift
  if manifest "$@" > rejected.json 2> rejected.log \
      || [[ -s rejected.json ]] || ! grep -Fq -- "$reason" rejected.log; then
    echo "Expected rejection without a manifest: $reason" >&2
    cat rejected.log >&2
    exit 1
  fi
  printf 'release-artifact-contract: rejected %s\n' "$reason"
}

expect_rejection "full source commit SHA" amd64 "$tmp/srtla_send" "$tmp" short "$tmp" "${library_dirs[@]}"
expect_rejection "ELF architecture does not match target" arm64 "$tmp/srtla_send" "$tmp" "$revision" "$tmp" "${library_dirs[@]}"
mv libfixture-leaf.so hidden-leaf
expect_rejection "libfixture-leaf.so: runtime library missing" amd64 "$tmp/srtla_send" "$tmp" "$revision" "$tmp" "${library_dirs[@]}"
mv hidden-leaf libfixture-leaf.so

cp srtla_send other-binary
printf 'different executable bytes' >> other-binary
expect_rejection "installed binary differs from the build binary" amd64 "$tmp/other-binary" "$tmp" "$revision" "$tmp" "${library_dirs[@]}"
sha256sum other-binary > "$checksum"
expect_rejection "published checksum does not match the .deb" amd64 "$tmp/srtla_send" "$tmp" "$revision" "$tmp" "${library_dirs[@]}"

GITHUB_REF_TYPE=tag GITHUB_REF_NAME="v$version" \
  bash "$repo/ci/build-deb.sh" arm64 "$tmp/srtla_send" "$tmp"
mv "srtla_${version}_arm64.deb" "$name"
sha256sum "$name" > "$checksum"
expect_rejection "unexpected Debian package metadata" amd64 "$tmp/srtla_send" "$tmp" "$revision" "$tmp" "${library_dirs[@]}"
