# pg-zfsd — design

## Context

pg-zfsd is a single-host Rust daemon that:
- **imports** template databases from logical dumps,
- **provisions** isolated, ad-hoc PostgreSQL instances from the *latest* template within seconds, using ZFS copy-on-write clones,
- **refreshes** instances, either re-cloning from the latest template or resetting to the instance's own origin, chosen per call,
- **destroys** instances.

Typical consumers are Rails apps and CI jobs that want a fresh `DATABASE_URL`.

**Core decisions**
- Import is a logical dump restored with `pg_restore`.
- Each instance runs its own postmaster.
- Refresh mode is chosen per call: `latest` or `origin`.
- The interface is a JSON HTTP API, on a Unix socket plus optional TCP listeners (one or more addresses) with bearer-token auth, and a thin CLI.

**Defaults**
- PostgreSQL 18 or later, one major version per deployment (configurable; the config rejects `pg_major` below 18). Dumps made by older `pg_dump` versions can still be imported. Templates record their major version, and the daemon refuses to start an instance on mismatched binaries.
- TTLs are optional, with a configurable default.
- Multiple named templates (for example `myapp`, `billing`) are supported, each with its own "latest" pointer. Provisioning uses the default template name if none is given.

---

## 1. Process and privilege model

- `pg-zfsd` runs as **root** under systemd. ZFS create, clone, destroy and mount on Linux need `CAP_SYS_ADMIN`. `zfs allow` delegation does not cover mounting on Linux; verify this on the target OpenZFS version and document the result.
- Every Postgres process (`initdb`, `pg_ctl`, `postgres`, `pg_restore`) is spawned as the unprivileged `postgres` OS user. This uses `std::os::unix::process::CommandExt::uid/gid`, because Postgres refuses to run as root.
- Postmasters are started via `pg_ctl start -w`, so they detach from the daemon. The daemon tracks them by **polling** `postmaster.pid` and `/proc` (see *Liveness* below), never through a handle on the process. This gives one uniform code path for instances it started and instances it *adopts* after a daemon restart. A pidfd was considered and dropped: it would only notice exits sooner than the poll, adopted postmasters need the polling path anyway, and the supervisor's restart backoff makes the extra latency irrelevant. A failed connection is deliberately **not** taken as death: a server at `max_connections`, or briefly busy, refuses connections while perfectly alive, and restarting it would destroy the work in it.
- The systemd unit uses `KillMode=process`, so restarting or upgrading the daemon does not bounce every database.
- Child tools run with a cleared environment (so `PG*` variables can't redirect them), `LC_ALL=C`, null stdin, and kill-on-drop under a timeout. `pg_ctl start` always gets `-l <log>` and file (never pipe) stdio. `pg_ctl` calls `setsid()` and redirects the postmaster to the log, so the postmaster never holds the daemon's pipes.
- **Stopping** escalates `pg_ctl stop -m fast` → `-m immediate` → SIGKILL of the postmaster. It returns only once no server process is left in the data directory, because either kind of straggler makes a following `zfs destroy` fail with "dataset is busy":
  - `pg_ctl stop -w` returns when the pid file is removed, while the postmaster may still be exiting.
  - After a SIGKILL, children can outlive the postmaster. Each child calls `setsid()`, so process groups don't capture them, and a backend busy in a CPU-bound query doesn't notice postmaster death.

  Server processes are found by `/proc/<pid>/cwd` inside `pgdata` (every server process runs there) plus a `postgres` executable, or an unreadable one, which as root means the process is exiting but may still hold files. After a grace period the stragglers get SIGKILL.
- **`start`** stops any half-started server when `pg_ctl start` fails or times out, so an error always means "not running". **`prepare`** (the fix-up step) refuses to run while a postmaster is running, since it empties `run/`.
- **Liveness** (`running_pid`) trusts `postmaster.pid` only if its data-directory line names this `pgdata` (a clone carries the template's file), and `/proc/<pid>/cwd` is this `pgdata` too, which guards against PID reuse.
- **Leftover tools.** With `KillMode=process`, a daemon killed mid-import leaves `initdb` or `pg_restore` running. They work in the dataset root, outside `pgdata`, so the server sweep misses them. Before destroying an import's (or orphan's, or instance's) dataset, every process **of the OS user** whose cwd is inside the dataset is SIGKILLed (`kill_tools`); other users' processes, such as an administrator's shell, are never touched.

### Resource limits

With `[resources] enforcement = "systemd"`, each instance's server runs in its own transient systemd scope, so that no instance can take the host's memory, CPU or process slots from the others or from the daemon:

```
-.slice
├─ system.slice
│  └─ pgzfsd.service                      the daemon (and its short-lived tools)
└─ pgzfsd.slice                           shipped unit
   └─ pgzfsd-instances.slice              shipped unit; [resources.all_instances]
      └─ pgzfsd-instance-<name>.scope     one per instance; its effective limits
```

- **Placement.** `pg_ctl start` runs under `systemd-run --scope --unit=pgzfsd-instance-<name>.scope --slice=pgzfsd-instances.slice --uid=<os_user> --gid=… -p <limits> --`. In scope mode systemd-run registers its own PID in the new scope, switches uid and gid, and execs `pg_ctl`, so the postmaster and every backend are born inside the scope, with no window outside it. The daemon drops its supplementary groups before exec, since systemd-run keeps them. Nothing else changes: the daemon holds no handle on the postmaster, liveness is still `running_pid`, stops still go through `pg_ctl` and the cwd sweep, and the supervisor still owns restarts. Transient `.service` units were rejected because systemd's `Restart=` would compete with the supervisor and reconciliation; D-Bus `StartTransientUnit` with `PIDs=` because moving a spawned PID races its first fork and needs a D-Bus client; `Delegate=` on `pgzfsd.service` because instances would stay inside the service's cgroup.
- **Which limits.** An instance's *effective* limits are `[resources.instance]`, overlaid with `[resources.templates.<its template name>]`, overlaid with the instance's own. Its own limits are given at create (`resources` in the request, `pgzfs create --memory-max 2G …`) or changed later (`PUT /v1/instances/{name}/resources`, `pgzfs limits`), each at most `[resources.instance_max]`, and are stored on the instance row (`instances.resources`, JSON), so they survive restarts, refreshes and reboots. The config's defaults are read at each start, like `[instance_profile]`. A request that sets limits without enforcement, above a ceiling, or with effective limits the profile can't run under (too few tasks, `memory_max` under `shared_buffers` + 64M) fails with `invalid_resources`, before anything changes.
- **Scope settings.** The effective limits (`MemoryMax`, `MemoryHigh`, `MemorySwapMax`, `CPUQuota`, `CPUWeight`, `TasksMax`), `MemorySwapMax=0` unless configured, `OOMPolicy=continue` on systemd 253 and later (scopes ignore it before; the default, `stop`, would stop the whole instance at the first OOM kill), `KillSignal=SIGINT` and `TimeoutStopSec=<pg_stop_timeout_secs>` for host shutdown (SIGINT is a fast shutdown for the postmaster and a query cancel for backends), and `--collect`, so a failed scope is unloaded once empty and its name can be used again.
- **OOM.** After `pg_ctl start` returns, the daemon writes `-1000` to the postmaster's `oom_score_adj`, and `pg_ctl` runs with `PG_OOM_ADJUST_FILE=/proc/self/oom_score_adj` and `PG_OOM_ADJUST_VALUE=0`, so every child resets its own to 0, as the PostgreSQL docs recommend. `memory.oom.group` stays 0. An OOM kill in the scope therefore takes a backend; the postmaster terminates the other backends, reinitialises shared memory and recovers, all while `running_pid` sees it alive, so the supervisor has nothing to do. If the postmaster itself dies, the usual restart backoff and `max_restart_attempts` apply.
- **Live changes.** Changing an instance's own limits writes the row, then, if its server runs in its scope, applies all six limits with `systemctl set-property --runtime pgzfsd-instance-<name>.scope`, each unset one lifted (`infinity`, or empty for the CPU settings; swap stays 0) so a dropped limit stops applying. No restart, no dropped connections. Lowering `memory_max` below the scope's `memory.current` is refused unless `force`, since the kernel would reclaim and then OOM-kill backends to get there. The row is written first: if the daemon stops before the live change, or the change fails, the server's next start applies it, so the change needs no intent state of its own. An instance that isn't running, or runs unconfined, gets the new limits at its next start.
- **Usage.** An instance's `usage` in the API, and `pgzfs ls <name>`, is read from its scope's cgroup files under `/sys/fs/cgroup/pgzfsd.slice/pgzfsd-instances.slice/pgzfsd-instance-<name>.scope/` at each request: memory in use and its peak (`memory.current`, `memory.peak`), processes (`pids.current`), OOM kills and the times memory reached `memory_max` or went over `memory_high` (`memory.events`), and CPU time used and throttled by `cpu_quota` (`cpu.stat`). The counters count from the server's last start, since each start gets a new scope, and nothing is stored. Without a scope (enforcement `none`, a server that is down, or an unconfined one) there is no `usage`. The supervisor reads the OOM kill count on each pass and logs a warning, with the instance's `memory_max`, when it has gone up: Postgres recovers by itself, so the kill would otherwise go unnoticed. Its count is kept in memory; after a daemon restart the first look at an adopted server only takes the count.
- **Restarts and reboots.** Scopes live outside `pgzfsd.service`, so daemon restarts never touch them. Every start (provision, refresh, `restart`, a supervisor restart, the first start after a reboot) creates the scope from the current config and the instance's own limits; transient scopes don't survive a reboot and need not. A stop can leave the old scope loaded briefly, since systemd notices it emptied asynchronously: when systemd-run reports that the unit already exists, the start stops it (nothing of ours runs in it any more) and tries once more. Reconciliation reports an adopted server outside its scope (started while enforcement was `none`) as `unconfined`; `restart` confines it. Moving a running process tree into a new scope is not worth a D-Bus client for what is an upgrade one-off.
- **Host shutdown.** Scopes are stopped before shutdown, and are ordered after their slice, which the shipped units order after `zfs-mount.service`, so servers get their SIGINT while their datasets are still mounted. Without scopes, servers in `pgzfsd.service` are left to the final kill.
- **The slice.** `[resources.all_instances]` is applied to `pgzfsd-instances.slice` at startup with `systemctl set-property --runtime`, only for the limits that are set, so operators' drop-ins for the others stand.
- **Requirements.** The daemon is root, which is all `systemd-run` and `systemctl set-property` need. At startup (and in `--check-config`) it checks that systemd is PID 1, cgroup v2 has the `memory`, `cpu` and `pids` controllers, and systemd is 252 or later; otherwise it refuses to start rather than run instances unbounded. With `enforcement = "none"` (the default, and the setting for containers and hosts without systemd) servers start as before, without scopes, and no limit may be set.
- **Not limited.** IO: ZFS writes are issued by its own kernel threads and reads served mostly from the ARC, neither charged to the instance's cgroup, so `IOWeight` and `IO*BandwidthMax` would promise control they don't deliver; disk space is bounded by `refquota`. The ARC is not charged to the scope's memory either. Import servers and `pg_restore` still run in `pgzfsd.service`.

## 2. ZFS dataset layout

```
<pool>/pgzfsd                         compression=lz4 atime=off (recordsize configurable; set on the parent so children inherit)
<pool>/pgzfsd/templates/<template_id>   readonly=on once ready
    └─ @ready                         the snapshot every clone is taken from
<pool>/pgzfsd/instances/<instance>    zfs clone of templates/<tid>@ready; refquota=<per-instance quota>
<pool>/pgzfsd/staging                 uploaded dump files (planned; not created yet)
```

Inside each dataset's mountpoint:
- `pgdata/` holds the data directory (mode 0700, owned by `postgres`). It contains **both data and WAL** (no separate `pg_wal`), so a single snapshot is atomic.
- `run/` is the Unix socket directory, private to the instance.
- `conf/pg_hba.conf` and `conf/pg_ident.conf` are managed by the daemon and live outside `pgdata`. They are passed with `-c hba_file=… -c ident_file=…`, for import as well as instances.
  - The hba file contains `local all postgres peer map=pgzfsd`, `host <db> <app> <cidrs> scram-sha-256`, and nothing else.
  - The ident map is `pgzfsd root postgres` plus `pgzfsd postgres postgres`. This lets the root daemon connect as the `postgres` superuser over the private socket using `tokio-postgres`.
- `log/` holds `postgres.log`.

Everything an instance owns lives in its dataset, so `zfs destroy -r` removes all of it.

ZFS user properties tag every managed dataset: `pgzfsd:kind=template|instance`, `pgzfsd:id=<uuid>`, `pgzfsd:template=<name>`. Startup reconciliation uses these tags to find orphans.

**Talking to ZFS** (`CliZfs`). The daemon runs the `zfs` command line (from `PATH`), never libzfs. The points it relies on were checked against the OpenZFS sources (`cmd/zfs/zfs_main.c`, `lib/libzfs/libzfs_util.c`):
- Every command runs with `LC_ALL=C`, no stdin, and a 10-minute timeout, and is killed if its caller gives up. Failures are classified from the C-locale message: "dataset does not exist" becomes the typed `DatasetNotFound` (a no-op for destroy), "filesystem already mounted" is success for `mount`, and "busy" (a process still releasing the mount) makes `destroy` retry five times with a growing delay before failing.
- Datasets are listed with one `zfs get -H -p -r -t filesystem -o name,property,value,source mounted,mountpoint,pgzfsd:kind,pgzfsd:id,pgzfsd:template`. A tag counts only if its source is `local`: user properties are inherited, so a dataset someone creates below one of ours would otherwise carry our `pgzfsd:id` and be mistaken for it.
- `zfs create` and `zfs clone` do not reliably report a failed mount: current OpenZFS exits 0, and older versions exit 1 with "filesystem successfully created, but not mounted". Both count as created, and every user of a new dataset checks `mounted` first, with one `zfs mount` attempt, before writing anything into it. Writing into a bare mountpoint directory would hide the files under the real mount, or make it fail later.
- Destroys are always `destroy -r`, never `-R`: a template with clones must fail to destroy, never take the clones with it.
- The supervisor lists `instances/` once per pass rather than once per instance. It acts on that possibly stale listing only when the instance looks healthy, and looks again before treating one as lost or unmounted.

A contract test suite (`tests/zfs_contract.rs`) asserts these semantics for any backend. It runs against FakeZfs in every `cargo test`, and against CliZfs on a real pool (§10). That shared suite is what makes the fake-backed end-to-end tests evidence about real ZFS.

## 3. State and source of truth

- **SQLite** (`/var/lib/pgzfsd/state.db`, mode 0600, WAL mode) is the authoritative store for metadata and secrets. Instance passwords are kept there, never in ZFS properties, because `zfs get` is world-readable.
- Tables:
  - `templates(id, name, status{importing,ready,failed,gc}, pg_major, dataset, snapshot, created_at, error)`
  - Template status `gc` is the recorded intent while GC destroys a template's dataset; reconciliation finishes the destroy.
  - `template_heads(name PK, template_id)` is the "latest" pointer.
  - `instances(id, name UNIQUE, template_id, origin_template_id, status{provisioning,ready,refreshing,stopped,destroying,failed,lost}, desired{running,stopped}, port UNIQUE, password, pending_source, expires_at, created_at, resources)`; `resources` is the instance's own resource limits as JSON (§1, *Resource limits*).
  - `import_jobs(id, template_id, source, status, log_path, started_at, finished_at)`
- Every multi-step operation writes its intent (`status` plus `pending_source`) **before** touching ZFS or processes, so reconciliation can roll it forward or back after a crash.

## 4. Operations

All operations are idempotent and run under a per-instance async mutex (or per template name, for imports). A global semaphore caps concurrent provisions, and imports run one at a time by default.

Operations are **not cancel-safe**: if a `provision` or `destroy` future is dropped part-way, it stops at an await, releases its lock, and leaves a half-done row for reconciliation. The HTTP handlers therefore run each operation in a spawned task rather than in the request future, so a client disconnecting can't abort it.

### Import (async job)
1. Validate the name and canonicalize the dump path. In one transaction, insert the `templates` row (status `importing`) and its `import_jobs` row. The job then runs in the background, one import at a time overall and per template name; it logs to `state_dir/logs/import-<job>.log`.
2. `zfs create templates/<tid>` with tags, then the fix-up step (`conf/`, `run/`, `log/`).
3. **Read the dump's table of contents** (`pg_restore --list`, as the OS user). This fails fast on unreadable dumps, for example from a newer `pg_dump` or not readable by `postgres`. It also yields the extensions the dump creates (`EXTENSION - <name>` entries). If any is missing from `template_extensions`, the import fails: the operator decides which extensions run as superuser.
4. Run `initdb -D pgdata -U postgres --auth-local=peer --auth-host=scram-sha-256` with the configured `template_encoding` and `template_locale`.
5. Start Postgres with `listen_addresses=''` (socket only), using import-tuned `-c` flags: `fsync=off`, `wal_level=minimal`, `max_wal_senders=0`, `autovacuum=off`, a large `maintenance_work_mem`.
6. Create the app role and database (owned by the role).
7. Restore in **three passes**, each `pg_restore --no-owner --no-privileges --exit-on-error --use-list=<list>` from a subset of the TOC. The app role can't create untrusted extensions, nor run `COMMENT ON EXTENSION` on one the superuser created ("must be owner of extension"); a single restore as the app role would fail every dump that uses an extension.
   1. The dump's `SCHEMA` entries, as the app role (`--role=<app>`), so it owns them.
   2. The dump's `EXTENSION` entries, as superuser. They are rendered with `pg_restore --file=-`, and only the `CREATE EXTENSION ... WITH SCHEMA ...` statements are run, one per required extension. The rest of that script is session settings and, since recent minor releases, psql meta-commands (`\restrict`) a server can't execute. This keeps each extension in the schema the dump put it in, which pass 1 created. Allowed extensions the dump doesn't create are then created in the default schema.
   3. Everything else except comments on extensions, as the app role, with `-j import_jobs`.
   - **Any restore error fails the import.** The global `allow_restore_errors` setting drops `--exit-on-error`; the errors are then written to the job log.
   - **Known limitation:** objects that reference roles other than the app role (for example row-level security policies `TO some_role`, or grants, which `--no-privileges` drops anyway) fail to restore, since only the app role exists. `post_restore_sql` runs too late to create such roles.
8. Run the `post_restore_sql` files (for example anonymisation) as superuser in the app database. A failing hook fails the import.
9. `VACUUM (FREEZE, ANALYZE)` in the app database, `CHECKPOINT`, then `pg_ctl stop -m fast`. Freezing leaves every heap page hinted, all-visible and all-frozen, and resets each table's count of inserts since the last vacuum. Statistics survive the clean stop, so without it every clone would start owing an insert-driven autovacuum on every restored table. That autovacuum, or on PostgreSQL 19 a clone's first scan of each page (scans can now set the visibility map), would rewrite nearly every heap page and make the clone diverge from the snapshot. Before the vacuum, a synchronously committed WAL message flushes the WAL: the restore committed asynchronously, and until a commit record is flushed its tuples can't be hinted, so VACUUM would freeze their pages without marking them all-visible. The cost is one more pass over the heap at import, with little WAL under `wal_level=minimal`. `pg_controldata` must then report `shut down`: a **clean shutdown**, so clones need no crash recovery. The import's server log moves into the job log, so it isn't copied into every clone.
10. Take `zfs snapshot templates/<tid>@ready` and set `readonly=on`.
11. In one SQLite transaction, set status to `ready`, upsert `template_heads` and mark the job succeeded. This is the atomic flip of "latest".
12. On any failure: stop Postgres, append its log to the job log, `zfs destroy -r` the dataset, and mark the template and job `failed` with the error.

The source is a server-local path. It is **canonicalized** (symlinks and `..` resolved) before checking that it sits under the configured `import_dir`. The canonical path is passed to `pg_restore` as a file argument. Stdin is not an option, because `pg_restore -j` needs a regular file or directory, and directory-format (`-Fd`) dumps can't be streamed. `import_dir` must therefore be readable by `os_user` and writable only by trusted users, since the path is checked before it is used. Streaming HTTP upload is planned: uploads would land in the `staging` dataset and be restored from there.

### Provision (synchronous, seconds)
1. Check the request's own resource limits, if any (§1, *Resource limits*): a refused request creates nothing. Pick the name (or generate `<template>-<6 random chars>`, retrying on a collision or a held lock) and **take the instance lock before inserting the row**, so nothing can act on the row between its insert and the clone. Generate a password: 32 alphanumeric characters from a cryptographically secure RNG.
2. In one SQLite transaction: check `max_instances` and the name, resolve `template_heads[name]`, allocate a port, and insert an `instances` row (status `provisioning`, both `template_id` and `origin_template_id` set to the resolved template). Because the template reference is written in the same transaction that reads "latest", GC can never remove a template from under an in-flight provision.
   - The port is the lowest one in the range that is free in the database **and** not bound by another program on the host (probe-bound on IPv4 and IPv6). Otherwise one squatted port would make every later provision pick it and fail.
3. **Clear leftovers.** If a dataset already exists at `instances/<name>` and is tagged `pgzfsd:kind=instance` with a `pgzfsd:id` (set locally), it is a leftover, for example of a provision whose cleanup was cut short. No live instance can own it: the lock is held and the row just inserted is the only one of that name. So it is destroyed as an orphan would be (§5): its server and the OS user's tools in it are stopped, then `zfs destroy -r`. This happens whatever `orphan_policy` says, which governs only the startup sweep. A dataset without those tags (or tagged as something else) is not pgzfsd's: it is never touched, and the provision fails with `dataset_exists` (409).
   Then run `zfs clone -o refquota=… -o pgzfsd:… templates/<tid>@ready instances/<name>`.
4. **Fix-ups.** Remove any stale `postmaster.pid` and `postmaster.opts`, write `conf/pg_hba.conf` and `conf/pg_ident.conf`, create `run/` and `log/`, and empty `run/` of sockets and lock files carried over from the template.
5. Start Postgres with `pg_ctl start -w -o "-c port=… -c unix_socket_directories=<run> -c hba_file=<conf/pg_hba.conf> -c listen_addresses=<cfg> <instance profile settings>"`. Command-line settings override the template's `postgresql.conf`, so the template needs no per-instance config.
6. Connect through the socket as `postgres` (peer auth) and run `ALTER ROLE <app> PASSWORD '<verifier>'` with a SCRAM-SHA-256 verifier computed by the daemon, so the plaintext password never reaches the server or its logs.
7. Mark the instance `ready` and return `{name, port, database_url, template, expires_at}`.

**Idempotent by name.** If a name is given and an instance of that name already exists, provision returns it as it is (in whatever status, with its own template, port, password and expiry) and does nothing else; the API answers 200 instead of 201. The check is made under the instance lock, before the template is resolved or a provision slot taken, and a create that finds no instance keeps the lock until it has finished. So concurrent creates of one name provision it once: the others wait for that one to finish and return its instance, whatever their own template, TTL or place in the provision queue, and even when that instance took the last of `max_instances`. A retried create (say, after a client timeout) likewise gets the instance the first one made. If the first create fails and its row is deleted, the next waiter finds no instance and provisions it itself. If the row is kept as `failed`, the waiters return it as is. A generated name is always new: its lock is only ever tried, never waited for, because the create holds a provision slot by then and a named create may hold that name's lock while it waits for a slot.

On failure, steps 3–6 undo only what they created (stop the server, destroy the clone) and the row is deleted. If clearing a leftover or the clone itself fails, nothing more is destroyed: nothing of this attempt's exists yet. A provision killed while clearing a leftover leaves a `provisioning` row, which reconciliation undoes without touching the leftover (it is not tagged with the row's id) and then reports as an orphan; the next create of that name clears it. If undoing fails too (say the dataset is busy), the row is **kept** as `failed` with both errors, so `destroy` can retry the cleanup: deleting it would strand a dataset that no command could reach, and leave its name unusable.

### Refresh (`mode = latest | origin`)
1. Take the instance lock. Resolve the target template, `template_heads[name]` or `origin_template_id`, and **validate before anything is destroyed**: the target is `ready`, the binaries serve its major version, and its `@ready` snapshot exists. A rejected refresh changes nothing: the instance keeps running, its row untouched. Then set status `refreshing` and set `pending_source` to the target (this transaction re-checks that the target is `ready`, so it can't race GC). The clone is taken from that template's `@ready` snapshot.
2. Run `pg_ctl stop -m fast`, escalating to `-m immediate` after a timeout. Then `zfs destroy -r instances/<name>`.
3. Re-clone from the `pending_source` template's `@ready` snapshot and run the **same fix-ups and start sequence as provision**, keeping the same port, password and name, so the `DATABASE_URL` is unchanged.
4. Set both `template_id` and `origin_template_id` to `pending_source`, clear it, mark the instance `ready`, then trigger GC. In `latest` mode this makes the new template the origin; in `origin` mode `pending_source` already is the origin. Completing therefore needs only persisted state, so reconciliation can finish an interrupted refresh without knowing its mode.

Both refresh modes and provision share one `clone_and_start(source_snapshot)` routine. If a step after step 1 fails, the instance becomes `failed` with the error and `pending_source` is cleared; the next refresh (either mode) or a destroy recovers it. Refresh also recovers `failed` and `lost` instances.

**Datasets are matched by tag.** Every operation on an instance's dataset (start, stop, destroy, adopt) first lists it and checks that its `pgzfsd:id` is the row's. A dataset of the right name with another tag, or none, is somebody else's: it is never started, stopped or destroyed on the row's behalf, and the row counts as having no dataset.

**Mounting.** Starting an instance (provision, refresh, supervisor restart, reconciliation) requires its dataset to be mounted. An unmounted one gets one `zfs mount`; if it is still unmounted the start fails. Fix-ups are never written into a bare mountpoint directory: on some OpenZFS versions files there would block the real mount later.

### Restart
Applies the daemon's current `[instance_profile]`, listen addresses, HBA rules and `[resources.instance]` limits to an existing instance, keeping its data. Those are passed on the command line and written into `conf/` at every start (§4 Provision step 5), and nothing else ever reloads or restarts a running server: a daemon restart adopts servers as they are (§5), so a config change reaches only instances started after it.
1. Take the instance lock. **Validate before anything changes**: the instance is `ready`, `stopped` or `failed` (not mid-operation, and not `lost`) and has a mounted dataset of its own. A `failed` instance whose dataset is gone (say, after a failed refresh) is refused with `invalid_state`; refresh recovers it. A rejected restart changes nothing.
2. Record the intent: status `ready`, desired state `running`, error cleared, `restart_attempts` 0.
3. `pg_ctl stop -m fast` (escalating like destroy), then the start sequence the supervisor uses: stop leftovers, rewrite `conf/`, start with the current settings, set the app role's password. The port, password and URL are unchanged; connected clients are disconnected.
4. If the start fails (a setting the server rejects, say), the instance becomes `failed` with `restart failed: <reason>`, and the supervisor leaves it alone rather than retrying a bad config. Once the cause is fixed, a restart recovers it in place; so do refresh and destroy, as for any `failed` instance.

A restart needs no state of its own: interrupted after step 2, it leaves a `ready` instance that should be running, so reconciliation adopts its server if it is up or hands it to the supervisor, which starts it with the settings then in force (§5).

### Destroy
Take the lock, set status `destroying`, stop Postgres (fast, then immediate, then SIGKILL) and kill leftover tools, run `zfs destroy -r`, delete the row (which frees the port), then trigger GC. Works on rows in any state, including `provisioning` or `destroying` rows left by a crash. A dataset that is already gone counts as destroyed: the `Zfs` trait reports a missing dataset as a typed `DatasetNotFound` error, so this doesn't depend on any backend's message text.

### Template GC
A template is destroyed (`zfs destroy -r templates/<tid>`) when all of these hold:
- it is not a head,
- it is not among the `keep_previous` most recent ready templates for its name (default 1),
- no instance row references it as `template_id`, `origin_template_id` or `pending_source` (which covers a `latest` refresh still in flight),
- the cross-check `zfs get -Hp -o value clones templates/<tid>@ready` returns empty.

Because `origin` refresh needs it, an instance's origin template is kept for the instance's whole lifetime.

Each candidate goes through: the clones cross-check; then the intent (status `gc`), recorded in a write transaction that re-checks the template is not a head and referenced by no instance, so a refresh can't start using it in between; then `zfs destroy -r`; then the row is deleted. One GC pass runs at a time. A template left in `gc` by a crash is finished by the next pass. GC runs after every destroy, refresh and successful import, and at startup; its failures are logged, never returned to the operation that triggered it.

### TTL reaper
A background task (every `reap_interval_secs`) destroys instances past `expires_at`. `POST /extend` sets the expiry to *now + ttl*, also on an instance that had none; a ttl of 0 clears it, as at create. The reaper re-checks the expiry under the instance lock, which `extend` also takes, so an instance extended after the reaper listed it survives. An instance busy with another operation is skipped until the next pass.

## 5. Startup reconciliation

1. Load the config and open SQLite.
Reconciliation (`Daemon::recover`: reconcile, then a GC pass) runs once at startup, before anything is served, and returns a report of what it found and did.

2. List datasets under `<pool>/pgzfsd` with `zfs list -Hp -r -t filesystem -o name,mounted,mountpoint,pgzfsd:kind,pgzfsd:id,pgzfsd:template`. Rows are matched to datasets by name and `pgzfsd:id` (§4). Starting an instance whose dataset is not `mounted=yes` first tries `zfs mount` once; if it still isn't mounted, that start attempt fails (and after `max_restart_attempts` such attempts the instance is `failed`). Never write fix-ups into, or start Postgres on, a bare mountpoint directory. The systemd unit also declares `After=zfs-mount.service zfs.target` and `Requires=zfs-mount.service`.
3. Templates still `importing`: stop the import's server and leftover tools, destroy the dataset and mark them `failed` (interrupted). `failed` templates whose dataset is still there (its cleanup failed): destroy it. Templates in `gc`: the GC pass that follows finishes the destroy and deletes the row.
4. Instances, each under its lock:
   - `provisioning`: destroy the dataset and delete the row, since the client never got a response.
   - `refreshing`: redo the refresh from `pending_source` (validated as in §4 first; if it can't be redone, the instance becomes `failed`).
   - `destroying`: finish the destroy.
   - `ready` or `stopped` with no dataset of its own: mark `lost`. Only those states: a `failed` instance (say, after a failed refresh) legitimately has no dataset.
   - `failed` and `lost` are left alone.
5. Running postmasters: `running_pid` (§1). Live ones are adopted, untouched. With instance scopes (§1, *Resource limits*), one running outside `pgzfsd-instance-<name>.scope` (per `/proc/<pid>/cgroup`) is reported as `unconfined`. Instances whose desired state is `running` but which are not running (host reboots) are **handed to the supervisor**, which starts them on its first pass without a backoff and, if that fails, retries with backoff up to `max_restart_attempts` like any other restart. Reconciliation itself starts nothing, so the API comes up without waiting for every instance to start, and one failed start (a port briefly taken, a slow recovery) is retried instead of being final.
6. Tagged datasets with no DB row are orphans; datasets without tags (or with tags that don't fit their place) are *unmanaged*. Both are reported. With `orphan_policy = destroy`, orphans are destroyed (servers and tools in them stopped first), instances before templates, since an orphan instance may be a clone of an orphan template. Unmanaged datasets are never destroyed. And if state has **no rows at all**, nothing is destroyed whatever the policy: an empty state database more likely means a wrong `state_dir` than a pool full of orphans.

### Supervisor
7. A health loop (every `health_interval_secs`) checks each `ready` instance whose desired state is `running`. Liveness is polled through `running_pid` (§1), never a connection attempt. Instances whose lock is held (a refresh, say) are skipped, not waited for. A dead instance is restarted after a backoff of `restart_backoff_base_ms` doubling per attempt (capped at 60 s), counted in `restart_attempts`. Leftovers of the dead server (backends can outlive a killed postmaster) are stopped before the restart, so they can't block it or use up an attempt.
   - An instance that stays up for `restart_stable_secs` after a restart has its count reset.
   - After `max_restart_attempts` (default 5) failed attempts it becomes `failed`, with the tail of its log recorded. An `fsync=off` instance can be unrecoverable after power loss.
   - `refresh` (either mode) recovers a `failed` instance, because it re-clones the dataset. `restart` recovers one in place, keeping its data, if its dataset is still there (§4 Restart).
   - An OOM kill inside an instance's scope takes a backend, not the postmaster (§1, *Resource limits*), so the server stays alive and the supervisor only logs a warning (§1, *Usage*).
   - An instance whose dataset has disappeared becomes `lost`.
   - The count is persisted; the timing is in memory, so after a daemon restart the clocks start over.

Background loops (reaper and supervisor) stop between passes, never in the middle of one: operations are not cancel-safe (an aborted operation is what reconciliation exists for), so shutdown lets the current pass finish.

## 6. HTTP API (Unix socket, mode 0660, group `listen.unix_group`; optional TCP with bearer tokens)

```
POST   /v1/templates/{name}/imports   {source:{kind:"path",path}} → 202 {job_id, template_id}
GET    /v1/templates/{name}/imports                              → that name's import jobs, oldest first (no log)
GET    /v1/imports                                               → all import jobs, oldest first (no log)
GET    /v1/imports/{job_id}                                      → job: status, error, source, log tail
GET    /v1/templates[/{name}]                                    → templates: status, is_head, instance_refs, error
POST   /v1/instances   {template?, name?, ttl_secs?, resources?} → 201 instance (200 if `name` exists)
GET    /v1/instances[/{name}]                                    → instance(s)
POST   /v1/instances/{name}/refresh  {mode:"latest"|"origin"}    → 200 instance
POST   /v1/instances/{name}/restart                              → 200 instance (same dataset, current settings)
POST   /v1/instances/{name}/extend   {ttl_secs}                  → 200 instance (expires now + ttl; 0 = never)
PUT    /v1/instances/{name}/resources {resources, force?}        → 200 instance (its own limits replaced, applied live)
DELETE /v1/instances/{name}                                      → 204
GET    /healthz                                                  → {status, version} (never needs a token)
```

An instance is `{name, status, template_name, template_id, origin_template_id, port, database_url, expires_at, created_at, restart_attempts, error, resources, effective_resources, usage?}`. `resources` (in a create request too) is `{memory_max?, memory_high?, memory_swap_max?, cpu_quota?, cpu_weight?, tasks_max?}` in systemd's syntax: the instance's own limits, and in `effective_resources` the ones its server runs with (§1, *Resource limits*). `usage`, present only while the server runs in its scope, is `{memory_current, memory_peak?, tasks_current, oom_kills, memory_max_events, memory_high_events, cpu_usage_usec, cpu_throttled_periods, cpu_throttled_usec}`, counted from the server's last start. Errors are `{code, message}` with a stable `code`:

| Status | `code` |
|---|---|
| 400 | `bad_request` (malformed JSON, unknown field, bad path parameter), `invalid_name`, `import_path_outside_root`, `invalid_resources` (limits not enforced, malformed, above `[resources.instance_max]`, or unsuited to `[instance_profile]`) |
| 401 | `unauthorized` (TCP without a valid token) |
| 404 | `instance_not_found`, `no_template`, `job_not_found`, `not_found` (no such endpoint) |
| 409 | `instance_exists` (only if no free generated name was found), `dataset_exists` (an untagged dataset sits at the new instance's name), `invalid_state`, `pg_major_mismatch` |
| 413 | `payload_too_large` (bodies are capped at 64 KiB) |
| 422 | `dump_rejected` (missing or unreadable dump, extension not allowed, ...) |
| 503 | `ports_exhausted`, `instance_limit` |
| 500 | `internal` |

**Operations outlive requests.** Operations are not cancel-safe, so a handler never runs one inline: each runs in its own task and the handler awaits it. A client that disconnects mid-request (a CI job cancelled during `pgzfs create`) does not abort the provision; it completes, and the instance is listed (and expires by TTL if it had one). Imports are accepted with 202 and run in the background.

**Startup and shutdown.** The daemon takes an exclusive lock on `state_dir` before anything else: a second daemon on the same state would reconcile the first one's in-flight work as if it had crashed, so it exits with an error instead. It then reconciles, binds the listeners, starts the reaper and supervisor, and only then signals readiness (`sd_notify READY=1`; the unit is `Type=notify`). On SIGTERM it stops accepting connections, waits for in-flight requests and the operations they started, lets the background loops finish their current pass, removes its socket and exits. Postgres servers keep running (`KillMode=process`) and are adopted at the next start. Imports still running are cut off; the next start marks them failed and cleans up. If stopping takes longer than `TimeoutStopSec`, the SIGKILL is safe for the same reason.

**The socket** is created under a temporary name, given its group and mode, and renamed into place, so it is never reachable with looser permissions, and a stale socket from a previous run is replaced atomically. Without `listen.unix_group` it is mode 0600 (root only). An unknown group is a startup error.

**Input validation.**
- Instance names and template names must match `^[a-z][a-z0-9_-]{0,39}$`. Names appear only as ZFS dataset components, mountpoint directories, URL path segments and SQLite keys (never in SQL, connection URLs or socket file names), and every character in the set is valid and needs no quoting in all of them. The rule keeps dataset names valid and keeps socket paths (`<mountpoint>/run/.s.PGSQL.<port>`) under the roughly 107-byte `sun_path` limit.
- At startup, the daemon checks that the longest possible socket path fits under the configured mountpoint and refuses to start if it doesn't.

**Transport security.** Responses contain DB passwords. The TCP listeners (`listen.tcp`, one address or a list) are therefore off by default, share one router and token set, require at least one bearer token when enabled, and is documented for loopback (the example config uses `127.0.0.1`) or trusted networks only, or behind a TLS-terminating proxy. Native TLS (via `rustls`) is a later option. Tokens are configured as SHA-256 digests (`pgzfsd --hash-token` prints one), so the config file holds no usable secret; a presented token is hashed and compared against every digest in constant time. Request logs carry method, path, status and duration only, never headers or bodies.

**CLI.** `pgzfs` mirrors these endpoints: `import [--wait]`, `job`, `jobs [template]`, `templates`, `create`, `ls`, `refresh`, `restart`, `extend`, `limits`, `rm`, `health`, with `--json` for raw responses. For example, `pgzfs create --template myapp --ttl 4h --print-url` prints only the URL, convenient for `export DATABASE_URL=$(…)` in CI and Rails. It talks to the socket (`--socket`, `$PGZFS_SOCKET`) or to the TCP listener (`--url http://host:port`, `$PGZFS_URL`). The token comes only from `$PGZFS_TOKEN`, since command-line arguments are visible in `ps`. The client speaks plain HTTP: across untrusted networks, tunnel to the socket (e.g. `ssh -L`). Errors exit with status 1 and print `code (status): message`. `create` and `refresh` also exit with status 1 when the instance they return is not `ready` (a create of an existing name returns it in whatever status it is in, `failed` included): the instance is still printed, except with `--print-url`, which prints nothing, so `$(…)` never captures the URL of an instance that isn't serving. `restart` takes one or more names, or `--all` for every `ready` instance; it restarts them one at a time, carries on past a failure, and exits with status 1 naming each instance it could not restart. `create` and `limits <name>` take `--memory-max`, `--memory-high`, `--memory-swap-max`, `--cpu-quota`, `--cpu-weight` and `--tasks-max`; `limits` changes only the limits given, `--unset <key>` drops one, `--reset` drops all, and with none of these it shows the instance's own and effective limits.

## 7. Configuration (TOML, `/etc/pgzfsd/config.toml`)

Every key, its default and its validation are documented in [CONFIG.md](CONFIG.md); `packaging/config.example.toml` lists them all. Unknown keys are errors (except in the free maps `[instance_profile]` and `[pool_root_props]`), and values rendered into `pg_hba.conf` and `DATABASE_URL` (`app_role`, `app_database`, `hba_allowed_cidrs`) are validated at load. `[resources]` limits are checked against `[instance_profile]` (enough processes for its connections and workers, more memory than `shared_buffers`), and with `enforcement = "systemd"` the host is checked at startup (§1, *Resource limits*).

## 8. Code layout (Cargo workspace)

```
Cargo.toml                 workspace
crates/pgzfs-types/        serde request/response types shared by daemon and CLI
crates/pgzfsd/             daemon (lib + bin)
  src/main.rs              args, config, tracing; open (state-dir lock), recover, background loops,
                           bind, READY=1, serve until SIGTERM/SIGINT
  src/config.rs
  src/daemon.rs            Daemon context: config, backends, state, locks; operations are its methods
  src/zfs/{mod.rs,cli.rs,fake.rs}
                           trait Zfs { create, clone, snapshot, destroy, list, get/set props, mountpoint }
                           CliZfs runs `zfs -H -p` (§2, "Talking to ZFS"). FakeZfs copies directories under a temp root,
                           which enables end-to-end tests without ZFS. It keeps one flat directory
                           per dataset plus a JSON metadata file, stages copies and renames them
                           into place, and on open discards anything the metadata doesn't know,
                           so a crash leaves only states real ZFS could also be in.
                           The trait uses `impl Future` methods, so it is not dyn-compatible:
                           the backend is chosen at runtime through the `AnyZfs` enum, which
                           implements `Zfs` by delegating to the selected variant.
  src/pg/{binaries.rs,cluster.rs,runas.rs,settings.rs,sql.rs,toc.rs}
                           initdb, pg_ctl start/stop, readiness wait, pg_restore, run-as-user, version check,
                           SQL quoting, dump TOC parsing and filtering
  src/state/{mod.rs,migrations/}
                           SQLite access and schema migrations
  src/ops/{import.rs,provision.rs,refresh.rs,restart.rs,resources.rs,destroy.rs,gc.rs,reconcile.rs,reaper.rs,clone_start.rs}
  src/supervisor.rs        liveness polling, health loop, restart backoff, background loops
  src/ports.rs, src/locks.rs, src/names.rs, src/procfs.rs
  src/api/{mod.rs,handlers.rs,auth.rs}
                           axum routers (Unix: no auth; TCP: bearer auth), error mapping, socket
                           creation, graceful serve; handlers run operations in tracked tasks
  src/systemd.rs           sd_notify
  src/resources.rs         [resources] limits and their validation, instance scopes (systemd-run
                           arguments), host checks, the slice's limits, /proc/<pid>/cgroup
crates/pgzfs/              client library (hyper HTTP/1 over the Unix socket or TCP) and the CLI
                           (`cli::run`, a library function so tests drive the real commands)
packaging/pgzfsd.service   systemd unit (Type=notify, KillMode=process)
packaging/pgzfsd.slice, packaging/pgzfsd-instances.slice
                           slices for instance scopes, ordered after zfs-mount.service
packaging/pgzfsd.sysusers  the socket group
scripts/zfs-integration.sh real-ZFS test run on a throwaway file-backed pool
docs/DESIGN.md
```

**Crates.** In use: `tokio`, `tokio-util` (task tracking, cancellation), `axum` (API server), `hyper`, `hyper-util` and `http-body-util` (CLI client), `sha2` (token digests), `rusqlite` (with bundled SQLite), `tokio-postgres`, `postgres-protocol` (SCRAM verifiers), `nix`, `rand`, `serde`, `toml`, `clap`, `tracing`, `uuid`, `thiserror` and `anyhow`, with `tempfile` for tests.

| Purpose | Crate |
|---|---|
| Async runtime | `tokio` |
| HTTP API | `axum` (server), `hyper` + `hyper-util` (client) |
| SQLite | `rusqlite` |
| Postgres client | `tokio-postgres` |
| Serialization and config | `serde`, `toml` |
| CLI | `clap` |
| Logging | `tracing` |
| Signals | `nix` |
| Passwords and IDs | `rand`, `uuid` |
| Error handling | `thiserror`, `anyhow` |

The ZFS CLI is wrapped behind a trait in preference to libzfs bindings. The CLI's output is stable with `-H -p`, and the trait keeps everything testable.

## 9. Status

Everything in §1–§8 is implemented: import, provision, refresh in both modes, restart, destroy, template GC, the TTL reaper, startup reconciliation, the supervisor, the HTTP API with the `pgzfs` CLI, both ZFS backends and the systemd packaging. Instance scopes with limits per template and per instance, and their usage counters (§1, *Resource limits*), are implemented too. The verification in §10 passes on PostgreSQL 18 and 19, against FakeZfs and against real OpenZFS on Ubuntu 24.04.

Planned, not implemented:
- Streaming dump upload over HTTP into the `staging` dataset (§4, Import).
- Native TLS on the TCP listeners (§6, Transport security).
- Import servers and `pg_restore` in scopes of their own, then `KillMode=mixed` for `pgzfsd.service`.

## 10. Verification

- **Unit tests** (`cargo test`): port allocation; state transitions; GC eligibility rules; settings rendering; `CliZfs` argument construction, output parsing and error classification (with output and messages as OpenZFS prints them), and its process handling against a stub `zfs` (locale, timeout, busy retries, missing binary).
- **Backend contract** (`tests/zfs_contract.rs`, in every `cargo test`): what the daemon relies on from any `Zfs` backend (§2), run against FakeZfs, and against CliZfs in the real-ZFS run.
- **End-to-end tests without ZFS** (`cargo test -p pgzfsd --features e2e`, as root). They fail rather than skip without root or the binaries (and the resource-limit test without systemd as PID 1 and cgroup v2); `PGZFSD_TEST_PG_BIN` overrides the binary directory. Clusters run socket-only so tests never contend for TCP ports, and a drop guard stops them if an assertion fails. These use `FakeZfs` with real PostgreSQL binaries: version `PGZFSD_TEST_PG_MAJOR` (default 18) from `/usr/lib/postgresql/<version>/bin`. CI runs them on 18 and on the newest release, 19. Each test is a short sequence:
  1. Make a small `pg_dump -Fc` fixture.
  2. Import it, provision two instances, and connect with the returned URLs.
  3. Write different data to each and check that they are isolated.
  4. Refresh with `origin` and check that the data is reset; import a v2 template, refresh with `latest`, and check that it shows v2.
  5. Check that GC destroys v1 only after its last reference is gone, and not while ZFS still shows a clone of it.
  6. Kill the daemon in the middle of a provision, a refresh, a destroy, a GC and an import (with a leftover tool), restart it, and check that reconciliation rolls each forward or back. Crashes are simulated by aborting the operation at a pause injected into the ZFS wrapper and reopening the daemon from disk, with servers left running as `KillMode=process` leaves them.
  7. After a restart: running servers are adopted (same postmaster, same client connection), stopped ones handed to the supervisor (started on its first pass; unmountable ones end `failed`), missing datasets reported `lost`; orphans reported, and destroyed only under `orphan_policy = destroy` with a non-empty state.
  8. Kill a postmaster: the supervisor waits out the backoff, restarts it, resets the count once stable, and after `max_restart_attempts` failed starts marks it `failed` with the reason.
  9. Change `[instance_profile]` and restart the daemon: running servers keep their settings. `restart` applies the new ones with the data and URL kept; one killed between stop and start is started by the supervisor after reconciliation; one with a setting the server rejects ends `failed`, and a restart once the config is fixed recovers it.
  10. The API through the real CLI code: the whole lifecycle, every error code path, TCP token checks on two TCP listeners, socket permissions, and a client that disconnects mid-provision (the provision still completes; with operations run inline the test fails).
  11. New datasets that come up unmounted get one `zfs mount` before anything is written into them, or the import or provision fails and the dataset is destroyed. A supervisor pass lists datasets once.
  12. With `[resources] enforcement = "systemd"` (the test needs systemd as PID 1 and cgroup v2, as on the CI runners): a server started before enforcement is adopted as `unconfined`; new servers run in their scope, with their usage read from it, as `postgres` with no supplementary groups, with the configured cgroup limits and swap off, and the slice gets its limit; the postmaster's `oom_score_adj` is -1000 and a backend's 0; a backend allocating past `memory_max` is OOM-killed while the postmaster survives and the instance stays `ready` with its data, its usage counts the kill, and the supervisor reports it once; a daemon restart leaves the scope alone; restarts and supervisor restarts reuse the scope's name, and `restart` confines the unconfined server. A second test: limits from the template's defaults and the instance's own at create, a create above a ceiling refused with nothing made, live changes applied to the same server (dropped limits lifted, refused ones changing nothing), own limits kept through a supervisor restart and a refresh, and a changed template default reaching the server at its `restart`, not at a daemon restart.
  13. The `pgzfsd` binary with the fake backend: `READY=1` once serving, a second daemon on the same `state_dir` refused, SIGTERM exits cleanly and leaves databases running, and a restart adopts them.
- **Real-ZFS integration** (on a Linux host or VM with OpenZFS, as root, with PostgreSQL 18 or later and a `postgres` user). `scripts/zfs-integration.sh` creates a pool named `pgzt-<random>` on a sparse 8 GiB file, with `compression=lz4`. It runs the contract suite and the `e2e_ops`, `e2e_recovery` and `e2e_api` tests against it with CliZfs, then destroys that pool, and never one it did not create:

  ```bash
  sudo env "PATH=$PATH" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" scripts/zfs-integration.sh
  ```

  The tests select real ZFS through `PGZFSD_TEST_ZFS_PARENT=<pool>/<dataset>`, an existing dataset. Each test creates its own uniquely named dataset below it, refuses one that already exists, and destroys only that one. If the variable is set but the dataset is unusable, the tests fail rather than fall back to the fake. Fault injection (failed clones, destroys and mounts; pauses that simulate crashes) wraps either backend, so the same tests run on both. Afterwards, check by hand that clones are near-instant and nearly zero-size (`zfs list -o used,refer`). The `zfs-integration` GitHub Actions workflow (`.github/workflows/zfs-integration.yml`) runs the script on a hosted Ubuntu 24.04 runner, with Ubuntu's ZFS packages and kernel module, on PostgreSQL 18 and 19.
- **CI** (`.github/workflows/ci.yml`, every push and pull request): `cargo fmt --check`, clippy with `-D warnings` (with and without the `e2e` feature), the unit and contract tests unprivileged, and the end-to-end tests as root on PostgreSQL 18 (the oldest supported) and 19 (the newest release), with PostgreSQL installed by `scripts/install-postgres.sh` from apt.postgresql.org. The unit and end-to-end tests run on both x86_64 and aarch64 runners. Once those pass, it packages the release tarball natively for x86_64 and aarch64, and publishes both as a GitHub release for a `v*` tag.
- **Manual smoke test** via the CLI against a running daemon. Assuming the default unit setup, enable the service with:

  ```bash
  systemctl enable --now pgzfsd
  ```

  Then import, create, refresh and destroy with `pgzfs` commands, and connect with `psql "$(pgzfs create --print-url)"`.
