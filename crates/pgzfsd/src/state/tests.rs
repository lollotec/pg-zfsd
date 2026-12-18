use std::os::unix::fs::PermissionsExt;

use super::*;

fn limits() -> Limits<'static> {
    Limits { port_range: 6000..=6002, max_instances: 10, port_usable: &|_| true }
}

/// Import and publish a template named `name` created at `at`; returns its id.
fn import(s: &State, name: &str, at: i64) -> Uuid {
    let id = Uuid::new_v4();
    let t = NewTemplate {
        id,
        name: name.into(),
        pg_major: 18,
        dataset: format!("tank/pgzfsd/templates/{id}"),
        snapshot: format!("tank/pgzfsd/templates/{id}@ready"),
        created_at: at,
    };
    s.begin_import(&t, Uuid::new_v4(), "/imports/x.dump", "/logs/x.log").unwrap();
    s.publish_template(id, at + 1).unwrap();
    id
}

fn new_instance(name: &str, template: &str) -> NewInstance {
    NewInstance {
        id: Uuid::new_v4(),
        name: name.into(),
        template_name: template.into(),
        password: "pw".into(),
        expires_at: None,
        created_at: 100,
        resources: Default::default(),
    }
}

#[test]
fn every_enum_variant_round_trips_through_check_constraints() {
    let s = State::open_in_memory().unwrap();
    let t = import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();

    for &status in TemplateStatus::ALL {
        s.conn()
            .execute("UPDATE templates SET status = ?2 WHERE id = ?1", params![t.to_string(), status.as_str()])
            .unwrap();
        assert_eq!(s.template(t).unwrap().unwrap().status, status);
    }
    for &status in InstanceStatus::ALL {
        s.set_instance_status("a", status, None).unwrap();
        assert_eq!(s.instance("a").unwrap().unwrap().status, status);
    }
    for &desired in Desired::ALL {
        s.set_desired("a", desired).unwrap();
        assert_eq!(s.instance("a").unwrap().unwrap().desired, desired);
    }
    for &status in JobStatus::ALL {
        s.conn().execute("UPDATE import_jobs SET status = ?1", [status.as_str()]).unwrap();
        let id: String = s.conn().query_row("SELECT id FROM import_jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(s.import_job(Uuid::from_str(&id).unwrap()).unwrap().unwrap().status, status);
    }
    // And the constraints reject anything else.
    assert!(s.conn().execute("UPDATE instances SET status = 'bogus'", []).is_err());
}

#[test]
fn file_database_is_private_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let s = State::open(&path).unwrap();
    let t = import(&s, "app", 1);
    drop(s);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

    let s = State::open(&path).unwrap();
    assert_eq!(s.head("app").unwrap().unwrap().id, t);
    let version: i64 = s.conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, MIGRATIONS.len() as i64);
}

#[test]
fn refuses_newer_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(State::open(&path).unwrap());
    Connection::open(&path).unwrap().pragma_update(None, "user_version", 999).unwrap();
    assert!(matches!(State::open(&path), Err(Error::State(_))));
}

#[test]
fn foreign_keys_are_enforced() {
    let s = State::open_in_memory().unwrap();
    let t = import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    // Referenced by an instance (and a head): refused.
    assert!(s.delete_template(t).is_err());
    assert!(s.conn().execute("UPDATE instances SET template_id = ?1", [Uuid::new_v4().to_string()]).is_err());
}

#[test]
fn publishing_flips_the_head() {
    let s = State::open_in_memory().unwrap();
    assert!(s.head("app").unwrap().is_none());
    let v1 = import(&s, "app", 1);
    assert_eq!(s.head("app").unwrap().unwrap().id, v1);
    let v2 = import(&s, "app", 2);
    let other = import(&s, "other", 3);
    assert_eq!(s.head("app").unwrap().unwrap().id, v2);
    assert_eq!(s.heads().unwrap(), BTreeMap::from([("app".into(), v2), ("other".into(), other)]));
    assert_eq!(s.templates(Some("app")).unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [v1, v2]);

    // Only an importing template can be published.
    assert!(matches!(s.publish_template(v1, 9), Err(Error::InvalidState(_))));

    let job: String = s
        .conn()
        .query_row("SELECT id FROM import_jobs WHERE template_id = ?1", [v2.to_string()], |r| r.get(0))
        .unwrap();
    let job = s.import_job(Uuid::from_str(&job).unwrap()).unwrap().unwrap();
    assert_eq!((job.status, job.finished_at), (JobStatus::Succeeded, Some(3)));
}

