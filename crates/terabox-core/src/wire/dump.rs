//! Append-only JSONL dump of sanitized wire traffic, for a live run to become a test fixture.
//!
//! [`DumpWriter::record`] takes a [`Captured`], which only [`Captured::build`] can produce, so the
//! writer has no path to an unredacted value.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::AsyncWriteExt;

use super::redact::Captured;
use crate::error::{Result, TeraBoxError};

pub struct DumpWriter {
    path: std::path::PathBuf,
    file: tokio::fs::File,
}

impl DumpWriter {
    /// Create or append to the dump file. Parents are created so `--wire-dump` works on a bare box.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| TeraBoxError::Storage(e.to_string()))?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
            .map_err(|e| TeraBoxError::Storage(e.to_string()))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    /// Append one sanitized exchange as a single JSON line, stamped at write time so the redaction
    /// type carries no clock.
    pub async fn record(&mut self, captured: &Captured) -> Result<()> {
        let mut line =
            serde_json::to_value(captured).map_err(|e| TeraBoxError::Internal(e.to_string()))?;
        line.as_object_mut()
            .expect("captured serializes to a map")
            .insert("ts".to_string(), serde_json::json!(timestamp()));
        let line =
            serde_json::to_string(&line).map_err(|e| TeraBoxError::Internal(e.to_string()))?;
        self.file
            .write_all(line.as_bytes())
            .await
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", self.path.display())))?;
        self.file
            .write_all(b"\n")
            .await
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", self.path.display())))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Wall-clock stamp for a dump line, without a date-time dependency.
pub fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:.3}", now.as_secs_f64())
}
