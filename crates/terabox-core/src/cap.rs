//! The run's own throughput expectation, and the verdict when bytes stop arriving against it.
//!
//! A folder pull that moves 100 KiB/s across twelve connections shows the user a number and no
//! explanation, and the honest reading of that number depends on a fact only the server knows. What
//! *is* knowable from inside the client: how fast this line was delivering when the run started, and
//! how far the run then fell from it. That gap is what this module measures and says out loud — the
//! cause stays unnamed, because the candidates (the free tier's daily volume ceiling, a sick CDN
//! edge, this client's own link-mint intake) cannot be told apart from the byte stream, and a
//! confident wrong diagnosis would teach the user to distrust the tool.
//!
//! The expectation is therefore *measured per run* rather than quoted from a stored figure: the one
//! number in the architecture notes came from four files on one account and has never been retaken,
//! so it survives here only as the floor that catches a probe which landed below it (see
//! [`FREE_MEASURED_BPS`]).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::progress::{Event, RateWindow, Reporter};

/// The free tier's per-file download ceiling as last measured: ~425 KiB/s.
///
/// One sample, on one free account, across four concurrently fetched files (33 MiB in 19.4 s against
/// 32.7 s sequential) — see *Throughput, measured on a free account* in `architecture.md`. It is
/// never used as the expectation for a run, only as the floor below which a probe has measured the
/// ceiling already pressed down rather than the ceiling itself.
pub const FREE_MEASURED_BPS: f64 = 425.0 * 1024.0;

/// How far under the expectation counts as a capped run rather than a busy line: a factor of eight,
/// chosen for its margin. The run this module exists for sat 49× under; ordinary congestion does not
/// reach an eighth of a line's opening rate and hold it.
pub const GAP_RATIO: f64 = 8.0;

/// How long the shortfall must last before it is said aloud. Long enough that a slow file, a mint
/// round trip, or a routing change cannot produce a notice, and short enough that a 48-hour run is
/// not five minutes in before the user learns why.
pub const SUSTAIN: Duration = Duration::from_secs(60);

/// The probe's size: one span of [`crate::transfer`]`'s minimum, so it exercises the same bounded
/// range the download engine does.
pub const PROBE_BYTES: u64 = 1024 * 1024;

/// Longest the probe may take. A probe that has to stop for this reason has measured a trickle, which
/// is a finding rather than a failure — so the rate at the deadline is kept (see [`probe`]).
pub const PROBE_BUDGET: Duration = Duration::from_secs(10);

/// Shortest span the probe must run over to say anything about a *rate*.
///
/// A 1 MiB body that arrives in 200 ms came from a CDN cache, not from a sustained connection: the
/// number is a burst, and dividing an eighth of it into the run's first minute would announce a cap
/// that does not exist. Silence is the correct answer to a sample too short to be a rate.
pub const PROBE_MIN_SAMPLE: Duration = Duration::from_secs(1);

/// How far apart rate samples must be for the shortfall clock to keep running. The window is two
/// seconds wide, so a check every second is already reading mostly the same samples; checking on
/// every chunk would make the verdict depend on chunk size.
const CHECK_EVERY: Duration = Duration::from_millis(500);

/// A statement about the run, composed once so no two faces can word it differently.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Notice {
    /// Stable identifier for `--json` and MCP consumers.
    pub kind: NoticeKind,
    /// The sentence, formatted for a terminal and carried verbatim by every face.
    pub text: String,
    /// The account's tier as the membership service reported it: `free` or `unknown`. A `premium`
    /// session gets no notice at all — see [`Detector::new`].
    pub tier: String,
    /// Files started and not yet settled when the verdict was reached.
    pub in_flight: usize,
    /// Aggregate bytes per second over the sample window.
    pub aggregate_bps: f64,
    /// That rate divided by [`in_flight`](Notice::in_flight), floored at one file.
    pub per_file_bps: f64,
    /// What this run's single connection was measured at, in bytes per second, when the run started.
    /// For [`NoticeKind::CappedAtStart`] this is the trickle the probe found; the ceiling it fell
    /// under is quoted in the text.
    pub expectation_bps: f64,
    /// Seconds the shortfall had already lasted when the notice was earned.
    pub held_secs: u64,
}

