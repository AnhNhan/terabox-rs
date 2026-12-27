//! Rendering the progress event stream: bars on a terminal that owns its stderr, plain lines when
//! piped, one JSON object per line under `--json`.
//!
//! Core says what is happening and what the run's own throughput means; this decides how it looks. All
//! three renderings read the same events, so a scripted run and a human run cannot disagree about how
//! far a transfer got — and neither is derived from the other, which is how a piped `terabox get` ends
//! up printing exactly the per-file lines the terminal path replaced.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use terabox_core::progress::{Event, RateWindow, Reporter};
use terabox_core::transfer::Disposition;

use crate::render;

const RATE_UPDATE_INTERVAL: Duration = Duration::from_millis(500);

/// Cached aggregate rate/ETA snapshot updated at most at 2 Hz ([`RATE_UPDATE_INTERVAL`]) so
/// fast progress-bar repaints do not flicker throughput or ETA figures on every chunk.
#[derive(Default)]
struct RateDisplay {
    last_updated: Option<Instant>,
    rate: f64,
    average: f64,
    eta: Option<Duration>,
}

impl RateDisplay {
    fn snapshot_at(
        &mut self,
        now: Instant,
        force: bool,
        compute: impl FnOnce() -> (f64, f64, Option<Duration>),
    ) -> (f64, f64, Option<Duration>) {
        let due = force
            || self
                .last_updated
                .is_none_or(|t| now.duration_since(t) >= RATE_UPDATE_INTERVAL);
        if due {
            let (rate, average, eta) = compute();
            self.rate = rate;
            self.average = average;
            self.eta = eta;
            self.last_updated = Some(now);
        }
        (self.rate, self.average, self.eta)
    }
}

/// The bar face. Its accumulation lives here rather than in the events: core says what happened, and
/// the arithmetic over what a *denominator* means — totals, the ETA's window, which files are counted
/// once and which twice — belongs to the thing drawing it. (`RateWindow` and the throughput verdict are
/// the deliberate exception: they are judgements every face must share, so they live in core.)
struct Bars {
    multi: MultiProgress,
    total: ProgressBar,
    /// Rows by the id that opened them, so a finished or failed file retires its own row instead of
    /// leaving a bar behind for every file that ever moved.
    rows: Mutex<HashMap<u64, ProgressBar>>,
    window: Mutex<RateWindow>,
    rate_display: Mutex<RateDisplay>,
    /// Bytes accounted as present on disk: a resumed `.part` head start, plus every chunk received,
    /// plus files that were already complete. This is the bar's position and it moves on every chunk,
    /// so a 100 MB file animates while it downloads rather than jumping when it ends.
    on_disk: AtomicU64,
    /// The denominator: sizes the drive declared for files we have heard about. It grows while the walk
    /// is still finding files, which is why an ETA is withheld until the total is final.
    ///
    /// Note this counts bytes the *drive* says exist while `on_disk` counts bytes that *arrived*. Those
    /// are different measurements and can differ by a little for the same file (see `transfer` on the
    /// stored digest), so the bar clamps its length to whichever is larger rather than pretending they
    /// are one quantity.
    declared: AtomicU64,
    files: AtomicU64,
    /// Set once `Planned` arrived: the totals are exact and complete, so per-file events move the
    /// bar's *position* only. Counting them into `files`/`declared` as well would double the
    /// denominator — a resumed 645-file share ended at "645/1290" before this flag existed.
    planned: AtomicBool,
    settled: AtomicU64,
    /// Rows opened and not yet retired. The divisor of the per-file rate, and a counter rather than
    /// `rows.len()` because a file whose size the drive never named opens no row while still
    /// occupying a connection.
    in_flight: AtomicU64,
    /// True once `Planned` arrived or the walk ended: after that no further file can appear, so the
    /// counts are complete and an ETA is arithmetic instead of a guess.
    final_total: AtomicBool,
    /// Whether a single file is being pulled: one file needs the aggregate bar only, a second row
    /// saying the same thing would be noise.
    folder: AtomicBool,
    /// The directory a pull announced, which every file line after it is named inside. `None` for a
    /// push, whose files are named against the working directory instead.
    dest: Mutex<Option<PathBuf>>,
    /// This process's working directory, taken once: the base a push's local paths are shortened
    /// against, and the reason `put ~/src/photos` reads as `photos/a.bin` rather than a wall of
    /// absolute paths.
    cwd: Option<PathBuf>,
}

