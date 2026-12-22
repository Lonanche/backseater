//! OAuth credential persistence: stores platform credentials in the OS keyring
//! on Windows (Credential Manager, DPAPI-encrypted at rest — protects tokens in
//! config-dir backups/synced folders/shared zips, though not against same-user
//! malware; the entries are visible under Generic Credentials / `cmdkey /list`).
//! If the keyring errors, a plaintext JSON file in
//! `<config>/backseater/<name>.json` is the fallback so login still works (a
//! successful save then moves the credentials into the keyring and deletes the
//! file). Non-Windows platforms keep the plaintext file until they're ported
//! (matches the app's Windows-first support).
//!
//! Non-secret app persistence (settings, tabs, caches) lives in `crates/app`'s
//! own `storage` module, not here.

use std::path::PathBuf;

use anyhow::Context;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// The keyring service name credentials are filed under.
#[cfg(windows)]
const KEYRING_SERVICE: &str = "backseater";

fn path(name: &str) -> anyhow::Result<PathBuf> {
    let dir = dirs::config_dir()
        .context("no OS config dir")?
        .join("backseater");
    Ok(dir.join(format!("{name}.json")))
}

/// Writes a plaintext credential fallback to `<config>/backseater/<name>.json`
/// via a sibling temp file + rename, restricting permissions to owner-only
/// (`0600`) on Unix.
fn save_plaintext_secret<T: Serialize>(name: &str, creds: &T) -> anyhow::Result<()> {
    let path = path(name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("creating config dir")?;
    }
    let json = serde_json::to_string_pretty(creds)?;
    write_atomic(&path, json.as_bytes(), true)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn write_atomic(path: &std::path::Path, bytes: &[u8], secret: bool) -> std::io::Result<()> {
    use std::io::Write;

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp = PathBuf::from(tmp_name);

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret;
        let mut f = opts.open(&tmp)?;
        let res = f.write_all(bytes).and_then(|()| f.sync_all());
        drop(f);
        if let Err(err) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }

    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Loads a legacy/fallback plaintext credential file from
/// `<config>/backseater/<name>.json`, or `None` if it does not exist yet.
fn load<T: DeserializeOwned>(name: &str) -> anyhow::Result<Option<T>> {
    let path = path(name)?;
    load_path(&path)
}

fn load_path<T: DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(json) => Ok(Some(
            serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Removes a legacy/fallback plaintext credential file
/// (`<config>/backseater/<name>.json`). Succeeds if it did not exist.
fn clear(name: &str) -> anyhow::Result<()> {
    let path = path(name)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// The keyring entry for `name`, or `None` (with a warning) if the keyring
/// itself is unavailable — callers then fall back to the plaintext file.
/// The target is set explicitly to `backseater.<name>` — it's what Credential
/// Manager displays, and the crate's default (`<name>.backseater`) reads
/// backwards there.
#[cfg(windows)]
fn keyring_entry(name: &str) -> Option<keyring::Entry> {
    let target = format!("{KEYRING_SERVICE}.{name}");
    match keyring::Entry::new_with_target(&target, KEYRING_SERVICE, name) {
        Ok(entry) => Some(entry),
        Err(e) => {
            tracing::warn!("OS keyring unavailable for {name}: {e}");
            None
        }
    }
}

/// Saves a credential: into the OS keyring where supported (removing any legacy
/// plaintext file), else the plaintext file.
pub fn save_secret<T: Serialize>(name: &str, value: &T) -> anyhow::Result<()> {
    #[cfg(windows)]
    if let Some(entry) = keyring_entry(name) {
        let json = serde_json::to_string(value)?;
        match entry.set_password(&json) {
            Ok(()) => {
                // A stale plaintext copy would shadow nothing (keyring is read
                // first) but shouldn't linger on disk.
                if let Err(err) = clear(name) {
                    tracing::warn!(
                        "removing stale plaintext credentials for {name} failed: {err:#}"
                    );
                }
                return Ok(());
            }
            Err(e) => {
                tracing::warn!("keyring save failed for {name}, using the file instead: {e}");
                // Remove any stale keyring entry so `load_secret` (which checks
                // the keyring first) doesn't shadow the fresher fallback file
                // with an old pre-refresh token on next launch.
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => {}
                    Err(del_err) => {
                        tracing::warn!("removing stale keyring entry for {name} failed: {del_err}");
                    }
                }
            }
        }
    }
    save_plaintext_secret(name, value)
}

/// Loads a credential: from the OS keyring where supported, else the plaintext
/// file. A file that predates the keyring (or was written while it was broken)
/// still loads via the fallback; the next successful [`save_secret`] puts the
/// credentials in the keyring and deletes it.
pub fn load_secret<T: DeserializeOwned>(name: &str) -> anyhow::Result<Option<T>> {
    #[cfg(windows)]
    if let Some(entry) = keyring_entry(name) {
        match entry.get_password() {
            Ok(json) => {
                return Ok(Some(
                    serde_json::from_str(&json)
                        .with_context(|| format!("parsing saved credentials ({name})"))?,
                ));
            }
            Err(keyring::Error::NoEntry) => {}
            Err(e) => {
                tracing::warn!("keyring read failed for {name}, using the file instead: {e}");
            }
        }
    }
    load(name)
}

/// Removes a credential from the keyring and any plaintext file (logout).
/// Succeeds if there was nothing stored.
pub fn clear_secret(name: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    if let Some(entry) = keyring_entry(name) {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => tracing::warn!("keyring delete failed for {name}: {e}"),
        }
    }
    clear(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_succeeds_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "bks-auth-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("config.json");

        write_atomic(&target, b"{\"ok\":true}\n", false).unwrap();
        write_atomic(&target, b"{\"ok\":2}\n", false).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"{\"ok\":2}\n");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("config.json")]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_path_reports_actual_filename_on_parse_error() {
        let dir = std::env::temp_dir().join(format!(
            "bks-auth-load-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("missing.json");
        assert_eq!(load_path::<serde_json::Value>(&missing).unwrap(), None);

        let valid = dir.join("tabs.json");
        std::fs::write(&valid, r#"{"active":1}"#).unwrap();
        assert_eq!(
            load_path::<serde_json::Value>(&valid).unwrap(),
            Some(serde_json::json!({"active": 1}))
        );

        let corrupt = dir.join("settings.json");
        std::fs::write(&corrupt, "{not valid json").unwrap();
        let err = load_path::<serde_json::Value>(&corrupt).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("settings.json"), "got: {msg}");
        assert!(msg.contains("parsing "), "got: {msg}");
        assert!(!msg.contains("saved credentials"), "got: {msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
