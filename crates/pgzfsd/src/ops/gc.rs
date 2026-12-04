//! Template garbage collection (DESIGN.md §4 Template GC).
//!
//! Eligibility is a pure function over state ([`eligible`]) so it can be tested exhaustively.
//! [`Daemon::gc`] then, per candidate: cross-checks that `zfs get clones <tid>@ready` is empty;
//! records the intent (status `gc`, which re-checks eligibility in the same write transaction);
//! destroys the dataset; deletes the row. A template left in `gc` by a crash is finished by the
//! next pass. Runs after destroy, refresh and import, and at startup.

use std::collections::{BTreeSet, HashSet};

use pgzfs_types::TemplateStatus;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::state::TemplateRecord;
use crate::zfs::Zfs;
use crate::{Error, Result};

impl<Z: Zfs> Daemon<Z> {
    /// One GC pass. Returns the templates destroyed. A template that can't be collected now is
    /// skipped (and logged), not an error.
    pub async fn gc(&self) -> Result<Vec<Uuid>> {
        let _gc = self.gc_lock.lock().await;
        let mut destroyed = Vec::new();

        // Interrupted passes first: their intent is already recorded.
        let marked = self.state.templates(None)?.into_iter().filter(|t| t.status == TemplateStatus::Gc);
        let candidates = self.state.gc_candidates(self.cfg.keep_previous)?;
        let mut todo: Vec<TemplateRecord> = marked.collect();
        for id in candidates {
            if let Some(t) = self.state.template(id)? {
                todo.push(t);
            }
        }

        for t in todo {
            match self.zfs.clones_of(&t.snapshot).await {
                Ok(clones) if !clones.is_empty() => {
                    tracing::warn!(template = %t.id, ?clones, "template unreferenced in state but still has clones; keeping it");
                    continue;
                }
                Ok(_) | Err(Error::DatasetNotFound(_)) => {}
                Err(e) => {
                    tracing::warn!(template = %t.id, error = %e, "could not list the template's clones; keeping it");
                    continue;
                }
            }
            if let Err(e) = self.state.mark_template_gc(t.id) {
                tracing::debug!(template = %t.id, error = %e, "no longer collectable");
                continue;
            }
            if let Err(e) = self.zfs.destroy_recursive(&t.dataset).await {
                tracing::warn!(template = %t.id, error = %e, "destroying template dataset failed; will retry");
                continue;
            }
            self.state.delete_template(t.id)?;
            tracing::info!(template = %t.id, name = %t.name, "template collected");
            destroyed.push(t.id);
        }
        Ok(destroyed)
    }

    /// [`Daemon::gc`] after an operation that may have released a template: failures are
    /// logged, never returned, since the operation itself succeeded.
    pub(crate) async fn gc_quietly(&self) {
        if let Err(e) = self.gc().await {
            tracing::warn!(error = %e, "template GC failed");
        }
    }
}

#[derive(Debug, Clone)]
pub struct TemplateRow {
    pub id: Uuid,
    pub name: String,
    pub ready: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct InstanceRefs {
    pub template_id: Uuid,
    pub origin_template_id: Uuid,
    /// Target of an in-flight refresh.
    pub pending_source: Option<Uuid>,
}

/// Ready templates that may be destroyed: not a head, not among the `keep_previous` newest
/// non-head ready templates of their name, and not referenced by any instance as current,
/// origin, or pending refresh source.
pub fn eligible(
    templates: &[TemplateRow],
    heads: &HashSet<Uuid>,
    instances: &[InstanceRefs],
    keep_previous: usize,
) -> BTreeSet<Uuid> {
    let referenced: HashSet<Uuid> = instances
        .iter()
        .flat_map(|i| [Some(i.template_id), Some(i.origin_template_id), i.pending_source])
        .flatten()
        .collect();

    let mut names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();

    let mut out = BTreeSet::new();
    for name in names {
        let mut previous: Vec<&TemplateRow> = templates
            .iter()
            .filter(|t| t.name == name && t.ready && !heads.contains(&t.id))
            .collect();
        previous.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        out.extend(
            previous
                .into_iter()
                .skip(keep_previous)
                .map(|t| t.id)
                .filter(|id| !referenced.contains(id)),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: u128, name: &str, at: i64) -> TemplateRow {
        TemplateRow { id: Uuid::from_u128(n), name: name.into(), ready: true, created_at: at }
    }
    fn refs(cur: u128, origin: u128, pending: Option<u128>) -> InstanceRefs {
        InstanceRefs {
            template_id: Uuid::from_u128(cur),
            origin_template_id: Uuid::from_u128(origin),
            pending_source: pending.map(Uuid::from_u128),
        }
    }

    #[test]
    fn keeps_head_and_previous() {
        let ts = [t(1, "a", 1), t(2, "a", 2), t(3, "a", 3), t(4, "a", 4)];
        let heads = HashSet::from([Uuid::from_u128(4)]);
        let got = eligible(&ts, &heads, &[], 1);
        assert_eq!(got, BTreeSet::from([Uuid::from_u128(1), Uuid::from_u128(2)]));
    }

    #[test]
    fn referenced_templates_survive() {
        let ts = [t(1, "a", 1), t(2, "a", 2), t(3, "a", 3), t(4, "a", 4)];
        let heads = HashSet::from([Uuid::from_u128(4)]);
        // 1 is an origin, 2 is a pending refresh target.
        let inst = [refs(4, 1, None), refs(3, 3, Some(2))];
        assert!(eligible(&ts, &heads, &inst, 0).is_empty());
    }

    #[test]
    fn names_are_independent_and_unready_skipped() {
        let mut importing = t(5, "b", 5);
        importing.ready = false;
        let ts = [t(1, "a", 1), t(2, "a", 2), t(3, "b", 3), importing];
        let heads = HashSet::from([Uuid::from_u128(2), Uuid::from_u128(3)]);
        assert_eq!(eligible(&ts, &heads, &[], 0), BTreeSet::from([Uuid::from_u128(1)]));
    }
}
