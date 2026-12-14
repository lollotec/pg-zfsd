#!/usr/bin/env bash
# Install PostgreSQL <major> (18 or later) from apt.postgresql.org on Debian or Ubuntu, for CI
# and test hosts. Run as root. No default cluster is created: the tests run their own.
#
#   sudo scripts/install-postgres.sh 18
set -euo pipefail
if [ -n "${GITHUB_ACTIONS:-}" ]; then
    trap 'echo "::error title=install-postgres.sh::line $LINENO: \`$BASH_COMMAND\` failed"' ERR
fi

major=${1:?usage: install-postgres.sh <major version, 18 or later>}
if [ "$major" -lt 18 ]; then
    echo "pg-zfsd supports PostgreSQL 18 or later, not $major" >&2
    exit 1
fi

export DEBIAN_FRONTEND=noninteractive
if [ -n "${GITHUB_ACTIONS:-}" ]; then
    # GitHub's runner images ship apt sources for packages.microsoft.com, which we don't use.
    # That repository intermittently answers 403, which makes apt-get update exit 100 and fails
    # the job, so turn those sources off. apt ignores files with a .disabled suffix.
    grep -lsr 'packages\.microsoft\.com' /etc/apt/sources.list.d/ | while read -r f; do
        echo "disabling apt source $f"
        mv "$f" "$f.disabled"
    done || true
fi
apt-get update -q
apt-get install -y -q postgresql-common
/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y
conf=/etc/postgresql-common/createcluster.conf
if grep -qE '^\s*#?\s*create_main_cluster' "$conf"; then
    sed -i -E 's/^\s*#?\s*create_main_cluster.*/create_main_cluster = false/' "$conf"
else
    echo 'create_main_cluster = false' >> "$conf"
fi
apt-get install -y -q "postgresql-$major"
id postgres
version=$("/usr/lib/postgresql/$major/bin/postgres" --version)
echo "$version"
if [ -n "${GITHUB_ACTIONS:-}" ]; then
    echo "::notice title=PostgreSQL::$version"
fi
