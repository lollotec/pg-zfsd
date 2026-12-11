#!/usr/bin/env bash
# Build release binaries and package them, with the systemd unit, sysusers snippet, example
# config and docs, as dist/pg-zfsd-<version>-<target>.tar.gz plus a .sha256 file next to it.
# The archive unpacks into one directory laid out for the install steps in README.md.
#
#   scripts/package-release.sh [version]
#
# version defaults to the workspace version in Cargo.toml. Prints the archive's path last.
set -euo pipefail
cd "$(dirname "$0")/.."

crate_version=$(cargo metadata --no-deps --format-version 1 --locked \
    | sed -n 's/.*"name":"pgzfsd","version":"\([^"]*\)".*/\1/p')
if [ -z "$crate_version" ]; then
    echo "cannot read the pgzfsd version from cargo metadata" >&2
    exit 1
fi
version=${1:-$crate_version}
target=$(rustc -vV | sed -n 's/^host: //p')
name="pg-zfsd-$version-$target"

cargo build --release --locked -p pgzfsd -p pgzfs

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
root="$stage/$name"
install -d "$root/bin" "$root/packaging" "$root/docs"
install -m 0755 target/release/pgzfsd target/release/pgzfs "$root/bin/"
install -m 0644 packaging/* "$root/packaging/"
install -m 0644 docs/*.md "$root/docs/"
install -m 0644 README.md LICENSE "$root/"

mkdir -p dist
archive="dist/$name.tar.gz"
# Reproducible-ish: fixed owner and order, mtime of the commit being packaged.
mtime=$(git log -1 --format=%ct 2>/dev/null || date +%s)
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$mtime" \
    -C "$stage" -cf - "$name" | gzip -n -9 >"$archive"
(cd dist && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$archive"
