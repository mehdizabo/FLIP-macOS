//! Bounded, ordered execution of the independent conversion units of one batch.
//!
//! A batch submitted to [`super::convert_files_with_options`] is a grid of
//! `(source, format)` units. They are independent of each other: every unit
//! resolves its own target directory, creates its own UUID-named
//! [`crate::core::staging::JobStaging`] directory and commits with the atomic,
//! never-overwriting rename in `staging`, so two units can never read or
//! overwrite each other's staged files even when they finish at the same
//! instant.
//!
//! What is *not* safe to share is an engine that talks to a process-wide
//! resource. The audit below is deliberately conservative: a unit only runs in
//! parallel when its whole route is in-process Rust with no external tool and no
//! AppleScript app, or when every hop of a multi-hop route is an explicitly
//! audited bridge hop that runs as its own short-lived process with per-unit
//! paths and no shared automation:
//!
//! | family | parallel? | why |
//! | --- | --- | --- |
//! | data tables (`DATA_EXTS` → JSON/YAML/TOML/XML/CSV/TSV/INI/JSONL/XLSX/TXT/MD/HTML) | yes | serde/csv/quick-xml + per-unit staging |
//! | data → PDF/PDF-A | no | `data::convert` renders PDF through the native bridge |
//! | geo (`GEO_EXTS`) | yes | pure Rust parser, no external tool |
//! | `svg` → DXF, `dxf` → SVG | yes | pure Rust vector engine |
//! | images, image tools | no | `image::convert` / `image_tools::apply` decode through the bridge (ImageIO) and some tools OCR through Vision |
//! | media, subtitles, transcription | no | FFmpeg/whisper external tools, one at a time by design |
//! | pdf, pdfa, document, comic, mesh, archive | no | native bridge, Ghostscript, Pandoc, Pages/Numbers/Keynote or `unrar`/`unar` |
//!
//! Multi-hop planned chains are excluded as a category, with one explicit
//! exception: a chain joins the pool only when every one of its hops is listed
//! in the per-hop audit inside [`is_parallel_safe_unit`] (today the
//! PDF → BMP → GIF chain). Each hop still runs sequentially inside its unit;
//! only independent units overlap. Batch-wide actions (COMBINE_PDF, MERGE_PDF,
//! ANIMATE_GIF, ZIP) stay on the caller's exclusive sequential path and never
//! share the pool.
//!
//! Concurrency is bounded by [`MAX_PARALLEL_UNITS`] (and by the machine's CPU
//! count), never unbounded. Cancellation is the batch's single
//! `AtomicBool`: a worker checks it before every unit, engines check it while
//! running, and the caller still receives `Cancelled` for the whole batch.
//! Results are returned in submission order, and progress is published only
//! from the calling thread through [`AggregateProgress`], which never emits a
//! percentage lower than one already emitted.

