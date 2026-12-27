//! Number formatting shared by every face, so one quantity never reads two ways.
//!
//! A notice core composes as text (`cap`) states rates in the same breath as the progress line does,
//! and the two would drift the moment each kept its own rounding rule. These helpers are pure and
//! carry no terminal knowledge — the CLI's `render` adds colour and column widths on top of them,
//! which is the part that belongs to a face rather than to the library.

use std::time::Duration;

/// `157.1 MiB`, `8.2 KiB`, `903 B`. Below a KiB the number is exact because rounding it would say
/// "0.9 KiB" about a value the caller already knows to the byte.
pub fn human_bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = value as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// `3.1 MiB/s`. A rate is a size with a unit of time appended, so it reuses the size formatting
/// rather than keeping a second rounding rule that could disagree with the first.
pub fn rate_line(bytes_per_second: f64) -> String {
    format!("{}/s", human_bytes(bytes_per_second.max(0.0) as u64))
}

/// A countdown as `m:ss` (or `h:mm:ss` past an hour): `1:04` reads at a glance, where `64s` competes
/// with the rate printed next to it.
pub fn remaining(left: Duration) -> String {
    let seconds = left.as_secs();
    let (hours, rest) = (seconds / 3_600, seconds % 3_600);
    if hours > 0 {
        format!("{hours}:{:02}:{:02}", rest / 60, rest % 60)
    } else {
        format!("{}:{:02}", rest / 60, rest % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_and_its_size_round_the_same_way() {
        // The property this module exists for: `X` and `X/s` are the same number said twice.
        let bytes = 3 * 1024 * 1024 / 2;
        assert_eq!(human_bytes(bytes), "1.5 MiB");
        assert_eq!(rate_line(bytes as f64), "1.5 MiB/s");
    }

    #[test]
    fn bytes_below_a_kib_stay_exact() {
        assert_eq!(human_bytes(903), "903 B");
        assert_eq!(rate_line(903.0), "903 B/s");
    }

    #[test]
    fn a_countdown_widens_only_past_an_hour() {
        assert_eq!(remaining(Duration::from_secs(64)), "1:04");
        assert_eq!(remaining(Duration::from_secs(3_661)), "1:01:01");
    }
}
