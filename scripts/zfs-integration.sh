#!/usr/bin/env bash
# Run the ZFS backend contract suite and the end-to-end tests against real ZFS (CliZfs), on a
# throwaway file-backed pool. Needs root, OpenZFS (the kernel module plus zfs and zpool), an OS
# user named postgres, and PostgreSQL 18 or later (PGZFSD_TEST_PG_MAJOR, default 18; or point
# PGZFSD_TEST_PG_BIN at the binaries).
#
#   sudo env "PATH=$PATH" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" scripts/zfs-integration.sh [cargo test args]
#
# (RUSTUP_HOME lets root use a rustup toolchain installed for your user.) It builds into
# $CARGO_TARGET_DIR (default /var/tmp/pgzfsd-zfs-target), so no root-owned files end up in the
# checkout. It creates a pool named pgzt-<random> on a sparse 8 GiB file under /var/tmp, and on
# exit destroys that pool (only that one: never one it did not create) and removes the file.
set -euo pipefail

if [ "$(id -u)" != 0 ]; then
    echo "run as root (the daemon's ZFS and Postgres handling needs it)" >&2
    exit 1
fi
for tool in zfs zpool cargo; do
    command -v "$tool" >/dev/null || { echo "$tool not found in PATH" >&2; exit 1; }
done
if [ ! -e /dev/zfs ]; then
    echo "/dev/zfs is missing: is the zfs kernel module loaded? (modprobe zfs)" >&2
    exit 1
fi

# Short: Unix socket paths below the pool's mountpoint are length-limited.
pool="pgzt-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"
if zpool list -H "$pool" >/dev/null 2>&1; then
    echo "a pool named $pool already exists; refusing to touch it" >&2
    exit 1
fi
img="$(mktemp /var/tmp/pgzfsd-test.XXXXXX.img)"
created=""
cleanup() {
    if [ -n "$created" ]; then
        zpool destroy -f "$pool" || echo "warning: zpool destroy $pool failed; destroy it by hand" >&2
    fi
    rm -f "$img"
}
trap cleanup EXIT

truncate -s 8G "$img"
zpool create -m "/$pool" -O compression=lz4 -O atime=off "$pool" "$img"
created=1
chmod 755 "/$pool"
zfs create "$pool/e2e"
echo "test pool: $pool (on $img)"

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/var/tmp/pgzfsd-zfs-target}"
PGZFSD_TEST_ZFS_PARENT="$pool/e2e" cargo test -p pgzfsd --features e2e \
    --test zfs_contract --test e2e_ops --test e2e_recovery --test e2e_api "$@"