use crate::core::policy::{
    direct_outputs, planned_conversion_hops, EngineCapabilities, DATA_EXTS, GEO_EXTS,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

/// Hard ceiling on concurrently running units. Conservative on purpose: each
/// unit may hold a whole decoded table in memory, and the pure-Rust engines are
/// fast enough that more threads would mostly add memory pressure.
pub const MAX_PARALLEL_UNITS: usize = 4;

/// Bounded worker count for `total` units: at least 1, at most
/// [`MAX_PARALLEL_UNITS`] and the CPU count.
pub fn default_parallelism(total: usize) -> usize {
    // Start with two units until memory pressure is measured on large inputs.
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    cpus.min(2).min(total.max(1)).max(1)
}

/// Whether one `(source extension, target format)` unit is audited as safe to
/// run next to another unit. See the module table for the reasoning per family.
///
/// A multi-hop target is judged hop by hop, never by category: `raw_mode`
/// bypasses planned chains, so it can only be parallel when the direct audit
/// already covers the route.
pub fn is_parallel_safe_unit(
    ext: &str,
    format: &str,
    caps: &EngineCapabilities,
    raw_mode: bool,
) -> bool {
    if super::image_tools::ImageTool::parse(format).is_some() || format == "WAVEFORM_PNG" {
        return false;
    }
    let source = format!("probe.{ext}");
    if direct_outputs(&[source.as_str()], caps)
        .iter()
        .any(|target| target == format)
    {
        return is_parallel_safe_direct_unit(ext, format);
    }
    // Raw mode never runs a planned chain, so a chain audit would not describe
    // the route that actually executes.
    !raw_mode && is_parallel_safe_chain(ext, format, caps)
}

/// The historical per-family audit for direct `(source, target)` routes.
fn is_parallel_safe_direct_unit(ext: &str, format: &str) -> bool {
    if DATA_EXTS.contains(&ext) {
        return matches!(
            format,
            "JSON"
                | "YAML"
                | "TOML"
                | "XML"
                | "CSV"
                | "TSV"
                | "INI"
                | "JSONL"
                | "XLSX"
                | "TXT"
                | "MD"
                | "HTML"
        );
    }
    if GEO_EXTS.contains(&ext) {
        return matches!(format, "GPX" | "KML" | "GEOJSON");
    }
    matches!((ext, format), ("svg", "DXF") | ("dxf", "SVG"))
}

/// Whether a planned multi-hop route may share the pool: every hop must be in
/// the explicit [`AUDITED_CHAIN_HOPS`] table. One unaudited hop keeps the whole
/// chain sequential.
fn is_parallel_safe_chain(ext: &str, format: &str, caps: &EngineCapabilities) -> bool {
    // Cheap gate first: only a source that starts an audited hop can ever be
    // admitted, so unrelated multi-hop targets never pay for a plan.
    if !AUDITED_CHAIN_HOPS.iter().any(|(from, _)| *from == ext) {
        return false;
    }
    let Some(hops) = planned_conversion_hops(ext, format, caps) else {
        return false;
    };
    if hops.len() < 2 {
        return false;
    }
    let mut from = ext.to_ascii_lowercase();
    for hop in &hops {
        if !is_audited_chain_hop(&from, hop) {
            return false;
        }
        from = hop.to_ascii_lowercase();
    }
    true
}

/// Explicit per-hop audit for multi-hop routes. Each entry is one
/// `(from extension, to format)` hop proven safe to run beside another unit:
///
/// - `pdf → BMP`: `pdf::convert` renders pages through the bridge, a fresh
///   subprocess per call (PDFKit only, no AppleScript/Finder automation) that
///   writes into this hop's private staging directory, then encodes BMP with the
///   in-process Rust image crate;
/// - `bmp → GIF`: `image::convert` encodes through the same kind of short-lived
///   bridge subprocess (ImageIO only) with per-unit paths, falling back to the
///   Rust image crate with a UUID-named file inside the hop staging directory.
///
/// Nothing else is listed: a bridge hop that is not here keeps its chain
/// sequential, and direct units are still judged by the family table.
const AUDITED_CHAIN_HOPS: &[(&str, &str)] = &[("pdf", "BMP"), ("bmp", "GIF")];

fn is_audited_chain_hop(from_ext: &str, to_format: &str) -> bool {
    AUDITED_CHAIN_HOPS.contains(&(from_ext, to_format))
}

/// One observable step of a unit, delivered to the caller's thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A unit reported intermediate progress, `pct` in `0..=100`.
    Progress { unit: usize, pct: u8 },
    /// A unit settled (success or failure) and its slot is now complete.
    Finished { unit: usize },
}

enum Message<T> {
    Progress { unit: usize, pct: u8 },
    Finished { unit: usize },
    Done { slot: usize, value: T },
}

/// Runs `units` (unit identifiers, in submission order) on at most
/// `max_parallel` worker threads.
///
/// `run` is the per-unit body; it receives the unit identifier and a progress
/// sink. `on_event` runs only on the calling thread, while the pool is drained,
/// so callbacks that are not `Send` (the UI progress callback) stay valid.
///
/// Returns one `Option<T>` per entry of `units`, in the same order: `Some` for
/// a unit that ran, `None` for a unit skipped because the batch was cancelled
/// before a worker picked it up.
pub fn run_ordered<T, R>(
    units: &[usize],
    max_parallel: usize,
    cancel: &AtomicBool,
    run: R,
    mut on_event: impl FnMut(Event),
) -> Vec<Option<T>>
where
    T: Send,
    R: Fn(usize, &dyn Fn(u8)) -> T + Sync,
{
    let mut outcomes: Vec<Option<T>> = units.iter().map(|_| None).collect();
    if units.is_empty() {
        return outcomes;
    }
    let bound = max_parallel.clamp(1, MAX_PARALLEL_UNITS).min(units.len());
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<Message<T>>();

    std::thread::scope(|scope| {
        for _ in 0..bound {
            let tx = tx.clone();
            let next = &next;
            let run = &run;
            scope.spawn(move || loop {
                // Per-batch cancel: no new unit starts once the flag is set;
                // units already running finish (their engines honour the same
                // flag internally).
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let slot = next.fetch_add(1, Ordering::Relaxed);
                if slot >= units.len() {
                    break;
                }
                let unit = units[slot];
                let progress_tx = tx.clone();
                let value = run(unit, &|pct| {
                    let _ = progress_tx.send(Message::Progress {
                        unit,
                        pct: pct.min(100),
                    });
                });
                let _ = tx.send(Message::Finished { unit });
                let _ = tx.send(Message::Done { slot, value });
            });
        }
        drop(tx);
        for message in rx {
            match message {
                Message::Progress { unit, pct } => on_event(Event::Progress { unit, pct }),
                Message::Finished { unit } => on_event(Event::Finished { unit }),
                Message::Done { slot, value } => outcomes[slot] = Some(value),
            }
        }
    });

    outcomes
}

