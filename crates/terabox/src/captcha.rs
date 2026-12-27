//! Showing the captcha. The path is always printed; an inline image is a bonus when the terminal
//! can take it.

use base64::Engine;
use std::io::{IsTerminal, Write};

/// Kitty graphics (Ghostty, Konsole, WezTerm, foot) and iTerm2 inline are both a base64 payload in
/// one escape sequence. Sixel is skipped: it needs a device-attributes round trip for a tiny image.
pub fn show(image: &[u8], path: &str) {
    if std::io::stderr().is_terminal() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(image);
        if std::env::var("KITTY_WINDOW_ID").is_ok() || is_ghostty() {
            eprint!("\x1b_Ga=T,f=100;{encoded}\x1b\\");
        } else if std::env::var("ITERM_SESSION_ID").is_ok() {
            eprint!("\x1b]1337;File=inline=1:{encoded}\x07");
        }
        let _ = std::io::stderr().flush();
    }
    eprintln!("captcha image: {path}");
}

fn is_ghostty() -> bool {
    std::env::var("TERM_PROGRAM").is_ok_and(|program| program == "ghostty")
}
