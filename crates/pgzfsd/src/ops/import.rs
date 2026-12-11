//! Template import job (DESIGN.md §4 Import).
//!
//! create dataset → prepare → read the dump's TOC (fail fast; check extensions) → initdb →
//! socket-only start → app role and database → restore in three passes (schemas as the app role,
//! the dump's extensions as superuser, then the rest as the app role; see [`crate::pg::toc`]) →
//! post-restore SQL → VACUUM (FREEZE, ANALYZE) → CHECKPOINT → clean stop (verified with `pg_controldata`) →
//! snapshot `@ready` → `readonly=on` → one transaction: status `ready` plus the
//! `template_heads` flip. Any failure stops the server, destroys the dataset, and marks
//! the template and its job failed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::pg::cluster::{Cluster, InitdbOptions, RestoreOptions, StopMode};
use crate::pg::settings::{self, IMPORT_PORT};
use crate::pg::sql::quote_ident;
use crate::pg::{runas, toc};
use crate::state::NewTemplate;
use crate::zfs::{props, DatasetInfo, Zfs};
use crate::{names, Error, Result};

/// An accepted import, running in the background.
#[derive(Debug)]
pub struct ImportStarted {
    pub job_id: Uuid,
    pub template_id: Uuid,
    pub handle: JoinHandle<Result<()>>,
}

/// The job's log under `state_dir/logs/`: kept after failures, when the dataset (and the
/// server log in it) is gone.
#[derive(Debug, Clone)]
pub struct ImportLog {
    pub path: PathBuf,
}

impl ImportLog {
    fn line(&self, msg: &str) {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let written = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .and_then(|mut f| writeln!(f, "[{ts}] {msg}"));
        if let Err(e) = written {
            tracing::warn!(path = %self.path.display(), error = %e, "could not write import log");
        }
    }

    /// Append another file (e.g. the server log) under a heading.
    fn append_file(&self, heading: &str, path: &Path) {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                self.line(&format!("---- {heading} ----\n{}\n---- end {heading} ----", text.trim_end()));
            }
        }
    }
}

struct Job {
    template_id: Uuid,
    name: String,
    dataset: String,
    snapshot: String,
    dump: PathBuf,
    log: ImportLog,
}

