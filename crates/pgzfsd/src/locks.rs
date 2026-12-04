//! Per-instance and per-template-name async locks (DESIGN.md §4).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Map of name → async mutex. Guards are owned so they can be held across `.await`.
#[derive(Default)]
pub struct KeyedLocks {
    inner: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl KeyedLocks {
    pub async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let m = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Drop entries nobody holds or waits for (only the map's reference is left), so
            // generated keys don't accumulate. Safe under the map lock: a waiter always holds a
            // clone of the Arc.
            map.retain(|k, m| k == key || Arc::strong_count(m) > 1);
            map.entry(key.to_owned()).or_default().clone()
        };
        m.lock_owned().await
    }

    /// Like [`KeyedLocks::lock`], but `None` instead of waiting if the key is held.
    pub fn try_lock(&self, key: &str) -> Option<OwnedMutexGuard<()>> {
        let m = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|k, m| k == key || Arc::strong_count(m) > 1);
            map.entry(key.to_owned()).or_default().clone()
        };
        m.try_lock_owned().ok()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn same_key_serializes_different_keys_do_not() {
        let locks = KeyedLocks::default();
        let _a = locks.lock("a").await;
        let _b = locks.lock("b").await; // must not deadlock
        let m = locks.inner.lock().unwrap().get("a").unwrap().clone();
        assert!(m.try_lock().is_err());
    }

    #[tokio::test]
    async fn try_lock_does_not_wait() {
        let locks = KeyedLocks::default();
        let held = locks.lock("a").await;
        assert!(locks.try_lock("a").is_none());
        assert!(locks.try_lock("b").is_some());
        drop(held);
        assert!(locks.try_lock("a").is_some());
    }

    #[tokio::test]
    async fn unused_entries_are_pruned() {
        let locks = KeyedLocks::default();
        for i in 0..10 {
            drop(locks.lock(&format!("k{i}")).await);
        }
        let held = locks.lock("held").await;
        assert_eq!(locks.len(), 1);
        drop(locks.lock("other").await);
        assert_eq!(locks.len(), 2, "held entry survives pruning");
        drop(held);
    }
}
