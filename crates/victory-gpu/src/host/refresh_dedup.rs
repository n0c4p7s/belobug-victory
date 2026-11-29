//! Conservative refresh request deduplication. These are planning checks,
//! not proofs that CPU/GPU bytes are fresh or that a fence can be skipped.
use std::sync::OnceLock;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_DEDUP").is_none_or(|v| v != "0"))
}

/// Nonempty, half-open intervals. Reject overflow before testing containment.
#[inline]
pub(super) fn contains(from: usize, len: usize, at: usize, n: usize) -> bool {
    match (from.checked_add(len), at.checked_add(n)) {
        (Some(to), Some(end)) => contains_end(from, to, at, end),
        _ => false,
    }
}

#[inline]
pub(super) fn contains_end(from: usize, to: usize, at: usize, end: usize) -> bool {
    from <= at && at < end && end <= to
}

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
#[cfg(feature = "diagnostics")]
static COUNTERS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

#[cfg(feature = "diagnostics")]
fn profile_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHADOW_PROFILE").is_some_and(|v| v == "1"))
}

#[cfg(feature = "diagnostics")]
pub(super) fn note_recorded(len: usize) {
    if profile_on() {
        COUNTERS[0].fetch_add(1, Relaxed);
        COUNTERS[1].fetch_add(len as u64, Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
pub(super) fn note_pending(len: usize) {
    if profile_on() {
        COUNTERS[2].fetch_add(1, Relaxed);
        COUNTERS[3].fetch_add(len as u64, Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn report(elapsed_ms: u64, frame: u64) {
    let [recorded_steps_elided_total, recorded_request_bytes_elided_total,
        pending_requests_elided_total, pending_request_bytes_elided_total] =
        std::array::from_fn(|i| COUNTERS[i].load(Relaxed));
    tracing::info!(target: "victory_memory::refresh_dedup", schema = 1u64, elapsed_ms, frame,
        recorded_steps_elided_total, recorded_request_bytes_elided_total,
        pending_requests_elided_total, pending_request_bytes_elided_total,
        "shadow.refresh_dedup.summary");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    #[test]
    fn only_nonempty_contained_intervals() {
        assert!(contains(100, 100, 100, 100));
        assert!(contains(100, 100, 110, 20));
        assert!(!contains(100, 100, 99, 20));
        assert!(!contains(100, 100, 199, 2));
        assert!(!contains(100, 100, 200, 1));
        assert!(!contains(100, 100, 110, 0));
        assert!(!contains(usize::MAX - 3, 8, usize::MAX - 2, 1));
        assert!(!contains(0, usize::MAX, usize::MAX - 2, 4));
    }

    // Model recording and the original Batch envelope per barrier. Preserve
    // exact keys even if the new recording path eliminates a step.
    type Ask = (usize, usize, usize);
    #[derive(Clone, Copy, Debug)]
    enum Step { Refresh(Ask), GpuWrite(usize), TitleWrite, Other }

    fn record(input: &[Step], dedup: bool) -> Vec<Step> {
        let mut out = Vec::new();
        let mut exact = HashSet::new();
        for &step in input {
            if let Step::Refresh((key, at, n)) = step {
                if !exact.insert((key, at, n)) { continue; }
                if dedup && let Some(Step::Refresh((old, from, len))) = out.last()
                    && *old == key && contains(*from, *len, at, n) { continue; }
            } else if matches!(step, Step::TitleWrite) { exact.clear(); }
            out.push(step);
        }
        out
    }

    // Compare ordered flush events as well as each pending envelope. A GPU
    // write flushes one copy; a title write flushes all and invalidates ahead.
    fn flushes(input: &[Step], ahead: &BTreeMap<usize, (usize, usize)>, fast: bool)
        -> Vec<(u8, Vec<(usize, usize, usize)>)>
    {
        let mut pending: Vec<(usize, usize, usize)> = Vec::new();
        let mut ahead = ahead.clone();
        let mut out = Vec::new();
        for &step in input {
            match step {
                Step::Refresh((key, at, n)) => {
                    let end = at + n;
                    if fast && pending.last().is_some_and(|&(k, a, b)| k == key && contains_end(a, b, at, end)) { continue; }
                    if ahead.get(&key).is_some_and(|&(a,b)| a <= at && end <= b) { continue; }
                    if let Some(p) = pending.iter_mut().find(|p| p.0 == key) {
                        p.1 = p.1.min(at); p.2 = p.2.max(end);
                    } else { pending.push((key, at, end)); }
                }
                Step::GpuWrite(key) => {
                    ahead.remove(&key);
                    let flushed = pending.iter().position(|p| p.0 == key).map(|i| pending.swap_remove(i));
                    out.push((1, flushed.into_iter().collect()));
                }
                Step::TitleWrite => { out.push((2, std::mem::take(&mut pending))); ahead.clear(); }
                Step::Other => { out.push((3, Vec::new())); }
            }
        }
        out.push((4, pending));
        out
    }

    #[test]
    fn recording_keeps_exact_keys_and_does_not_cross_barriers() {
        use Step::*;
        let input = [Refresh((1, 0, 100)), Refresh((1, 10, 20)), GpuWrite(1),
            Refresh((1, 10, 20)), Refresh((1, 20, 20)), TitleWrite, Refresh((1, 10, 20)),
            Other, Refresh((2, 10, 20))];
        let a = record(&input, false);
        let b = record(&input, true);
        assert_eq!(a.len(), b.len() + 1);
        assert_eq!(flushes(&a, &BTreeMap::new(), false), flushes(&b, &BTreeMap::new(), true));
    }

    #[test]
    fn randomized_envelopes_match_original_with_ahead_and_barriers() {
        let mut seed = 12345u64;
        let mut next = |n: usize| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); (seed >> 32) as usize % n };
        for _ in 0..5000 {
            let mut input = Vec::new();
            let mut ahead = BTreeMap::new();
            for key in 0..4 { if next(2) == 0 { ahead.insert(key, (20, 100)); } }
            for _ in 0..80 {
                let key = next(4);
                input.push(match next(10) {
                    0 => Step::TitleWrite, 1 => Step::GpuWrite(key), 2 => Step::Other,
                    _ => Step::Refresh((key, next(16)*8, 1+next(8)*8)),
                });
            }
            let a = record(&input, false);
            let b = record(&input, true);
            assert_eq!(flushes(&a, &ahead, false), flushes(&b, &ahead, true));
        }
    }
}