/// Which of the two observations was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    /// The probe, run before the first byte of the pull, landed under the floor: this line arrived
    /// already capped, so the run has no healthy rate to be measured against.
    CappedAtStart,
    /// Throughput held far under this run's own opening rate for [`SUSTAIN`].
    Capped,
}

/// The shortfall clock.
///
/// Fed the same [`Event`] stream the faces render, because "what moved" is exactly what they are
/// shown; a detector wired to a parallel accounting path would drift from the bar the moment one of
/// the two counted a resumed byte.
pub struct Detector {
    /// Bytes per second one connection was *measured* at when this run started. This is the number
    /// the notice quotes, so it is kept raw: rounding it down to the tier's ceiling would put a figure
    /// in the user's face that the probe never delivered.
    measured: f64,
    /// The per-file rate under which the run counts as capped: [`GAP_RATIO`] below the measured rate,
    /// bounded by the tier's per-file ceiling. Bounded because a fast line measured on one connection
    /// cannot be the floor for twelve sharing it — see [`with_clock`](Self::with_clock).
    floor: f64,
    tier: String,
    /// Whether `--wire-dump` is open, which is what makes it fair to name the client's own intake as
    /// a suspect: with a transcript the user can check the claim, without one it is a confession they
    /// cannot verify.
    wire_dump: bool,
    /// Seconds since this detector opened. A clock rather than an `Instant` so the 60-second verdict
    /// is reachable from a test — the same seam [`RateWindow::add_at`] gives the rate arithmetic.
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    window: RateWindow,
    in_flight: usize,
    /// Set while the run is short of its floor, cleared the moment it is not: the shortfall has to be
    /// continuous, which is what stops a capped minute and a healthy minute from summing into a
    /// verdict.
    low_since: Option<f64>,
    last_check: Option<f64>,
    fired: bool,
}

impl Detector {
    /// A detector for this run, or `None` when no notice may be earned: a `premium` session, whose
    /// ceiling has never been measured, and any run whose probe produced no rate at all.
    ///
    /// `None` for those cases is the whole of the honesty argument: with nothing measured there is
    /// nothing to compare against, and a notice that degrades to a guess is worse than no notice.
    pub fn new(probe: Option<f64>, tier: &str, wire_dump: bool) -> Option<Self> {
        let opened = Instant::now();
        Self::with_clock(
            probe,
            tier,
            wire_dump,
            Arc::new(move || opened.elapsed().as_secs_f64()),
        )
    }

