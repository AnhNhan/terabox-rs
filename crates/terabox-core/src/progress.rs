//! The progress event stream the transfer engine emits, which each face renders its own way.
//!
//! Core reports *what is happening* — a file started, bytes arrived, the walk is over — and knows
//! nothing about bars, spinners or terminal capabilities. The CLI draws `indicatif` on a TTY, prints
//! plain lines when piped, and streams one JSON object per line under `--json`; the desktop window
//! folds the same events into its rows, and an MCP server would forward them as
//! `notifications/progress`. One stream, several renderings, so a scripted run and a human run can
//! never disagree about how far a transfer got.
//!
//! The one thing core says about what it *means* is [`crate::cap`]'s throughput verdict, carried here
//! as [`Event::Notice`]: the sentence is composed once and handed to every face, because three
//! renderers re-deriving the same comparison is how a bar and a JSON report end up explaining the same
//! stall differently.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a rate sample is taken over. The headline is deliberately short — it is the number a
/// user reads to decide whether the transfer is alive *now*.
pub const WINDOW: Duration = Duration::from_secs(2);

/// One moment of a transfer, reported on the shared [`Reporter`].
///
/// `id` ties byte chunks to the file they belong to, which is what lets a renderer keep one row per
/// in-flight transfer without core knowing that rows exist. Ids are assigned by the caller that owns
/// the fan-out, not by an engine, so a folder pull and a single pull hand them out the same way.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// What the source turned out to be, known as soon as the drive answers and before any pull.
    ///
    /// A renderer needs this to choose its shape: a folder earns a live line per file, while a single
    /// file must stay silent until the final text, or `get big.zip` would print the same file twice —
    /// once as a progress line and once as its own report.
    Kind { folder: bool, path: String },
    /// The local directory a pull writes into, known once the drive has answered and before any byte
    /// moves.
    ///
    /// Emitted only by a pull: a push's destination is a drive path, which every one of its lines
    /// already carries. A face needs it for two things at once — saying the full path once, and
    /// printing every file after it relative to that directory instead of repeating a long absolute
    /// prefix a hundred times (see `render::rel`).
    Destination { dir: PathBuf },
    /// A file began moving. `resumed_from` is how much was already there when this run continued —
    /// bytes on disk for a download, blocks the server already holds for an upload — so a row can
    /// start at the truth instead of at zero, which is the difference between a bar that says a 5 MiB
    /// transfer is underway and one that claims it started over.
    Started {
        id: u64,
        path: String,
        size: Option<u64>,
        resumed_from: u64,
    },
    /// Bytes that moved. For a download, counted as received rather than as written: the writer
    /// flushes on its own schedule. For an upload, counted as sent. A renderer advances the live
    /// position with these, so a 100 MB file moves while it is transferring instead of jumping when
    /// it ends.
    Chunk { id: u64, bytes: u64 },
    /// A file finished, with the facts about it. Carried whole rather than reduced to a boolean so the
    /// line rendering and the bar rendering report the same thing.
    ///
    /// The id is the one that opened the row: without it a renderer that keys rows by id has no way to
    /// retire the row it started, and every finished file would leave a bar behind.
    Fetched {
        id: u64,
        outcome: crate::transfer::Outcome,
    },
    /// A file finished going *up*, with the facts about it. The mirror of [`Event::Fetched`], and a
    /// separate variant because the outcome describes a different thing: where in the drive the bytes
    /// landed, which route took them there, and how much of a resumed file did not have to travel.
    ///
    /// Carries the id that opened the row for the same reason `Fetched` does: a renderer keyed by id
    /// has no other way to retire the row it started.
    Uploaded {
        id: u64,
        outcome: crate::upload::Outcome,
    },
    /// A push found the drive already holding this target at the requested name with the requested
    /// number of bytes, and left it alone. The mirror of a download's
    /// [`crate::transfer::Disposition::AlreadyComplete`]: the file is done — it belongs in the run's
    /// totals, not in its failures. This is what makes re-running a killed upload report the work
    /// that is left rather than the work that is finished.
    ///
    /// No row opened for a skip: it announces itself as one line and moves no bytes.
    Skipped { path: String, bytes: u64 },
    /// A file could not be fetched. Named by path: one loss in a folder of 500 must not hide.
    ///
    /// `id` is `None` when the failure came from the walk itself — an unreadable folder or a file the
    /// link batch never answered for — because in that case no row was ever opened to retire.
    Failed {
        id: Option<u64>,
        path: String,
        reason: String,
    },
    /// The run was cancelled, and this row was in flight when it stopped. The mirror of
    /// [`Event::Failed`]'s id shape — `Some` retires the row that `Started` opened, `None` names a
    /// stop that opened no row — but a separate variant because a cancelled transfer is not a
    /// failed one: the bytes on disk are kept and resumable, and a face that rendered this as a
    /// failure would blame the service for the user's own choice.
    Cancelled { id: Option<u64> },
    /// The totals of a pre-counted pull, known before a single byte moves.
    ///
    /// Authoritative: once a face has seen `Planned`, the totals are final and per-file events
    /// move only the position — a renderer that also counted `Started`/`Fetched` into its
    /// totals would end at twice the real count.
    Planned { files: usize, bytes: u64 },
    /// The walk ended: no further files will be discovered, so totals are final and an ETA honest.
    Done,
    /// A line worth showing that is not part of the file accounting: the pull paused for something
    /// the user should know about — the server demanded an anti-bot challenge and the client is
    /// solving one. A TTY renders it above the bars; the piped renderer drops it, because stdout
    /// there is file lines and nothing else.
    Note { message: String },
    /// A judgement about the run as a whole rather than about one file: the bytes are arriving far
    /// below what this line was just measured to deliver. [`crate::cap`] owns what earns one.
    ///
    /// Carried as one composed value rather than as raw numbers, because the sentence has to be
    /// identical on every face — a TTY that explained the stall and a JSON run that only reported a
    /// low average would leave a script's user with the original problem.
    Notice { notice: crate::cap::Notice },
}