impl<Z: Zfs + 'static> Daemon<Z> {
    /// Validate and record an import of `dump_path` (relative to, or inside, `import_dir`) as the
    /// next template named `template_name`, then run it in the background.
    pub fn start_import(self: &Arc<Self>, template_name: &str, dump_path: &Path) -> Result<ImportStarted> {
        names::validate_name(template_name)?;
        let dump = names::resolve_import_path(&self.cfg.import_dir, dump_path)?;
        if !dump.is_file() && !dump.is_dir() {
            return Err(Error::DumpRejected(format!("{} is not a file or directory", dump.display())));
        }
        let template_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let dataset = self.template_dataset(template_id);
        let snapshot = format!("{dataset}@ready");
        let log = ImportLog { path: self.cfg.logs_dir().join(format!("import-{job_id}.log")) };
        self.state.begin_import(
            &NewTemplate {
                id: template_id,
                name: template_name.to_owned(),
                pg_major: self.bins.major,
                dataset: dataset.clone(),
                snapshot: snapshot.clone(),
                created_at: self.now(),
            },
            job_id,
            &dump.display().to_string(),
            &log.path.display().to_string(),
        )?;
        log.line(&format!("import of {} as template {template_name} ({template_id}) queued", dump.display()));

        let job = Job { template_id, name: template_name.to_owned(), dataset, snapshot, dump, log };
        let daemon = Arc::clone(self);
        let handle = tokio::spawn(async move { daemon.run_import(job).await });
        Ok(ImportStarted { job_id, template_id, handle })
    }

    async fn run_import(&self, job: Job) -> Result<()> {
        let _slot = self.import_slots.acquire().await.expect("semaphore never closed");
        let _lock = self.import_locks.lock(&job.name).await;
        job.log.line("import started");
        let mut dataset_created = false;
        let result = self.import_steps(&job, &mut dataset_created).await;
        match &result {
            Ok(()) => {
                job.log.line("import succeeded; template published");
                tracing::info!(template = %job.name, id = %job.template_id, "template published");
                // The previous head may now be collectable.
                self.gc_quietly().await;
            }
            Err(e) => {
                job.log.line(&format!("import failed: {e}"));
                tracing::warn!(template = %job.name, id = %job.template_id, error = %e, "import failed");
                if dataset_created {
                    self.cleanup_failed_import(&job).await;
                }
                if let Err(se) = self.state.fail_template(job.template_id, &e.to_string(), self.now()) {
                    tracing::error!(id = %job.template_id, error = %se, "could not record import failure");
                }
            }
        }
        result
    }

    async fn import_steps(&self, job: &Job, dataset_created: &mut bool) -> Result<()> {
        let log = &job.log;
        let dataset_props = BTreeMap::from([
            (props::KIND.to_owned(), "template".to_owned()),
            (props::ID.to_owned(), job.template_id.to_string()),
            (props::TEMPLATE.to_owned(), job.name.clone()),
        ]);
        self.zfs.create(&job.dataset, &dataset_props).await?;
        *dataset_created = true;
        // `zfs create` may succeed without mounting the new dataset.
        let cluster = self.cluster_at(&self.mounted_mountpoint(&job.dataset).await?);
        cluster.prepare(&self.hba(), &self.ident())?;

        log.line("reading the dump's table of contents");
        let toc_text = cluster.read_toc(&job.dump).await?;
        let required = toc::required_extensions(&toc_text);
        let allowed: BTreeSet<String> = self.cfg.template_extensions.iter().cloned().collect();
        let missing: Vec<&String> = required.difference(&allowed).collect();
        if !missing.is_empty() {
            return Err(Error::DumpRejected(format!(
                "the dump needs extensions not listed in template_extensions: {missing:?}"
            )));
        }

        log.line("initdb");
        cluster
            .initdb(&InitdbOptions {
                encoding: self.cfg.template_encoding.clone(),
                locale: self.cfg.template_locale.clone(),
                no_sync: false,
            })
            .await?;
        let import_settings = settings::import_settings(&cluster.layout.run_dir(), &cluster.layout.conf_dir());
        cluster.start(&import_settings, self.start_timeout()).await?;

        let role = quote_ident(&self.cfg.app_role);
        let superuser = cluster.connect(IMPORT_PORT, "postgres").await?;
        // Separate statements: CREATE DATABASE can't run in the implicit transaction of a batch.
        superuser.batch_execute(&format!("CREATE ROLE {role} LOGIN")).await?;
        superuser
            .batch_execute(&format!("CREATE DATABASE {} OWNER {role}", quote_ident(&self.cfg.app_database)))
            .await?;
        let db = cluster.connect(IMPORT_PORT, &self.cfg.app_database).await?;
        let restore_opts = |list: PathBuf, jobs: u32| RestoreOptions {
            port: IMPORT_PORT,
            database: self.cfg.app_database.clone(),
            role: self.cfg.app_role.clone(),
            jobs,
            allow_errors: self.cfg.allow_restore_errors,
            list: Some(list),
            timeout: Duration::from_secs(self.cfg.import_timeout_secs),
        };

        // Pass 1: the dump's schemas, owned by the app role.
        let schemas = toc::schema_entries(&toc_text);
        if toc::has_entries(&schemas) {
            log.line("restoring schemas");
            let list = self.write_restore_list(&cluster, "schemas.list", &schemas)?;
            let restored = cluster.restore(&job.dump, &restore_opts(list.clone(), 1)).await;
            let _ = std::fs::remove_file(&list);
            self.log_restore_warnings(log, restored?);
        }

        // Pass 2: the dump's extensions, as superuser, in the schemas the dump chose; then any
        // other allowed extension.
        let extensions = toc::extension_entries(&toc_text);
        if toc::has_entries(&extensions) {
            log.line(&format!("creating extensions {required:?}"));
            let list = self.write_restore_list(&cluster, "extensions.list", &extensions)?;
            let sql = cluster.restore_sql(&job.dump, &list).await;
            let _ = std::fs::remove_file(&list);
            let statements = toc::create_extension_statements(&sql?);
            if statements.len() != required.len() {
                return Err(Error::DumpRejected(format!(
                    "expected {} CREATE EXTENSION statements for {required:?}, found {statements:?}",
                    required.len()
                )));
            }
            for statement in statements {
                db.batch_execute(&statement)
                    .await
                    .map_err(|e| Error::DumpRejected(format!("{statement} failed: {}", Error::from(e))))?;
            }
        }
        for ext in allowed.difference(&required) {
            log.line(&format!("creating extension {ext}"));
            db.batch_execute(&format!("CREATE EXTENSION IF NOT EXISTS {} CASCADE", quote_ident(ext)))
                .await
                .map_err(|e| Error::DumpRejected(format!("creating extension {ext}: {}", Error::from(e))))?;
        }

        // Pass 3: everything else.
        log.line("restoring");
        let list = self.write_restore_list(&cluster, "restore.list", &toc::main_entries(&toc_text))?;
        let restored = cluster.restore(&job.dump, &restore_opts(list.clone(), self.cfg.import_jobs)).await;
        let _ = std::fs::remove_file(&list);
        self.log_restore_warnings(log, restored?);

        for file in &self.cfg.post_restore_sql {
            log.line(&format!("running {}", file.display()));
            let sql = std::fs::read_to_string(file)?;
            db.batch_execute(&sql)
                .await
                .map_err(|e| Error::Postgres(format!("{}: {}", file.display(), Error::from(e))))?;
        }

        // Freeze, not just analyze: clones then start with every page hinted, all-visible and
        // all-frozen, and with no inserts owed an autovacuum (statistics survive the clean stop).
        // Otherwise each clone's first autovacuum, or on PostgreSQL 19 its first reads, rewrite
        // nearly every heap page and diverge from the snapshot (DESIGN.md §4 Import, step 9).
        log.line("vacuum freeze, analyze and checkpoint");
        wait_for_restore_backends(&db).await?;
        db.batch_execute("VACUUM (FREEZE, ANALYZE)").await?;
        drop(db);
        superuser.batch_execute("CHECKPOINT").await?;
        drop(superuser);
        cluster.stop(StopMode::Fast, self.stop_timeout()).await?;
        let state = cluster.control_state().await?;
        if state != "shut down" {
            return Err(Error::Postgres(format!("template did not shut down cleanly (state: {state})")));
        }

        // Keep the import's server log in the job log, not in every clone.
        log.append_file("server log", &cluster.layout.log_file());
        for file in [cluster.layout.log_file(), cluster.layout.pg_ctl_log_file()] {
            let _ = std::fs::remove_file(file);
        }

        self.zfs.snapshot(&job.snapshot).await?;
        self.zfs.set(&job.dataset, "readonly", "on").await?;
        self.state.publish_template(job.template_id, self.now())
    }

    fn log_restore_warnings(&self, log: &ImportLog, warnings: Vec<String>) {
        for warning in warnings {
            log.line(&format!("restore error (allowed): {warning}"));
        }
    }

    /// A `pg_restore -L` list as a file the OS user can read.
    fn write_restore_list(&self, cluster: &Cluster, name: &str, list: &str) -> Result<PathBuf> {
        let path = cluster.layout.log_dir().join(name);
        std::fs::write(&path, list)?;
        self.user.chown(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(path)
    }

    async fn cleanup_failed_import(&self, job: &Job) {
        // Only a mounted dataset can hold a server or logs; never look into a bare directory.
        if let Ok(Some(DatasetInfo { mountpoint: Some(mountpoint), mounted: true, .. })) =
            self.dataset_info(&job.dataset).await
        {
            let cluster = self.cluster_at(&mountpoint);
            if let Err(e) = cluster.stop(StopMode::Immediate, self.stop_timeout()).await {
                job.log.line(&format!("stopping the import server failed: {e}"));
            }
            job.log.append_file("server log", &cluster.layout.log_file());
            let pg_ctl =
                runas::tail(&std::fs::read_to_string(cluster.layout.pg_ctl_log_file()).unwrap_or_default(), 20);
            if !pg_ctl.is_empty() {
                job.log.line(&format!("pg_ctl: {pg_ctl}"));
            }
        }
        match self.destroy_template_dataset(&job.dataset, job.template_id).await {
            Ok(()) => job.log.line("dataset destroyed"),
            Err(e) => job.log.line(&format!("destroying {} failed: {e}", job.dataset)),
        }
    }
}

/// Wait (up to 30 s) for `pg_restore`'s server backends in the app database to exit. A backend
/// that is still exiting can flush its insert counts after the vacuum reset them, and every clone
/// would then start owing that table an autovacuum.
async fn wait_for_restore_backends(db: &tokio_postgres::Client) -> Result<()> {
    const SQL: &str = "SELECT count(*) FROM pg_stat_activity \
                       WHERE datname = current_database() AND pid <> pg_backend_pid()";
    for _ in 0..300 {
        let others: i64 = db.query_one(SQL, &[]).await?.get(0);
        if others == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}
