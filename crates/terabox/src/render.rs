//! Output rendering for the two human modes and the machine mode, plus the exit-code map.
//!
//! Byte, rate and countdown formatting are re-exported from `terabox_core::fmt` rather than defined
//! here: a throughput verdict composed in core quotes the same numbers this file lays out, and two
//! rounding rules would drift. What stays here is what only a face can own — the date column, whose
//! clock no library report needs, plus columns, colour and the exit-code map.

use std::io::IsTerminal;
use std::path::Path;

use terabox_core::error::TeraBoxError;
use terabox_core::transfer;

/// Where a pull puts its bytes, said once and in full.
///
/// Every file line after this one is relative to this directory, so the pair answers both questions a
/// transfer raises — where, and which file — without a 600-file pull spending its whole output on the
/// same absolute prefix. A relative `--to` is widened here rather than repeated as typed, because the
/// point of the line is a location the user can `cd` to afterwards.
pub fn destination_line(dir: &Path) -> String {
    let full = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    format!("→ {}", full.display())
}

/// A path as the run's own base sees it: the part past `base` when it sits under it, and the path as
/// given otherwise. `base` is the directory [`destination_line`] announced for a pull, or the working
/// directory for a push's local side — whichever end the user already knows.
///
/// The fallback carries the weight: a push's local path is whatever was typed, and one outside the
/// working directory has no shorter true name, so it keeps the long one rather than a lie full of
/// `../`. A leading `./` is dropped for the same reason it is never worth reading.
pub fn rel(base: Option<&Path>, path: &Path) -> String {
    if let Some(rest) = base.and_then(|b| path.strip_prefix(b).ok())
        && !rest.as_os_str().is_empty()
    {
        return rest.display().to_string();
    }
    let text = path.display().to_string();
    match text.strip_prefix("./") {
        Some(stripped) if !stripped.is_empty() => stripped.to_string(),
        _ => text,
    }
}

/// One line for a finished file: `+` moved bytes, `=` nothing moved. Shared by the bar face and the
/// plain-line face so a piped run and a terminal run describe the same event in the same words.
///
/// `base` is the directory the run announced, and the file is named inside it: the destination is one
/// fact stated once, not a prefix paid again per file.
pub fn outcome_line(outcome: &transfer::Outcome, base: Option<&Path>) -> String {
    let size = human_bytes(outcome.bytes);
    let target = rel(base, &outcome.target);
    match outcome.disposition {
        transfer::Disposition::AlreadyComplete => format!("= {target} ({size})"),
        transfer::Disposition::Downloaded => {
            let resumed = if outcome.resumed_from > 0 {
                format!(", resumed at {}", human_bytes(outcome.resumed_from))
            } else {
                String::new()
            };
            format!("+ {target} ({size}{resumed})")
        }
    }
}

/// One line for a finished upload: the local path, the drive path it became, and how much of it this
/// run did not have to send. Held apart from [`outcome_line`] because the two moves carry different
/// facts — a download knows the file it wrote, an upload knows the blocks the server already had.
///
/// `base` shortens the local side against the working directory; the drive side stays whole because it
/// is the answer to where the file went, not a prefix the lines share.
pub fn upload_line(outcome: &terabox_core::upload::Outcome, base: Option<&Path>) -> String {
    let size = human_bytes(outcome.bytes);
    let resumed = if outcome.resumed_blocks > 0 {
        format!(", {} blocks already there", outcome.resumed_blocks)
    } else {
        String::new()
    };
    format!(
        "+ {} → {} ({size}{resumed})",
        rel(base, &outcome.local),
        outcome.target
    )
}

/// One line for a push's skipped file: the drive already held it, same name and length, so
/// nothing moved. `=` because `+` would claim bytes this run did not send; the same marker the
/// download side uses for a file it left alone.
pub fn skipped_line(path: &str, bytes: u64) -> String {
    format!("= {path} ({})", human_bytes(bytes))
}

/// A duration as an age: `41s`, `7m`, `3h`, `9d`. One unit, because a column of ages is scanned, not
/// read, and `2d 4h 13m` in every cell makes the row impossible to compare.
pub fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// `3.1 MiB/s`, `157.1 MiB`, `1:04`.
///
/// The formatting itself lives in `terabox_core::fmt` because a throughput notice composed in core
/// quotes the same rates as this line, and two rounding rules would drift the first time one of them
/// was tuned. Re-exported here so every call site keeps reading as `render::…`.
pub use terabox_core::fmt::{human_bytes, rate_line, remaining};

