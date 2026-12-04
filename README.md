# pg-zfsd

A single-host Rust daemon that provisions, refreshes and destroys isolated PostgreSQL instances
from ZFS copy-on-write clones of the latest imported template database.

```
pg_dump file ──import──▶ templates/<id>@ready ──zfs clone──▶ instances/<name> ──▶ DATABASE_URL
```

**Status:** M1–M4 of five milestones are done: import, provision, refresh (`latest` and
`origin`), destroy, template GC, TTL expiry, crash recovery and postmaster supervision, served
over an HTTP API (Unix socket, optional TCP with bearer tokens) with the `pgzfs` CLI. Everything
is tested end to end against real PostgreSQL with a directory-backed ZFS stand-in. The real `zfs`
backend is M5, so nothing has run on real ZFS yet.
The architecture is described in [docs/DESIGN.md](docs/DESIGN.md); milestones are in §9.

## Layout

| Path | Purpose |
|---|---|
| `crates/pgzfsd` | the daemon (lib + bin) |
| `crates/pgzfs` | CLI client |
| `crates/pgzfs-types` | API request/response types shared by both |
| `packaging/` | systemd unit, example config |

## Usage

```bash
pgzfs import myapp myapp.dump --wait        # dump under the daemon's import_dir
export DATABASE_URL=$(pgzfs create --ttl 4h --print-url)
pgzfs ls
pgzfs refresh <name> --mode origin          # back to the data it was created with
pgzfs refresh <name>                        # onto the newest template; same URL
pgzfs rm <name>
```

Users in the socket's group (`listen.unix_group`) may use the API. See
`packaging/config.example.toml`, `packaging/pgzfsd.service` and `packaging/pgzfsd.sysusers`.

## Development

```bash
cargo test
```

End-to-end tests run real PostgreSQL (default `/usr/lib/postgresql/16/bin`, override with
`PGZFSD_TEST_PG_BIN`) with the directory-backed `FakeZfs` backend. They must run as root, and
the OS must have a `postgres` user:

```bash
cargo test -p pgzfsd --features e2e
```

Real-ZFS integration tests need a host with OpenZFS (DESIGN.md §10).
