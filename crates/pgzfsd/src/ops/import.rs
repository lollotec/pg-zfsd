//! Template import job (DESIGN.md §4 Import). Milestone M2.
//!
//! create dataset → initdb → socket-only start → app role/db → extensions → pg_restore
//! (--exit-on-error) → analyze → CHECKPOINT → clean stop → snapshot @ready → readonly=on →
//! one transaction: status=ready + flip template_heads. Any failure destroys the dataset.
