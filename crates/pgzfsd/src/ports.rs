//! Port allocation for instances (DESIGN.md §4 Provision). The authoritative uniqueness
//! constraint is `instances.port UNIQUE` in SQLite; this picks a candidate inside that transaction.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use crate::{Error, Result};

/// Lowest port in `range` that is not in `used`.
pub fn allocate(range: &RangeInclusive<u16>, used: &BTreeSet<u16>) -> Result<u16> {
    range
        .clone()
        .find(|p| !used.contains(p))
        .ok_or(Error::PortsExhausted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_lowest_free() {
        let used = BTreeSet::from([6000, 6001, 6003]);
        assert_eq!(allocate(&(6000..=6010), &used).unwrap(), 6002);
    }

    #[test]
    fn exhausted() {
        let used = BTreeSet::from([6000, 6001]);
        assert!(matches!(allocate(&(6000..=6001), &used), Err(Error::PortsExhausted)));
    }
}