#[test]
fn import_jobs_are_listed_oldest_first_with_their_template_name() {
    let s = State::open_in_memory().unwrap();
    assert!(s.import_jobs(None).unwrap().is_empty());
    let v1 = import(&s, "app", 1);
    let other = import(&s, "other", 2);
    let v2 = import(&s, "app", 3);
    let listed = |name| s.import_jobs(name).unwrap().into_iter().map(|(j, n)| (j.template_id, n)).collect::<Vec<_>>();
    assert_eq!(listed(None), [(v1, "app".into()), (other, "other".into()), (v2, "app".into())]);
    assert_eq!(listed(Some("app")), [(v1, "app".into()), (v2, "app".into())]);
    assert!(listed(Some("nope")).is_empty());
    let (job, _) = &s.import_jobs(Some("other")).unwrap()[0];
    assert_eq!(s.import_job(job.id).unwrap().unwrap().template_id, other);
}

#[test]
fn failed_import_does_not_become_head() {
    let s = State::open_in_memory().unwrap();
    let v1 = import(&s, "app", 1);
    let id = Uuid::new_v4();
    let job = Uuid::new_v4();
    let t = NewTemplate {
        id,
        name: "app".into(),
        pg_major: 18,
        dataset: "d".into(),
        snapshot: "d@ready".into(),
        created_at: 5,
    };
    s.begin_import(&t, job, "src", "log").unwrap();
    s.fail_template(id, "pg_restore failed", 6).unwrap();
    assert_eq!(s.head("app").unwrap().unwrap().id, v1);
    assert_eq!(s.template(id).unwrap().unwrap().status, TemplateStatus::Failed);
    let job = s.import_job(job).unwrap().unwrap();
    assert_eq!((job.status, job.error.as_deref()), (JobStatus::Failed, Some("pg_restore failed")));
}

#[test]
fn create_instance_checks_and_allocates() {
    let s = State::open_in_memory().unwrap();
    assert!(matches!(s.create_instance(&new_instance("a", "app"), &limits()), Err(Error::NoTemplate(_))));
    let t = import(&s, "app", 1);

    let a = s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    assert_eq!((a.port, a.status, a.template_id, a.origin_template_id), (6000, InstanceStatus::Provisioning, t, t));
    assert_eq!(s.create_instance(&new_instance("b", "app"), &limits()).unwrap().port, 6001);
    assert!(matches!(s.create_instance(&new_instance("a", "app"), &limits()), Err(Error::InstanceExists(_))));
    s.create_instance(&new_instance("c", "app"), &limits()).unwrap();
    assert!(matches!(s.create_instance(&new_instance("d", "app"), &limits()), Err(Error::PortsExhausted)));

    // Deleting frees the port.
    assert!(s.delete_instance("a").unwrap());
    assert!(!s.delete_instance("a").unwrap());
    assert_eq!(s.create_instance(&new_instance("d", "app"), &limits()).unwrap().port, 6000);

    let tight = Limits { port_range: 7000..=7100, max_instances: 3, port_usable: &|_| true };
    assert!(matches!(s.create_instance(&new_instance("e", "app"), &tight), Err(Error::InstanceLimit(3))));
}

#[test]
fn ports_busy_on_the_host_are_skipped() {
    let s = State::open_in_memory().unwrap();
    import(&s, "app", 1);
    let busy = Limits { port_usable: &|p| p != 6000, ..limits() };
    assert_eq!(s.create_instance(&new_instance("a", "app"), &busy).unwrap().port, 6001);
    assert_eq!(s.create_instance(&new_instance("b", "app"), &busy).unwrap().port, 6002);
    assert!(matches!(s.create_instance(&new_instance("c", "app"), &busy), Err(Error::PortsExhausted)));
    assert_eq!(s.create_instance(&new_instance("c", "app"), &limits()).unwrap().port, 6000);
}

