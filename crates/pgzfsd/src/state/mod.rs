//! SQLite-backed state: the source of truth for metadata and secrets (DESIGN.md §3).
//!
//! Every multi-step operation records its intent (status, `pending_source`) here before touching
//! ZFS or processes, so startup reconciliation can roll it forward or back.
//!
//! The connection sits behind a synchronous mutex and every method is synchronous: queries are
//! short and local, and no lock can be held across an `.await`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::OpenOptions;
use std::ops::RangeInclusive;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use pgzfs_types::{InstanceStatus, JobStatus, RefreshMode, ResourceLimits, TemplateStatus};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use uuid::Uuid;

use crate::ops::gc;
use crate::{Error, Result};

/// Schema migrations, applied in order and tracked with `PRAGMA user_version`.
pub const MIGRATIONS: &[&str] =
    &[include_str!("migrations/0001_init.sql"), include_str!("migrations/0002_instance_resources.sql")];

/// Mapping between enums and the strings stored in (and `CHECK`ed by) the database.
pub trait Codec: Sized + Copy + 'static {
    const ALL: &'static [Self];
    fn as_str(self) -> &'static str;
    fn parse(s: &str) -> Option<Self>;
}

macro_rules! codec {
    ($ty:ty { $($variant:ident => $s:literal),* $(,)? }) => {
        impl Codec for $ty {
            const ALL: &'static [Self] = &[$(<$ty>::$variant),*];
            fn as_str(self) -> &'static str {
                match self { $(<$ty>::$variant => $s),* }
            }
            fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some(<$ty>::$variant),)* _ => None }
            }
        }
    };
}

codec!(TemplateStatus { Importing => "importing", Ready => "ready", Failed => "failed", Gc => "gc" });
codec!(InstanceStatus {
    Provisioning => "provisioning", Ready => "ready", Refreshing => "refreshing", Stopped => "stopped",
    Destroying => "destroying", Failed => "failed", Lost => "lost",
});
codec!(JobStatus { Running => "running", Succeeded => "succeeded", Failed => "failed" });
codec!(Desired { Running => "running", Stopped => "stopped" });