/// Every listing row is `{size:>10}  {date:>16}  {name}`. Ten characters covers `1023.9 TiB`, the
/// widest thing `human_bytes` can emit, and sixteen is exactly `YYYY-MM-DD HH:MM`.
const SIZE_WIDTH: usize = 10;
const DATE_WIDTH: usize = 16;
const UNKNOWN: &str = "-";

/// One row of a listing, shared by `ls` and `link` so the two cannot drift apart.
///
/// Colour is applied **after** width padding: an escape sequence inside a padded field counts as
/// characters, so dimming first would re-break the very alignment the field widths exist to create.
/// That is why the formatter, not its callers, owns the dimming.
pub fn row(
    is_dir: bool,
    size: Option<u64>,
    mtime: Option<u64>,
    name: String,
    note: &str,
) -> String {
    // A directory's size is not information — the API reports 0, which reads as an empty file — so
    // `d` takes the size column and the row shape needs no kind column of its own. It is dimmed with
    // the rest of the column: the eye scans names, and a bright `d` pulled focus the way a bright
    // measurement would.
    let size_cell = if is_dir {
        "d".to_string()
    } else {
        size.map_or_else(|| UNKNOWN.to_string(), human_bytes)
    };
    format!(
        "{}  {}  {}{}",
        dim(&right(&size_cell, SIZE_WIDTH)),
        dim(&right(
            &mtime.map_or_else(|| UNKNOWN.to_string(), date),
            DATE_WIDTH
        )),
        name,
        dim(note)
    )
}

/// Right-align in a fixed width. Counted in characters, not bytes, so a name or note that carries
/// non-ASCII text still lands in the right column.
pub fn right(value: &str, width: usize) -> String {
    let pad = width.saturating_sub(value.chars().count());
    format!("{}{value}", " ".repeat(pad))
}

/// Grey for secondary columns and annotations only. `90` is a fixed bright-black grey (faint's look
/// depends on theme blending), and `0` is a full SGR reset so nothing after it can inherit the tint.
/// Emitted only when stdout is a terminal and `NO_COLOR` is unset, so pipes and `--json` stay plain
/// bytes.
pub fn dim(note: &str) -> String {
    paint(note, use_color())
}

/// Split out so the escape sequence itself is testable: `dim()` cannot be exercised directly because
/// a test's stdout is never a terminal.
fn paint(note: &str, color: bool) -> String {
    if note.is_empty() || !color {
        return note.to_string();
    }
    format!("\x1b[90m{note}\x1b[0m")
}

fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        && std::io::stdout().is_terminal()
}

/// Unix seconds as `YYYY-MM-DD HH:MM` UTC. Howard Hinnant's civil-from-days, shifted to the epoch: a
/// listing is a report, not a clock, and this keeps a date crate out of the binary.
pub fn date(seconds: u64) -> String {
    let secs = seconds as i64;
    let (clock, days) = (secs.rem_euclid(86_400), secs.div_euclid(86_400) + 719_468);
    let era = (if days >= 0 { days } else { days - 146_096 }) / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        clock / 3_600,
        (clock % 3_600) / 60
    )
}

/// A run that finished and came back short. Not an error — the report says what arrived and what
/// did not — but not `0` either, because `0` has to mean "everything you asked for is here" or a
/// script cannot tell a whole folder from one that quietly came back short, or a complete search
/// from a walk the server stopped partway. Two things earn it today: a pull that lost files, and a
/// search whose walk was refused mid-way and kept the pages it paid for. Kept out of the error map
/// because there is no `TeraBoxError`: the operation finished and explained itself.
pub const PARTIAL: u8 = 9;

/// A run the user stopped — Ctrl+C or a Cancel button. 130 is the SIGINT convention (128 + signal
/// 2): a script that already branches on a signal-killed command reads a graceful cancel the same
/// way, and the number stays distinct from every failure class, because nothing failed.
pub const CANCELLED: u8 = 130;

/// The server's frequency control refused this account and the client's own waits did not outlast
/// it. Its own number rather than `7` (network) because the retry decision differs: a transport
/// failure is re-run when the connection is better, a throttle is re-run when the *window* has
/// passed, and a cron that retries the second one as eagerly as the first keeps earning it.
pub const RATE_LIMITED: u8 = 10;

