//! `VICTORY_PRESENT_SMOOTH=<fraction>`: each host present is held until at least that fraction of
//! the recent mean interval between presents has passed since the one before, so a quick frame
//! after a slow one waits a little instead of being shown at once (the title's simulation step is
//! unchanged; only when its frame is shown moves). Unset or `0`: none; `1`: 0.9; at most 0.95.
//!
//! The mean is a running one (the newest interval weighs 0.1), each interval taken into it at most
//! 100 ms (a load's stall would hold presents for long after), and without the time [`hold`]
//! held it: a held interval in the mean would keep the hold up for seconds after a slow stretch
//! (it falls 1 % a frame at 0.9), the one change from mandy's version. Called on the presenting
//! thread right before the host's present ([`hold`]) and right after it ([`presented`]).
//!
//! From ProjectLeonida/mandy (`crates/leonida-gpu/src/smooth.rs`, GPL-3.0), after
//! kylepelham/El1xr (`pacing.rs`, GPL-3.0). Their numbers on the same title at 19-21 frames a
//! second without frame generation: the change from one present interval to the next 12.7-15.3 ms
//! to 6.2 ms; mandy's with frame generation 2x: 13.5 -> 7.6 ms, the median interval within 2 ms.
//! Not yet measured here: off unless asked (an A/B switch in diagnostics builds).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The fraction for `1` or when switched on by `VICTORY_AB`.
const DEFAULT: f64 = 0.9;
/// The weight of the newest interval in the running mean.
const WEIGHT: f64 = 0.1;
/// The longest interval taken into the mean, microseconds.
const MAX_US: f64 = 100_000.0;
/// The largest fraction: at 1 the mean could only grow (each held interval is the mean plus
/// the present's own time).
const MOST: f64 = 0.95;

/// `VICTORY_PRESENT_SMOOTH` as given: none for unset, empty, not a number or `0` or less;
/// [`DEFAULT`] for `1` (as a switch: a fraction of 1 would hold every present to the mean);
/// others clamped to 0.1 ..= [`MOST`].
fn parse(value: Option<&str>) -> Option<f64> {
    let f = value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|f| f.is_finite())?;
    (f > 0.0).then(|| if f == 1.0 { DEFAULT } else { f.clamp(0.1, MOST) })
}

fn asked() -> Option<f64> {
    static ASKED: OnceLock<Option<f64>> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let asked = parse(std::env::var("VICTORY_PRESENT_SMOOTH").ok().as_deref());
        tracing::info!(fraction = ?asked, "presents held to a fraction of the recent mean interval (VICTORY_PRESENT_SMOOTH; unset or 0: none)");
        asked
    })
}

/// The fraction now: as asked, or switched by `VICTORY_AB` (on: as asked or [`DEFAULT`]).
fn fraction() -> Option<f64> {
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = crate::ab::pick("VICTORY_PRESENT_SMOOTH") {
        return on.then(|| asked().unwrap_or(DEFAULT));
    }
    asked()
}

struct Pace {
    /// When the last present returned.
    last: Option<Instant>,
    /// The running mean interval, microseconds (0: none yet).
    mean_us: f64,
    /// How long [`hold`] held the present now being made.
    held: Duration,
}

static PACE: Mutex<Pace> = Mutex::new(Pace { last: None, mean_us: 0.0, held: Duration::ZERO });

/// The running mean after an interval of `us` microseconds.
fn next_mean(mean_us: f64, us: f64) -> f64 {
    let us = us.min(MAX_US);
    if mean_us == 0.0 { us } else { mean_us + WEIGHT * (us - mean_us) }
}

/// How long to hold a present `since` after the last one returned, with the mean `mean_us`.
fn hold_for(fraction: f64, mean_us: f64, since: Duration) -> Duration {
    Duration::from_micros((mean_us * fraction) as u64).saturating_sub(since)
}

/// Right before the host's present: held until the fraction of the mean has passed since the
/// last present returned. Returns how long it held.
pub(crate) fn hold() -> Duration {
    let Some(fraction) = fraction() else { return Duration::ZERO };
    let (last, mean_us) = {
        let p = PACE.lock().unwrap_or_else(|e| e.into_inner());
        (p.last, p.mean_us)
    };
    let Some(last) = last else { return Duration::ZERO };
    let wait = hold_for(fraction, mean_us, last.elapsed());
    if !wait.is_zero() {
        std::thread::sleep(wait);
        PACE.lock().unwrap_or_else(|e| e.into_inner()).held = wait;
    }
    wait
}

/// Right after the host's present returned: the interval since the last one, less what [`hold`]
/// held, goes into the mean (whether or not presents are held, so that a switch turned on finds
/// it ready).
pub(crate) fn presented() {
    let now = Instant::now();
    let mut p = PACE.lock().unwrap_or_else(|e| e.into_inner());
    let held = std::mem::take(&mut p.held);
    if let Some(last) = p.last {
        p.mean_us = next_mean(p.mean_us, now.duration_since(last).saturating_sub(held).as_micros() as f64);
    }
    p.last = Some(now);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presents_are_held_to_a_fraction_of_the_running_mean() {
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("")), None);
        assert_eq!(parse(Some("x")), None);
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("-1")), None);
        assert_eq!(parse(Some("1")), Some(DEFAULT));
        assert_eq!(parse(Some("0.8")), Some(0.8));
        assert_eq!(parse(Some("3")), Some(MOST));
        assert_eq!(next_mean(0.0, 70_000.0), 70_000.0);
        assert_eq!(next_mean(70_000.0, 80_000.0), 71_000.0);
        // A stall counts as 100 ms.
        assert_eq!(next_mean(70_000.0, 900_000.0), 73_000.0);
        // 0.9 of 70 ms is 63: a present 50 ms after the last waits 13, one 70 ms after none.
        assert_eq!(hold_for(0.9, 70_000.0, Duration::from_millis(50)), Duration::from_millis(13));
        assert_eq!(hold_for(0.9, 70_000.0, Duration::from_millis(70)), Duration::ZERO);
    }
}