impl Bars {
    fn new() -> Self {
        Self::with_draw_target(ProgressDrawTarget::stderr())
    }

    fn with_draw_target(target: ProgressDrawTarget) -> Self {
        let multi = MultiProgress::with_draw_target(target);
        let total = multi.add(
            ProgressBar::new(0)
                .with_style(total_style())
                .with_message("starting"),
        );
        Self {
            multi,
            total,
            rows: Mutex::new(HashMap::new()),
            window: Mutex::new(RateWindow::new()),
            rate_display: Mutex::new(RateDisplay::default()),
            on_disk: AtomicU64::new(0),
            declared: AtomicU64::new(0),
            files: AtomicU64::new(0),
            planned: AtomicBool::new(false),
            settled: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            final_total: AtomicBool::new(false),
            folder: AtomicBool::new(true),
            dest: Mutex::new(None),
            cwd: cwd(),
        }
    }

    fn handle(&self, event: Event) {
        match event {
            Event::Kind { folder, path } => {
                self.folder.store(folder, Ordering::Relaxed);
                self.total.set_prefix(path);
                // A single file's total is known the moment the drive names its size.
                self.final_total.store(!folder, Ordering::Relaxed);
            }
            Event::Destination { dir } => {
                // Recorded either way — the file lines after it are named inside it — but said aloud
                // only for a folder: a single file's own report line already carries the full target,
                // so a header above the bars would state the same directory twice.
                let announced = announce(&self.dest, &dir) && self.folder.load(Ordering::Relaxed);
                if announced {
                    self.total.println(render::destination_line(&dir));
                }
            }
            Event::Planned { files, bytes } => {
                self.files.store(files as u64, Ordering::Relaxed);
                self.declared.store(bytes, Ordering::Relaxed);
                self.planned.store(true, Ordering::Relaxed);
                self.final_total.store(true, Ordering::Relaxed);
                self.repaint(true);
            }
            Event::Started {
                id,
                path,
                size,
                resumed_from,
            } => {
                // Under a plan this file is already counted in both totals; without one, its
                // announcement is the first the totals hear of it.
                if !self.planned.load(Ordering::Relaxed) {
                    self.files.fetch_add(1, Ordering::Relaxed);
                    if let Some(size) = size {
                        self.declared.fetch_add(size, Ordering::Relaxed);
                    }
                }
                self.on_disk.fetch_add(resumed_from, Ordering::Relaxed);
                self.in_flight.fetch_add(1, Ordering::Relaxed);
                if let Some(size) = size
                    && self.folder.load(Ordering::Relaxed)
                {
                    let row = self.multi.add(
                        ProgressBar::new(size)
                            .with_style(row_style())
                            .with_prefix(shorten(&path))
                            .with_position(resumed_from),
                    );
                    self.rows.lock().expect("rows").insert(id, row);
                }
                self.repaint(true);
            }
            Event::Chunk { id, bytes } => {
                self.window.lock().expect("window").add(bytes);
                self.on_disk.fetch_add(bytes, Ordering::Relaxed);
                if let Some(row) = self.rows.lock().expect("rows").get(&id) {
                    row.inc(bytes);
                }
                self.repaint(false);
            }
            Event::Fetched { id, outcome } => {
                // A file skipped as already complete never announced a size and never streamed a
                // chunk, so its bytes count toward the position here — but under a plan the file
                // and its bytes are already in the totals, and adding them again would double
                // the denominator of a fully resumed run.
                if outcome.disposition == Disposition::AlreadyComplete {
                    self.on_disk.fetch_add(outcome.bytes, Ordering::Relaxed);
                    if !self.planned.load(Ordering::Relaxed) {
                        self.declared.fetch_add(outcome.bytes, Ordering::Relaxed);
                        self.files.fetch_add(1, Ordering::Relaxed);
                    }
                }
                self.settled.fetch_add(1, Ordering::Relaxed);
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                // Above the bars, not interleaved into a redraw.
                let base = self.dest.lock().expect("dest").clone();
                self.total
                    .println(render::outcome_line(&outcome, base.as_deref()));
                self.retire(id);
                self.repaint(true);
            }
            Event::Uploaded { id, outcome } => {
                // A push's bytes were announced by `Started` and advanced by `Chunk`, so nothing here
                // adds to the totals: the row is retired and the line is printed, which is all a
                // finished file owes the aggregate bar.
                self.settled.fetch_add(1, Ordering::Relaxed);
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                self.total
                    .println(render::upload_line(&outcome, self.cwd.as_deref()));
                self.retire(id);
                self.repaint(true);
            }
            Event::Failed { id, path, reason } => {
                self.settled.fetch_add(1, Ordering::Relaxed);
                // Only a pull ever announced itself: a failure from the walk (`id: None`) closed no
                // row and occupies no connection, so retiring one here would underflow the divisor.
                if id.is_some() {
                    self.in_flight.fetch_sub(1, Ordering::Relaxed);
                }
                self.total.println(format!("! {path}: {reason}"));
                if let Some(id) = id {
                    self.retire(id);
                }
                self.repaint(true);
            }
            Event::Cancelled { id } => {
                // The run was stopped, not lost: the row retires without a `!` line blaming the
                // service, and without counting as settled — the file never arrived. The run's own
                // error (`cancelled`, exit 130) names the stop; a `None` id opened no row.
                if let Some(id) = id {
                    self.in_flight.fetch_sub(1, Ordering::Relaxed);
                    self.retire(id);
                }
                self.repaint(true);
            }
            Event::Skipped { path, bytes } => {
                // A push's already-delivered file: it opened no row and moves no bytes now, but
                // under a plan it is counted in the totals, and its bytes are done as surely as a
                // fetched download's — without adding them to the position the bar of a fully
                // resumed run could never reach 100%.
                self.settled.fetch_add(1, Ordering::Relaxed);
                self.on_disk.fetch_add(bytes, Ordering::Relaxed);
                if !self.planned.load(Ordering::Relaxed) {
                    self.files.fetch_add(1, Ordering::Relaxed);
                    self.declared.fetch_add(bytes, Ordering::Relaxed);
                }
                self.total.println(render::skipped_line(&path, bytes));
                self.repaint(true);
            }
            Event::Done => {
                self.final_total.store(true, Ordering::Relaxed);
                self.repaint(true);
            }
            // A line above the bars, not a message on them: the note is about a pause, not about
            // progress, and the aggregate line must keep reading as the transfer's own state.
            Event::Note { message } => {
                self.total.println(format!("· {message}"));
            }
            // Bright, and unsent: a throughput verdict is the one line the user has to notice, and
            // the same sentence the piped face prints and the JSON face streams, word for word.
            Event::Notice { notice } => {
                self.total.println(&notice.text);
            }
        }
    }

