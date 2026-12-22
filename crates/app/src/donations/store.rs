//! Encrypted per-tab donation token persistence backed by [`bks_auth::store`].
//!
//! Raw Streamlabs Socket API tokens and StreamElements JWTs are **never** stored
//! in `tabs.json`. Instead, each tab that enables donations gets an opaque
//! `donation_key` in `tabs.json`, and the actual tokens live in the OS keyring
//! (Windows Credential Manager, DPAPI-encrypted at rest) under a single
//! `donation_tokens` secret map, cached in memory so UI reads never block.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use super::DonationTokens;

const SECRET_STORE_NAME: &str = "donation_tokens";

type TokenMap = HashMap<String, DonationTokens>;

fn cache() -> &'static RwLock<TokenMap> {
    static CACHE: OnceLock<RwLock<TokenMap>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let loaded = match bks_auth::store::load_secret::<TokenMap>(SECRET_STORE_NAME) {
            Ok(Some(mut map)) => {
                map.retain(|_, v| {
                    v.normalize();
                    !v.is_empty()
                });
                map
            }
            Ok(None) => HashMap::new(),
            Err(err) => {
                tracing::warn!("failed to load saved donation tokens: {err:#}");
                HashMap::new()
            }
        };
        RwLock::new(loaded)
    })
}

fn persist(map: &TokenMap) {
    let res = if map.is_empty() {
        bks_auth::store::clear_secret(SECRET_STORE_NAME)
    } else {
        bks_auth::store::save_secret(SECRET_STORE_NAME, map)
    };
    if let Err(err) = res {
        tracing::warn!("failed to save donation tokens: {err:#}");
    }
}

/// Offloads blocking OS-keyring persistence onto the background blocking pool,
/// serializing writes and re-reading the latest in-memory cache snapshot so
/// rapid edits can never overwrite newer tokens with an older snapshot.
fn persist_async() {
    crate::bridge::runtime().spawn_blocking(|| {
        static PERSIST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = PERSIST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let snapshot = cache().read().unwrap_or_else(|e| e.into_inner()).clone();
        persist(&snapshot);
    });
}

/// Generates a fresh, opaque non-secret key for linking a [`crate::tabs::TabConfig`]
/// to its encrypted token entry.
pub fn generate_key() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u128(now);
    h1.write_u64(seq);
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u32(std::process::id());
    h2.write_u64(h1.finish());
    format!("don_{:016x}{:016x}", h1.finish(), h2.finish())
}

/// Returns the saved donation tokens for `key` (or empty if none).
pub fn get_tokens(key: Option<&str>) -> DonationTokens {
    let Some(key) = key.filter(|k| !k.trim().is_empty()) else {
        return DonationTokens::default();
    };
    cache()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .cloned()
        .unwrap_or_default()
}

/// Saves or clears donation tokens for `key`, updating the in-memory cache
/// immediately and persisting asynchronously to the OS keyring.
pub fn set_tokens(key: &str, mut tokens: DonationTokens) {
    if key.trim().is_empty() {
        return;
    }
    tokens.normalize();
    {
        let mut map = cache().write().unwrap_or_else(|e| e.into_inner());
        if tokens.is_empty() {
            map.remove(key);
        } else {
            map.insert(key.to_string(), tokens);
        }
    }
    persist_async();
}

/// Removes the secret entry for `key` (called when a tab is closed and no other
/// tab references the same `donation_key`).
pub fn remove_key(key: &str) {
    if key.trim().is_empty() {
        return;
    }
    {
        let mut map = cache().write().unwrap_or_else(|e| e.into_inner());
        if map.remove(key).is_none() {
            return;
        }
    }
    persist_async();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_unique_and_non_empty() {
        let a = generate_key();
        let b = generate_key();
        assert!(a.starts_with("don_"));
        assert!(b.starts_with("don_"));
        assert_ne!(a, b);
    }
}
