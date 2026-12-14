# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

pg-zfsd is a single-host Rust daemon (`pgzfsd`, runs as root) that imports PostgreSQL dumps into
ZFS template datasets and provisions, refreshes and destroys per-instance postmasters from ZFS
clones of them, served over a JSON HTTP API with a thin CLI (`pgzfs`). `docs/DESIGN.md` is the
authoritative design (section numbers below refer to it); `docs/CONFIG.md` documents every config key.

## Toolchain and commands

With rustup, `rust-toolchain.toml` selects the pinned toolchain automatically, and the e2e tests
expect PostgreSQL in `/usr/lib/postgresql/<major>/bin` (Debian/Ubuntu: `sudo scripts/install-postgres.sh 18`).
Alternatively, use the Nix flake. Its dev shell provides the same toolchain,
PostgreSQL 18 and `gh`, and sets `PGZFSD_TEST_PG_BIN`:

```bash
nix develop                     # or: nix develop -c <cmd>
nix build                       # package; runs the unit and contract tests (not e2e)
```

The local part of the CI gate (`.github/workflows/ci.yml`). CI also runs the e2e tests on
PostgreSQL 18 and 19, and runs the real-ZFS suite (`zfs-integration.yml`) for changes under `crates/**`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --features pgzfsd/e2e --locked -- -D warnings
cargo test --workspace --locked
```

Clippy runs twice because the e2e test files are `#![cfg(feature = "e2e")]` and are otherwise not compiled.

Single tests:

```bash
cargo test -p pgzfsd --lib ports::                 # unit tests (in-module #[cfg(test)]) by path filter
cargo test -p pgzfsd --test zfs_contract           # backend contract suite (one test, FakeZfs)
cargo test -p pgzfs --lib                          # CLI client crate
```

End-to-end tests (`crates/pgzfsd/tests/e2e_{cluster,ops,recovery,api}.rs`) need `--features e2e`,
root, real PostgreSQL binaries and a `postgres` OS user; `instances_run_in_scopes_with_limits` and
`limits_per_template_and_instance_change_live` also need systemd as PID 1 with cgroup v2 (true on the CI runners, not in most containers). They
**fail rather than skip** when any of these is missing. Binaries come from `PGZFSD_TEST_PG_BIN`, or `/usr/lib/postgresql/$PGZFSD_TEST_PG_MAJOR/bin`
(default major 18). Under sudo, pass the environment through, as CI does:

```bash
sudo env "PATH=$PATH" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" "CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}" \
  cargo test -p pgzfsd --features e2e --test e2e_ops import_provision_destroy_lifecycle
# In the Nix dev shell, use: sudo env "PATH=$PATH" "PGZFSD_TEST_PG_BIN=$PGZFSD_TEST_PG_BIN" cargo test ...
```

Don't pass an empty `PGZFSD_TEST_PG_BIN`: an empty value is used as the directory instead of falling back to the default.

`PGZFSD_TEST_ZFS_PARENT=<pool>/<dataset>` switches the e2e and contract tests from FakeZfs to real
ZFS. `scripts/zfs-integration.sh` (root, OpenZFS host) creates a throwaway file-backed pool and runs
them against it (§10). `scripts/package-release.sh <version>` builds the release tarball into `dist/`.

Formatting: `rustfmt.toml` uses `max_width = 120` and `use_small_heuristics = "Max"`.

## Architecture

Workspace crates: `pgzfs-types` (serde API types shared by both sides), `pgzfsd` (daemon, lib + bin),
`pgzfs` (hyper client library + CLI; `cli::run` is a library function so e2e tests drive the real CLI).

In `crates/pgzfsd/src`:
- `daemon.rs`: the `Daemon` context (config, ZFS backend, SQLite state, locks). Every operation in
  `ops/` (import, provision, refresh, destroy, gc, reconcile, reaper) is a method on it. Provision
  and both refresh modes share `ops/clone_start.rs`.
- `zfs/`: the `Zfs` trait uses `impl Future` methods, so it is not dyn-compatible. The backend is
  picked at runtime via the `AnyZfs` enum: `CliZfs` (shells out to `zfs -H -p`, classifies errors
  from C-locale messages) or `FakeZfs` (directory copies; also selectable in config as
  `[zfs] backend = "fake"` to run the binaries without ZFS).
- `pg/`: initdb, `pg_ctl` start/stop escalation, liveness via `postmaster.pid` + `/proc`,
  run-as-`postgres`, settings rendering, SQL quoting, `pg_restore --list` TOC filtering.
- `state/`: SQLite (rusqlite, WAL), migrations in `state/migrations/` applied via `user_version`.
- `resources.rs`: `[resources]` limits; with `enforcement = "systemd"`, `Cluster::start_in` runs
  `pg_ctl` under `systemd-run --scope` so each postmaster is born in `pgzfsd-instance-<name>.scope`.
- `supervisor.rs`: health loop and restart backoff; `api/`: axum routers (Unix socket with no auth, TCP with bearer tokens).

Invariants that span files. Don't break them:
- **Intent before action.** Every multi-step operation records its intent in SQLite (`status`,
  `pending_source`) before touching ZFS or processes. `ops/reconcile.rs` rolls interrupted work
  forward or back at startup (§3, §5). A new operation or state needs a matching reconcile path
  and an `e2e_recovery` test.
- **Operations are not cancel-safe.** API handlers run each one in a tracked spawned task, never
  inline in the request future. Background loops stop only between passes.
- **Datasets are matched by their `pgzfsd:id` tag**, not just by name. A tag counts only when its
  source is `local`. Destroys are `destroy -r`, never `-R`.
- **Backend contract.** Any ZFS behaviour the daemon relies on must be asserted in
  `tests/zfs_contract.rs` and hold for both `CliZfs` and `FakeZfs`. That is what makes the
  fake-backed e2e tests evidence about real ZFS.
- Postgres processes always run as the `postgres` OS user with a cleared environment and `LC_ALL=C`.
  The daemon never holds a handle on a postmaster.
- Test fault injection (`FlakyZfs`/`Faults` in `tests/common/`) wraps either backend. Crashes are
  simulated by pausing inside a ZFS call, aborting, and reopening the daemon from disk.

## Keeping docs in step

The docs are detailed and kept accurate. Update them in the same change:
- A config key touches `config.rs` (unknown keys are errors), `docs/CONFIG.md` and
  `packaging/config.example.toml`, which lists every key.
- An API change or new error code touches `pgzfs-types`, `api/handlers.rs`, the CLI and the
  endpoint/error tables in DESIGN.md §6.
- Behaviour changes go in the matching DESIGN.md section; user-facing ones go in the README too.

## Version control

This is a colocated jj repository (`.jj/` plus `.git/`) with a GitHub remote (`lollotec/pg-zfsd`); use `jj`.
Changes land as pull requests to `main`; `v*` tags must match the workspace version in `Cargo.toml`.
Commit messages are plain imperative sentences, optionally with a prefix such as `CI:` or
`flake.nix:` (see `git log`).