    fn retire(&self, id: u64) {
        if let Some(row) = self.rows.lock().expect("rows").remove(&id) {
            row.finish_and_clear();
        }
    }

    /// Recompose the aggregate line. Everything on it is measured or accumulated; nothing is estimated
    /// except the ETA, and that only appears when the denominator can no longer grow.
    fn repaint(&self, force_rates: bool) {
        let on_disk = self.on_disk.load(Ordering::Relaxed);
        let declared = self.declared.load(Ordering::Relaxed);
        self.total.set_length(declared.max(on_disk));
        self.total.set_position(on_disk);

        let settled = self.settled.load(Ordering::Relaxed);
        let files = self.files.load(Ordering::Relaxed);
        let final_total = self.final_total.load(Ordering::Relaxed);
        let mut message = if final_total {
            format!("{settled}/{files} files")
        } else {
            // The walk is still finding files, so a denominator here would be a count of what has been
            // seen and read as a finished total.
            format!("{settled} files so far")
        };

        let mut display = self.rate_display.lock().expect("rate display");
        let (rate, avg, eta) = display.snapshot_at(Instant::now(), force_rates, || {
            let window = self.window.lock().expect("window");
            let rate = window.rate();
            let avg = window.average();
            drop(window);
            let left = declared.saturating_sub(on_disk);
            let eta = (final_total && rate > 1.0 && left > 0)
                .then(|| Duration::from_secs_f64(left as f64 / rate));
            (rate, avg, eta)
        });
        drop(display);

        message.push_str(&format!(
            " · {} · {}",
            render::human_bytes(on_disk),
            render::rate_line(rate)
        ));
        // The per-file figure, because an aggregate alone hides the one comparison that matters: the
        // free tier caps a *file*, so twelve connections sharing one file's worth of bytes is the
        // reading that has to be visible. Floored at one so a moment between two files divides by
        // nothing, and shown only for a folder — for a single file it repeats the rate beside it.
        if self.folder.load(Ordering::Relaxed) {
            let in_flight = self.in_flight.load(Ordering::Relaxed).max(1) as f64;
            message.push_str(&format!(" · {}/file", render::rate_line(rate / in_flight)));
        }
        if final_total {
            message.push_str(&format!(" · avg {}", render::rate_line(avg)));
            if let Some(eta) = eta {
                message.push_str(&format!(" · ETA {}", render::remaining(eta)));
            }
        }
        self.total.set_message(message);
    }
}

