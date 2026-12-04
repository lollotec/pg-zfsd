# pg-zfsd

A single-host Rust daemon that provisions, refreshes and destroys isolated PostgreSQL instances
from ZFS copy-on-write clones of the latest imported template database.

```
pg_dump file ──import──▶ templates/<id>@ready ──zfs clone──▶ instances/<name> ──▶ DATABASE_URL
```

**Status:** M1 of five milestones is done: ZFS abstraction with a directory-backed fake,
PostgreSQL process control, and the SQLite state layer. The daemon does not serve requests yet.
The architecture is described in [docs/DESIGN.md](docs/DESIGN.md); milestones are in §9.

## Layout

| Path | Purpose |
|---|---|
| `crates/pgzfsd` | the daemon (lib + bin) |
| `crates/pgzfs` | CLI client |
| `crates/pgzfs-types` | API request/response types shared by both |
| `packaging/` | systemd unit, example config |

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