/// Bytes seen over a sliding window, plus the lifetime total behind it.
///
/// The measurement every rate on screen rests on, shared by the bar's headline and by
/// [`crate::cap`]'s detector: two implementations of "bytes per second lately" would disagree about
/// when a run is slow, which is exactly the judgement this exists to make.
///
/// Time arrives from the caller (`add_at`) in tests and from a monotonic clock in production
/// (`add`), so the arithmetic is checkable without sleeping.
pub struct RateWindow {
    start: Instant,
    samples: VecDeque<(f64, u64)>,
    total: u64,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl RateWindow {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            samples: VecDeque::new(),
            total: 0,
        }
    }

    pub fn add(&mut self, bytes: u64) {
        self.add_at(self.start.elapsed().as_secs_f64(), bytes);
    }

    /// Sampled at an explicit time so the arithmetic is testable without sleeping.
    pub fn add_at(&mut self, at: f64, bytes: u64) {
        self.total += bytes;
        self.samples.push_back((at, self.total));
        let cutoff = at - WINDOW.as_secs_f64();
        // Keep one sample beyond the window: it brackets the cut, so subtracting it leaves the dropped
        // bytes out of the numerator. Two samples is the floor — with one there is no interval.
        while self.samples.len() > 2 && self.samples[1].0 < cutoff {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the retained samples. A lone sample has no interval, so it reports the
    /// lifetime rate rather than dividing by zero.
    pub fn rate(&self) -> f64 {
        let (Some(first), Some(last)) = (self.samples.front(), self.samples.back()) else {
            return 0.0;
        };
        if last.0 == first.0 {
            return self.average();
        }
        (last.1 - first.1) as f64 / (last.0 - first.0)
    }

    /// Bytes per second since the first chunk.
    pub fn average(&self) -> f64 {
        self.average_at(self.start.elapsed().as_secs_f64())
    }

    /// [`average`](Self::average) at an explicit elapsed time, for the same test seam `add_at` gives.
    pub fn average_at(&self, at: f64) -> f64 {
        if at <= 0.0 {
            0.0
        } else {
            self.total as f64 / at
        }
    }

    /// Every byte this window ever saw, which is what a total is counted from.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Whether the window holds enough samples to state a rate. One sample has no interval, so the
    /// rate it reports is the lifetime average — a different quantity, and not one a detector should
    /// compare against.
    pub fn is_measurable(&self) -> bool {
        self.samples.len() >= 2
    }
}

/// A sink for [`Event`]s, shared by every in-flight transfer of one pull.
///
/// `Send + Sync` because the events arrive from the concurrent pulls of one folder. The sink is a
/// plain function rather than a trait, so a face builds one out of a closure over its own bars or
/// counters without core naming any of them.
pub type Reporter = Arc<dyn Fn(Event) + Send + Sync>;

/// Which row of a face's rendering one file belongs to.
///
/// The id is handed out by whoever owns the fan-out, not by an engine, so a folder pull and a single
/// pull, and a folder push and a single push, all hand them out the same way.
#[derive(Clone)]
pub struct Progress {
    pub report: Reporter,
    pub id: u64,
}

// Written by hand rather than derived: the sink is a trait object with no `Debug`, and the id is the
// only part of it a reader could act on anyway.
impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Progress(id {})", self.id)
    }
}

impl Progress {
    /// Report one moment of this file's move.
    pub(crate) fn emit(&self, event: Event) {
        (self.report)(event);
    }
}

/// A reporter that does nothing: a caller that only wants the finished report.
pub fn silent() -> Reporter {
    Arc::new(|_| {})
}

#[cfg(test)]
mod tests {
    use super::RateWindow;

    #[test]
    fn a_window_measures_the_tail_not_the_whole_run() {
        let mut window = RateWindow::new();
        // 1000 B/s for a second, then a stall, then 10_000 B/s.
        for t in 0..10 {
            window.add_at(t as f64 * 0.1, 100);
        }
        let before_stall = window.rate();
        assert!(before_stall > 500.0, "steady rate {before_stall}");
        for i in 0..10 {
            window.add_at(2.0 + i as f64 * 0.1, 1_000);
        }
        let after = window.rate();
        // The lifetime average still carries the slow first second; the window does not.
        assert!(
            after > before_stall * 3.0,
            "windowed rate {after} should follow the recent 10x, having measured {before_stall}"
        );
    }

    #[test]
    fn a_single_sample_reports_the_average_rather_than_dividing_by_zero() {
        let mut window = RateWindow::new();
        window.add_at(0.5, 1_000);
        let rate = window.rate();
        assert!(rate.is_finite() && rate > 0.0, "rate {rate}");
        // …and says so, rather than leaving a caller to guess that this rate is not a rate: a
        // detector comparing against it would be comparing against its own clock.
        assert!(!window.is_measurable());
        window.add_at(1.5, 1_000);
        assert!(window.is_measurable());
        assert_eq!(window.rate(), 1_000.0);
    }
}