/// The aggregate line: the drive path, the running counts and rate, then the bar itself.
const TOTAL_TEMPLATE: &str =
    "{prefix}\n{msg}\n{bar:44.cyan/blue} {human_pos}/{human_len} {percent:>3}%";
/// One in-flight file: name, its own bar, its own bytes.
const ROW_TEMPLATE: &str = "{prefix:.dim} {bar:26.cyan/blue} {human_pos}/{human_len}";

fn total_style() -> ProgressStyle {
    ProgressStyle::with_template(TOTAL_TEMPLATE).expect("total template")
}

fn row_style() -> ProgressStyle {
    ProgressStyle::with_template(ROW_TEMPLATE).expect("row template")
}

/// A row label that cannot wrap: a name long enough to break the line it labels destroys the bar next
/// to it, and the destination path is not what identifies a file mid-pull.
fn shorten(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= 34 {
        name.to_string()
    } else {
        format!("{}…", chars[..28].iter().collect::<String>())
    }
}

/// Record the directory a pull announced, answering whether it is a new one worth saying aloud.
///
/// The dedupe is for the share fallback route, which runs one drive pull per root entry into the same
/// place: without it a three-root share would announce its destination three times, which reads as
/// three destinations rather than one.
fn announce(held: &Mutex<Option<PathBuf>>, dir: &Path) -> bool {
    let mut held = held.lock().expect("dest");
    let fresh = held.as_deref() != Some(dir);
    if fresh {
        *held = Some(dir.to_path_buf());
    }
    fresh
}

/// This process's working directory, taken once per face and never again.
///
/// It is the base a push names its files against, and it is allowed to be unknown: a directory the
/// process cannot read (deleted beneath it, say) leaves every path printed as given rather than
/// turning the whole report into an error for the sake of tidiness.
fn cwd() -> Option<PathBuf> {
    std::env::current_dir().ok()
}

