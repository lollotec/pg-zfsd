# pg-zfsd configuration

The daemon reads one TOML file, `/etc/pgzfsd/config.toml` by default (`pgzfsd --config <path>`
to use another). [`packaging/config.example.toml`](../packaging/config.example.toml) lists every
key with its default and is the starting point for a new install:

```bash
sudo install -D -m 0640 packaging/config.example.toml /etc/pgzfsd/config.toml
```

At least set `pool_root`, `pg_bin_dir`/`pg_major`, `import_dir` and `advertise_host`, then check
the file:

```bash
sudo pgzfsd --check-config
```

`--check-config` parses and validates the file (the checks under [Validation](#validation)) and
exits. Checks that need the host, such as whether `import_dir` is readable by `os_user` or
whether `listen.unix_group` exists, run when the daemon starts.

## File format

- Unknown keys are errors in every table except `[instance_profile]` and `[pool_root_props]`,
  which are free maps of Postgres settings and ZFS properties.
- TOML puts every key after a `[table]` header into that table, so top-level keys must come before
  the first table. The example lists every top-level key, commented or not, before its first
  table, so uncommenting a setting where it stands puts it in the right place. A unit test
  uncomments every setting in place and checks each takes effect.

## Networking: the API and the databases are separate

Two separate things accept connections on a pg-zfsd host:

1. **The pg-zfsd API.** The `pgzfs` CLI and other clients use it to provision, refresh and
   destroy instances. It is configured by `[listen]` and `[auth]`.
2. **The Postgres instances.** There is one per provisioned database, each on its own port from
   `[port_range]`. They are configured by `advertise_host`, `instance_listen_addresses` and
   `hba_allowed_cidrs`.

Neither set of settings affects the other. The API can stay on a Unix socket while the databases
are reachable over the network, or the other way round.

`advertise_host` is not bound to anything. It is only the host name written into the
`DATABASE_URL` the API returns:

```
postgres://<app_role>:<password>@<advertise_host>:<port>/<app_database>
```

(IPv6 addresses are bracketed.) Set it to the name or address your database clients use to reach
this machine. It must agree with `instance_listen_addresses` and `hba_allowed_cidrs`, or clients
get a URL they cannot connect to. For database clients on other machines, with the API kept local:

```toml
advertise_host = "db-host.internal"     # what clients are told to connect to
instance_listen_addresses = "*"         # Postgres binds on all interfaces
hba_allowed_cidrs = ["10.0.0.0/8"]      # and accepts the app role from these networks

[listen]
unix = "/run/pgzfsd/api.sock"
unix_group = "pgzfsd"
tcp = "127.0.0.1:7432"                  # management API: loopback only

[auth]
token_sha256 = ["<64 hex characters>"]
```

Each instance's `pg_hba.conf` allows the superuser over the instance's private Unix socket (peer
authentication) and `app_role` over TCP from `hba_allowed_cidrs` (SCRAM password), and nothing
else. So `instance_listen_addresses = ""` (Unix socket only) leaves instances unusable through
`DATABASE_URL`.

## Reference

Required keys have no default. Keys marked *optional* have no default and are off when omitted.

### Host and binaries

| Key | Default | Purpose |
|---|---|---|
| `pool_root` | required | Parent ZFS dataset, e.g. `tank/pgzfsd`, on an existing pool. Created if missing, with `pool_root_props`; `templates` and `instances` datasets are created below it |
| `state_dir` | `/var/lib/pgzfsd` | State database (`state.db`) and logs; made root-only (0700). The daemon locks it at startup, so a second daemon on the same state exits with an error |
| `pg_bin_dir` | required | Directory holding the PostgreSQL binaries (`initdb`, `pg_ctl`, `pg_restore`, …) |
| `pg_major` | required | Major version of the binaries in `pg_bin_dir`; 18 or later. Dumps made by older `pg_dump` versions can still be imported |
| `os_user` | `postgres` | OS user Postgres runs as |

### Instance networking

| Key | Default | Purpose |
|---|---|---|
| `advertise_host` | required | Host name put in `DATABASE_URL`. Not bound to anything: see [Networking](#networking-the-api-and-the-databases-are-separate) |
| `instance_listen_addresses` | `*` | Postgres `listen_addresses` for every instance. `""` is Unix socket only |
| `hba_allowed_cidrs` | `["127.0.0.1/32", "::1/128"]` | Networks allowed to log in as `app_role` over TCP, written into each instance's `pg_hba.conf`. Each entry must be a valid IPv4 or IPv6 CIDR |
| `[port_range]` `start`, `end` | required | Ports available to instances, inclusive. Unless `instance_listen_addresses` is `""`, ports another process is already listening on are skipped |

### Templates and imports

| Key | Default | Purpose |
|---|---|---|
| `app_role`, `app_database` | `app`, `app` | Role and database created in every template and named in `DATABASE_URL`. Must match `^[a-z_][a-z0-9_]{0,62}$` and not be `postgres`, because they are written into `pg_hba.conf` and `DATABASE_URL` |
| `template_encoding`, `template_locale` | `UTF8`, `C.UTF-8` | `initdb --encoding` and `--locale` for new templates |
| `import_dir` | required | The only directory dumps are imported from; import paths are resolved (symlinks and `..` included) and must stay inside it. Must be readable and searchable by `os_user`, since `pg_restore` reads dumps as that user (checked at startup), and must not be inside the root-only `state_dir` |
| `import_jobs` | `4` | `pg_restore --jobs` |
| `import_timeout_secs` | `21600` (6 h) | Restore timeout |
| `allow_restore_errors` | `false` | When `true`, a restore with errors still succeeds and the errors are returned as warnings; otherwise `pg_restore` runs with `--exit-on-error` |
| `template_extensions` | `[]` | Extensions a dump may use; created as superuser before `pg_restore` runs. A dump needing any other extension fails to import. Names are letters, digits, `_` and `-` |
| `post_restore_sql` | `[]` | SQL files run as superuser in the app database after the restore (e.g. anonymisation) |

### Instances

| Key | Default | Purpose |
|---|---|---|
| `default_template` | optional | Template used when a provision request names none. Without one, requests must name a template |
| `default_ttl_secs` | optional | TTL applied when a request gives none. Omitted or `0`: no expiry |
| `max_instances` | `50` | Most instances at once |
| `instance_refquota` | optional | ZFS `refquota` per instance, e.g. `20G` |
| `max_concurrent_provisions` | `4` | Provisions run at once; at least 1 |
| `pg_start_timeout_secs` | `120` | Timeout for each start attempt |
| `pg_stop_timeout_secs` | `30` | Timeout for each stop attempt |
| `[instance_profile]` | see below | Postgres `-c` settings for every instance |

`[instance_profile]` is a map of Postgres settings (string values), passed as `-c` options so
they override the template's `postgresql.conf`. The default is an ephemeral profile, fast but
**not crash-safe**, for disposable instances:

```toml
[instance_profile]
shared_buffers = "128MB"
max_connections = "50"
fsync = "off"
synchronous_commit = "off"
full_page_writes = "off"
```

Setting the table replaces the whole default profile, so list every setting you want: one left
out gets the Postgres default. `port`, `listen_addresses`, `unix_socket_directories`, `hba_file`
and `ident_file` are always set by the daemon and cannot be overridden here.

These settings, `instance_listen_addresses` and `hba_allowed_cidrs` are applied each time an
instance's server starts. Restarting the daemon leaves running servers as they are, so after a
change, `pgzfs restart <name>` (or `pgzfs restart --all`) applies it to existing instances,
keeping their data. New instances get it straight away.

### Lifecycle

| Key | Default | Purpose |
|---|---|---|
| `keep_previous` | `1` | Previous templates kept per name, beyond those still in use by instances |
| `orphan_policy` | `warn` | `warn` or `destroy`: what startup reconciliation does with tagged datasets that have no row in state. A create always clears such a leftover at the name it provisions |
| `reap_interval_secs` | `60` | How often expired instances are destroyed |
| `health_interval_secs` | `10` | How often the supervisor checks instances |
| `max_restart_attempts` | `5` | Supervisor restarts before an instance is marked `failed` (until refreshed) |
| `restart_backoff_base_ms` | `1000` | First restart backoff; doubles per attempt, capped at 60 s |
| `restart_stable_secs` | `600` | Uptime after a restart at which the restart count resets |

### ZFS

| Key | Default | Purpose |
|---|---|---|
| `[pool_root_props]` | `compression = "lz4"`, `atime = "off"` | ZFS properties set on `pool_root` when the daemon creates it (not on an existing one); datasets below inherit them. Setting the table replaces the defaults |
| `[zfs]` `backend` | `cli` | `cli` runs the `zfs` command. `fake`, with `root = "<dir>"`, uses directories instead of datasets (no copy-on-write), for development and tests only. A non-empty `root` without the fake pool's `meta.json` is refused, since opening a fake pool deletes directories it doesn't know |

### Resource limits

| Key | Default | Purpose |
|---|---|---|
| `[resources]` `enforcement` | `none` | `systemd`: each instance's server runs in its own systemd scope, `pgzfsd-instance-<name>.scope` in `pgzfsd-instances.slice`, with the limits below. `none`: no scopes and no limits; no limit may then be set |
| `[resources.instance]` `memory_max` | unset | `MemoryMax` of each instance's scope. Above it the kernel OOM-kills one process in the scope: a backend, never the postmaster, after which Postgres restarts its backends in place and the instance stays up |
| `[resources.instance]` `memory_high` | unset | `MemoryHigh`: reclaim and throttle above this; nothing is killed. At most `memory_max` |
| `[resources.instance]` `memory_swap_max` | `"0"` under systemd | `MemorySwapMax`. Swap is off for instances unless set |
| `[resources.instance]` `cpu_quota` | unset | `CPUQuota`, a percentage of one CPU: `"200%"` is at most two CPUs. Above it the server is throttled |
| `[resources.instance]` `cpu_weight` | unset | `CPUWeight`, 1–10000: the share of CPU under contention (systemd's default is 100) |
| `[resources.instance]` `tasks_max` | unset | `TasksMax`: processes. At the limit Postgres refuses new connections; existing ones carry on |
| `[resources.templates.<name>]` | none | The same keys: defaults for the instances of template `<name>`, over `[resources.instance]` |
| `[resources.instance_max]` | none | The same keys: ceilings for an instance's own limits (given at create or with `pgzfs limits`). A limit without a ceiling takes any value |
| `[resources.all_instances]` | unset | The same keys, for `pgzfsd-instances.slice`: all instances together |

Sizes are bytes with an optional `K`, `M`, `G` or `T` suffix (base 1024), or `"infinity"`. Every
limit is unset by default; set them for your hosts. For example:

```toml
[resources]
enforcement = "systemd"

[resources.instance]
memory_max = "1G"
memory_high = "768M"
cpu_quota = "200%"
tasks_max = 256

[resources.templates.billing]
memory_max = "4G"

[resources.instance_max]
memory_max = "8G"
cpu_quota = "400%"
tasks_max = 1024

[resources.all_instances]
memory_max = "48G"
cpu_quota = "1200%"
```

`systemd` needs systemd 252 or later as PID 1, the unified cgroup v2 hierarchy with the
`memory`, `cpu` and `pids` controllers, and `systemd-run` and `systemctl` on the `PATH`. These are
checked by `--check-config` and at startup; if any is missing the daemon refuses to start rather
than run instances without limits. Containers and hosts without systemd use `none`.

An instance runs with `[resources.instance]`, overlaid with `[resources.templates.<its template>]`,
overlaid with its own limits. Its own are set at create (`pgzfs create --memory-max 2G`, or
`resources` in the API request) or changed later with `pgzfs limits <name> --memory-max 3G`
(`--unset memory_max` drops one, `--reset` all); each must be at most `[resources.instance_max]`.
They are stored with the instance and kept through restarts, refreshes and reboots. A change is
applied to the running server at once, with `systemctl set-property --runtime`, without a restart;
lowering `memory_max` below what the instance uses now needs `--force`.

The config's limits are applied each time an instance's server starts, like `[instance_profile]`:
restarting the daemon leaves running servers, and their scopes, as they are. After a change,
`pgzfs restart <name>` (or `--all`) applies it. A server that was started while enforcement was
`none` keeps running outside any scope after the switch; startup reconciliation reports it as
unconfined, and `pgzfs restart` confines it.

`[resources.all_instances]` is applied to `pgzfsd-instances.slice` when the daemon starts, with
`systemctl set-property --runtime`, which lasts until the next boot. Only the limits that are set
are applied, so removing one from the config takes effect at the next boot (or run
`systemctl set-property --runtime pgzfsd-instances.slice MemoryMax=infinity`, say).

IO limits are not offered: on ZFS, writes are issued by ZFS's own kernel threads and reads are
served mostly from the ARC, neither charged to the instance's cgroup, so systemd's IO settings
have little effect. Disk space is bounded by `instance_refquota`. The ARC is not charged to the
scope's memory either: `memory_max` bounds Postgres's own memory, not the cache.

### API

| Key | Default | Purpose |
|---|---|---|
| `[listen]` `unix` | `/run/pgzfsd/api.sock` | API socket path |
| `[listen]` `unix_group` | optional | Group owning the socket (mode 0660); its members may use the API. Without one the socket is mode 0600, root only. An unknown group is a startup error |
| `[listen]` `tcp` | none | TCP addresses to serve the API on: one, e.g. `"127.0.0.1:7432"`, or a list, e.g. `["127.0.0.1:7432", "[::1]:7432"]`. Each must be an IP address and port (no host names), listed once. Unless empty, requires at least one `auth.token_sha256`. Any address that cannot be bound is a startup error |
| `[auth]` `token_sha256` | `[]` | Bearer tokens accepted on the TCP listeners, as SHA-256 hex digests (64 hex characters each) |

The API's responses contain database passwords, so keep the TCP listeners on loopback or a trusted
network, or put a TLS-terminating proxy in front. On Linux, an IPv6 wildcard such as `[::]:7432`
normally accepts IPv4 connections too (unless `net.ipv6.bindv6only` is set), so listing it
alongside `0.0.0.0` on the same port fails to bind. The `[listen]` settings have no effect on the
Postgres instances or on `DATABASE_URL`.

Tokens are stored as digests, so the config file holds no usable secret. To make one:

```bash
echo -n "$TOKEN" | pgzfsd --hash-token
```

Clients pass the token itself in `$PGZFS_TOKEN`.

## Validation

When the file is loaded, the daemon (and `--check-config`) refuses it if:

- a key is unknown, or a required key is missing;
- `pg_major` is below 18;
- `port_range.start` is greater than `port_range.end`;
- `default_template` is not a valid template name (`^[a-z][a-z0-9_-]{0,39}$`);
- `import_dir` is inside `state_dir`;
- `app_role` or `app_database` is not a plain identifier, or is `postgres`;
- an `hba_allowed_cidrs` entry is not a valid CIDR;
- a `template_extensions` entry has characters other than letters, digits, `_` and `-`;
- `max_concurrent_provisions` is 0;
- `listen.tcp` lists an address that is not an IP address and port, or lists one twice;
- `listen.tcp` lists any address without any `auth.token_sha256`, or a digest is not 64 hex characters.
- a `[resources]` limit is not valid (a size, a percentage such as `"200%"`, a weight from 1 to
  10000, at least 1 task), or `memory_high` exceeds `memory_max`;
- a `[resources]` limit is set while `enforcement` is `none`;
- a `[resources.templates.<name>]` table names an invalid template name;
- `[resources.instance]` `tasks_max` (or a template's, over it) does not exceed the processes `[instance_profile]` allows:
  `max_connections + autovacuum_worker_slots + max_worker_processes + max_wal_senders + io_workers + 10`,
  with PostgreSQL's defaults for settings the profile leaves out;
- `[resources.instance]` `memory_max` (or a template's, over it) is less than `shared_buffers` plus 64M.

An instance's own limits get the same checks, together with its template's defaults, at create
and at `pgzfs limits`, and must be at most `[resources.instance_max]`; a request that fails them
is refused with `invalid_resources` and changes nothing.

With `enforcement = "systemd"`, `--check-config` and startup also check the host (see Resource limits).