    /// [`new`](Self::new) with the clock handed in.
    pub fn with_clock(
        probe: Option<f64>,
        tier: &str,
        wire_dump: bool,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Option<Self> {
        if tier == "premium" {
            return None;
        }
        let measured = probe.filter(|bps| *bps > 0.0)?;
        // The bound is a units correction, not a caution: the probe measures *one* connection holding
        // the line to itself, while the run shares whatever that line can do between N files. On a
        // line faster than the cap, the raw probe would set a per-file floor no fan-out could ever
        // clear — a healthy 12-way pull at 1.9 MiB/s aggregate is 162 KiB/s per file, which a
        // 1.4 MiB/s probe would have called capped at a 179 KiB/s floor. Bounding can only ever
        // lower the floor, so it errs towards silence, and the probe still decides the number in the
        // case the notice exists for: a line already pressing against its ceiling.
        let floor = measured.min(FREE_MEASURED_BPS) / GAP_RATIO;
        Some(Self {
            measured,
            floor,
            tier: tier.to_string(),
            wire_dump,
            clock,
            window: RateWindow::new(),
            in_flight: 0,
            low_since: None,
            last_check: None,
            fired: false,
        })
    }

    /// The verdict the probe itself earns, before a single file is pulled.
    ///
    /// A probe under the floor is not measuring this account's headroom — it is measuring a ceiling
    /// already pressed down. Reporting it once at the start is what keeps the run from calibrating to
    /// the throttle and then spending eight hours confirming it against itself.
    pub fn at_start(&self) -> Option<Notice> {
        (self.measured < FREE_MEASURED_BPS / GAP_RATIO).then(|| Notice {
            kind: NoticeKind::CappedAtStart,
            // One sentence per line, never a wrapped sentence: the width belongs to the terminal
            // reading it, and hard wraps here can split a phrase like "free tier's" down the middle.
            // Joins inside a sentence therefore end in a space — the `\` continuation eats the newline
            // and the indent with it.
            text: format!(
                "capped from the start: this line delivered {} for the first {} of the pull.\n\
                 That is itself under the ~{} per file last measured on a free account, so it is a \
                 ceiling already pressed down rather than this account's headroom — most likely the \
                 free tier's daily volume limit (the CDN trickles and resets connections past roughly \
                 4.5 GiB/day) or a sick edge. Expect the run to move at about this rate.\n\
                 Re-run after the daily reset: a resumed pull takes up where it stopped.",
                crate::fmt::rate_line(self.measured),
                crate::fmt::human_bytes(PROBE_BYTES),
                crate::fmt::rate_line(FREE_MEASURED_BPS),
            ),
            tier: self.tier.clone(),
            in_flight: 0,
            aggregate_bps: self.measured,
            per_file_bps: self.measured,
            expectation_bps: FREE_MEASURED_BPS,
            held_secs: 0,
        })
    }

    /// Feed one event, timestamped by this detector's clock.
    pub fn observe(&mut self, event: &Event) -> Option<Notice> {
        let at = (self.clock)();
        self.observe_at(at, event)
    }

    /// [`observe`](Self::observe) with the clock handed in, which is what makes a 60-second verdict
    /// testable without a 60-second test.
    pub fn observe_at(&mut self, at: f64, event: &Event) -> Option<Notice> {
        match event {
            Event::Started { .. } => self.in_flight += 1,
            // Every way a row retires: a file that landed, a file that went up, a file that failed.
            // Missing one would leave the denominator inflated and the notice firing late — or, the
            // other way, never at all.
            Event::Fetched { .. } | Event::Uploaded { .. } | Event::Failed { .. } => {
                self.in_flight = self.in_flight.saturating_sub(1);
            }
            // A cancelled row retires too — but only a row that was opened: a stop that opened
            // nothing (`id: None`) occupies no connection, and subtracting for it would deflate
            // the divisor of a run that is still moving.
            Event::Cancelled { id: Some(_) } => {
                self.in_flight = self.in_flight.saturating_sub(1);
            }
            Event::Chunk { bytes, .. } => self.window.add_at(at, *bytes),
            _ => {}
        }

        if self.fired {
            return None;
        }
        // Nothing is transferring, so the rate says nothing about the line. The clock holds rather
        // than resetting: a run whose files briefly drain is still one continuous shortfall, while a
        // run that has finished is no longer a run.
        if self.in_flight == 0 {
            return None;
        }
        if self.window.total() == 0 || !self.window.is_measurable() {
            return None;
        }
        if let Some(last) = self.last_check
            && at - last < CHECK_EVERY.as_secs_f64()
        {
            return None;
        }
        self.last_check = Some(at);

        let aggregate = self.window.rate();
        let per_file = aggregate / self.in_flight.max(1) as f64;
        if per_file >= self.floor {
            self.low_since = None;
            return None;
        }
        let since = *self.low_since.get_or_insert(at);
        let held = at - since;
        if held < SUSTAIN.as_secs_f64() {
            return None;
        }
        self.fired = true;
        Some(self.capped(aggregate, held))
    }

    fn capped(&self, aggregate: f64, held: f64) -> Notice {
        let in_flight = self.in_flight;
        let per_file = aggregate / in_flight.max(1) as f64;
        // A single transferring file is a different observation from twelve sharing one connection's
        // worth of bytes: only the second says anything about a cap *above* the per-file ceiling.
        let (opening, framing) = if in_flight > 1 {
            (
                format!(
                    "capped: {in_flight} files in flight are sharing {} — ~{} each.",
                    crate::fmt::rate_line(aggregate),
                    crate::fmt::rate_line(per_file),
                ),
                "so the limit is above the per-file cap".to_string(),
            )
        } else {
            (
                format!(
                    "capped: the transfer is holding at {}.",
                    crate::fmt::rate_line(aggregate)
                ),
                "so the line is running far under its own opening rate".to_string(),
            )
        };
        let mut suspects =
            "free-tier daily volume (the CDN trickles and resets connections past ~4.5 GiB/day) \
             or a sick edge"
                .to_string();
        if self.wire_dump {
            suspects.push_str(
                ", or this client's link-mint intake keeping the slots fed — the transcript shows \
                 which",
            );
        }
        let mut text = format!(
            "{opening}\nThis run measured {} per connection when it started, {framing}: {suspects}.",
            crate::fmt::rate_line(self.measured)
        );
        if in_flight > 1 {
            text.push_str("\nNothing you set is wrong: --concurrency is the lever that does pay.");
        }
        text.push_str("\nRe-run later to take it up where it stopped; finished files are skipped.");
        Notice {
            kind: NoticeKind::Capped,
            text,
            tier: self.tier.clone(),
            in_flight,
            aggregate_bps: aggregate,
            per_file_bps: per_file,
            expectation_bps: self.measured,
            held_secs: held.max(0.0) as u64,
        }
    }
}

/// Wrap a face's reporter so the detector sees exactly what the faces see, and collect what it says.
///
/// The notices travel twice — out as [`Event::Notice`] while the run is live, and back in the
/// returned vector for the finished report — because the JSON envelope is a *second* document at the
/// end of the run, and a capped run has to say so in both places or a script reading only the
/// envelope misses the one fact that explains its failures.
///
/// A detector that is born with a verdict ([`Detector::at_start`]) announces it here, at the moment
/// the run opens: the alternative is a start notice that some future route forgets to send.
pub fn watching(
    inner: Reporter,
    detector: Option<Detector>,
) -> (Reporter, Arc<Mutex<Vec<Notice>>>) {
    let opening = detector.as_ref().and_then(Detector::at_start);
    let detector = Arc::new(Mutex::new(detector));
    let notices: Arc<Mutex<Vec<Notice>>> = Arc::new(Mutex::new(Vec::new()));
    if let Some(notice) = opening {
        notices.lock().expect("notices").push(notice.clone());
        (inner)(Event::Notice { notice });
    }
    let sink = Arc::clone(&detector);
    let shared = Arc::clone(&notices);
    let reporter: Reporter = Arc::new(move |event| {
        let verdict = sink
            .lock()
            .expect("detector")
            .as_mut()
            .and_then(|d| d.observe(&event));
        if let Some(notice) = verdict {
            shared.lock().expect("notices").push(notice.clone());
            (inner)(Event::Notice { notice });
        }
        (inner)(event);
    });
    (reporter, notices)
}

/// Measure what one connection on this line can actually deliver, in bytes per second.
///
/// Fetches [`PROBE_BYTES`] of `dlink` as a bounded range and times it, discarding the body: the bytes
/// are a sample, not a download, so they are deliberately *not* reported as [`Event::Chunk`] — a
/// progress bar that counted probe bytes would show a file further along than it is.
///
/// `None` — silence, never a guess — when the request fails, when the range is refused, or when the
/// body arrives too fast to be a rate ([`PROBE_MIN_SAMPLE`]). A run that stops at the deadline
/// *does* answer: a slow probe is the finding, not a failed one.
pub async fn probe(wire: &crate::wire::WireClient, dlink: &str) -> Option<f64> {
    let start = Instant::now();
    let mut response = match wire.download_span(dlink, 0, PROBE_BYTES - 1).await {
        Ok(response) => response,
        // Silent by design, but not silent to `RUST_LOG=debug`: a run that got no notice because the
        // probe could not ask is a different fact from one that got no notice because it was healthy,
        // and from the outside the two are indistinguishable.
        Err(e) => {
            tracing::debug!(error = %e, "the throughput probe could not reach the download edge");
            return None;
        }
    };
    if !(200..300).contains(&response.status()) {
        tracing::debug!(
            status = response.status(),
            "the throughput probe received a non-2xx response"
        );
        return None;
    }
    // Ignored ranges send the whole document, which measures a rate all the same: the bytes counted
    // are only the ones read, and nothing is written to disk where a wrong offset could splice them.
    let mut delivered = 0u64;
    loop {
        let left = PROBE_BUDGET.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        // The caller's own deadline, not the download idle watchdog: a stalled edge must cost a
        // second of the run, not a minute.
        let chunk = match tokio::time::timeout(left, response.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            // Timed out mid-body, or a body that broke: either way the bytes so far were delivered
            // over a known span of wall clock.
            Ok(Err(_)) | Err(_) => break,
        };
        let Some(chunk) = chunk else { break };
        delivered += chunk.len() as u64;
        if delivered >= PROBE_BYTES {
            break;
        }
    }
    let elapsed = start.elapsed();
    if delivered == 0 {
        tracing::debug!("the throughput probe delivered no bytes; no notice this run");
        return None;
    }
    if elapsed < PROBE_MIN_SAMPLE {
        // The other way to end up silent without being healthy: a body this fast came from a cache, so
        // it says nothing about a sustained rate, and the run goes unjudged rather than misjudged.
        tracing::debug!(
            delivered,
            elapsed_ms = elapsed.as_millis() as u64,
            "the throughput probe measured a burst, not a rate; no notice this run"
        );
        return None;
    }
    let bps = delivered as f64 / elapsed.as_secs_f64();
    tracing::debug!(
        bps,
        delivered,
        elapsed_ms = elapsed.as_millis() as u64,
        "throughput probe measured this line's single-connection rate"
    );
    Some(bps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(id: u64) -> Event {
        Event::Started {
            id,
            path: format!("f{id}"),
            size: Some(10 * 1024 * 1024),
            resumed_from: 0,
        }
    }

    fn chunk(bytes: u64) -> Event {
        Event::Chunk { id: 1, bytes }
    }

    fn fetched(id: u64) -> Event {
        Event::Fetched {
            id,
            outcome: crate::transfer::Outcome {
                target: std::path::PathBuf::from("f"),
                bytes: 1,
                disposition: crate::transfer::Disposition::Downloaded,
                resumed_from: 0,
                md5: None,
                md5_expected: None,
                md5_matched: None,
                md5_provenance: None,
            },
        }
    }

    /// A run under a virtual clock. Time advances only through [`Sim::tick`] and [`Sim::observe_at`],
    /// so a 60-second verdict costs microseconds — the reason [`RateWindow::add_at`] exists.
    struct Sim {
        d: Detector,
        now: Arc<Mutex<f64>>,
    }

    impl Sim {
        /// A free-tier run with `in_flight` files started, expecting 400 KiB/s per connection, so the
        /// floor the detector watches sits at 50 KiB/s.
        fn free(in_flight: usize) -> Sim {
            Sim::with(in_flight, 400.0 * 1024.0, false)
        }

        fn with(in_flight: usize, expectation: f64, wire_dump: bool) -> Sim {
            let now = Arc::new(Mutex::new(0.0f64));
            let tick = Arc::clone(&now);
            let mut d = Detector::with_clock(
                Some(expectation),
                "free",
                wire_dump,
                Arc::new(move || *tick.lock().expect("clock")),
            )
            .expect("measured");
            for id in 0..in_flight as u64 {
                d.observe_at(0.0, &started(id));
            }
            Sim { d, now }
        }

        /// `secs` seconds of `bps` arriving, one chunk per second, last verdict returned.
        ///
        /// One chunk per second clears `CHECK_EVERY`, so every second is a real sample and the window
        /// keeps the two-second shape it has in production.
        /// `secs` seconds of `bps` arriving, one chunk per second, returning the verdict earned — if
        /// any. Stops at the first: a notice fires once, so returning only the final tick's result
        /// would hide a verdict that arrived earlier.
        ///
        /// One chunk per second clears `CHECK_EVERY`, so every second is a real sample and the window
        /// keeps the two-second shape it has in production.
        fn tick(&mut self, secs: u64, bps: f64) -> Option<Notice> {
            for _ in 0..secs {
                *self.now.lock().expect("clock") += 1.0;
                if let Some(notice) = self.d.observe(&chunk(bps as u64)) {
                    return Some(notice);
                }
            }
            None
        }

        fn observe_at(&mut self, at: f64, event: &Event) -> Option<Notice> {
            *self.now.lock().expect("clock") = at;
            self.d.observe(event)
        }
    }

    #[test]
    fn a_run_holding_at_an_eighth_of_its_opening_rate_is_capped() {
        let mut d = Sim::free(12);
        // 12 files sharing 60 KiB/s is 5 KiB/s each, twelve times under the 50 KiB/s floor.
        assert!(
            d.tick(59, 60.0 * 1024.0).is_none(),
            "fifty-nine seconds is not yet a verdict"
        );
        let notice = d.tick(3, 60.0 * 1024.0).expect("capped");
        assert_eq!(notice.kind, NoticeKind::Capped);
        assert_eq!(notice.in_flight, 12);
        assert!(notice.text.contains("12 files in flight"));
        assert!(
            notice.text.contains("--concurrency is the lever"),
            "the run must be told its own setting was not the mistake: {}",
            notice.text
        );
    }

    #[test]
    fn a_sustained_healthy_rate_never_speaks() {
        let mut d = Sim::free(12);
        // 12 × 200 KiB/s: far from the measured four-file aggregate, and none of the user's business.
        assert!(d.tick(300, 12.0 * 200.0 * 1024.0).is_none());
    }

    #[test]
    fn a_shortfall_that_recovers_does_not_accumulate() {
        let mut d = Sim::free(4);
        assert!(d.tick(40, 10.0 * 1024.0).is_none());
        // 20 seconds healthy, then the trickle resumes: the clock restarts, so 40 more seconds is
        // still under the minute the verdict needs.
        assert!(d.tick(20, 4.0 * 1024.0 * 1024.0).is_none());
        assert!(d.tick(40, 10.0 * 1024.0).is_none());
        assert!(d.tick(25, 10.0 * 1024.0).is_some());
    }

    #[test]
    fn it_speaks_once_per_run() {
        let mut d = Sim::free(12);
        d.tick(65, 60.0 * 1024.0);
        assert!(
            d.tick(120, 60.0 * 1024.0).is_none(),
            "a standing condition gets one sentence, not one per tick"
        );
    }

    #[test]
    fn one_file_is_measured_against_the_line_rather_than_against_itself() {
        let mut d = Sim::free(1);
        let notice = d.tick(65, 5.0 * 1024.0).expect("capped");
        assert_eq!(notice.in_flight, 1);
        assert!(
            !notice.text.contains("--concurrency"),
            "a single-file run did not set concurrency, so that sentence is not its advice: {}",
            notice.text
        );
    }

    #[test]
    fn a_drained_run_holds_the_clock_rather_than_earning_a_verdict() {
        // Nothing in flight is not a throughput fact: a folder of finished files between two mints
        // must not read as a cap.
        let mut d = Sim::free(2);
        d.observe_at(1.0, &fetched(0));
        d.observe_at(2.0, &fetched(1));
        assert!(d.tick(300, 1.0).is_none());
    }

    #[test]
    fn a_premium_session_hears_nothing() {
        assert!(Detector::new(Some(1.0), "premium", false).is_none());
    }

    #[test]
    fn an_unmeasured_expectation_silences_the_run() {
        for expectation in [None, Some(0.0)] {
            assert!(Detector::new(expectation, "free", false).is_none());
        }
    }

    // The false positive this pins, from a real 12-way run: a fast line measured 1.4 MiB/s on one
    // connection while the fan-out shared it, so each file legitimately held 162 KiB/s — a quarter of
    // what a single connection had managed seconds earlier. Compared raw, that healthy 1.9 MiB/s
    // aggregate was a "capped" run. Bounding the floor to the tier's per-file ceiling is what keeps
    // the notice for the case it describes.
    #[test]
    fn a_fast_line_sharing_itself_between_files_is_not_called_capped() {
        let mut d = Sim::with(12, 1.4 * 1024.0 * 1024.0, false);
        // 1.9 MiB/s aggregate across 12 files, held for five minutes.
        assert!(d.tick(300, 1.9 * 1024.0 * 1024.0).is_none());
        // The same run genuinely trickling: 30 KiB/s aggregate is 2.5 KiB/s per file, under the
        // 53 KiB/s floor the ceiling sets.
        let mut trickle = Sim::with(12, 1.4 * 1024.0 * 1024.0, false);
        assert!(trickle.tick(65, 30.0 * 1024.0).is_some());
    }

    #[test]
    fn a_probe_below_the_floor_is_reported_before_the_first_file() {
        let d = Detector::new(Some(20.0 * 1024.0), "free", false).expect("measured");
        let notice = d.at_start().expect("capped at once");
        assert_eq!(notice.kind, NoticeKind::CappedAtStart);
        assert!(notice.text.contains("capped from the start"));
        // 421 KiB/s is a healthy free-tier connection: no verdict available at t=0.
        assert!(
            Detector::new(Some(421.0 * 1024.0), "free", false)
                .expect("measured")
                .at_start()
                .is_none()
        );
    }

    #[test]
    fn the_clients_own_intake_is_named_only_with_a_transcript_open() {
        let text = |wire_dump| {
            let mut d = Sim::with(1, 400.0 * 1024.0, wire_dump);
            d.tick(65, 5.0 * 1024.0).expect("capped").text
        };
        assert!(!text(false).contains("link-mint"));
        assert!(text(true).contains("link-mint"));
    }

    #[test]
    fn the_notice_carries_the_numbers_behind_its_sentence() {
        let mut d = Sim::free(12);
        let notice = d.tick(65, 12.0 * 40.0 * 1024.0).expect("capped");
        assert_eq!(notice.tier, "free");
        assert!((notice.per_file_bps - 40.0 * 1024.0).abs() < 1.0);
        assert!((notice.aggregate_bps - 12.0 * 40.0 * 1024.0).abs() < 12.0);
        assert_eq!(notice.expectation_bps, 400.0 * 1024.0);
        assert!(notice.held_secs >= 60);
    }

    #[test]
    fn a_notice_reaches_the_face_and_the_report_alike() {
        // The watcher's own path, clock and all: a run that never earns a verdict must not emit an
        // event, and one that does must deliver it twice — to the face and to the report.
        let now = Arc::new(Mutex::new(0.0f64));
        let tick = Arc::clone(&now);
        let mut d = Detector::with_clock(
            Some(400.0 * 1024.0),
            "free",
            false,
            Arc::new(move || *tick.lock().expect("clock")),
        )
        .expect("measured");
        for id in 0..12u64 {
            d.observe_at(0.0, &started(id));
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let inner: Reporter = Arc::new(move |event| {
            if let Event::Notice { notice } = event {
                sink.lock().expect("seen").push(notice.text.clone());
            }
        });
        let (reporter, notices) = watching(inner, Some(d));
        for _ in 0..65 {
            *now.lock().expect("clock") += 1.0;
            reporter(chunk(60 * 1024));
        }
        assert_eq!(seen.lock().expect("seen").len(), 1, "the face heard it");
        assert_eq!(
            notices.lock().expect("notices").len(),
            1,
            "the report kept it"
        );
    }

    #[test]
    fn a_run_with_no_detector_reports_and_hears_nothing() {
        let (reporter, notices) = watching(Arc::new(|_| {}), None);
        reporter(chunk(1024));
        assert!(notices.lock().expect("notices").is_empty());
    }

    // The bug this pins: a sentence hard-wrapped inside the composed text arrived double-wrapped on a
    // real terminal and split the phrase "free tier's" down the middle. Wrapping belongs to the face
    // reading it, so core hands over one line per sentence.
    #[test]
    fn a_notice_is_one_line_per_sentence_never_a_wrapped_sentence() {
        let at_start = Detector::new(Some(19.0 * 1024.0), "free", false)
            .expect("measured")
            .at_start()
            .expect("verdict");
        assert!(
            at_start.text.contains("free tier's daily volume limit"),
            "a phrase split by a hard wrap arrives as one word at the end of a line: {:?}",
            at_start.text
        );

        let capped = Sim::free(12).tick(65, 60.0 * 1024.0).expect("verdict");
        // Both verdicts, since they assemble their text by different paths.
        for notice in [at_start, capped] {
            for line in notice.text.lines() {
                assert!(
                    line.ends_with('.') || line.ends_with('?'),
                    "line stops mid-sentence: {line:?}"
                );
            }
        }
    }
}

/// The probe, against a server whose whole job is to answer one request a known way.
///
/// Kept apart from the detector tests because it needs a socket and a runtime, and those are the only
/// two things about it that are not arithmetic.
#[cfg(test)]
mod probe_tests {
    use super::*;
    use crate::wire::WireClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answer one request with `head` followed by `body`, split into `chunks` writes.
    ///
    /// The request head is read before anything is written back: answering while hyper is still
    /// sending earns an `UnexpectedMessage` rather than a conversation (see `wire`'s stall test). The
    /// socket is then held open so a short body is a *trickle* and not a hang-up.
    async fn serve(head: String, body: Vec<u8>, chunks: usize, gap: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(head.as_bytes()).await;
            let share = body.len() / chunks.max(1);
            let mut sent = 0usize;
            for i in 0..chunks {
                let end = if i == chunks - 1 {
                    body.len()
                } else {
                    sent + share
                };
                if socket.write_all(&body[sent..end]).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
                sent = end;
                tokio::time::sleep(gap).await;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        format!("http://{addr}/dlink")
    }

    fn response(len: usize) -> (String, Vec<u8>) {
        (
            format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\n\r\n"),
            vec![7u8; len],
        )
    }

    async fn client() -> WireClient {
        WireClient::new(Default::default(), None)
            .await
            .expect("client")
    }

    /// The whole span of the probe's minimum sample, paid deliberately: a body that arrives faster
    /// than [`PROBE_MIN_SAMPLE`] is a cache burst, and a burst is not a rate.
    #[tokio::test]
    async fn a_probe_reports_what_the_line_actually_delivered() {
        let (head, body) = response(PROBE_BYTES as usize);
        let url = serve(head, body, 10, Duration::from_millis(145)).await;
        let bps = probe(&client().await, &url).await.expect("a measured rate");
        // Ten writes at 145 ms apart is ~1.45 s for a MiB: ~727 KiB/s, with room for a loaded box.
        assert!(
            (250.0 * 1024.0..4.0 * 1024.0 * 1024.0).contains(&bps),
            "probe measured {bps} B/s"
        );
    }

    #[tokio::test]
    async fn a_burst_is_not_reported_as_a_rate() {
        // The false positive this guards: a whole MiB out of a CDN cache in a few milliseconds would
        // set an expectation so high that every later file looked capped.
        let (head, body) = response(PROBE_BYTES as usize);
        let url = serve(head, body, 1, Duration::ZERO).await;
        assert!(
            probe(&client().await, &url).await.is_none(),
            "a sample shorter than PROBE_MIN_SAMPLE must say nothing"
        );
    }

    #[tokio::test]
    async fn a_refused_or_unreachable_probe_yields_no_expectation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            // Accept and hang up: no status line at all.
            let (socket, _) = listener.accept().await.expect("accept");
            drop(socket);
        });
        assert!(
            probe(&client().await, &format!("http://{addr}/dlink"))
                .await
                .is_none(),
            "a probe that cannot speak to the server must not invent a rate"
        );
    }
}
