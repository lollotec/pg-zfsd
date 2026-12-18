//! Request handlers and conversions from state records to wire types.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use pgzfs_types as wire;
use uuid::Uuid;

use super::{ApiErr, App};
use crate::daemon::Daemon;
use crate::state::{ImportJobRecord, InstanceRecord, TemplateRecord};
use crate::zfs::Zfs;
use crate::Error;

type Res<T> = Result<T, ApiErr>;
type S<Z> = State<Arc<App<Z>>>;

/// Lines of the job log returned with an import job.
const LOG_TAIL_LINES: usize = 30;

fn bad_request(msg: String) -> ApiErr {
    ApiErr(StatusCode::BAD_REQUEST, "bad_request", msg)
}

fn body<T>(json: Result<Json<T>, JsonRejection>) -> Res<T> {
    json.map(|Json(t)| t).map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiErr(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", e.body_text()),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            ApiErr(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type", e.body_text())
        }
        _ => bad_request(e.body_text()),
    })
}

fn path<T>(p: Result<Path<T>, PathRejection>) -> Res<T> {
    p.map(|Path(t)| t).map_err(|e| bad_request(e.body_text()))
}

pub async fn healthz() -> Json<wire::Health> {
    Json(wire::Health { status: "ok".into(), version: env!("CARGO_PKG_VERSION").into() })
}

// ---- templates ----------------------------------------------------------------------------

pub async fn list_templates<Z: Zfs + 'static>(State(app): S<Z>) -> Res<Json<Vec<wire::Template>>> {
    Ok(Json(templates(&app.daemon, None)?))
}

/// All templates (any status) named `name`; 404 if there are none.
pub async fn get_templates<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
) -> Res<Json<Vec<wire::Template>>> {
    let name = path(name)?;
    crate::names::validate_name(&name)?;
    let list = templates(&app.daemon, Some(&name))?;
    if list.is_empty() {
        return Err(Error::NoTemplate(name).into());
    }
    Ok(Json(list))
}

fn templates<Z: Zfs>(d: &Daemon<Z>, name: Option<&str>) -> crate::Result<Vec<wire::Template>> {
    let heads = d.state.heads()?;
    let mut refs: HashMap<Uuid, u32> = HashMap::new();
    for i in d.state.instances()? {
        let mut ids = vec![i.template_id, i.origin_template_id];
        ids.extend(i.pending_source);
        ids.sort();
        ids.dedup();
        for id in ids {
            *refs.entry(id).or_default() += 1;
        }
    }
    Ok(d.state
        .templates(name)?
        .into_iter()
        .map(|t| template_to_wire(&t, heads.get(&t.name) == Some(&t.id), refs.get(&t.id).copied().unwrap_or(0)))
        .collect())
}

fn template_to_wire(t: &TemplateRecord, is_head: bool, instance_refs: u32) -> wire::Template {
    wire::Template {
        id: t.id,
        name: t.name.clone(),
        status: t.status,
        pg_major: t.pg_major,
        is_head,
        instance_refs,
        created_at: t.created_at,
        error: t.error.clone(),
    }
}

// ---- imports ------------------------------------------------------------------------------

pub async fn start_import<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
    req: Result<Json<wire::ImportRequest>, JsonRejection>,
) -> Res<(StatusCode, Json<wire::ImportAccepted>)> {
    let name = path(name)?;
    let wire::ImportSource::Path { path: dump } = body(req)?.source;
    // Imports run for long: started in the background, not tracked as a request operation.
    let started = app.daemon.start_import(&name, std::path::Path::new(&dump))?;
    Ok((StatusCode::ACCEPTED, Json(wire::ImportAccepted { job_id: started.job_id, template_id: started.template_id })))
}

pub async fn get_import<Z: Zfs + 'static>(
    State(app): S<Z>,
    job_id: Result<Path<Uuid>, PathRejection>,
) -> Res<Json<wire::ImportJob>> {
    let job_id = path(job_id)?;
    let d = &app.daemon;
    let job = d
        .state
        .import_job(job_id)?
        .ok_or_else(|| ApiErr(StatusCode::NOT_FOUND, "job_not_found", format!("import job {job_id} not found")))?;
    let template_name = d.state.template(job.template_id)?.map(|t| t.name).unwrap_or_default();
    Ok(Json(job_to_wire(job, template_name)))
}

pub async fn list_imports<Z: Zfs + 'static>(State(app): S<Z>) -> Res<Json<Vec<wire::ImportJobSummary>>> {
    Ok(Json(import_jobs(&app.daemon, None)?))
}