/// The reporter for this invocation. Bars go to stderr — progress is diagnostics, and piping stdout
/// must not lose the report itself.
pub fn reporter(json: bool) -> Reporter {
    if json {
        return machine();
    }
    if std::io::stderr().is_terminal() {
        let bars = Arc::new(Bars::new());
        let shared = Arc::clone(&bars);
        return Arc::new(move |event| shared.handle(event));
    }
    // Piped: one line per finished file, and nothing for a single file, whose own report line is the
    // output. `Kind` is what makes that distinction possible before the first file finishes.
    let folder = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&folder);
    let dest: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let push_base = cwd();
    Arc::new(move |event| {
        if let Event::Kind { folder, .. } = &event {
            seen.store(*folder, Ordering::Relaxed);
        }
        // The destination leads the file lines on stdout, where a redirected log is read afterwards:
        // every line after it is relative to this directory, so a log without it is a list of paths
        // with nothing to resolve them against. Only the bar face keeps its framing on stderr,
        // because there the report itself is what stdout is for.
        if let Event::Destination { dir } = &event {
            let announced = announce(&dest, dir) && seen.load(Ordering::Relaxed);
            if announced {
                println!("{}", render::destination_line(dir));
            }
        }
        // Before the folder test, and on stderr: a throughput verdict is about the run rather than
        // about a file, so it must survive `get` on a single file and a stdout redirect alike.
        if let Event::Notice { notice } = &event {
            eprintln!("{}", notice.text);
        }
        if !seen.load(Ordering::Relaxed) {
            return;
        }
        match event {
            Event::Fetched { outcome, .. } => {
                let base = dest.lock().expect("dest").clone();
                println!("{}", render::outcome_line(&outcome, base.as_deref()));
            }
            Event::Uploaded { outcome, .. } => {
                println!("{}", render::upload_line(&outcome, push_base.as_deref()));
            }
            Event::Failed { path, reason, .. } => println!("! {path}: {reason}"),
            Event::Skipped { path, bytes, .. } => {
                println!("{}", render::skipped_line(&path, bytes));
            }
            _ => {}
        }
    })
}

/// How often the `--json` face repeats its throughput summary.
const STATS_EVERY: Duration = Duration::from_secs(2);

/// The `--json` face: the same event stream, one JSON object per line on stdout.
///
/// Silent until now, which left a script driving a capped run with a slow average and no explanation.
/// Two rules keep the stream usable:
///
/// - Every event passes through as core defined it ([`Event`] is serializable for exactly this
///   reason), so the live stream and the finished envelope cannot tell two stories about one
///   transfer.
/// - `Chunk` is folded into a [`Stats`] line at most every [`STATS_EVERY`]. A chunk per line would be
///   hundreds of thousands of objects whose only news is a byte count the next line repeats, and it
///   would outrun any consumer not built for it.
///
/// The envelope `Out::emit` prints stays the *last* line of stdout, so a caller that wants only the
/// result reads the final line and ignores everything before it.
fn machine() -> Reporter {
    let state = Arc::new(Mutex::new(Machine::new()));
    Arc::new(move |event| {
        let stats = state.lock().expect("machine").observe(&event);
        if !matches!(event, Event::Chunk { .. }) {
            emit(&event);
        }
        if let Some(stats) = stats {
            emit(&stats);
        }
    })
}

/// One object, one line. A face that cannot write its own framing has no report to give.
fn emit<T: serde::Serialize>(value: &T) {
    match serde_json::to_string(value) {
        Ok(line) => println!("{line}"),
        Err(e) => tracing::warn!(%e, "a progress event could not be serialized"),
    }
}

/// The machine face's own accumulation: what [`machine`] reports between envelope lines.
struct Machine {
    window: RateWindow,
    /// Files opened and not yet retired, the divisor of the per-file rate.
    in_flight: u64,
    settled: u64,
    last_stats: Instant,
}

impl Machine {
    fn new() -> Self {
        Self {
            window: RateWindow::new(),
            in_flight: 0,
            settled: 0,
            last_stats: Instant::now(),
        }
    }

