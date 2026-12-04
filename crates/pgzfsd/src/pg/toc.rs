//! Reading and filtering a dump's table of contents (`pg_restore -l`) (DESIGN.md §4 Import).
//!
//! Restoring as the app role (`--role=<app>`) cannot create untrusted extensions, nor run
//! `COMMENT ON EXTENSION` for one the superuser created ("must be owner of extension"). So an
//! import restores in three passes, each from a `pg_restore -L` list:
//!
//! 1. [`schema_entries`], as the app role, so the app role owns the dump's schemas.
//! 2. [`extension_entries`], rendered to SQL (`CREATE EXTENSION ... WITH SCHEMA ...`) and run as
//!    superuser. This keeps extensions in the schemas the dump put them in, which now exist.
//! 3. [`main_entries`], everything else except comments on extensions, as the app role.

use std::collections::BTreeSet;

/// Extensions every new cluster already has; never listed as a requirement.
const BUILTIN_EXTENSIONS: &[&str] = &["plpgsql"];

/// Names of the extensions a dump creates (its `EXTENSION - <name>` entries), excluding built-ins.
pub fn required_extensions(toc: &str) -> BTreeSet<String> {
    toc.lines()
        .filter_map(|line| entry_tag(line)?.strip_prefix("EXTENSION - "))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && !BUILTIN_EXTENSIONS.contains(&name.as_str()))
        .collect()
}

/// Pass 1: the `SCHEMA` entries.
pub fn schema_entries(toc: &str) -> String {
    select(toc, |tag| tag.starts_with("SCHEMA - "))
}

/// Pass 2: the `EXTENSION` entries.
pub fn extension_entries(toc: &str) -> String {
    select(toc, |tag| tag.starts_with("EXTENSION - "))
}

/// Pass 3: everything not restored by passes 1 and 2, minus comments on extensions.
pub fn main_entries(toc: &str) -> String {
    select(toc, |tag| {
        !(tag.starts_with("SCHEMA - ") || tag.starts_with("EXTENSION - ") || tag.starts_with("COMMENT - EXTENSION "))
    })
}

/// The `CREATE EXTENSION ...;` statements from `pg_restore --file=-` output for the
/// [`extension_entries`] list. Only these are run, not the whole script, which also contains
/// session settings and, in recent releases, psql meta-commands (`\restrict`) that a server
/// can't execute.
pub fn create_extension_statements(sql: &str) -> Vec<String> {
    sql.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("CREATE EXTENSION ") && l.ends_with(';'))
        .map(str::to_owned)
        .collect()
}

/// Whether a list from [`select`] contains any entry (not just header comments).
pub fn has_entries(list: &str) -> bool {
    list.lines().any(|l| entry_tag(l).is_some())
}

/// Entry lines whose tag satisfies `keep`, plus all comment lines (pg_restore ignores those).
fn select(toc: &str, keep: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(toc.len());
    for line in toc.lines() {
        if entry_tag(line).is_none_or(&keep) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// For an entry line `<dumpId>; <tableoid> <oid> <desc...>`, the part after the two OIDs.
/// Comment lines (`;` first) and headers yield `None`.
fn entry_tag(line: &str) -> Option<&str> {
    let (id, rest) = line.split_once(';')?;
    if id.trim().is_empty() || !id.trim().chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut parts = rest.trim_start().splitn(3, ' ');
    let (tableoid, oid, tag) = (parts.next()?, parts.next()?, parts.next()?);
    (tableoid.chars().all(|c| c.is_ascii_digit()) && oid.chars().all(|c| c.is_ascii_digit())).then_some(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from `pg_restore -l` of a PG16 custom-format dump.
    const TOC: &str = ";\n\
; Archive created at 2026-12-04 18:40:00 UTC\n\
;     dbname: shop\n\
;\n\
; Selected TOC Entries:\n\
;\n\
3; 3079 16422 EXTENSION - dblink \n\
3504; 0 0 COMMENT - EXTENSION dblink \n\
2; 3079 16385 EXTENSION - pgcrypto \n\
3505; 0 0 COMMENT - EXTENSION pgcrypto \n\
4; 3079 16468 EXTENSION - uuid-ossp \n\
3506; 0 0 COMMENT - EXTENSION \"uuid-ossp\" \n\
240; 1255 16480 FUNCTION public n_items() postgres\n\
218; 1259 16470 TABLE public items postgres\n\
3507; 0 0 COMMENT public TABLE items postgres\n\
6; 2615 16400 SCHEMA - ext postgres\n\
3508; 0 0 COMMENT - SCHEMA ext postgres\n";

    #[test]
    fn finds_required_extensions() {
        let exts: Vec<_> = required_extensions(TOC).into_iter().collect();
        assert_eq!(exts, ["dblink", "pgcrypto", "uuid-ossp"]);
        assert!(required_extensions("5; 3079 1 EXTENSION - plpgsql \n").is_empty());
    }

    fn entries(list: &str) -> Vec<&str> {
        list.lines().filter(|l| entry_tag(l).is_some()).collect()
    }

    #[test]
    fn passes_partition_the_toc() {
        assert_eq!(entries(&schema_entries(TOC)), ["6; 2615 16400 SCHEMA - ext postgres"]);
        assert_eq!(entries(&extension_entries(TOC)).len(), 3);
        let main = main_entries(TOC);
        assert!(!main.contains("EXTENSION") && !main.contains("SCHEMA - ext"), "{main}");
        for kept in ["FUNCTION public n_items()", "TABLE public items", "COMMENT public TABLE items", "COMMENT - SCHEMA ext", "; Archive created"] {
            assert!(main.contains(kept), "{kept} missing");
        }
        // Every entry is in exactly one pass, except comments on extensions, which none restore.
        let total = entries(TOC).len();
        let comments_on_extensions = 3;
        assert_eq!(
            entries(&schema_entries(TOC)).len() + entries(&extension_entries(TOC)).len() + entries(&main).len(),
            total - comments_on_extensions
        );
        assert!(has_entries(&main) && !has_entries(&schema_entries(";\n; header\n")));
    }

    #[test]
    fn extracts_create_extension_statements() {
        // `pg_restore --file=-` output from PostgreSQL 16.15.
        let sql = "\\restrict nPenslVBhbmQkZgONORsdmu9pqNX0nqrsTiHCog3gdhIZFxI1tdQ\n\
SET statement_timeout = 0;\n\
SELECT pg_catalog.set_config('search_path', '', false);\n\
--\n\
-- Name: pgcrypto; Type: EXTENSION; Schema: -; Owner: -\n\
--\n\
CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA ext;\n\
CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\" WITH SCHEMA public;\n\
\\unrestrict nPenslVBhbmQkZgONORsdmu9pqNX0nqrsTiHCog3gdhIZFxI1tdQ\n";
        assert_eq!(
            create_extension_statements(sql),
            [
                "CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA ext;",
                "CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\" WITH SCHEMA public;"
            ]
        );
    }

    #[test]
    fn object_names_containing_keywords_are_kept() {
        let toc = "9; 1259 1 TABLE public \"EXTENSION - x\" app\n";
        assert!(required_extensions(toc).is_empty());
        assert_eq!(main_entries(toc), toc);
        assert!(!has_entries(&schema_entries(toc)));
    }
}
