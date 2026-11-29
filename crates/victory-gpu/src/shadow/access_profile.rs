//! Observation-only shadow access profiling. No resource contents, locks in
//! the hot-path counters, allocation policy, or synchronization decisions.
use super::{Shadow, buffers_read, EXACT, LOOSE};
use super::version_profile::{self, Event, Probe, Snapshot, VersionProfile};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const STRIDE: u64 = 16;
const LARGE: u64 = 16 << 20;
const LIMIT: usize = 128;
const PERIOD_MS: u64 = 10_000;
static CREATED: AtomicU64 = AtomicU64::new(0);
static RETIRED: AtomicU64 = AtomicU64::new(0);

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHADOW_PROFILE").is_some_and(|v| v == "1"))
}

fn selected(id: u64, len: u64) -> bool {
    id % STRIDE == 0 || len >= LARGE
}

/// Counters are lifetime totals, not synchronized snapshots of the object.
/// Only selected copies update counters. Unsized lookups are not accesses
/// of a known number of bytes. GPU writes are declarations, not observations.
pub(super) struct Profile {
    active: bool,
    born_ms: u64,
    known: AtomicU64,
    unsized_count: AtomicU64,
    refreshes: AtomicU64,
    refresh_bytes: AtomicU64,
    write_bytes: AtomicU64,
    checked: AtomicU64,
    chosen: AtomicU64,
    fallback: AtomicU64,
    clean_fast: AtomicU64,
    landed: AtomicU64,
    low: AtomicU64,
    high: AtomicU64,
    version: Option<Box<VersionProfile>>,
}

impl Profile {
    pub(super) fn new(id: u64, len: u64) -> Self {
        let active = selected(id, len) && enabled();
        if active {
            CREATED.fetch_add(1, Relaxed);
        }
        Self {
            active,
            born_ms: if active { crate::host::now_ms() } else { 0 },
            known: 0.into(), unsized_count: 0.into(), refreshes: 0.into(),
            refresh_bytes: 0.into(), write_bytes: 0.into(), checked: 0.into(),
            chosen: 0.into(), fallback: 0.into(), clean_fast: 0.into(),
            landed: 0.into(), low: u64::MAX.into(), high: 0.into(),
            version: (active && version_profile::on()).then(|| Box::new(VersionProfile::new())),
        }
    }

    #[inline]
    pub(super) fn version_event(&self, event: Event) {
        if let Some(v) = &self.version { v.event(event); }
    }

    #[inline]
    pub(super) fn begin_version(&self, from: usize, to: usize) -> Option<Probe<'_>> {
        self.version.as_ref()?.begin(from, to)
    }

    #[inline]
    pub(super) fn finish_version(&self, probe: Option<Probe<'_>>, written: &[(usize, u64)], selected: usize) {
        if let (Some(v), Some(probe)) = (&self.version, probe) {
            let stamp = written.iter().map(|&(_, stamp)| stamp).max().unwrap_or(0);
            v.finish(probe, stamp, selected);
        }
    }

    #[inline]
    pub(super) fn lookup(&self, len: u64) {
        if self.active {
            (if len <= 1 { &self.unsized_count } else { &self.known }).fetch_add(1, Relaxed);
        }
    }

    #[inline]
    pub(super) fn refresh(&self, offset: u64, len: u64) {
        if self.active {
            self.refreshes.fetch_add(1, Relaxed);
            self.refresh_bytes.fetch_add(len, Relaxed);
            if len != 0 {
                self.low.fetch_min(offset, Relaxed);
                self.high.fetch_max(offset.saturating_add(len), Relaxed);
            }
        }
    }

    #[inline]
    pub(super) fn writes(&self, len: u64) {
        if self.active { self.write_bytes.fetch_add(len, Relaxed); }
        if len != 0 { self.version_event(Event::Declare); }
    }

    #[inline]
    pub(super) fn checked(&self, bytes: u64, chosen: u64) {
        if self.active {
            self.checked.fetch_add(bytes, Relaxed);
            self.chosen.fetch_add(chosen, Relaxed);
        }
    }

    #[inline]
    pub(super) fn fallback(&self, bytes: u64) {
        if self.active { self.fallback.fetch_add(bytes, Relaxed); }
        if bytes != 0 { self.version_event(Event::Fallback); }
    }

    #[inline]
    pub(super) fn clean_fast(&self, bytes: u64) {
        if self.active { self.clean_fast.fetch_add(bytes, Relaxed); }
    }

    #[inline]
    pub(super) fn landed(&self, bytes: u64) {
        if self.active { self.landed.fetch_add(bytes, Relaxed); }
        if bytes != 0 { self.version_event(Event::Land); }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if self.active { RETIRED.fetch_add(1, Relaxed); }
    }
}