/// Monotonic aggregate progress over a batch of units.
///
/// Every published percentage is strictly greater than the previous one, so
/// interleaved reports from concurrent units can never make the bar jump
/// backwards. Callers map the returned percentage to their UI; `None` means
/// "no visible change, do not emit".
#[derive(Debug)]
pub struct AggregateProgress {
    total: usize,
    completed: usize,
    last: u8,
}

impl AggregateProgress {
    pub fn new(total: usize) -> Self {
        Self {
            total: total.max(1),
            completed: 0,
            last: 0,
        }
    }

    pub fn completed(&self) -> usize {
        self.completed
    }

    /// Floor of the overall bar while a unit starts (same 2..=95 window the
    /// sequential loop used).
    pub fn unit_started(&mut self) -> Option<u8> {
        let pct = ((self.completed * 100) / self.total).clamp(2, 95) as u8;
        self.publish(pct)
    }

    /// Intermediate progress inside the unit currently running.
    pub fn unit_progress(&mut self, pct: u8) -> Option<u8> {
        let pct = f64::from(pct.min(100));
        let mapped = ((self.completed as f64) + pct / 100.0) * 100.0 / self.total as f64;
        self.publish(mapped.round().clamp(3.0, 98.0) as u8)
    }

    /// A unit settled: advance the completed counter and publish its share.
    pub fn unit_finished(&mut self) -> Option<u8> {
        self.completed += 1;
        let pct = ((self.completed * 100) / self.total).min(100) as u8;
        self.publish(pct)
    }

