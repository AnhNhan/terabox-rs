//! The pending verification challenge, so a login can finish in a later invocation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Paths;
use crate::error::{Result, TeraBoxError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChallengeKind {
    /// A code the server sent to the account's email.
    Code,
    /// An image the user has to read.
    Captcha,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingChallenge {
    pub email: String,
    pub kind: ChallengeKind,
    /// Unix seconds. The server's own deadline is what makes an abandoned login expire.
    pub expires_at: i64,
}

impl PendingChallenge {
    pub fn is_stale(&self, now: i64) -> bool {
        now >= self.expires_at
    }
}

pub struct ChallengeStore {
    paths: Paths,
}

impl ChallengeStore {
    pub fn new(paths: Paths) -> Self {
        Self { paths }
    }

    /// Keyed by a hash of the email so no address appears in a filename.
    fn path(&self, email: &str) -> PathBuf {
        let digest = Sha256::digest(email.to_lowercase().as_bytes());
        let short: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
        self.paths.challenges_dir.join(format!("{short}.json"))
    }

    pub fn save(&self, challenge: &PendingChallenge) -> Result<()> {
        std::fs::create_dir_all(&self.paths.challenges_dir).map_err(storage)?;
        let text = serde_json::to_string_pretty(challenge).map_err(storage)?;
        std::fs::write(self.path(&challenge.email), text).map_err(storage)
    }

    /// A stale record reads as absent and is removed, so an abandoned login never wedges the account.
    pub fn take(&self, email: &str, now: i64) -> Result<Option<PendingChallenge>> {
        let path = self.path(email);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(None);
        };
        match serde_json::from_str::<PendingChallenge>(&text) {
            Ok(challenge) if challenge.is_stale(now) => {
                let _ = std::fs::remove_file(&path);
                Ok(None)
            }
            Ok(challenge) => Ok(Some(challenge)),
            // An unreadable record cannot be honoured either.
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                Ok(None)
            }
        }
    }

    pub fn path_for(&self, email: &str) -> PathBuf {
        self.path(email)
    }

    pub fn clear(&self, email: &str) {
        let _ = std::fs::remove_file(self.path(email));
    }
}

fn storage(e: impl std::fmt::Display) -> TeraBoxError {
    TeraBoxError::Storage(e.to_string())
}