/// The binary owns the numbers; core only owns the variants.
pub fn exit_code(error: &TeraBoxError) -> u8 {
    match error {
        // A cancelled run names itself with the SIGINT convention rather than a failure class:
        // the user stopped it, and the bytes on disk are kept resumable.
        TeraBoxError::Cancelled => CANCELLED,
        // "Accounts exist, none was chosen" is the same news to a caller as "nothing to act as":
        // both mean the command ran against no session, and both are fixed by the same kind of step.
        TeraBoxError::AuthRequired | TeraBoxError::NoActiveAccount(_) => 3,
        // Naming a profile that is not registered, or re-logining over a different account without
        // --force, is the command as written being wrong: clap's number.
        TeraBoxError::NoSuchAccount(_) | TeraBoxError::ProfileExists(..) => 2,
        TeraBoxError::AuthExpired => 4,
        // A refused share password is the same credential class as a refused account password:
        // the secret offered was wrong, and the fix is the right secret, not a retry.
        TeraBoxError::WrongPassword | TeraBoxError::SharePasswordWrong => 5,
        // Both challenge failures share a code: a script treats "the server gated the action
        // behind a challenge we could not clear" identically whichever challenge it was.
        TeraBoxError::ChallengeUnresolvable | TeraBoxError::CaptchaUnsolved => 6,
        TeraBoxError::HttpStatus { .. } => 8,
        // Throttled, not broken: the request was fine and the server said "not now" — see
        // [`RATE_LIMITED`] for why it is not filed with the transport failures.
        TeraBoxError::RateLimited { .. } => RATE_LIMITED,
        // The idle watchdog is a transport failure by another name: the connection died,
        // it just never bothered to say so.
        TeraBoxError::Network(_) | TeraBoxError::Stalled { .. } => 7,
        // Both guards are "the command as written does not mean what you asked for", which is the
        // same class clap's argument errors live in, so they share its number rather than adding two
        // codes for what a script handles identically.
        TeraBoxError::NeedsRecursive(_) | TeraBoxError::DriveRoot(_) => 2,
        // A name already taken in the drive is the same class of refusal: nothing failed, the
        // command simply did not say what to do about a file that is already there. A script that
        // wants it replaced passes --force and gets 0.
        TeraBoxError::TargetExists(_) => 2,
        // "You did not authorise this delete" is the command as written being incomplete — the
        // missing word is --yes — so it shares the usage class rather than reading as a client
        // failure in a script's error log.
        TeraBoxError::ConfirmationRequired => 2,
        _ => 1,
    }
}

/// One envelope for every command: `{"ok":true,"data":…}` or `{"ok":false,"error":{…}}`.
pub struct Out {
    pub json: bool,
}

impl Out {
    /// Emit a successful result. The JSON side serializes the ops type as-is, so machine output
    /// cannot drift from the library types; the human text is only built when it will be printed.
    pub fn emit(&self, data: &impl serde::Serialize, human: impl FnOnce() -> String) {
        if self.json {
            println!(
                "{}",
                serde_json::to_string(&Ok_ { ok: true, data }).expect("serializable")
            );
        } else {
            println!("{}", human());
        }
    }

    pub fn error(&self, error: &TeraBoxError) {
        if self.json {
            let report = Err_ {
                ok: false,
                error: Error {
                    kind: error.kind(),
                    message: error.to_string(),
                    hint: error.hint(),
                },
            };
            println!("{}", serde_json::to_string(&report).expect("serializable"));
        } else {
            eprintln!("error: {error}");
            if let Some(hint) = error.hint() {
                eprintln!("hint: {hint}");
            }
        }
    }
}

#[derive(serde::Serialize)]
struct Ok_<'a, T: serde::Serialize> {
    ok: bool,
    data: &'a T,
}

#[derive(serde::Serialize)]
struct Err_ {
    ok: bool,
    error: Error,
}

#[derive(serde::Serialize)]
struct Error {
    kind: &'static str,
    message: String,
    hint: Option<&'static str>,
}

#[cfg(test)]
mod tests {
    use super::{
        DATE_WIDTH, RATE_LIMITED, date, destination_line, exit_code, outcome_line, paint, rel,
        right, row, upload_line,
    };
    use std::path::Path;