    fn publish(&mut self, pct: u8) -> Option<u8> {
        if pct > self.last {
            self.last = pct;
            Some(pct)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn ids(range: std::ops::Range<usize>) -> Vec<usize> {
        range.collect()
    }

    /// Two units really run at the same time (they meet inside a wait), and the
    /// observed concurrency never exceeds the bound. The wait is bounded, so a
    /// sequential implementation fails on the recorded maximum instead of
    /// hanging the suite.
    #[test]
    fn bound_is_reached_but_never_exceeded() {
        const BOUND: usize = 2;
        let units = ids(0..6);
        let last_unit = *units.last().unwrap();
        let state = Arc::new((
            Mutex::new((0usize, 0usize)), // in flight, max seen
            Condvar::new(),
            Mutex::new(Vec::<bool>::new()),
        ));
        let worker_state = Arc::clone(&state);
        let outcomes = run_ordered(
            &units,
            BOUND,
            &AtomicBool::new(false),
            |unit, _progress| {
                let (lock, cv, met) = &*worker_state;
                {
                    let mut guard = lock.lock().unwrap();
                    guard.0 += 1;
                    guard.1 = guard.1.max(guard.0);
                    cv.notify_all();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut paired = guard.0 >= BOUND;
                    // The last unit may legitimately be alone if the other worker
                    // already claimed everything else; only earlier units must wait.
                    while !paired && unit != last_unit && Instant::now() < deadline {
                        let (next_guard, timeout) = cv
                            .wait_timeout(guard, deadline.saturating_duration_since(Instant::now()))
                            .unwrap();
                        guard = next_guard;
                        if timeout.timed_out() {
                            break;
                        }
                        paired = guard.0 >= BOUND;
                    }
                    met.lock().unwrap().push(paired);
                }
                std::thread::sleep(Duration::from_millis(10));
                let mut guard = lock.lock().unwrap();
                guard.0 -= 1;
                cv.notify_all();
                drop(guard);
                unit
            },
            |_| {},
        );

        assert_eq!(outcomes.len(), 6);
        assert!(outcomes.iter().all(Option::is_some));
        assert_eq!(state.0.lock().unwrap().1, BOUND, "bound must be reached");
        assert!(
            state.2.lock().unwrap().iter().filter(|paired| **paired).count() >= BOUND,
            "at least two units must have observed a peer running"
        );
    }

    /// Results come back in submission order even when units complete in the
    /// opposite order.
    #[test]
    fn results_keep_submission_order() {
        let units = ids(0..5);
        let outcomes = run_ordered(
            &units,
            4,
            &AtomicBool::new(false),
            |unit, _progress| {
                // Earlier units take longer: completion order is reversed.
                std::thread::sleep(Duration::from_millis(((5 - unit) * 10) as u64));
                unit * 10
            },
            |_| {},
        );
        assert_eq!(
            outcomes,
            vec![Some(0), Some(10), Some(20), Some(30), Some(40)]
        );
    }

    /// Cancelling inside a unit stops new units from being picked up: at most
    /// one full wave of work starts, the rest is skipped.
    #[test]
    fn cancel_stops_new_units() {
        const BOUND: usize = 2;
        let cancel = AtomicBool::new(false);
        let started = AtomicUsize::new(0);
        let outcomes = run_ordered(
            &ids(0..8),
            BOUND,
            &cancel,
            |unit, _progress| {
                started.fetch_add(1, Ordering::SeqCst);
                if unit == 0 {
                    cancel.store(true, Ordering::SeqCst);
                }
                unit
            },
            |_| {},
        );

        let ran = started.load(Ordering::SeqCst);
        assert!(ran >= 1, "the cancelling unit itself ran");
        assert!(
            ran <= BOUND,
            "at most one wave starts after a cancel, saw {ran}"
        );
        assert!(
            outcomes.iter().filter(|o| o.is_some()).count() == ran,
            "skipped units stay None"
        );
    }

    /// Progress events carry the unit they belong to and are clamped to 100.
    #[test]
    fn progress_events_are_per_unit_and_clamped() {
        let seen = Arc::new(Mutex::new(Vec::<(usize, u8)>::new()));
        let sink = Arc::clone(&seen);
        let outcomes = run_ordered(
            &ids(0..3),
            2,
            &AtomicBool::new(false),
            |unit, progress| {
                progress(0);
                progress(50);
                progress(150);
                unit
            },
            |event| {
                if let Event::Progress { unit, pct } = event {
                    sink.lock().unwrap().push((unit, pct));
                }
            },
        );
        assert!(outcomes.iter().all(Option::is_some));
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|(unit, pct)| *unit == 0 && *pct == 50));
        assert!(seen.iter().all(|(_, pct)| *pct <= 100));
        // Every unit reported through its own identifier.
        for unit in 0..3 {
            assert!(seen.iter().any(|(u, _)| *u == unit));
        }
    }

    /// The aggregate percentage is strictly increasing no matter how the
    /// concurrent units interleave, and it ends at 100.
    #[test]
    fn aggregate_progress_is_monotonic() {
        let mut progress = AggregateProgress::new(2);
        let mut published = Vec::new();
        for value in [
            progress.unit_started(),
            progress.unit_progress(80),
            progress.unit_progress(10), // a slower peer must not move backwards
            progress.unit_finished(),
            progress.unit_progress(5),
            progress.unit_finished(),
        ]
        .into_iter()
        .flatten()
        {
            published.push(value);
        }
        assert!(
            published.windows(2).all(|w| w[0] < w[1]),
            "not strictly increasing: {published:?}"
        );
        assert_eq!(published.last(), Some(&100));
    }

