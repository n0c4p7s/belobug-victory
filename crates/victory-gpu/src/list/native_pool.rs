//! Opt-in reclamation of cold, already-recycled D3D12 execution objects.
//! Keep the existing burst capacity and fence/retirement path. Never trim
//! recordings, flights, or resources still owned by a backing shell here.
//! Driver allocator bytes are opaque: count objects, not guessed byte savings.
use super::{IDLE, IDLE_MOST, Idle};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const MAX_TRIM: usize = 32;
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static EVICTED: AtomicU64 = AtomicU64::new(0);
static EVICTED_SCRATCH: AtomicU64 = AtomicU64::new(0);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        super::pools()
            && std::env::var_os("VICTORY_THIN").is_some_and(|v| v == "1")
            && std::env::var_os("VICTORY_NATIVE_LISTS").is_some_and(|v| v == "1")
            && std::env::var_os("VICTORY_NATIVE_POOL").is_some_and(|v| v == "1")
    })
}

pub(super) fn idle_since() -> Option<Instant> {
    enabled().then(Instant::now)
}

pub(super) fn note_take(hit: bool) {
    if enabled() {
        (if hit { &HITS } else { &MISSES }).fetch_add(1, Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Band {
    Normal,
    High,
    Critical,
}

impl Band {
    fn next(self, physical: u64, commit: u64) -> Self {
        // Both dimensions must recover before leaving a pressure band.
        if physical <= GIB || commit <= 1536 * MIB
            || (self == Self::Critical && (physical < 2 * GIB || commit < 3 * GIB))
        {
            Self::Critical
        } else if physical <= 3 * GIB || commit <= 4 * GIB
            || (self != Self::Normal && (physical < 5 * GIB || commit < 6 * GIB))
        {
            Self::High
        } else {
            Self::Normal
        }
    }

    fn policy(self) -> (usize, Duration) {
        match self {
            Self::Normal => (IDLE_MOST.0, Duration::from_secs(0)),
            Self::High => (128, Duration::from_secs(2)),
            Self::Critical => (64, Duration::from_secs(1)),
        }
    }
}

fn trim_count(total: usize, cold: usize, target: usize) -> usize {
    total.saturating_sub(target).min(cold).min(MAX_TRIM)
}

/// Remove only old entries from the cold end. fresh_list takes the newest.
/// D3D12 Release runs after the lock is dropped, on this maintenance worker.
fn trim(band: Band, now: Instant) -> (usize, u64, usize, usize) {
    let (target, age) = band.policy();
    let (victims, scratch, before, after) = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let before = idle.0.len();
        let cold = if before > target {
            idle.0.iter().take_while(|i| {
                i.2.is_some_and(|since| now.saturating_duration_since(since) >= age)
            }).count()
        } else { 0 };
        let n = trim_count(before, cold, target);
        let victims: Vec<Idle> = idle.0.drain(..n).collect();
        let scratch = victims.iter().map(|i| i.1).sum::<u64>();
        idle.1 -= scratch;
        (victims, scratch, before, idle.0.len())
    };
    let count = victims.len();
    drop(victims);
    EVICTED.fetch_add(count as u64, Relaxed);
    EVICTED_SCRATCH.fetch_add(scratch, Relaxed);
    (count, scratch, before, after)
}

pub(super) fn start() {
    if !enabled() { return; }
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        if let Err(error) = std::thread::Builder::new().name("victory-native-pool".into()).spawn(run) {
            tracing::warn!(%error, "native pool: maintenance worker could not start; keeping legacy pool");
        }
    });
}

fn run() {
    tracing::info!(target: "victory_memory::native_pool", "native allocator pool maintenance started");
    let mut band = Band::Normal;
    let mut ticks = 0u64;
    let mut failed = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        ticks += 1;
        let Some((working, private, physical, commit, _, _)) = crate::host::ram_sample() else {
            failed += 1;
            if failed == 1 || ticks.is_multiple_of(5) {
                tracing::warn!(target: "victory_memory::native_pool", sample_failures = failed, "native pool: memory sample failed; no trim");
            }
            continue;
        };
        let next = band.next(physical, commit);
        let changed = next != band;
        band = next;
        let began = Instant::now();
        let (count, scratch, before, after) = trim(band, began);
        let trim_us = began.elapsed().as_micros() as u64;
        if changed || count != 0 || ticks.is_multiple_of(5) {
            let (empty_backs, owning_backs, back_parts) = super::thin::native_back_counts();
            let (hits, misses) = (HITS.load(Relaxed), MISSES.load(Relaxed));
            tracing::info!(
                target: "victory_memory::native_pool",
                frame = crate::frame::current(),
                band = ?band,
                free_physical_bytes = physical,
                available_commit_bytes = commit,
                private_commit_bytes = private,
                working_set_bytes = working,
                idle_target = band.policy().0,
                idle_before = before,
                idle_after = after,
                evicted_this_tick = count,
                evicted_total = EVICTED.load(Relaxed),
                evicted_scratch_this_tick_bytes = scratch,
                evicted_scratch_total_bytes = EVICTED_SCRATCH.load(Relaxed),
                trim_us,
                pool_hits_total = hits,
                pool_misses_total = misses,
                backs_without_host = empty_backs,
                backs_with_host = owning_backs,
                backs_host_parts = back_parts,
                sample_failures = failed,
                "native allocator pool accounting"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_tracks_both_ram_and_commit_with_hysteresis() {
        assert_eq!(Band::Normal.next(8 * GIB, GIB), Band::Critical);
        assert_eq!(Band::Normal.next(GIB, 8 * GIB), Band::Critical);
        assert_eq!(Band::Critical.next(2 * GIB, 2 * GIB), Band::Critical);
        assert_eq!(Band::Critical.next(2 * GIB, 3 * GIB), Band::High);
        assert_eq!(Band::High.next(4 * GIB, 7 * GIB), Band::High);
        assert_eq!(Band::High.next(5 * GIB, 6 * GIB), Band::Normal);
        assert_eq!(Band::Normal.next(4 * GIB, 5 * GIB), Band::Normal);
    }

    #[test]
    fn trim_preserves_warm_floor_cold_requirement_and_rate_limit() {
        assert_eq!(trim_count(60, 60, 64), 0);
        assert_eq!(trim_count(512, 0, 64), 0);
        assert_eq!(trim_count(512, 12, 64), 12);
        assert_eq!(trim_count(70, 70, 64), 6);
        assert_eq!(trim_count(512, 512, 64), MAX_TRIM);
        assert_eq!(trim_count(512, 512, 512), 0);
    }
}