#[test]
fn refresh_latest_and_origin() {
    let s = State::open_in_memory().unwrap();
    let v1 = import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    // Refresh is refused while provisioning.
    assert!(matches!(s.refresh_target("a", RefreshMode::Latest), Err(Error::InvalidState(_))));
    assert!(matches!(s.begin_refresh("a", v1), Err(Error::InvalidState(_))));
    s.set_instance_status("a", InstanceStatus::Ready, None).unwrap();
    let v2 = import(&s, "app", 2);

    // Origin mode targets v1 and leaves the origin alone. Resolving the target records nothing.
    let (inst, target) = s.refresh_target("a", RefreshMode::Origin).unwrap();
    assert_eq!((inst.status, target.id), (InstanceStatus::Ready, v1));
    assert_eq!(s.instance("a").unwrap().unwrap().status, InstanceStatus::Ready);
    s.begin_refresh("a", v1).unwrap();
    let a = s.finish_refresh("a").unwrap();
    assert_eq!((a.template_id, a.origin_template_id, a.pending_source), (v1, v1, None));

    // Latest mode targets the head and moves the origin with it.
    s.set_instance_status("a", InstanceStatus::Failed, Some("boom")).unwrap();
    s.bump_restart_attempts("a").unwrap();
    let (_, target) = s.refresh_target("a", RefreshMode::Latest).unwrap();
    assert_eq!(target.id, v2);
    let a = s.begin_refresh("a", v2).unwrap();
    assert_eq!((a.status, a.pending_source), (InstanceStatus::Refreshing, Some(v2)));
    let a = s.finish_refresh("a").unwrap();
    assert_eq!((a.template_id, a.origin_template_id), (v2, v2));
    assert_eq!((a.status, a.restart_attempts, a.error), (InstanceStatus::Ready, 0, None));

    assert!(matches!(s.finish_refresh("a"), Err(Error::InvalidState(_))));
    assert!(matches!(s.refresh_target("zz", RefreshMode::Latest), Err(Error::InstanceNotFound(_))));

    // A failed refresh releases its target; only ready templates can be targeted.
    s.begin_refresh("a", v1).unwrap();
    s.fail_refresh("a", "boom").unwrap();
    let a = s.instance("a").unwrap().unwrap();
    assert_eq!((a.status, a.pending_source, a.error.as_deref()), (InstanceStatus::Failed, None, Some("boom")));
    s.fail_template(v1, "gone", 3).unwrap();
    assert!(matches!(s.begin_refresh("a", v1), Err(Error::InvalidState(_))));
    assert_eq!(s.instance("a").unwrap().unwrap().status, InstanceStatus::Failed);
}

#[test]
fn restart_intent() {
    let s = State::open_in_memory().unwrap();
    import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    assert!(matches!(s.begin_restart("zz"), Err(Error::InstanceNotFound(_))));

    // Only ready, stopped and failed instances; the others are left as they are.
    for status in
        [InstanceStatus::Provisioning, InstanceStatus::Refreshing, InstanceStatus::Destroying, InstanceStatus::Lost]
    {
        s.set_instance_status("a", status, Some("why")).unwrap();
        assert!(matches!(s.begin_restart("a"), Err(Error::InvalidState(_))), "{status:?}");
        let a = s.instance("a").unwrap().unwrap();
        assert_eq!((a.status, a.error.as_deref()), (status, Some("why")));
    }

    // A failed (or stopped) one becomes ready and supervised again, with a clean slate.
    for status in [InstanceStatus::Failed, InstanceStatus::Stopped, InstanceStatus::Ready] {
        s.set_instance_status("a", status, Some("gave up")).unwrap();
        s.set_desired("a", Desired::Stopped).unwrap();
        s.bump_restart_attempts("a").unwrap();
        let a = s.begin_restart("a").unwrap();
        assert_eq!(
            (a.status, a.desired, a.restart_attempts, a.error.as_deref()),
            (InstanceStatus::Ready, Desired::Running, 0, None),
            "{status:?}"
        );
        assert_eq!(s.instance("a").unwrap().unwrap(), a);
    }
}

#[test]
fn guarded_transitions() {
    let s = State::open_in_memory().unwrap();
    import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    let lost = [InstanceStatus::Ready, InstanceStatus::Stopped];
    assert!(!s.transition("a", &lost, InstanceStatus::Lost, None).unwrap());
    s.set_instance_status("a", InstanceStatus::Ready, None).unwrap();
    assert!(s.transition("a", &lost, InstanceStatus::Lost, Some("gone")).unwrap());
    let a = s.instance("a").unwrap().unwrap();
    assert_eq!((a.status, a.error.as_deref()), (InstanceStatus::Lost, Some("gone")));
    assert!(matches!(s.transition("zz", &lost, InstanceStatus::Lost, None), Err(Error::InstanceNotFound(_))));
}