/// The import jobs of templates named `name`; 404 if there is no such template.
pub async fn get_template_imports<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
) -> Res<Json<Vec<wire::ImportJobSummary>>> {
    let name = path(name)?;
    crate::names::validate_name(&name)?;
    if app.daemon.state.templates(Some(&name))?.is_empty() {
        return Err(Error::NoTemplate(name).into());
    }
    Ok(Json(import_jobs(&app.daemon, Some(&name))?))
}

fn import_jobs<Z: Zfs>(d: &Daemon<Z>, template_name: Option<&str>) -> crate::Result<Vec<wire::ImportJobSummary>> {
    Ok(d.state
        .import_jobs(template_name)?
        .into_iter()
        .map(|(job, template_name)| wire::ImportJobSummary {
            job_id: job.id,
            template_id: job.template_id,
            template_name,
            source: job.source,
            status: job.status,
            error: job.error,
            started_at: job.started_at,
            finished_at: job.finished_at,
        })
        .collect())
}

fn job_to_wire(job: ImportJobRecord, template_name: String) -> wire::ImportJob {
    let log = std::fs::read_to_string(&job.log_path).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    let log_tail = lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].iter().map(|l| l.to_string()).collect();
    wire::ImportJob {
        job_id: job.id,
        template_id: job.template_id,
        template_name,
        source: job.source,
        status: job.status,
        error: job.error,
        log_tail,
        started_at: job.started_at,
        finished_at: job.finished_at,
    }
}

// ---- instances ----------------------------------------------------------------------------

fn instance_to_wire<Z: Zfs>(d: &Daemon<Z>, i: &InstanceRecord) -> wire::Instance {
    wire::Instance {
        name: i.name.clone(),
        status: i.status,
        template_name: i.template_name.clone(),
        template_id: i.template_id,
        origin_template_id: i.origin_template_id,
        port: i.port,
        database_url: d.database_url(i),
        expires_at: i.expires_at,
        created_at: i.created_at,
        restart_attempts: i.restart_attempts,
        error: i.error.clone(),
        resources: i.resources.clone(),
        effective_resources: d.effective_resources(i),
        usage: d.instance_usage(i),
    }
}

pub async fn create_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    req: Result<Json<wire::CreateInstanceRequest>, JsonRejection>,
) -> Res<(StatusCode, Json<wire::Instance>)> {
    let req = body(req)?;
    let p = app.run(|d| async move { d.provision(&req).await }).await?;
    // 201 for a new instance, 200 for an existing one returned as is.
    let status = if p.created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(instance_to_wire(&app.daemon, &p.instance))))
}

pub async fn list_instances<Z: Zfs + 'static>(State(app): S<Z>) -> Res<Json<Vec<wire::Instance>>> {
    let d = &app.daemon;
    Ok(Json(d.state.instances()?.iter().map(|i| instance_to_wire(d, i)).collect()))
}

pub async fn get_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
) -> Res<Json<wire::Instance>> {
    let name = path(name)?;
    crate::names::validate_name(&name)?;
    let d = &app.daemon;
    let inst = d.state.instance(&name)?.ok_or(Error::InstanceNotFound(name))?;
    Ok(Json(instance_to_wire(d, &inst)))
}

pub async fn refresh_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
    req: Result<Json<wire::RefreshRequest>, JsonRejection>,
) -> Res<Json<wire::Instance>> {
    let (name, mode) = (path(name)?, body(req)?.mode);
    let p = app.run(|d| async move { d.refresh(&name, mode).await }).await?;
    Ok(Json(instance_to_wire(&app.daemon, &p.instance)))
}

pub async fn restart_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
) -> Res<Json<wire::Instance>> {
    let name = path(name)?;
    let inst = app.run(|d| async move { d.restart(&name).await }).await?;
    Ok(Json(instance_to_wire(&app.daemon, &inst)))
}

pub async fn extend_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
    req: Result<Json<wire::ExtendRequest>, JsonRejection>,
) -> Res<Json<wire::Instance>> {
    let (name, ttl) = (path(name)?, body(req)?.ttl_secs);
    let inst = app.run(|d| async move { d.extend(&name, ttl).await }).await?;
    Ok(Json(instance_to_wire(&app.daemon, &inst)))
}

pub async fn set_instance_resources<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
    req: Result<Json<wire::SetResourcesRequest>, JsonRejection>,
) -> Res<Json<wire::Instance>> {
    let (name, req) = (path(name)?, body(req)?);
    let inst = app.run(|d| async move { d.set_resources(&name, &req.resources, req.force).await }).await?;
    Ok(Json(instance_to_wire(&app.daemon, &inst)))
}

pub async fn destroy_instance<Z: Zfs + 'static>(
    State(app): S<Z>,
    name: Result<Path<String>, PathRejection>,
) -> Res<StatusCode> {
    let name = path(name)?;
    app.run(|d| async move { d.destroy(&name).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}
