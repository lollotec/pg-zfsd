# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub:
[report a vulnerability](https://github.com/lollotec/pg-zfsd/security/advisories/new).
Don't open a public issue or pull request for them.

Include the affected version or commit, how to reproduce the problem, and what an attacker gains.
We will acknowledge the report, keep you informed while we fix it, and credit you in the advisory
unless you prefer otherwise.

## Supported versions

Fixes go into the latest release only.

## Scope

`pgzfsd` runs as root, runs PostgreSQL as the `postgres` user, and returns database passwords in
API responses, so these are especially relevant:

- getting root, or another user's privileges, through the daemon or the processes it starts;
- reaching the API without being in the socket's group or holding a valid bearer token;
- reading another instance's data or password;
- importing from paths outside `import_dir`;
- making the daemon destroy datasets it doesn't manage.

Some behaviour is documented and expected rather than a vulnerability (see
[docs/DESIGN.md](docs/DESIGN.md) §6):

- The TCP listener speaks plain HTTP. It is meant for loopback, trusted networks, or use behind a
  TLS-terminating proxy.
- Members of the socket's group have full use of the API.
- Whoever can write to `import_dir` controls what gets imported.