#[test]
fn gc_candidates_respect_heads_refs_and_pending() {
    let s = State::open_in_memory().unwrap();
    let v1 = import(&s, "app", 1);
    s.create_instance(&new_instance("a", "app"), &limits()).unwrap();
    s.set_instance_status("a", InstanceStatus::Ready, None).unwrap();
    let v2 = import(&s, "app", 2);
    let v3 = import(&s, "app", 3);
    let v4 = import(&s, "app", 4);

    // v1 is referenced by "a"; v3 is kept as previous; v4 is head.
    assert_eq!(s.gc_candidates(1).unwrap(), BTreeSet::from([v2]));

    // A refresh in flight to v2 pins it (DESIGN.md §4 Template GC).
    s.conn().execute("UPDATE instances SET pending_source = ?1", [v2.to_string()]).unwrap();
    assert_eq!(s.gc_candidates(0).unwrap(), BTreeSet::from([v3]));

    // GC intent, then deletion; the template's import job goes with it. The intent re-checks
    // eligibility: heads and referenced templates are refused.
    assert!(matches!(s.mark_template_gc(v4), Err(Error::InvalidState(_))));
    assert!(matches!(s.mark_template_gc(v1), Err(Error::InvalidState(m)) if m.contains("in use")));
    assert!(matches!(s.mark_template_gc(v2), Err(Error::InvalidState(m)) if m.contains("in use")));
    s.mark_template_gc(v3).unwrap();
    // Once marked, a refresh can no longer target it.
    assert!(matches!(s.begin_refresh("a", v3), Err(Error::InvalidState(_))));
    assert_eq!(s.template(v3).unwrap().unwrap().status, TemplateStatus::Gc);
    s.delete_template(v3).unwrap();
    let jobs: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM import_jobs WHERE template_id = ?1", [v3.to_string()], |r| r.get(0))
        .unwrap();
    assert_eq!(jobs, 0);
    assert!(s.template(v3).unwrap().is_none());
    let _ = v1;
}

#[test]
fn expiry_and_restart_attempts() {
    let s = State::open_in_memory().unwrap();
    import(&s, "app", 1);
    s.create_instance(&NewInstance { expires_at: Some(50), ..new_instance("a", "app") }, &limits()).unwrap();
    s.create_instance(&NewInstance { expires_at: Some(10), ..new_instance("b", "app") }, &limits()).unwrap();
    s.create_instance(&new_instance("c", "app"), &limits()).unwrap();
    assert_eq!(s.expired(49).unwrap(), ["b"]);
    assert_eq!(s.expired(50).unwrap(), ["b", "a"]);
    s.set_expiry("b", None).unwrap();
    assert_eq!(s.expired(100).unwrap(), ["a"]);

    assert_eq!(s.bump_restart_attempts("a").unwrap(), 1);
    assert_eq!(s.bump_restart_attempts("a").unwrap(), 2);
    s.reset_restart_attempts("a").unwrap();
    assert_eq!(s.instance("a").unwrap().unwrap().restart_attempts, 0);
    assert!(matches!(s.bump_restart_attempts("zz"), Err(Error::InstanceNotFound(_))));
    assert!(matches!(s.set_expiry("zz", None), Err(Error::InstanceNotFound(_))));
}

#[test]
fn instance_resources_are_kept() {
    let s = State::open_in_memory().unwrap();
    import(&s, "app", 1);
    let own = pgzfs_types::ResourceLimits { memory_max: Some("2G".into()), tasks_max: Some(300), ..Default::default() };
    let a = s.create_instance(&NewInstance { resources: own.clone(), ..new_instance("a", "app") }, &limits()).unwrap();
    assert_eq!(a.resources, own);
    let b = s.create_instance(&new_instance("b", "app"), &limits()).unwrap();
    assert!(b.resources.is_empty());
    let changed = pgzfs_types::ResourceLimits { cpu_quota: Some("50%".into()), ..Default::default() };
    s.set_instance_resources("b", &changed).unwrap();
    assert_eq!(s.instance("b").unwrap().unwrap().resources, changed);
    assert!(s.set_instance_resources("zz", &changed).is_err());
}

/// A database from before the resources column: existing instances get none of their own.
#[test]
fn migrates_instances_without_resources() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(MIGRATIONS[0]).unwrap();
    conn.pragma_update(None, "user_version", 1).unwrap();
    conn.execute_batch(
        "INSERT INTO templates (id, name, status, pg_major, dataset, snapshot, created_at) \
           VALUES ('00000000-0000-0000-0000-000000000001', 'app', 'ready', 18, 'd', 'd@ready', 1); \
         INSERT INTO instances (id, name, template_name, template_id, origin_template_id, status, port, password, \
                                created_at) \
           VALUES ('00000000-0000-0000-0000-000000000002', 'old', 'app', '00000000-0000-0000-0000-000000000001', \
                   '00000000-0000-0000-0000-000000000001', 'ready', 6000, 'pw', 1);",
    )
    .unwrap();
    let s = State::init(conn).unwrap();
    assert!(s.instance("old").unwrap().unwrap().resources.is_empty());
}
