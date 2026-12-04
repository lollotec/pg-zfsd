# pg-zfsd

A single-host Rust daemon that provisions, refreshes and destroys isolated PostgreSQL instances
from ZFS copy-on-write clones of the latest imported template database.

```
pg_dump file ──import──▶ templates/<id>@ready ──zfs clone──▶ instances/<name> ──▶ DATABASE_URL
```

**Status:** design and scaffold. The architecture is described in [docs/DESIGN.md](docs/DESIGN.md);
implementation proceeds through milestones M1–M5 (§9).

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

End-to-end tests (from M2) run as root against real PostgreSQL binaries with the directory-backed
`FakeZfs` backend; real-ZFS integration tests need a host with OpenZFS (DESIGN.md §10).