/// Plain scalar data: never clone a Shadow Arc (that would affect retirement).
struct Row {
    id: u64,
    class: &'static str,
    backing: &'static str,
    span: u64,
    born: u64,
    known: u64,
    unsized_count: u64,
    refreshes: u64,
    refresh_bytes: u64,
    write_bytes: u64,
    checked: u64,
    chosen: u64,
    fallback: u64,
    clean_fast: u64,
    landed: u64,
    envelope: u64,
    version: Option<Snapshot>,
    registration_id: u64,
    binding_generation: u64,
    binding_current: bool,
}

impl Row {
    fn of(s: &Shadow, class: &'static str) -> Option<Self> {
        let p = &s.profile;
        if !p.active { return None; }
        let low = p.low.load(Relaxed);
        let high = p.high.load(Relaxed);
        Some(Self {
            id: s.id, class,
            backing: if s.in_place() { "inplace" } else if s.mapped { "mapped_local" } else if s.card.is_some() { "paired" } else { "shared" },
            span: s.len, born: p.born_ms,
            known: p.known.load(Relaxed), unsized_count: p.unsized_count.load(Relaxed),
            refreshes: p.refreshes.load(Relaxed), refresh_bytes: p.refresh_bytes.load(Relaxed),
            write_bytes: p.write_bytes.load(Relaxed), checked: p.checked.load(Relaxed),
            chosen: p.chosen.load(Relaxed), fallback: p.fallback.load(Relaxed),
            clean_fast: p.clean_fast.load(Relaxed), landed: p.landed.load(Relaxed),
            envelope: high.saturating_sub(low).min(s.len),
            version: p.version.as_ref().and_then(|v| v.snapshot()),
            registration_id: s.registration.as_ref().map_or(0, |b| b.id()),
            binding_generation: s.registration.as_ref().map_or(0, |b| b.generation()),
            binding_current: s.registration.as_ref().is_some_and(|b| b.is_current()),
        })
    }

    fn score(&self) -> (u64, u64) {
        (self.refresh_bytes.max(self.span), self.id)
    }
}

/// Maintain a bounded list of high-traffic or large objects. This is not a
/// representative random sample, and cannot be extrapolated to all memory.
fn insert(rows: &mut Vec<Row>, row: Row) {
    if rows.iter().any(|r| r.id == row.id) { return; }
    if rows.len() < LIMIT {
        rows.push(row);
    } else if let Some((at, least)) = rows.iter().enumerate().min_by_key(|(_, r)| r.score()) {
        if row.score() > least.score() { rows[at] = row; }
    }
}

