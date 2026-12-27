//! Getting credentials without ever putting one in argv.

use std::io::{BufRead, IsTerminal, Write, stderr};

use terabox_core::error::{Result, TeraBoxError};
use zeroize::Zeroize;

/// Whether we can read an answer back from a human.
pub fn has_tty() -> bool {
    std::io::stdin().is_terminal()
}

pub fn line(question: &str) -> Result<String> {
    if !has_tty() {
        return Err(TeraBoxError::AuthRequired);
    }
    eprint!("{question}");
    let _ = stderr().flush();
    let mut value = String::new();
    std::io::stdin()
        .read_line(&mut value)
        .map_err(|e| TeraBoxError::Internal(e.to_string()))?;
    Ok(value.trim().to_string())
}

pub fn email(explicit: Option<&str>) -> Result<String> {
    match explicit {
        Some(email) => Ok(email.to_string()),
        None => match std::env::var("TERABOX_EMAIL") {
            Ok(email) => Ok(email),
            Err(_) if has_tty() => line("TeraBox email: "),
            Err(_) => Err(TeraBoxError::AuthRequired),
        },
    }
}

/// Password, in priority order: stdin flag, `TERABOX_PASSWORD`, then a hidden prompt. A literal
/// flag is deliberately absent — it would be readable in `ps` and shell history.
pub fn password(from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut line_buf = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line_buf)
            .map_err(|e| TeraBoxError::Internal(e.to_string()))?;
        let trimmed = line_buf.trim_end_matches(['\n', '\r']).to_string();
        line_buf.zeroize();
        return Ok(trimmed);
    }
    if let Ok(value) = std::env::var("TERABOX_PASSWORD") {
        return Ok(value);
    }
    rpassword::prompt_password("Password: ").map_err(|e| TeraBoxError::Internal(e.to_string()))
}
