<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CI / PACKAGING

Two workflows. Both build on the pinned nightly; neither publishes a binding.

- **`ci.yml`** (push/PR): the gate above, the `loom` and `miri` lanes, upstream's
  stable/beta/Windows/macOS lanes (they call `cargo +<channel>` explicitly so the pin
  does not shadow them), and a `build-deb` matrix that cross-compiles
  `aarch64-unknown-linux-gnu` and `x86_64-unknown-linux-gnu` and packages each `.deb`
  so a packaging break is caught before any tag. The CI `.deb` job runs on
  `ubuntu-latest` on purpose; its artifacts are never shipped.
- **`release.yml`** (tag push `v*`): the full gate plus `loom` and `miri`, then
  `build-deb` inside **`debian:bookworm-slim`** for both arches. Each ELF's versioned
  imports are inspected and anything above **`GLIBC_2.36`** (Debian 12, the device
  image) fails the job. Never move the release build back onto the raw runner userspace.

Each build leg uploads one named root (`srtla-arm64-deb` or `srtla-amd64-deb`)
containing exactly `srtla_<version>_<arch>.deb`, `srtla_<arch>.deb.sha256`, and
`srtla_<arch>.manifest.json`. The leg emits the SHA-256 of its manifest as its own
job output, separate from the artifact transport. The release job rejects extra,
missing, duplicate or misplaced entries and verifies the manifest against that
independent output before trusting its claims.

The manifest binds the tag and peeled source commit to the Cargo version, package
control fields and exact executable payload. The build checks the ELF machine,
interpreter and GLIBC imports and records the transitive `DT_NEEDED` closure with
library hashes from Bookworm. At attachment the job reopens the Debian payload and
checks the ELF and graph against the independently bound manifest; it does not
resolve the libraries against the Ubuntu release runner.

The release job refuses an existing release or draft for the tag. After creation
it requires a finalized stable release, an exact inventory of six uploaded assets
with matching GitHub-reported SHA-256 digests across all pages, and a still-matching
peeled tag before the existing stable `apt-reindex` for `srtla`.
This is an as-of-dispatch guard, not an immutability or replay guarantee: APT
fetches by tag in a later run. A failed readback may leave a new release, but does
not dispatch; rerunning does not repair an existing release automatically.

PR CI checks real synthetic C ELF/DEB fixtures and passive readback inputs only.
These tests do not create a release or qualify Bookworm Rust artifacts or APT.

`ci/build-deb.sh` is the single source of truth for the package: **Package `srtla`**,
binary at `/usr/bin/srtla_send`, `Architecture` `arm64`/`amd64`, filename
**`srtla_<ver>_<arch>.deb`** (it re-runs the image pipeline's `*${ARCH}*.deb` fetch glob
as a self-test), `Conflicts`/`Replaces` on the retired transitional package name. The
version comes from `Cargo.toml` (**`4.2.0`**), follows upstream's semver line (not
CalVer), and a tag build must be `v<version>`; the script rejects a mismatch. It normalizes
the staged package tree to `u=rwX,go=rX`, so the modes inside the package are the same
under any caller umask that leaves the owner's own permissions (`022`, `027`, `077`), while
the output keeps the caller's; `scripts/release_version_contract_test.sh` builds under
`0077` and checks both. A umask that removes the owner's permissions (such as `0177`)
cannot stage the package at all: `mktemp -d` then creates a directory the script cannot
enter.

aarch64 cross-build: linker `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc`,
apt `gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross binutils-aarch64-linux-gnu pkg-config`,
`PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig`.

The binary uses the system allocator; mimalloc was dropped with upstream `adc1f4a`, and the
crate has no default features. `docs/notes/mimalloc-decision.md`.

