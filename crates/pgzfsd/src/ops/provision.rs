//! Provision (DESIGN.md §4 Provision). Milestone M2.
//!
//! Reading `template_heads` and inserting the instance row (with its template reference) happen in
//! one transaction, so GC can never remove a template from under an in-flight provision.