/// Run beside the existing periodic memory report, not on each draw. Registry
/// locks are taken separately; formatting/logging happens after all are gone.
pub(crate) fn report() {
    if !enabled() { return; }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < PERIOD_MS || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() { return; }
    let started = std::time::Instant::now();
    let mut rows = Vec::with_capacity(LIMIT);
    let mut entries = 0u64;
    let mut sampled_entries = 0u64;
    let mut canonical = super::canonical_registry::Census::default();
    {
        let mut visit = |s: &Shadow, class| {
            entries += 1;
            if let Some(row) = Row::of(s, class) {
                sampled_entries += 1;
                insert(&mut rows, row);
            }
        };
        {
            let map = buffers_read();
            for (&(start, _), e) in map.iter() {
                let current = e.shadow.as_ref().map(|s| s.registration.as_ref().is_some_and(|b| e.registration.matches(b)));
                canonical.add(start, e.end, current);
                if let Some(s) = &e.shadow { visit(s, "registered"); }
            }
        }
        {
            let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
            for s in map.values() { visit(s, "loose"); }
        }
        {
            let map = EXACT.lock().unwrap_or_else(|e| e.into_inner());
            for (s, _) in map.1.values() { visit(s, "exact"); }
        }
    }
    rows.sort_unstable_by_key(|r| std::cmp::Reverse(r.score()));
    let frame = crate::queue::presented();
    super::dirty_ranges::report(now, frame as u64);
    crate::host::refresh_dedup::report(now, frame as u64);
    crate::inplace::selective::report(now, frame as u64);
    tracing::info!(target: "victory_memory::canonical_registry", schema = 1u64, elapsed_ms = now, frame,
        registered = canonical.registered, bound = canonical.bound, invalid_bindings = canonical.invalid,
        logical_bytes = canonical.logical_bytes, virtual_union_bytes = canonical.union_bytes,
        virtual_overlap_excess_bytes = canonical.logical_bytes.saturating_sub(canonical.union_bytes),
        "canonical.registry.summary");
    tracing::info!(target: "victory_memory::shadow_profile", schema = 1u64, elapsed_ms = now, frame,
        registry_entries = entries, sampled_entries, reported = rows.len(),
        sampled_created_total = CREATED.load(Relaxed), sampled_retired_total = RETIRED.load(Relaxed),
        stride = STRIDE, large_bytes = LARGE, scan_us = started.elapsed().as_micros() as u64,
        "shadow.profile.summary");
    for r in rows {
        tracing::info!(target: "victory_memory::shadow_profile", schema = 1u64, elapsed_ms = now, frame,
            shadow_id = r.id, class = r.class, backing = r.backing, span_bytes = r.span,
            age_ms = now.saturating_sub(r.born), known_lookups_total = r.known,
            unsized_lookups_total = r.unsized_count, refreshes_total = r.refreshes,
            refresh_requested_bytes_total = r.refresh_bytes, gpu_write_declared_bytes_total = r.write_bytes,
            watch_checked_bytes_total = r.checked, watch_selected_bytes_total = r.chosen,
            fallback_bytes_total = r.fallback, clean_fast_bytes_total = r.clean_fast,
            landing_notified_bytes_total = r.landed, refresh_envelope_bytes = r.envelope,
            registration_id = r.registration_id, binding_generation = r.binding_generation,
            binding_current = r.binding_current, "shadow.profile.object");
        if let Some(v) = r.version {
            tracing::info!(target: "victory_memory::shadow_version", schema = 1u64, elapsed_ms = now, frame,
                shadow_id = r.id, class = r.class, backing = r.backing, span_bytes = r.span,
                event_epoch = v.epoch, gpu_declare_total = v.events[0], gpu_submit_total = v.events[1],
                gpu_retire_notice_total = v.events[2], landing_total = v.events[3], fallback_total = v.events[4],
                journal_stamp_max = v.journal_max, selected_version = v.selected_version,
                observed_checks_total = v.checks, observed_checked_bytes_total = v.checked_bytes,
                observed_selected_bytes_total = v.selected_bytes, unstable_checks_total = v.unstable,
                missed_probe_stages_total = v.missed, candidates_total = v.candidates,
                candidate_bytes_total = v.candidate_bytes, false_candidates_total = v.false_candidates,
                false_candidate_bytes_total = v.false_candidate_bytes, false_selected_bytes_total = v.false_selected_bytes,
                candidate_stamp_changed_total = v.stamp_changed, "shadow.version.object");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_includes_large_objects_and_fixed_stride() {
        assert!(!selected(1, LARGE - 1));
        assert!(selected(16, 1));
        assert!(selected(1, LARGE));
    }
}