    fn pull(target: &str, bytes: u64) -> terabox_core::transfer::Outcome {
        terabox_core::transfer::Outcome {
            target: target.into(),
            bytes,
            disposition: terabox_core::transfer::Disposition::Downloaded,
            resumed_from: 0,
            md5: None,
            md5_expected: None,
            md5_matched: None,
            md5_provenance: None,
        }
    }

    fn push(local: &str, target: &str, bytes: u64) -> terabox_core::upload::Outcome {
        terabox_core::upload::Outcome {
            target: target.to_string(),
            renamed: false,
            local: local.into(),
            bytes,
            route: terabox_core::upload::Route::Single,
            resumed_blocks: 0,
            md5_expected: None,
            md5: None,
            md5_matched: None,
            md5_provenance: None,
            stored_size: None,
            fs_id: None,
        }
    }

    /// The whole point of the change: a folder pull says where it is writing once, and then spends
    /// every file line on the file rather than on the prefix.
    #[test]
    fn a_downloaded_file_is_named_inside_the_directory_that_was_announced() {
        let base = Path::new("/home/me/Downloads/stuff");
        let line = outcome_line(
            &pull("/home/me/Downloads/stuff/clip.mp4", 4_300),
            Some(base),
        );
        assert_eq!(line, "+ clip.mp4 (4.2 KiB)", "got {line:?}");
        // A deeper file keeps its path inside the destination, because the tree is the information.
        let deep = outcome_line(
            &pull("/home/me/Downloads/stuff/a/b/clip.mp4", 1),
            Some(base),
        );
        assert_eq!(deep, "+ a/b/clip.mp4 (1 B)", "got {deep:?}");
    }

    /// The fallback is what keeps the shortening honest: a path that is not under the base cannot be
    /// described by a relative lie, so it is printed as it was given — which is also what a
    /// single-file run does, where the one line is the only statement of the full path.
    #[test]
    fn a_path_outside_its_base_keeps_the_name_it_was_given() {
        assert_eq!(
            rel(
                Some(Path::new("/home/me/in")),
                Path::new("/elsewhere/x.bin")
            ),
            "/elsewhere/x.bin"
        );
        // No base at all, so nothing is known to shorten against.
        assert_eq!(rel(None, Path::new("/home/me/x.bin")), "/home/me/x.bin");
        // A typed `./` carries no information but does cost a column of alignment.
        assert_eq!(rel(None, Path::new("./photos/a.bin")), "photos/a.bin");
        // ... and a bare `.` keeps itself rather than becoming an empty cell.
        assert_eq!(rel(None, Path::new(".")), ".");
    }

    /// A push shortens only its local side: the drive path is the answer to where the bytes went, and
    /// the one fact a `put` line exists to carry.
    #[test]
    fn an_upload_shortens_the_local_side_and_names_the_drive_in_full() {
        let line = upload_line(
            &push("/home/me/src/photos/a.bin", "/docs/photos/a.bin", 1_024),
            Some(Path::new("/home/me")),
        );
        assert_eq!(line, "+ src/photos/a.bin → /docs/photos/a.bin (1.0 KiB)");
    }

    #[test]
    fn the_destination_is_said_in_full_even_when_it_was_typed_relative() {
        // An absolute one is shown exactly as it is.
        assert_eq!(
            destination_line(Path::new("/home/me/Downloads/stuff")),
            "→ /home/me/Downloads/stuff"
        );
        // A relative `--to` is widened, because the line's job is a location to return to later.
        let widened = destination_line(Path::new("./stuff"));
        assert!(
            widened.starts_with("→ ") && widened.ends_with("/stuff") && !widened.starts_with("→ ."),
            "got {widened:?}"
        );
    }

