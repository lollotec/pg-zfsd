# pg-zfsd

A single-host Rust daemon that provisions, refreshes and destroys isolated PostgreSQL instances
from ZFS copy-on-write clones of the latest imported template database.

```
pg_dump file ──import──▶ templates/<id>@ready ──zfs clone──▶ instances/<name> ──▶ DATABASE_URL
```

**Status:** the daemon covers import, provision, refresh (`latest` and `origin`), restart, destroy, template GC, TTL
expiry, crash recovery and postmaster supervision, served over an HTTP API (Unix socket, optional
TCP on one or more addresses with bearer tokens) with the `pgzfs` CLI. Everything is tested end
to end against real PostgreSQL, both with a directory-backed ZFS stand-in and, in CI, on real OpenZFS
(Ubuntu 24.04's, on a file-backed pool). Run `scripts/zfs-integration.sh` on your own host too
before relying on it there: its OpenZFS version and kernel may differ.
The architecture is described in [docs/DESIGN.md](docs/DESIGN.md); what is planned but not yet built is in §9.
Configuration is described in [docs/CONFIG.md](docs/CONFIG.md).

## Layout

| Path | Purpose |
|---|---|
| `crates/pgzfsd` | the daemon (lib + bin) |
| `crates/pgzfs` | CLI client |
| `crates/pgzfs-types` | API request/response types shared by both |
| `packaging/` | systemd units, example config |
| `scripts/zfs-integration.sh` | runs the tests against real ZFS on a throwaway pool |
| `scripts/package-release.sh` | builds the release tarball into `dist/` |

## Installing

On a Linux host with OpenZFS, PostgreSQL 18 or later (one major version per daemon; packages from
[apt.postgresql.org](https://wiki.postgresql.org/wiki/Apt) on Debian and Ubuntu) and a `postgres` OS user:

```bash
cargo build --release
sudo install -m 0755 target/release/pgzfsd target/release/pgzfs /usr/local/bin/
sudo install -D -m 0644 packaging/pgzfsd.sysusers /usr/lib/sysusers.d/pgzfsd.conf
sudo systemd-sysusers
sudo install -D -m 0640 packaging/config.example.toml /etc/pgzfsd/config.toml
sudo install -m 0644 packaging/pgzfsd.service packaging/pgzfsd.slice packaging/pgzfsd-instances.slice /etc/systemd/system/
```

Or use a release tarball instead of building: each `v*` tag has a GitHub release with
`pg-zfsd-<version>-x86_64-unknown-linux-gnu.tar.gz` and
`pg-zfsd-<version>-aarch64-unknown-linux-gnu.tar.gz` (each built natively on Ubuntu 24.04 with
glibc 2.39; hosts with an older glibc may not run them), each with its `.sha256`. Unpack it and run the same commands from its directory, with
`bin/` in place of `target/release/`. `scripts/package-release.sh` builds the same tarball
locally, in `dist/`.

Edit `/etc/pgzfsd/config.toml`: at least `pool_root`, `pg_bin_dir`/`pg_major`, `import_dir` and
`advertise_host` (see [docs/CONFIG.md](docs/CONFIG.md) for every setting). Create the import
directory: members of `pgzfsd` put dumps there, and the `postgres` user must be able to read them.
Then check the config, start the daemon, and add users who may use the API to the `pgzfsd` group:

```bash
sudo install -d -m 2775 -g pgzfsd /srv/pgzfsd/imports
sudo pgzfsd --check-config
sudo systemctl daemon-reload
sudo systemctl enable --now pgzfsd
sudo usermod -aG pgzfsd "$USER"
```

The daemon runs as root (ZFS needs it) and runs PostgreSQL as `postgres`. Instance servers keep
running across daemon restarts and upgrades (the unit uses `KillMode=process`), and the daemon
adopts them when it starts again. `pgzfs rm` stops and destroys an instance.

## Usage

```bash
pgzfs import myapp myapp.dump --wait        # dump under the daemon's import_dir
pgzfs jobs                                  # import jobs and their ids; pgzfs job <id> for one
export DATABASE_URL=$(pgzfs create --ttl 4h --print-url)
pgzfs ls
pgzfs refresh <name> --mode origin          # back to the data it was created with
pgzfs refresh <name>                        # onto the newest template; same URL
pgzfs restart <name>...                     # restart in place with the current settings; data kept
pgzfs restart --all                         # every ready instance, one at a time
pgzfs limits <name> --memory-max 2G         # change its resource limits live (see below)
pgzfs rm <name>
```

Instance and template names start with a lowercase letter, followed by up to 39 lowercase
letters, digits, underscores or dashes (`^[a-z][a-z0-9_-]{0,39}$`).

`pgzfs create --name <name>` is idempotent: if the instance exists it is returned as is, and
concurrent creates of one name provision it once and all wait for it. A leftover dataset at that
name with no instance behind it (tagged by pgzfsd) is destroyed and the create goes on; an
untagged dataset is never touched, and the create fails with `dataset_exists`. `create` and `refresh` exit
non-zero unless the instance is `ready`; `--print-url` then prints nothing.

Instance settings (`[instance_profile]`, `instance_listen_addresses`, `hba_allowed_cidrs`) are
applied when a server starts. Restarting the daemon re-reads the config but leaves running
servers as they are, so a change reaches new instances at once and existing ones at their next
start: run `pgzfs restart <name>` (or `--all`) to apply it now. Connected clients are
disconnected. A restart also recovers a `failed` instance whose data is still there.

To stop one instance from taking the host's memory, CPU or process slots, set
`[resources] enforcement = "systemd"` and limits in `[resources.instance]` (and optionally
`[resources.all_instances]` for all of them together). Each server then runs in its own systemd
scope, `pgzfsd-instance-<name>.scope` in `pgzfsd-instances.slice`, so `systemd-cgls` and
`systemctl status pgzfsd-instance-<name>.scope` show it. Hitting the memory limit kills one
backend, after which Postgres restarts its backends in place; the instance stays up. The
config's limits apply at each start, like instance settings: `pgzfs restart` applies a change to
running instances. `[resources.templates.<name>]` sets defaults per template, and an instance can
have its own, up to `[resources.instance_max]`:

```bash
pgzfs create --name big --memory-max 4G --cpu-quota 400%
pgzfs limits big --memory-max 6G            # applied to the running server, no restart
pgzfs limits big                            # its own and effective limits
pgzfs ls big                                # also its memory, processes, CPU and OOM kills
```

The daemon logs a warning when a backend is OOM-killed, since Postgres recovers without a trace
in the instance's status.

See [docs/CONFIG.md](docs/CONFIG.md#resource-limits).

Users in the socket's group (`listen.unix_group`) may use the API. Configuration is described in
[docs/CONFIG.md](docs/CONFIG.md); see also `packaging/pgzfsd.service`, the two `.slice` units and `packaging/pgzfsd.sysusers`.

## Development

```bash
cargo test
```

End-to-end tests run real PostgreSQL (version `PGZFSD_TEST_PG_MAJOR`, default 18, from
`/usr/lib/postgresql/<version>/bin`; override the directory with `PGZFSD_TEST_PG_BIN`) with the directory-backed `FakeZfs` backend. They must run as root, and
the OS must have a `postgres` user:

```bash
cargo test -p pgzfsd --features e2e
```

The ZFS backend contract suite (`tests/zfs_contract.rs`) runs against the fake in every
`cargo test`. On a host with OpenZFS, this runs it and the end-to-end tests against real ZFS,
on a file-backed pool it creates and destroys (DESIGN.md §10):

```bash
sudo env "PATH=$PATH" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" scripts/zfs-integration.sh
```

GitHub Actions runs two workflows. `ci` checks formatting (`cargo fmt`), runs clippy with
warnings as errors, and runs the unit tests and the end-to-end tests on PostgreSQL 18 and 19, on x86_64 and
aarch64, for every push and pull request; once those pass, it packages the release tarballs for
x86_64 and aarch64 (workflow artifacts on every run, and a GitHub release for a `v*` tag, which must match the version in
`Cargo.toml`). `zfs-integration` runs the real-ZFS script on both versions for
changes to the code. To install a PostgreSQL version the way CI does (Debian or Ubuntu):

```bash
sudo scripts/install-postgres.sh 18
```

## License

MIT; see [LICENSE](LICENSE).