/// Whether an instance should be running; reconciliation starts those that should.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desired {
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateRecord {
    pub id: Uuid,
    pub name: String,
    pub status: TemplateStatus,
    pub pg_major: u32,
    pub dataset: String,
    pub snapshot: String,
    pub created_at: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewTemplate {
    pub id: Uuid,
    pub name: String,
    pub pg_major: u32,
    pub dataset: String,
    pub snapshot: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRecord {
    pub id: Uuid,
    pub name: String,
    pub template_name: String,
    pub template_id: Uuid,
    pub origin_template_id: Uuid,
    pub status: InstanceStatus,
    pub desired: Desired,
    pub port: u16,
    pub password: String,
    pub pending_source: Option<Uuid>,
    pub restart_attempts: u32,
    pub error: Option<String>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    /// Its own resource limits, over the daemon's defaults for its template.
    pub resources: ResourceLimits,
}

#[derive(Debug, Clone)]
pub struct NewInstance {
    pub id: Uuid,
    pub name: String,
    pub template_name: String,
    pub password: String,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub resources: ResourceLimits,
}

pub struct Limits<'a> {
    pub port_range: RangeInclusive<u16>,
    pub max_instances: usize,
    /// Extra check for a candidate port, e.g. [`crate::ports::tcp_port_free`].
    pub port_usable: &'a (dyn Fn(u16) -> bool + Sync),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportJobRecord {
    pub id: Uuid,
    pub template_id: Uuid,
    pub source: String,
    pub status: JobStatus,
    pub log_path: String,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

pub struct State {
    conn: Mutex<Connection>,
}

const TEMPLATE_COLS: &str = "id, name, status, pg_major, dataset, snapshot, created_at, error";
const INSTANCE_COLS: &str = "id, name, template_name, template_id, origin_template_id, status, desired, port, \
     password, pending_source, restart_attempts, error, expires_at, created_at, resources";
const JOB_COLS: &str = "id, template_id, source, status, log_path, error, started_at, finished_at";

impl State {
    /// Open (creating with mode 0600 if needed) and migrate the database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.exists() {
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        }
        let conn = Connection::open(path)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // Intent records must be durable before the ZFS/process work they describe.
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
        migrate(&mut conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- templates ------------------------------------------------------------------------

    /// Record a new template (status `importing`) and its import job in one transaction.
    pub fn begin_import(&self, t: &NewTemplate, job_id: Uuid, source: &str, log_path: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO templates (id, name, status, pg_major, dataset, snapshot, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                t.id.to_string(),
                t.name,
                TemplateStatus::Importing.as_str(),
                t.pg_major,
                t.dataset,
                t.snapshot,
                t.created_at
            ],
        )?;
        tx.execute(
            "INSERT INTO import_jobs (id, template_id, source, status, log_path, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![job_id.to_string(), t.id.to_string(), source, JobStatus::Running.as_str(), log_path, t.created_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn template(&self, id: Uuid) -> Result<Option<TemplateRecord>> {
        query_template(&self.conn(), id)
    }

    /// Templates ordered by name, then age; optionally only those named `name`.
    pub fn templates(&self, name: Option<&str>) -> Result<Vec<TemplateRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TEMPLATE_COLS} FROM templates WHERE ?1 IS NULL OR name = ?1 ORDER BY name, created_at, id"
        ))?;
        let rows = stmt.query_map([name], template_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The latest ready template named `name`.
    pub fn head(&self, name: &str) -> Result<Option<TemplateRecord>> {
        let conn = self.conn();
        let id = head_id(&conn, name)?;
        id.map(|id| query_template(&conn, id)).transpose().map(Option::flatten)
    }

    pub fn heads(&self) -> Result<BTreeMap<String, Uuid>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT name, template_id FROM template_heads")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, uuid_col(r, 1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark an importing template ready, make it its name's head, and finish its import job,
    /// atomically: this is the moment "latest" flips.
    pub fn publish_template(&self, id: Uuid, finished_at: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE templates SET status = ?2, error = NULL WHERE id = ?1 AND status = ?3",
            params![id.to_string(), TemplateStatus::Ready.as_str(), TemplateStatus::Importing.as_str()],
        )?;
        if changed != 1 {
            return Err(Error::InvalidState(format!("template {id} is not importing")));
        }
        tx.execute(
            "INSERT INTO template_heads (name, template_id) SELECT name, id FROM templates WHERE id = ?1
             ON CONFLICT (name) DO UPDATE SET template_id = excluded.template_id",
            [id.to_string()],
        )?;
        finish_jobs(&tx, id, JobStatus::Succeeded, None, finished_at)?;
        tx.commit()?;
        Ok(())
    }

    /// Mark a template failed (an import that failed or was interrupted) and its job with it.
    pub fn fail_template(&self, id: Uuid, error: &str, finished_at: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE templates SET status = ?2, error = ?3 WHERE id = ?1",
            params![id.to_string(), TemplateStatus::Failed.as_str(), error],
        )?;
        finish_jobs(&tx, id, JobStatus::Failed, Some(error), finished_at)?;
        tx.commit()?;
        Ok(())
    }

    /// Record GC's intent to destroy a template (DESIGN.md §3). Re-checks, in the same write
    /// transaction, that it is ready (or already marked), not a head and referenced by no
    /// instance: eligibility was computed earlier, and [`State::begin_refresh`] only targets
    /// ready templates, so once this commits nothing can start using the template.
    pub fn mark_template_gc(&self, id: Uuid) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let t = query_template(&tx, id)?.ok_or_else(|| Error::InvalidState(format!("template {id} not found")))?;
        if !matches!(t.status, TemplateStatus::Ready | TemplateStatus::Gc) {
            return Err(Error::InvalidState(format!("template {id} is {}", t.status.as_str())));
        }
        let (is_head, referenced): (bool, bool) = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM template_heads WHERE template_id = ?1),
                    EXISTS (SELECT 1 FROM instances
                            WHERE ?1 IN (template_id, origin_template_id, pending_source))",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if is_head {
            return Err(Error::InvalidState(format!("template {id} is a head")));
        }
        if referenced {
            return Err(Error::InvalidState(format!("template {id} is in use")));
        }
        tx.execute(
            "UPDATE templates SET status = ?2 WHERE id = ?1",
            params![id.to_string(), TemplateStatus::Gc.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete a template row (after its dataset is gone). Foreign keys refuse while any instance
    /// still references it.
    pub fn delete_template(&self, id: Uuid) -> Result<()> {
        self.conn().execute("DELETE FROM templates WHERE id = ?1", [id.to_string()])?;
        Ok(())
    }

    /// Ready templates GC may destroy (see [`gc::eligible`]).
    pub fn gc_candidates(&self, keep_previous: usize) -> Result<BTreeSet<Uuid>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, name, status, created_at FROM templates")?;
        let templates = stmt
            .query_map([], |r| {
                Ok(gc::TemplateRow {
                    id: uuid_col(r, 0)?,
                    name: r.get(1)?,
                    ready: r.get::<_, String>(2)? == TemplateStatus::Ready.as_str(),
                    created_at: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = conn.prepare("SELECT template_id FROM template_heads")?;
        let heads = stmt.query_map([], |r| uuid_col(r, 0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut stmt = conn.prepare("SELECT template_id, origin_template_id, pending_source FROM instances")?;
        let refs = stmt
            .query_map([], |r| {
                Ok(gc::InstanceRefs {
                    template_id: uuid_col(r, 0)?,
                    origin_template_id: uuid_col(r, 1)?,
                    pending_source: opt_uuid_col(r, 2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(gc::eligible(&templates, &heads, &refs, keep_previous))
    }

    // ---- import jobs ----------------------------------------------------------------------

    pub fn import_job(&self, id: Uuid) -> Result<Option<ImportJobRecord>> {
        Ok(self
            .conn()
            .query_row(&format!("SELECT {JOB_COLS} FROM import_jobs WHERE id = ?1"), [id.to_string()], job_from_row)
            .optional()?)
    }

    /// Import jobs with their template's name, oldest first; only those of templates named
    /// `template_name` if given. Jobs go when their template is deleted.
    pub fn import_jobs(&self, template_name: Option<&str>) -> Result<Vec<(ImportJobRecord, String)>> {
        let conn = self.conn();
        let cols = JOB_COLS.split(", ").map(|c| format!("j.{c}")).collect::<Vec<_>>().join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {cols}, t.name FROM import_jobs j JOIN templates t ON t.id = j.template_id
             WHERE ?1 IS NULL OR t.name = ?1 ORDER BY j.started_at, j.id"
        ))?;
        let rows = stmt.query_map([template_name], |r| Ok((job_from_row(r)?, r.get(8)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- instances ------------------------------------------------------------------------

    /// The provision transaction (DESIGN.md §4): check limits and the name, resolve the head of
    /// `template_name`, allocate a port, and insert the row (status `provisioning`) referencing
    /// that template, all under one write lock, so GC can't remove the template in between.
    pub fn create_instance(&self, new: &NewInstance, limits: &Limits<'_>) -> Result<InstanceRecord> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM instances", [], |r| r.get(0))?;
        if count as usize >= limits.max_instances {
            return Err(Error::InstanceLimit(limits.max_instances));
        }
        if query_instance(&tx, &new.name)?.is_some() {
            return Err(Error::InstanceExists(new.name.clone()));
        }
        let template_id =
            head_id(&tx, &new.template_name)?.ok_or_else(|| Error::NoTemplate(new.template_name.clone()))?;
        let used = {
            let mut stmt = tx.prepare("SELECT port FROM instances")?;
            let ports = stmt.query_map([], |r| r.get::<_, u16>(0))?.collect::<rusqlite::Result<BTreeSet<_>>>()?;
            ports
        };
        let port = crate::ports::allocate(&limits.port_range, &used, limits.port_usable)?;
        tx.execute(
            &format!("INSERT INTO instances ({INSTANCE_COLS}) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, NULL, 0, NULL, ?9, ?10, ?11)"),
            params![
                new.id.to_string(), new.name, new.template_name, template_id.to_string(),
                InstanceStatus::Provisioning.as_str(), Desired::Running.as_str(), port, new.password,
                new.expires_at, new.created_at, limits_json(&new.resources)
            ],
        )?;
        let record = query_instance(&tx, &new.name)?.expect("just inserted");
        tx.commit()?;
        Ok(record)
    }

    pub fn instance(&self, name: &str) -> Result<Option<InstanceRecord>> {
        query_instance(&self.conn(), name)
    }

    pub fn instances(&self) -> Result<Vec<InstanceRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("SELECT {INSTANCE_COLS} FROM instances ORDER BY name"))?;
        let rows = stmt.query_map([], instance_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replace an instance's own resource limits.
    pub fn set_instance_resources(&self, name: &str, resources: &ResourceLimits) -> Result<()> {
        let changed = self
            .conn()
            .execute("UPDATE instances SET resources = ?2 WHERE name = ?1", params![name, limits_json(resources)])?;
        expect_one(changed, name)
    }

    /// Set an instance's status and error (cleared when `error` is `None`).
    pub fn set_instance_status(&self, name: &str, status: InstanceStatus, error: Option<&str>) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE instances SET status = ?2, error = ?3 WHERE name = ?1",
            params![name, status.as_str(), error],
        )?;
        expect_one(changed, name)
    }

    pub fn set_desired(&self, name: &str, desired: Desired) -> Result<()> {
        let changed = self
            .conn()
            .execute("UPDATE instances SET desired = ?2 WHERE name = ?1", params![name, desired.as_str()])?;
        expect_one(changed, name)
    }

    /// The instance and the template a refresh in `mode` would move it to: the head of its
    /// template name (`latest`) or its origin. Read-only, so a refresh can be validated before
    /// anything is recorded or destroyed.
    pub fn refresh_target(&self, name: &str, mode: RefreshMode) -> Result<(InstanceRecord, TemplateRecord)> {
        let conn = self.conn();
        let inst = query_instance(&conn, name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
        refreshable(&inst)?;
        let target = match mode {
            RefreshMode::Latest => {
                head_id(&conn, &inst.template_name)?.ok_or_else(|| Error::NoTemplate(inst.template_name.clone()))?
            }
            RefreshMode::Origin => inst.origin_template_id,
        };
        let template = query_template(&conn, target)?.expect("foreign key guarantees the template exists");
        Ok((inst, template))
    }

    /// Record the intent to refresh (DESIGN.md §4 Refresh): status `refreshing` and
    /// `pending_source` set to `target`, which must be ready. Re-entrant, so reconciliation can
    /// redo an interrupted refresh.
    pub fn begin_refresh(&self, name: &str, target: Uuid) -> Result<InstanceRecord> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inst = query_instance(&tx, name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
        refreshable(&inst)?;
        let template =
            query_template(&tx, target)?.ok_or_else(|| Error::InvalidState(format!("template {target} not found")))?;
        if template.status != TemplateStatus::Ready {
            return Err(Error::InvalidState(format!("template {target} is {}", template.status.as_str())));
        }
        tx.execute(
            "UPDATE instances SET status = ?2, pending_source = ?3 WHERE name = ?1",
            params![name, InstanceStatus::Refreshing.as_str(), target.to_string()],
        )?;
        let record = query_instance(&tx, name)?.expect("just updated");
        tx.commit()?;
        Ok(record)
    }

    /// A refresh failed: the instance is `failed` (no dataset, or a broken one) until the next
    /// refresh or destroy, and no longer pins the target template.
    pub fn fail_refresh(&self, name: &str, error: &str) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE instances SET status = ?2, error = ?3, pending_source = NULL WHERE name = ?1",
            params![name, InstanceStatus::Failed.as_str(), error],
        )?;
        expect_one(changed, name)
    }

    /// Set `to` (and `error`) only if the status is currently one of `from`. Returns whether it
    /// changed.
    pub fn transition(
        &self,
        name: &str,
        from: &[InstanceStatus],
        to: InstanceStatus,
        error: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn();
        let current = query_instance(&conn, name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?.status;
        if !from.contains(&current) {
            return Ok(false);
        }
        conn.execute(
            "UPDATE instances SET status = ?2, error = ?3 WHERE name = ?1",
            params![name, to.as_str(), error],
        )?;
        Ok(true)
    }

    /// Complete a refresh: the instance now runs `pending_source`, and is `ready` with a clean
    /// restart count. `pending_source` also becomes the origin: in `latest` mode that is the new
    /// template, and in `origin` mode it already is the origin. So completion needs only persisted
    /// state, and reconciliation can finish a refresh without knowing its mode.
    pub fn finish_refresh(&self, name: &str) -> Result<InstanceRecord> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE instances SET
                 template_id = pending_source,
                 origin_template_id = pending_source,
                 pending_source = NULL, status = ?2, restart_attempts = 0, error = NULL
             WHERE name = ?1 AND status = ?3 AND pending_source IS NOT NULL",
            params![name, InstanceStatus::Ready.as_str(), InstanceStatus::Refreshing.as_str()],
        )?;
        if changed != 1 {
            return Err(Error::InvalidState(format!("instance {name} has no refresh in progress")));
        }
        let record = query_instance(&tx, name)?.expect("just updated");
        tx.commit()?;
        Ok(record)
    }

    /// Record the intent to restart (DESIGN.md §4 Restart): a `ready`, `stopped` or `failed`
    /// instance becomes `ready` with desired state `running`, no error and a clean restart count.
    /// An interrupted restart is then an ordinary stopped server that should run, which
    /// reconciliation hands to the supervisor.
    pub fn begin_restart(&self, name: &str) -> Result<InstanceRecord> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inst = query_instance(&tx, name)?.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))?;
        restartable(&inst)?;
        tx.execute(
            "UPDATE instances SET status = ?2, desired = ?3, error = NULL, restart_attempts = 0 WHERE name = ?1",
            params![name, InstanceStatus::Ready.as_str(), Desired::Running.as_str()],
        )?;
        let record = query_instance(&tx, name)?.expect("just updated");
        tx.commit()?;
        Ok(record)
    }

    /// Delete an instance row (freeing its port). Returns whether it existed.
    pub fn delete_instance(&self, name: &str) -> Result<bool> {
        Ok(self.conn().execute("DELETE FROM instances WHERE name = ?1", [name])? == 1)
    }

    pub fn set_expiry(&self, name: &str, expires_at: Option<i64>) -> Result<()> {
        let changed =
            self.conn().execute("UPDATE instances SET expires_at = ?2 WHERE name = ?1", params![name, expires_at])?;
        expect_one(changed, name)
    }

    /// Names of instances whose TTL has passed at `now`.
    pub fn expired(&self, now: i64) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT name FROM instances WHERE expires_at IS NOT NULL AND expires_at <= ?1 ORDER BY expires_at",
        )?;
        let rows = stmt.query_map([now], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Count a health-loop restart; returns the new total.
    pub fn bump_restart_attempts(&self, name: &str) -> Result<u32> {
        let conn = self.conn();
        let attempts = conn
            .query_row(
                "UPDATE instances SET restart_attempts = restart_attempts + 1 WHERE name = ?1
                 RETURNING restart_attempts",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        attempts.ok_or_else(|| Error::InstanceNotFound(name.to_owned()))
    }

    pub fn reset_restart_attempts(&self, name: &str) -> Result<()> {
        let changed = self.conn().execute("UPDATE instances SET restart_attempts = 0 WHERE name = ?1", [name])?;
        expect_one(changed, name)
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current as usize > MIGRATIONS.len() {
        return Err(Error::State(format!(
            "database schema version {current} is newer than this daemon ({})",
            MIGRATIONS.len()
        )));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}

fn refreshable(inst: &InstanceRecord) -> Result<()> {
    if matches!(inst.status, InstanceStatus::Provisioning | InstanceStatus::Destroying) {
        return Err(Error::InvalidState(format!("instance {} is {}", inst.name, inst.status.as_str())));
    }
    Ok(())
}

/// Only an instance with a server of its own to restart: not one mid-operation, and not a
/// `lost` one, which has no dataset (refresh recovers it).
pub(crate) fn restartable(inst: &InstanceRecord) -> Result<()> {
    if !matches!(inst.status, InstanceStatus::Ready | InstanceStatus::Stopped | InstanceStatus::Failed) {
        return Err(Error::InvalidState(format!(
            "instance {} is {}; only ready, stopped or failed instances can be restarted",
            inst.name,
            inst.status.as_str()
        )));
    }
    Ok(())
}

fn expect_one(changed: usize, name: &str) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::InstanceNotFound(name.to_owned()))
    }
}

fn finish_jobs(tx: &Transaction<'_>, template: Uuid, status: JobStatus, error: Option<&str>, at: i64) -> Result<()> {
    tx.execute(
        "UPDATE import_jobs SET status = ?2, error = ?3, finished_at = ?4 WHERE template_id = ?1 AND status = ?5",
        params![template.to_string(), status.as_str(), error, at, JobStatus::Running.as_str()],
    )?;
    Ok(())
}

fn head_id(conn: &Connection, name: &str) -> Result<Option<Uuid>> {
    Ok(conn
        .query_row("SELECT template_id FROM template_heads WHERE name = ?1", [name], |r| uuid_col(r, 0))
        .optional()?)
}

fn query_template(conn: &Connection, id: Uuid) -> Result<Option<TemplateRecord>> {
    Ok(conn
        .query_row(&format!("SELECT {TEMPLATE_COLS} FROM templates WHERE id = ?1"), [id.to_string()], template_from_row)
        .optional()?)
}

fn query_instance(conn: &Connection, name: &str) -> Result<Option<InstanceRecord>> {
    Ok(conn
        .query_row(&format!("SELECT {INSTANCE_COLS} FROM instances WHERE name = ?1"), [name], instance_from_row)
        .optional()?)
}

fn conversion_error(idx: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, msg.into())
}

fn uuid_col(r: &Row<'_>, idx: usize) -> rusqlite::Result<Uuid> {
    let s: String = r.get(idx)?;
    Uuid::from_str(&s).map_err(|e| conversion_error(idx, format!("bad uuid {s:?}: {e}")))
}

fn opt_uuid_col(r: &Row<'_>, idx: usize) -> rusqlite::Result<Option<Uuid>> {
    let s: Option<String> = r.get(idx)?;
    s.map(|s| Uuid::from_str(&s).map_err(|e| conversion_error(idx, format!("bad uuid {s:?}: {e}")))).transpose()
}

fn enum_col<T: Codec>(r: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = r.get(idx)?;
    T::parse(&s).ok_or_else(|| conversion_error(idx, format!("unknown value {s:?}")))
}

fn template_from_row(r: &Row<'_>) -> rusqlite::Result<TemplateRecord> {
    Ok(TemplateRecord {
        id: uuid_col(r, 0)?,
        name: r.get(1)?,
        status: enum_col(r, 2)?,
        pg_major: r.get(3)?,
        dataset: r.get(4)?,
        snapshot: r.get(5)?,
        created_at: r.get(6)?,
        error: r.get(7)?,
    })
}

fn instance_from_row(r: &Row<'_>) -> rusqlite::Result<InstanceRecord> {
    Ok(InstanceRecord {
        id: uuid_col(r, 0)?,
        name: r.get(1)?,
        template_name: r.get(2)?,
        template_id: uuid_col(r, 3)?,
        origin_template_id: uuid_col(r, 4)?,
        status: enum_col(r, 5)?,
        desired: enum_col(r, 6)?,
        port: r.get(7)?,
        password: r.get(8)?,
        pending_source: opt_uuid_col(r, 9)?,
        restart_attempts: r.get(10)?,
        error: r.get(11)?,
        expires_at: r.get(12)?,
        created_at: r.get(13)?,
        resources: {
            let json: String = r.get(14)?;
            serde_json::from_str(&json).map_err(|e| conversion_error(14, format!("bad resources {json:?}: {e}")))?
        },
    })
}

fn limits_json(limits: &ResourceLimits) -> String {
    serde_json::to_string(limits).expect("limits serialize")
}

fn job_from_row(r: &Row<'_>) -> rusqlite::Result<ImportJobRecord> {
    Ok(ImportJobRecord {
        id: uuid_col(r, 0)?,
        template_id: uuid_col(r, 1)?,
        source: r.get(2)?,
        status: enum_col(r, 3)?,
        log_path: r.get(4)?,
        error: r.get(5)?,
        started_at: r.get(6)?,
        finished_at: r.get(7)?,
    })
}

#[cfg(test)]
mod tests;
