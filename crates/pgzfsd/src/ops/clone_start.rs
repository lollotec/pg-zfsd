//! Shared by provision and both refresh modes (DESIGN.md §4): clone `source_snapshot` into the
//! instance dataset, apply fix-ups (stale pid files, `conf/`, `run/`, `log/`), start the
//! postmaster with per-instance `-c` settings, and set the app role's password. Milestone M2.
