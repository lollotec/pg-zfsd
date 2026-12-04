//! Reading and filtering a dump's table of contents (`pg_restore -l`) (DESIGN.md §4 Import).
//!
//! Restoring as the app role (`--role=<app>`) cannot run `COMMENT ON EXTENSION` for an extension
//! the superuser created ("must be owner of extension"), and cannot create untrusted extensions.
//! So the daemon creates the extensions a dump needs itself, as superuser, and restores from a
//! TOC list without the `EXTENSION` and `COMMENT - EXTENSION` entries.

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

/// The TOC without extension entries and comments on extensions, for `pg_restore -L`.
pub fn without_extension_entries(toc: &str) -> String {
    let mut out = String::with_capacity(toc.len());
    for line in toc.lines() {
        let skip = entry_tag(line)
            .is_some_and(|tag| tag.starts_with("EXTENSION - ") || tag.starts_with("COMMENT - EXTENSION "));
        if !skip {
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
3507; 0 0 COMMENT public TABLE items postgres\n";

    #[test]
    fn finds_required_extensions() {
        let exts: Vec<_> = required_extensions(TOC).into_iter().collect();
        assert_eq!(exts, ["dblink", "pgcrypto", "uuid-ossp"]);
        assert!(required_extensions("5; 3079 1 EXTENSION - plpgsql \n").is_empty());
    }

    #[test]
    fn filters_only_extension_entries() {
        let filtered = without_extension_entries(TOC);
        assert!(!filtered.contains("EXTENSION"), "{filtered}");
        for kept in ["FUNCTION public n_items()", "TABLE public items", "COMMENT public TABLE items", "; Archive created"] {
            assert!(filtered.contains(kept), "{kept} missing");
        }
    }

    #[test]
    fn object_names_containing_extension_are_kept() {
        let toc = "9; 1259 1 TABLE public \"EXTENSION - x\" app\n";
        assert!(required_extensions(toc).is_empty());
        assert_eq!(without_extension_entries(toc), toc);
    }
}
