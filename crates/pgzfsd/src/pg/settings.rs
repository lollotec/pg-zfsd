//! Rendering of daemon-managed config that lives outside `pgdata` (DESIGN.md §2, §4).

use std::collections::BTreeMap;
use std::path::Path;

/// `pg_hba.conf`: superuser over the private socket via peer + ident map, the app role over TCP
/// with SCRAM from the allowed CIDRs, nothing else.
pub fn render_hba(app_database: &str, app_role: &str, cidrs: &[String]) -> String {
    let mut out = String::from(
        "# Managed by pg-zfsd; regenerated on every start.\n\
         local   all   postgres   peer map=pgzfsd\n",
    );
    for cidr in cidrs {
        out.push_str(&format!("host    {app_database}   {app_role}   {cidr}   scram-sha-256\n"));
    }
    out
}

/// `pg_ident.conf`: lets the root daemon (and the postgres user) connect as `postgres`.
pub fn render_ident(os_user: &str) -> String {
    format!(
        "# Managed by pg-zfsd.\n\
         pgzfsd   root   postgres\n\
         pgzfsd   {os_user}   postgres\n"
    )
}

/// Settings passed as `-c key=value` to postgres. Command-line settings override the template's
/// postgresql.conf, so per-instance values never have to be written into the data directory.
pub fn instance_settings(
    port: u16,
    socket_dir: &Path,
    conf_dir: &Path,
    listen_addresses: &str,
    profile: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut s = profile.clone();
    s.insert("port".into(), port.to_string());
    s.insert("listen_addresses".into(), listen_addresses.into());
    s.insert("unix_socket_directories".into(), socket_dir.display().to_string());
    s.insert("hba_file".into(), conf_dir.join("pg_hba.conf").display().to_string());
    s.insert("ident_file".into(), conf_dir.join("pg_ident.conf").display().to_string());
    s
}

/// Port of the socket-only cluster used while importing (it only names the socket file).
pub const IMPORT_PORT: u16 = 5432;

/// Settings for the socket-only cluster used while importing a template.
pub fn import_settings(socket_dir: &Path, conf_dir: &Path) -> BTreeMap<String, String> {
    let profile = [
        ("fsync", "off"),
        ("full_page_writes", "off"),
        ("synchronous_commit", "off"),
        ("wal_level", "minimal"),
        ("max_wal_senders", "0"),
        ("autovacuum", "off"),
        ("maintenance_work_mem", "1GB"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    instance_settings(IMPORT_PORT, socket_dir, conf_dir, "", &profile)
}

/// Render settings into one `pg_ctl -o` argument: `-c 'k=v' -c 'k=v' ...`.
/// Values are single-quoted for pg_ctl's shell-like option splitting.
pub fn to_pg_ctl_options(settings: &BTreeMap<String, String>) -> String {
    settings
        .iter()
        .map(|(k, v)| format!("-c {k}='{}'", v.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hba_has_only_peer_superuser_and_app_scram() {
        let hba = render_hba("app", "app", &["10.0.0.0/8".into()]);
        let rules: Vec<_> = hba.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(rules.len(), 2);
        assert!(rules[0].contains("peer map=pgzfsd"));
        assert!(rules[1].contains("10.0.0.0/8") && rules[1].ends_with("scram-sha-256"));
    }

    #[test]
    fn ident_maps_root_to_postgres() {
        assert!(render_ident("postgres").contains("pgzfsd   root   postgres"));
    }

    #[test]
    fn instance_settings_override_profile() {
        let profile = BTreeMap::from([("port".to_owned(), "1".to_owned()), ("fsync".to_owned(), "off".to_owned())]);
        let s = instance_settings(6001, Path::new("/m/run"), Path::new("/m/conf"), "*", &profile);
        assert_eq!(s["port"], "6001");
        assert_eq!(s["fsync"], "off");
        assert_eq!(s["hba_file"], "/m/conf/pg_hba.conf");
    }

    #[test]
    fn pg_ctl_options_quote_values() {
        let s = BTreeMap::from([("listen_addresses".to_owned(), "".to_owned()), ("x".to_owned(), "a'b".to_owned())]);
        assert_eq!(to_pg_ctl_options(&s), "-c listen_addresses='' -c x='a'\\''b'");
    }
}
