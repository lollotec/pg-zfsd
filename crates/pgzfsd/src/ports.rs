//! Port allocation for instances (DESIGN.md §4 Provision). The authoritative uniqueness
//! constraint is `instances.port UNIQUE` in SQLite; this picks a candidate inside that transaction.
//!
//! A port free in the database may still be taken by some other program on the host. Without a
//! check, every provision would pick that same lowest port and fail, so candidates are also
//! probed ([`tcp_port_free`]) and busy ones skipped.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use crate::{Error, Result};

/// Lowest port in `range` that is not in `used` and passes `usable`.
pub fn allocate(range: &RangeInclusive<u16>, used: &BTreeSet<u16>, usable: &dyn Fn(u16) -> bool) -> Result<u16> {
    range
        .clone()
        .find(|p| !used.contains(p) && usable(*p))
        .ok_or(Error::PortsExhausted)
}

/// Whether nothing on the host is listening on TCP `port` (IPv4 or IPv6, any address).
pub fn tcp_port_free(port: u16) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
    let v4 = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok();
    // Only "in use" means taken: other errors (no IPv6 support, EAFNOSUPPORT, or no IPv6
    // address) mean nothing can be listening there.
    let v6 = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::AddrInUse,
    };
    v4 && v6
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_lowest_free() {
        let used = BTreeSet::from([6000, 6001, 6003]);
        assert_eq!(allocate(&(6000..=6010), &used, &|_| true).unwrap(), 6002);
        assert_eq!(allocate(&(6000..=6010), &used, &|p| p != 6002).unwrap(), 6004);
    }

    #[test]
    fn exhausted() {
        let used = BTreeSet::from([6000, 6001]);
        assert!(matches!(allocate(&(6000..=6001), &used, &|_| true), Err(Error::PortsExhausted)));
    }

    #[test]
    fn probe_sees_a_listener() {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!tcp_port_free(port));
        drop(l);
        // Another test may briefly take the released ephemeral port: allow a few tries.
        assert!((0..50).any(|_| tcp_port_free(port) || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            false
        }));
    }
}
