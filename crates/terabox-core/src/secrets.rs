//! Where session material lives: the OS keyring, or a `0600` file when there is no keyring.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Paths;
use crate::error::{Result, TeraBoxError};

/// Keyring service name. Entries are keyed by account email.
pub const SERVICE: &str = "terabox-rs";

/// What a live session needs. `cookies` holds `ndus` and whatever else the API expects.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredSession {
    pub email: String,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    /// Unix seconds of the last successful authentication.
    pub saved_at: i64,
}

/// One schema for the fallback file, so sessions and opted-in passwords coexist.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PrivateStore {
    #[serde(default)]
    sessions: BTreeMap<String, StoredSession>,
    #[serde(default)]
    passwords: BTreeMap<String, String>,
}

pub enum SecretStore {
    Keyring,
    File(PathBuf),
}

impl SecretStore {
    /// Prefer the keyring; fall back to a private file where none is reachable — containers,
    /// headless boxes, or a desktop with no secret service running.
    ///
    /// `TERABOX_NO_KEYRING=1` forces the file backend, which is also how the tests stay
    /// deterministic on a machine that does have a keyring.
    pub fn open(paths: &Paths, email: &str) -> Self {
        if paths.keyring_disabled() {
            return Self::File(paths.session_file.clone());
        }
        let available = keyring::Entry::new(SERVICE, email)
            .map(|entry| matches!(entry.get_password(), Ok(_) | Err(keyring::Error::NoEntry)))
            .unwrap_or(false);
        if available {
            Self::Keyring
        } else {
            Self::File(paths.session_file.clone())
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Keyring => "keyring",
            Self::File(_) => "session file",
        }
    }

    pub fn load_session(&self, email: &str) -> Result<Option<StoredSession>> {
        match self {
            Self::Keyring => match entry(email)?.get_password() {
                Ok(raw) => Ok(Some(serde_json::from_str(&raw).map_err(msg)?)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(msg(e.to_string())),
            },
            Self::File(path) => Ok(read_store(path)?.sessions.get(email).cloned()),
        }
    }

    pub fn save_session(&self, session: &StoredSession) -> Result<()> {
        match self {
            Self::Keyring => entry(&session.email)?
                .set_password(&serde_json::to_string(session).map_err(msg)?)
                .map_err(|e| msg(e.to_string())),
            Self::File(path) => {
                let mut store = read_store(path)?;
                store
                    .sessions
                    .insert(session.email.clone(), session.clone());
                write_store(path, &store)
            }
        }
    }

    /// The password is its own entry, so `--save-password` stays a discrete, deletable thing.
    pub fn save_password(&self, email: &str, password: &str) -> Result<()> {
        match self {
            Self::Keyring => entry(&format!("{email}:password"))?
                .set_password(password)
                .map_err(|e| msg(e.to_string())),
            Self::File(path) => {
                let mut store = read_store(path)?;
                store
                    .passwords
                    .insert(email.to_string(), password.to_string());
                write_store(path, &store)
            }
        }
    }

    pub fn load_password(&self, email: &str) -> Result<Option<String>> {
        match self {
            Self::Keyring => match entry(&format!("{email}:password"))?.get_password() {
                Ok(password) => Ok(Some(password)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(msg(e.to_string())),
            },
            Self::File(path) => Ok(read_store(path)?.passwords.get(email).cloned()),
        }
    }

    /// Delete everything held for one identity: the session and the opted-in password together.
    /// Logging out means the account cannot act any more, and a password left behind would let it.
    ///
    /// A missing entry is success — there is nothing left to remove — but a keyring that refuses is
    /// reported, because a logout that silently kept a live session would be a lie.
    pub fn delete(&self, email: &str) -> Result<()> {
        match self {
            Self::Keyring => {
                for name in [email.to_string(), format!("{email}:password")] {
                    match entry(&name)?.delete_credential() {
                        Ok(()) | Err(keyring::Error::NoEntry) => {}
                        Err(e) => return Err(msg(e.to_string())),
                    }
                }
                Ok(())
            }
            Self::File(path) => {
                let mut store = read_store(path)?;
                store.sessions.remove(email);
                store.passwords.remove(email);
                write_store(path, &store)
            }
        }
    }
}

fn read_store(path: &Path) -> Result<PrivateStore> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(msg),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(PrivateStore::default()),
        Err(e) => Err(msg(format!("{}: {e}", path.display()))),
    }
}

/// Written private before any secret lands in it, and never world-readable afterwards. On Windows
/// the file sits inside the user profile, where the ACL already restricts it to that user.
fn write_store(path: &Path, store: &PrivateStore) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(msg)?;
    }
    let text = serde_json::to_string_pretty(store).map_err(msg)?;
    std::fs::write(path, text).map_err(msg)?;
    set_private(path)
}

#[cfg(unix)]
fn set_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(msg)
}

#[cfg(not(unix))]
fn set_private(_path: &Path) -> Result<()> {
    Ok(())
}

fn entry(email: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, email).map_err(|e| msg(e.to_string()))
}

fn msg(e: impl std::fmt::Display) -> TeraBoxError {
    TeraBoxError::Storage(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(email: &str) -> StoredSession {
        StoredSession {
            email: email.to_string(),
            cookies: [("ndus".to_string(), "TOKENVALUE".to_string())].into(),
            saved_at: 1_700_000_000,
        }
    }

    /// A temp path that does not depend on the host having a keyring daemon.
    fn file_store(dir: &Path) -> SecretStore {
        SecretStore::File(dir.join("session.json"))
    }

    #[test]
    fn file_fallback_round_trips_session_and_password() {
        let dir = std::env::temp_dir().join(format!("terabox-secrets-{}", std::process::id()));
        let store = file_store(&dir);

        store.save_session(&session("me@example.com")).unwrap();
        store.save_password("me@example.com", "hunter2").unwrap();

        let loaded = store
            .load_session("me@example.com")
            .unwrap()
            .expect("session stored");
        assert_eq!(loaded.cookies["ndus"], "TOKENVALUE");
        assert_eq!(
            store.load_password("me@example.com").unwrap().as_deref(),
            Some("hunter2")
        );
        assert_eq!(store.load_session("other@example.com").unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn delete_removes_the_session_and_the_opted_in_password() {
        let dir = std::env::temp_dir().join(format!("terabox-delete-{}", std::process::id()));
        let store = file_store(&dir);
        store.save_session(&session("me@example.com")).unwrap();
        store.save_password("me@example.com", "hunter2").unwrap();

        store.delete("me@example.com").unwrap();
        assert_eq!(store.load_session("me@example.com").unwrap(), None);
        assert_eq!(store.load_password("me@example.com").unwrap(), None);
        // Deleting what is already gone is a success: the state the caller wanted is the state now.
        store.delete("me@example.com").unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn fallback_file_is_owner_readable_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("terabox-mode-{}", std::process::id()));
        let store = file_store(&dir);
        store.save_session(&session("me@example.com")).unwrap();

        let mode = std::fs::metadata(dir.join("session.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "secrets file mode is {mode:o}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