    /// Fold one event into the sample, answering with a summary when [`STATS_EVERY`] has passed.
    fn observe(&mut self, event: &Event) -> Option<Stats> {
        match event {
            Event::Chunk { bytes, .. } => self.window.add(*bytes),
            Event::Started { .. } => self.in_flight += 1,
            Event::Fetched { .. } | Event::Uploaded { .. } => {
                self.in_flight = self.in_flight.saturating_sub(1);
                self.settled += 1;
            }
            Event::Failed { id, .. } => {
                // A failure from the walk opened no row, so it retires none: see `Bars::handle`.
                if id.is_some() {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
                self.settled += 1;
            }
            Event::Cancelled { id } => {
                // A cancelled row retires from the divisor but is not settled: the file neither
                // arrived nor failed. A stop that opened no row retires nothing.
                if id.is_some() {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
            }
            Event::Skipped { .. } => self.settled += 1,
            _ => {}
        }
        if !matches!(event, Event::Chunk { .. }) || self.last_stats.elapsed() < STATS_EVERY {
            return None;
        }
        self.last_stats = Instant::now();
        let bps = self.window.rate();
        Some(Stats {
            event: "stats",
            bytes: self.window.total(),
            bps,
            per_file_bps: bps / self.in_flight.max(1) as f64,
            in_flight: self.in_flight,
            settled: self.settled,
        })
    }
}

/// The periodic throughput line: `{"event":"stats",…}`.
///
/// Named by a field on the struct rather than a serde tag, because this object is the one thing on
/// the stream that core does not define — and it reads as its own kind either way.
#[derive(serde::Serialize)]
struct Stats {
    event: &'static str,
    bytes: u64,
    bps: f64,
    per_file_bps: f64,
    in_flight: u64,
    settled: u64,
}

#[cfg(test)]
mod tests {
    use super::{
        Bars, Machine, RATE_UPDATE_INTERVAL, ROW_TEMPLATE, RateDisplay, TOTAL_TEMPLATE, shorten,
    };
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use terabox_core::progress::Event;
    use terabox_core::transfer::{Disposition, Outcome};

    fn hidden_bars() -> Bars {
        Bars::with_draw_target(indicatif::ProgressDrawTarget::hidden())
    }

    fn outcome(bytes: u64, disposition: Disposition) -> Outcome {
        Outcome {
            target: std::path::PathBuf::from("/tmp/whatever"),
            bytes,
            disposition,
            resumed_from: 0,
            md5: None,
            md5_expected: None,
            md5_matched: None,
            md5_provenance: None,
        }
    }

    fn counts(bars: &Bars) -> (u64, u64, u64, u64) {
        (
            bars.files.load(Ordering::Relaxed),
            bars.declared.load(Ordering::Relaxed),
            bars.on_disk.load(Ordering::Relaxed),
            bars.settled.load(Ordering::Relaxed),
        )
    }

    // The bug this pins: a planned pull whose per-file events also incremented the totals
    // ended at twice the real count ("645/1290 files") — every file counted once by the
    // plan and again by its Started/Fetched event.
    #[test]
    fn a_planned_pull_counts_each_file_exactly_once() {
        let bars = hidden_bars();
        bars.handle(Event::Kind {
            folder: true,
            path: "/share".to_string(),
        });
        bars.handle(Event::Planned {
            files: 2,
            bytes: 20,
        });
        bars.handle(Event::Started {
            id: 1,
            path: "a.bin".to_string(),
            size: Some(10),
            resumed_from: 0,
        });
        bars.handle(Event::Chunk { id: 1, bytes: 10 });
        bars.handle(Event::Fetched {
            id: 1,
            outcome: outcome(10, Disposition::Downloaded),
        });
        bars.handle(Event::Fetched {
            id: 2,
            outcome: outcome(10, Disposition::AlreadyComplete),
        });
        bars.handle(Event::Done);
        assert_eq!(counts(&bars), (2, 20, 20, 2));
    }

    // A fully resumed run: every file arrives as AlreadyComplete with no Started at all.
    #[test]
    fn a_planned_resume_never_inflates_the_totals() {
        let bars = hidden_bars();
        bars.handle(Event::Kind {
            folder: true,
            path: "/share".to_string(),
        });
        bars.handle(Event::Planned {
            files: 3,
            bytes: 30,
        });
        for id in 1..=3 {
            bars.handle(Event::Fetched {
                id,
                outcome: outcome(10, Disposition::AlreadyComplete),
            });
        }
        bars.handle(Event::Done);
        assert_eq!(counts(&bars), (3, 30, 30, 3));
    }

    // Without a plan the walk is lazy: a file's own announcement is the first the totals
    // hear of it, so Started and AlreadyComplete must keep growing them.
    #[test]
    fn an_unplanned_pull_still_grows_its_totals_per_file() {
        let bars = hidden_bars();
        bars.handle(Event::Kind {
            folder: true,
            path: "/dir".to_string(),
        });
        bars.handle(Event::Started {
            id: 1,
            path: "a.bin".to_string(),
            size: Some(10),
            resumed_from: 0,
        });
        bars.handle(Event::Chunk { id: 1, bytes: 10 });
        bars.handle(Event::Fetched {
            id: 1,
            outcome: outcome(10, Disposition::Downloaded),
        });
        bars.handle(Event::Fetched {
            id: 2,
            outcome: outcome(5, Disposition::AlreadyComplete),
        });
        assert_eq!(counts(&bars), (2, 15, 15, 2));
    }

    // `with_template` turned out to validate almost nothing: it accepts an unknown placeholder name
    // (`{not_a_real_placeholder}` parses and would draw as literal text) and even an unclosed
    // `{bar`. So the `.expect` on the two styles above is not a safety net, and a typo like
    // `{human_post}` would reach a user's terminal as that exact string instead of failing here.
    // Matching the names against what indicatif actually knows is the check that can catch that.
    #[test]
    fn the_templates_use_placeholders_indicatif_knows() {
        const KNOWN: [&str; 6] = ["prefix", "msg", "bar", "human_pos", "human_len", "percent"];
        for template in [TOTAL_TEMPLATE, ROW_TEMPLATE] {
            for token in template.split('{').skip(1) {
                let name = token.split([':', '}']).next().expect("placeholder name");
                assert!(
                    KNOWN.contains(&name),
                    "unknown placeholder {name:?} in {template:?}"
                );
            }
        }
    }

    #[test]
    fn a_long_name_is_cut_at_a_character_boundary() {
        assert_eq!(shorten("/a/b/short.jpg"), "short.jpg");
        let long = format!("{}.jpg", "é".repeat(40));
        let label = shorten(&format!("/dir/{long}"));
        assert_eq!(label.chars().count(), 29, "28 chars plus one ellipsis");
        assert!(label.ends_with('…'), "got {label}");
    }

    fn started(id: u64) -> Event {
        Event::Started {
            id,
            path: format!("f{id}"),
            size: Some(100),
            resumed_from: 0,
        }
    }

    // The framing rule for a capped run: the machine face gets the verdict as an event and not only
    // inside the envelope, or a script driving the run learns why it was slow only after it finished.
    #[test]
    fn a_notice_is_a_line_of_its_own_with_its_numbers() {
        let notice = terabox_core::cap::Notice {
            kind: terabox_core::cap::NoticeKind::Capped,
            text: "capped: 12 files in flight are sharing 102.9 KiB/s".to_string(),
            tier: "free".to_string(),
            in_flight: 12,
            aggregate_bps: 105_369.0,
            per_file_bps: 8_781.0,
            expectation_bps: 431_104.0,
            held_secs: 60,
        };
        let line = serde_json::to_string(&Event::Notice { notice }).expect("serializable");
        assert!(line.starts_with(r#"{"event":"notice""#), "got {line}");
        assert!(line.contains(r#""in_flight":12"#), "got {line}");
        assert!(
            line.contains("capped: 12 files"),
            "the sentence travels: {line}"
        );
        assert!(
            !line.contains('\n'),
            "four lines of text still travel as one object: {line}"
        );
    }

    #[test]
    fn chunks_fold_into_the_summary_rather_than_becoming_a_line_each() {
        // The decision that keeps the stream usable: a big pull is millions of chunks, and every one
        // of them already appears in the next summary's byte count.
        let mut machine = Machine::new();
        machine.observe(&started(1));
        for _ in 0..1_000 {
            assert!(
                machine
                    .observe(&Event::Chunk { id: 1, bytes: 64 })
                    .is_none(),
                "a summary arrived before the interval, or every chunk announced itself"
            );
        }
    }

    #[test]
    fn the_summary_counts_files_by_how_they_closed() {
        let mut machine = Machine::new();
        for id in 1..=4 {
            machine.observe(&started(id));
        }
        // Three ways a file stops: it landed, it failed mid-pull (a row was open), and the *walk*
        // failed — which opened nothing, so the divisor must not move.
        machine.observe(&Event::Fetched {
            id: 1,
            outcome: outcome(10, Disposition::Downloaded),
        });
        machine.observe(&Event::Failed {
            id: Some(2),
            path: "f2".to_string(),
            reason: "network failure".to_string(),
        });
        machine.observe(&Event::Failed {
            id: None,
            path: "f5".to_string(),
            reason: "the share listing never answered a link".to_string(),
        });
        assert_eq!(machine.in_flight, 2, "two connections still held");
        assert_eq!(machine.settled, 3, "three files closed");

        // A summary is due once its interval has passed.
        machine.window.add_at(0.0, 400);
        machine.window.add_at(1.0, 400);
        machine.last_stats = Instant::now() - Duration::from_secs(10);
        let stats = machine
            .observe(&Event::Chunk { id: 3, bytes: 400 })
            .expect("a summary is due");
        assert_eq!(stats.event, "stats");
        assert_eq!(stats.in_flight, 2);
        assert_eq!(stats.settled, 3);
        assert_eq!(stats.bytes, 1_200);
    }

    // A cancelled row retires without claiming a fetch or a failure, on both faces: the bytes are
    // kept, the file never arrived, and the run's own error names the stop. A `None` id opened no
    // row, so it retires nothing and must not underflow the divisor.
    #[test]
    fn a_cancelled_row_retires_without_claiming_a_fetch_or_a_failure() {
        let bars = hidden_bars();
        bars.handle(Event::Kind {
            folder: true,
            path: "/dir".to_string(),
        });
        bars.handle(started(1));
        bars.handle(Event::Chunk { id: 1, bytes: 40 });
        bars.handle(Event::Cancelled { id: Some(1) });
        assert_eq!(
            bars.in_flight.load(Ordering::Relaxed),
            0,
            "the connection was released"
        );
        assert_eq!(
            bars.settled.load(Ordering::Relaxed),
            0,
            "a cancelled file is not a settled one"
        );
        assert!(
            bars.rows.lock().expect("rows").is_empty(),
            "the row retired"
        );
        bars.handle(Event::Cancelled { id: None });
        assert_eq!(
            bars.in_flight.load(Ordering::Relaxed),
            0,
            "a stop that opened no row retires none"
        );

        let mut machine = Machine::new();
        machine.observe(&started(1));
        machine.observe(&Event::Cancelled { id: Some(1) });
        machine.observe(&Event::Cancelled { id: None });
        assert_eq!(machine.in_flight, 0);
        assert_eq!(
            machine.settled, 0,
            "cancelled is not settled on the machine face either"
        );
    }

    #[test]
    fn rate_display_updates_at_2hz_unless_forced() {
        let t0 = Instant::now();
        let mut display = RateDisplay::default();

        let snap0 = display.snapshot_at(t0, false, || (100.0, 90.0, Some(Duration::from_secs(10))));
        assert_eq!(snap0, (100.0, 90.0, Some(Duration::from_secs(10))));

        // Inside the 500 ms window, unforced refreshes keep the previous snapshot.
        let snap_mid = display.snapshot_at(t0 + Duration::from_millis(200), false, || {
            (999.0, 888.0, Some(Duration::from_secs(1)))
        });
        assert_eq!(snap_mid, snap0);

        // Once 500 ms elapses, the snapshot refreshes cleanly.
        let snap_due = display.snapshot_at(t0 + RATE_UPDATE_INTERVAL, false, || {
            (250.0, 200.0, Some(Duration::from_secs(4)))
        });
        assert_eq!(snap_due, (250.0, 200.0, Some(Duration::from_secs(4))));

        // Structural updates (`force: true`) update immediately even inside the interval.
        let snap_forced = display.snapshot_at(
            t0 + RATE_UPDATE_INTERVAL + Duration::from_millis(50),
            true,
            || (0.0, 210.0, None),
        );
        assert_eq!(snap_forced, (0.0, 210.0, None));
    }
}
