//! Presentation-only formatting: the same facts the CLI renders, shaped for a window.
//! No business logic lives here — sizes, dates and paths arrive from core already decided.

/// Human bytes, binary units, one decimal above KiB — the CLI's shape.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

pub fn rate(bps: f64) -> String {
    if bps <= 0.0 {
        return "—".to_string();
    }
    format!("{}/s", bytes(bps as u64))
}

/// A countdown that never invents precision: whole seconds under a minute, then minutes.
pub fn eta(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "—".to_string();
    }
    let s = secs.ceil() as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// `YYYY-MM-DD HH:MM` in UTC, computed from the unix stamp without a calendar crate.
pub fn date(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since the epoch to (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// How long ago a partial last moved, in the coarse words a person scans.
pub fn age(secs: u64) -> String {
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Shorten a long name from the middle, keeping both ends — a path's tail is its identity.
pub fn middle(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let head = keep * 2 / 3;
    let tail = keep - head;
    let chars: Vec<char> = s.chars().collect();
    let head: String = chars[..head].iter().collect();
    let tail: String = chars[chars.len() - tail..].iter().collect();
    format!("{head}…{tail}")
}

/// A file's path relative to the directory a pull writes into, for transfer rows.
pub fn rel(path: &str, dir: &str) -> String {
    let dir = dir.trim_end_matches('/');
    match path.strip_prefix(&format!("{dir}/")) {
        Some(rest) => rest.to_string(),
        None => path.to_string(),
    }
}

/// Join a drive folder and a child name with exactly one '/': the root "/" must not
/// become "//name", and a trailing slash on the parent must not double either.
pub fn drive_join(parent: &str, name: &str) -> String {
    let parent = parent.trim_end_matches('/');
    let name = name.trim_start_matches('/');
    format!("{parent}/{name}")
}

/// The folder a drive path sits in: everything up to the last '/', and "/" for anything
/// directly under the root (or a bare name). The way home from a search result.
pub fn parent(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
        _ => "/".to_string(),
    }
}

/// Which icon family a file name belongs to.
pub fn file_kind(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "mp4" | "mkv" | "mov" | "avi"
        | "mp3" | "flac" | "wav" | "m4a" | "webm" => "media",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso" => "archive",
        _ => "file",
    }
}

pub fn is_video(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "flv" | "m4v" | "ts"
    )
}

/// The initial an avatar wears: first letter of the handle, uppercased.
pub fn initial(label: &str) -> String {
    label
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

#[cfg(test)]
mod tests {
    use super::{drive_join, parent};

    #[test]
    fn the_root_joins_without_a_double_slash() {
        assert_eq!(drive_join("/", "Docs"), "/Docs");
        assert_eq!(drive_join("", "Docs"), "/Docs");
    }

    #[test]
    fn a_trailing_slash_on_the_parent_does_not_double() {
        assert_eq!(drive_join("/Photos/", "2024"), "/Photos/2024");
        assert_eq!(drive_join("/Photos", "2024"), "/Photos/2024");
        assert_eq!(drive_join("/a/b/", "c"), "/a/b/c");
    }

    #[test]
    fn a_paths_parent_is_its_folder() {
        assert_eq!(parent("/Photos/2024/a.jpg"), "/Photos/2024");
        assert_eq!(parent("/a.jpg"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(parent("bare"), "/");
    }
}
