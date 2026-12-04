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
            let mut map = self.inner.lock().expect("lock map poisoned");
            map.entry(key.to_owned()).or_default().clone()
        };
        m.lock_owned().await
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
}