    /// The account-selection failures keep the codes a script already branches on: "nothing to act
    /// as" is 3 whichever reason it has, and "you named the wrong thing" is clap's 2.
    #[test]
    fn the_account_errors_keep_their_exit_classes() {
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::AuthRequired),
            3
        );
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::NoActiveAccount(2)),
            3
        );
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::NoSuchAccount(
                "wrok".into()
            )),
            2
        );
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::ProfileExists(
                "work".into(),
                "m***@work.com".into()
            )),
            2
        );
        // The unauthorised-delete guard is a usage refusal, not a client failure: a script has
        // to be able to branch on the missing --yes.
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::ConfirmationRequired),
            2
        );
        // A refused share password shares the account-password class: the secret was wrong.
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::SharePasswordWrong),
            5
        );
    }

    /// A cancelled run keeps the SIGINT convention — 130, the number a script already reads as
    /// "stopped by signal 2" — and never a failure class: the user stopped it, nothing went wrong.
    #[test]
    fn a_cancelled_run_exits_with_the_sigint_convention() {
        assert_eq!(
            exit_code(&terabox_core::error::TeraBoxError::Cancelled),
            130
        );
    }

    /// A throttled run gets its own number, and a `--json` caller its own kind: the retry a
    /// throttle asks for is "wait for the window", which is not the retry a dead connection asks
    /// for, so a script must be able to tell them apart without reading the message.
    #[test]
    fn a_throttled_run_exits_rate_limited() {
        let error = terabox_core::error::TeraBoxError::RateLimited {
            endpoint: "api/search".to_string(),
            errno: 31034,
            waited_secs: 7,
            retry_after_secs: None,
        };
        assert_eq!(exit_code(&error), RATE_LIMITED);
        assert_eq!(RATE_LIMITED, 10);
        assert_eq!(error.kind(), "RateLimited");
        assert!(
            error.to_string().contains("waited 7s"),
            "the patience it spent is part of the news: {error}"
        );
        assert!(!error.to_string().contains("unmapped"), "{error}");
    }

    #[test]
    fn missing_metadata_keeps_the_name_in_its_column() {
        let known = row(false, Some(4_300), Some(0), "notes.txt".into(), "");
        let unknown = row(false, None, None, "clip.mp4".into(), "");
        // Every present date is exactly DATE_WIDTH, so the two rows must start their names at the
        // same offset; the `-` marks the absence without moving anything.
        assert_eq!(
            known.find("notes.txt").expect("name"),
            unknown.find("clip.mp4").expect("name")
        );
    }

    #[test]
    fn a_directory_reports_its_kind_in_the_size_column() {
        let line = row(true, Some(0), Some(0), "photos/".into(), "");
        assert!(line.contains('d'), "got {line:?}");
        assert!(
            !line.contains("0 B"),
            "a directory must not read as an empty file"
        );
    }

    #[test]
    fn an_empty_file_still_shows_its_size() {
        assert!(row(false, Some(0), None, "x".into(), "").contains("0 B"));
    }

    #[test]
    fn grey_wraps_the_cell_only_and_fully_resets() {
        let painted = paint("  (not listed)", true);
        assert!(painted.starts_with("\x1b[90m"), "got {painted:?}");
        assert!(
            painted.ends_with("\x1b[0m"),
            "unterminated colour: {painted:?}"
        );
        // The escape sequence must not swallow the note's own text.
        assert_eq!(
            painted.trim_end_matches("\x1b[0m"),
            "\x1b[90m  (not listed)"
        );
        assert_eq!(paint("", true), "", "nothing to colour");
        assert_eq!(paint("  x", false), "  x");
    }

    #[test]
    fn padding_counts_characters_not_bytes() {
        assert_eq!(right("1.1 GiB", 10), "   1.1 GiB");
        assert_eq!(right("d", 10), "         d");
        // Wide than the field: no negative repeat, which would panic.
        assert_eq!(right("├── ", 2), "├── ");
        assert_eq!(right("é", 3).chars().count(), 3);
    }

    // A date is the one column every row must agree on, so the civil-from-days arithmetic is checked
    // against dates whose values are known independently: the epoch, a leap day, and a year that
    // crosses the March boundary the algorithm shifts the calendar at.
    #[test]
    fn a_date_is_fixed_width_and_correct() {
        assert_eq!(date(0), "1970-01-01 00:00");
        assert_eq!(date(86_399), "1970-01-01 23:59");
        assert_eq!(date(1_735_689_600), "2025-01-01 00:00");
        assert_eq!(date(1_741_651_200), "2025-03-11 00:00");
        // A leap day, and a century year that is *not* a leap year — the two cases the divisor chain
        // in civil-from-days exists to get right.
        assert_eq!(date(1_709_193_600), "2024-02-29 08:00");
        assert_eq!(date(4_102_444_800), "2100-01-01 00:00");
        for seconds in [0u64, 1, 86_399, 1_709_193_600, 1_741_651_200, 4_102_444_800] {
            assert_eq!(date(seconds).chars().count(), DATE_WIDTH, "{seconds}");
        }
    }
}
