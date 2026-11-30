//! Opt-in, cumulative, banked diagnostics shared with the HLE. No addresses,
//! resource contents, new locks, scheduling changes or policy decisions.
//! Times are inclusive wall time; sampled descriptor timings are not totals.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

macro_rules! metrics {
    ($($name:ident),+ $(,)?) => {
        #[derive(Clone, Copy)]
        #[repr(usize)]
        pub enum Metric { $($name),+ }
        const METRICS: &[(Metric, &str)] = &[$((Metric::$name, stringify!($name))),+];
    };
}
metrics!(
    PhysicalLock, RemapGate, AliasRange, AliasRangePages, AliasBatch, AliasBatchRanges, AliasBatchRequestedPages, AliasBatchAdjacentPairs, AliasBatchSerial, AliasBatchParallel,
    SerialChecked, SerialSameBacking, BatchChecked, BatchSameBacking, BatchAdjacentPairs,
    BatchChange, BatchPages, BatchPrepare, BatchKernel, BatchPublish,
    MapViewPath, UnmapViewPath, StorageExecute, StorageRead, StorageReadBytes,
    StorageInflate, StorageBcpack, StorageDestination, StoragePages,
    NativeAllocatorCreate, NativeListCreate, PreludeCreate, NativeAllocatorReset, NativeListReset,
    RelayLanding, RelayReadbacks, RelayCardDone, RelayOwnLanded, RelayDescriptorRelease,
    RelaySignal, RelayWrite, RelayBury, ResidencyOom, ResidencyStagingDeferred,
    DynamicLockSample, DynamicFindSample, DynamicTakeSample, DynamicReleaseSample,
    DynamicSlotsRequested, DynamicSlotsReleased, TableLookup, TableHit, TableReadyHit,
    RootBindRequest, RootBindWrite, NullTemplateAttempt, NullTemplateHit,
    NativeAllocatorReplacementReuse,
    NativeIdlePoolHit, NativeIdlePoolMiss, NativeIdlePoolPressureSweep, NativeIdlePoolTrim, NativeIdlePoolTrimWork,
    NativeThinBackHit, NativeThinBackMiss, NativeThinBackPressureSweep, NativeThinBackCool, NativeThinBackCoolWork,
    NativeThinBackRehydrate, NativeThinBackRehydrateFail,
);

const BANKS: usize = 32;
const N: usize = METRICS.len();
struct Counter {
    calls: AtomicU64,
    units: AtomicU64,
    ns: AtomicU64,
    max: AtomicU64,
}
impl Counter {
    const fn new() -> Self {
        Self { calls: AtomicU64::new(0), units: AtomicU64::new(0), ns: AtomicU64::new(0), max: AtomicU64::new(0) }
    }
    fn record(&self, units: u64, ns: u64) {
        if units != 0 { self.units.fetch_add(units, Relaxed); }
        if ns != 0 {
            self.ns.fetch_add(ns, Relaxed);
            self.max.fetch_max(ns, Relaxed);
        }
        self.calls.fetch_add(1, Relaxed);
    }
    fn snapshot(&self) -> [u64; 4] {
        [self.calls.load(Relaxed), self.units.load(Relaxed), self.ns.load(Relaxed), self.max.load(Relaxed)]
    }
}
#[repr(align(64))]
struct Bank([Counter; N]);
static COUNTS: [Bank; BANKS] = [const { Bank([const { Counter::new() }; N]) }; BANKS];

#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ROADMAP_PROFILE").is_some_and(|v| v == "1"))
}
fn bank() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static MINE: usize = NEXT.fetch_add(1, Relaxed) % BANKS);
    MINE.try_with(|v| *v).unwrap_or(0)
}
fn record(metric: Metric, units: u64, ns: u64) {
    COUNTS[bank()].0[metric as usize].record(units, ns);
}
/// Count an observation, with units (pages, bytes, slots, or pairs by metric).
#[inline]
pub fn add(metric: Metric, units: u64) {
    if enabled() { record(metric, units, 0); }
}
/// Deterministic per-thread sampling, not random and not a uniform workload sample.
#[inline]
pub fn sample() -> bool {
    if !enabled() { return false; }
    thread_local!(static NEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
    NEXT.try_with(|n| { let at = n.get(); n.set(at.wrapping_add(1)); at % 64 == 0 }).unwrap_or(false)
}
pub struct Scope {
    metric: Metric,
    start: Instant,
    _span: Option<crate::timeline::Span>,
}
impl Drop for Scope {
    fn drop(&mut self) {
        record(self.metric, 0, self.start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
    }
}
#[inline]
pub fn scope(metric: Metric, name: Option<&'static str>) -> Option<Scope> {
    enabled().then(|| Scope { metric, start: Instant::now(), _span: name.map(crate::timeline::span) })
}
#[inline]
pub fn sampled(on: bool, metric: Metric) -> Option<Scope> {
    on.then(|| Scope { metric, start: Instant::now(), _span: None })
}

/// The existing memory-accounting cadence. Independent relaxed snapshots can
/// straddle an update; do not enforce equality between fields in a live sample.
pub(crate) fn report(sample: u64, elapsed_ms: u64, frame: u64) {
    if !enabled() { return; }
    for &(metric, name) in METRICS {
        let mut v = [0u64; 4];
        for bank in &COUNTS {
            let x = bank.0[metric as usize].snapshot();
            for i in 0..3 { v[i] = v[i].saturating_add(x[i]); }
            v[3] = v[3].max(x[3]);
        }
        tracing::info!(schema = 1u64, sample, elapsed_ms, frame, metric = name,
            calls_total = v[0], units_total = v[1], ns_total = v[2], max_ns = v[3],
            "roadmap.profile.metric");
    }
}

#[cfg(test)]
pub(crate) fn test_calls(metric: Metric) -> u64 {
    COUNTS.iter().map(|b| b.0[metric as usize].calls.load(Relaxed)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roadmap_profile_counter_accumulates_and_keeps_max() {
        let c = Counter::new();
        c.record(5, 90); c.record(7, 10); c.record(0, 40);
        assert_eq!(c.snapshot(), [3, 12, 140, 90]);
    }
    #[test]
    fn roadmap_profile_metric_indices_are_dense() {
        for (i, &(metric, _)) in METRICS.iter().enumerate() {
            assert_eq!(i, metric as usize);
        }
    }
}