    /// The audit is per route, not per source family: a bridge-backed target of
    /// an otherwise safe family stays sequential.
    #[test]
    fn audit_keeps_bridge_backed_routes_sequential() {
        let caps = EngineCapabilities::all();
        assert!(is_parallel_safe_unit("csv", "JSON", &caps, false));
        assert!(!is_parallel_safe_unit("csv", "PDF", &caps, false));
        assert!(is_parallel_safe_unit("geojson", "KML", &caps, false));
        assert!(is_parallel_safe_unit("svg", "DXF", &caps, false));
        assert!(!is_parallel_safe_unit("svg", "PNG", &caps, false));
        assert!(!is_parallel_safe_unit("png", "WEBP", &caps, false));
        assert!(!is_parallel_safe_unit("pdf", "PNG", &caps, false));
        assert!(!is_parallel_safe_unit("dxf", "PNG", &caps, false));
        assert!(!is_parallel_safe_unit("dxf", "PDF", &caps, false));
        assert!(!is_parallel_safe_unit("csv", "ZIP", &caps, false));
        assert!(!is_parallel_safe_unit("csv", "WAVEFORM_PNG", &caps, false));
    }

    /// Only the chain whose every hop is explicitly audited joins the pool.
    /// A bridge hop is never admitted by category: the same BMP → ICNS hop
    /// stays sequential, and so does the direct BMP → GIF unit.
    #[test]
    fn only_the_explicitly_audited_chain_reaches_the_pool() {
        let caps = EngineCapabilities::all();
        assert_eq!(
            crate::core::policy::planned_conversion_hops("pdf", "GIF", &caps),
            Some(vec!["BMP".to_string(), "GIF".to_string()]),
            "the audited route is PDF → BMP → GIF"
        );
        assert!(is_parallel_safe_unit("pdf", "GIF", &caps, false));

        // The audit is per hop, not per bridge: these chains share the same kind
        // of hops but include one that is not listed.
        assert_eq!(
            crate::core::policy::planned_conversion_hops("pdf", "ICO", &caps),
            Some(vec!["BMP".to_string(), "ICO".to_string()])
        );
        assert!(!is_parallel_safe_unit("pdf", "ICO", &caps, false));
        assert!(!is_parallel_safe_unit("epub", "GIF", &caps, false));

        // A single audited hop is not enough: direct units keep the family audit.
        assert!(!is_parallel_safe_unit("bmp", "GIF", &caps, false));
        assert!(!is_parallel_safe_unit("png", "GIF", &caps, false));

        // Raw mode never executes the planned chain, so it must not inherit the
        // chain audit.
        assert!(!is_parallel_safe_unit("pdf", "GIF", &caps, true));
    }

    /// The audited chain units are the ones handed to the bounded pool, and they
    /// really overlap there. Synchronisation (a condvar) proves the overlap; the
    /// bounded wait only keeps a sequential implementation failing instead of
    /// hanging the suite.
    #[test]
    fn audited_chain_units_share_the_bounded_pool() {
        const BOUND: usize = 2;
        let caps = EngineCapabilities::all();
        let jobs = [("pdf", "GIF"), ("pdf", "GIF"), ("pdf", "PNG")];
        let eligible: Vec<usize> = jobs
            .iter()
            .enumerate()
            .filter(|(_, (ext, format))| is_parallel_safe_unit(ext, format, &caps, false))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(eligible, vec![0, 1], "only the audited chain units join");
        assert!(
            default_parallelism(eligible.len()) <= BOUND,
            "the pool keeps its two-unit cap"
        );

        let state = Arc::new((
            Mutex::new((0usize, Vec::<bool>::new())),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        let outcomes = run_ordered(
            &eligible,
            BOUND,
            &AtomicBool::new(false),
            |unit, _progress| {
                let (lock, cv) = &*worker_state;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = lock.lock().unwrap();
                guard.0 += 1;
                cv.notify_all();
                // Wait until every unit is in flight at the same time.
                while guard.0 < BOUND && Instant::now() < deadline {
                    let (next, timeout) = cv
                        .wait_timeout(guard, deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                    guard = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
                let paired = guard.0 >= BOUND;
                guard.1.push(paired);
                cv.notify_all();
                // Hold the slot until the peer recorded its observation too, so
                // the first unit can still see the second one in flight.
                while guard.1.len() < BOUND && Instant::now() < deadline {
                    let (next, timeout) = cv
                        .wait_timeout(guard, deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                    guard = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
                guard.0 -= 1;
                cv.notify_all();
                drop(guard);
                unit
            },
            |_| {},
        );

        assert_eq!(outcomes, vec![Some(0), Some(1)]);
        assert!(
            state.0.lock().unwrap().1.iter().all(|paired| *paired),
            "every audited chain unit must have observed its peer running"
        );
    }
}
