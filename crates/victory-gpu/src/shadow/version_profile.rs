//! Observation-only, bounded per-shadow version experiment. Never consulted
//! by the renderer when deciding whether to copy, wait, or retire a resource.
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::{Relaxed, SeqCst}};

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RESOURCE_VERSION_PROFILE").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy)]
pub(super) enum Event { Declare, Submit, Retire, Land, Fallback }
const EVENTS: usize = 5;

#[derive(Clone, Copy)]
struct Last {
    ticket: u64,
    epoch: u64,
    from: usize,
    to: usize,
    clean: bool,
    stamp: u64,
}

pub(super) struct Probe<'a> {
    active: &'a AtomicU64,
    exclusive: bool,
    ticket: u64,
    epoch: u64,
    from: usize,
    to: usize,
    candidate: bool,
    previous_stamp: u64,
}

impl Drop for Probe<'_> {
    fn drop(&mut self) { self.active.fetch_sub(1, SeqCst); }
}

#[derive(Default)]
struct State {
    last: Option<Last>,
    journal_max: u64,
    checks: u64,
    checked_bytes: u64,
    selected_bytes: u64,
    selected_version: u64,
    unstable: u64,
    candidates: u64,
    candidate_bytes: u64,
    false_candidates: u64,
    false_candidate_bytes: u64,
    false_selected_bytes: u64,
    stamp_changed: u64,
}

pub(super) struct VersionProfile {
    issued: AtomicU64,
    active: AtomicU64,
    epoch: AtomicU64,
    events: [AtomicU64; EVENTS],
    missed: AtomicU64,
    state: Mutex<State>,
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    pub epoch: u64,
    pub events: [u64; EVENTS],
    pub missed: u64,
    pub journal_max: u64,
    pub checks: u64,
    pub checked_bytes: u64,
    pub selected_bytes: u64,
    pub selected_version: u64,
    pub unstable: u64,
    pub candidates: u64,
    pub candidate_bytes: u64,
    pub false_candidates: u64,
    pub false_candidate_bytes: u64,
    pub false_selected_bytes: u64,
    pub stamp_changed: u64,
}

impl VersionProfile {
    pub(super) fn new() -> Self {
        Self {
            issued: 0.into(), active: 0.into(), epoch: 0.into(),
            events: [const { AtomicU64::new(0) }; EVENTS],
            missed: 0.into(), state: Mutex::default(),
        }
    }

    pub(super) fn event(&self, event: Event) {
        self.epoch.fetch_add(1, SeqCst);
        self.events[event as usize].fetch_add(1, Relaxed);
    }

    // A hypothetical skip is proposed BEFORE the existing watch query.
    // It requires the immediately preceding observed check of exactly this
    // range to have selected zero bytes, without observed invalidations.
    // This deliberately incomplete model cannot see an unobserved CPU write.
    pub(super) fn begin(&self, from: usize, to: usize) -> Option<Probe<'_>> {
        if from >= to { return None; }
        let exclusive = self.active.fetch_add(1, SeqCst) == 0;
        let ticket = self.issued.fetch_add(1, SeqCst).wrapping_add(1);
        let epoch = self.epoch.load(SeqCst);
        let Ok(state) = self.state.try_lock() else {
            self.missed.fetch_add(1, Relaxed);
            self.active.fetch_sub(1, SeqCst);
            return None;
        };
        let previous = state.last.filter(|last| {
            exclusive && last.ticket.wrapping_add(1) == ticket && last.epoch == epoch
                && last.from == from && last.to == to && last.clean
        });
        Some(Probe { active: &self.active, exclusive, ticket, epoch, from, to, candidate: previous.is_some(),
            previous_stamp: previous.map_or(0, |last| last.stamp) })
    }

    // Called only after the real algorithm completed. `selected` means
    // logical work selected by it, not bytes that definitely changed.
    pub(super) fn finish(&self, probe: Probe<'_>, stamp: u64, selected: usize) {
        let Ok(mut s) = self.state.try_lock() else {
            self.missed.fetch_add(1, Relaxed);
            return;
        };
        let bytes = (probe.to - probe.from) as u64;
        let selected = selected as u64;
        s.checks = s.checks.saturating_add(1);
        s.checked_bytes = s.checked_bytes.saturating_add(bytes);
        s.selected_bytes = s.selected_bytes.saturating_add(selected);
        s.journal_max = s.journal_max.max(stamp);
        if selected != 0 { s.selected_version = s.selected_version.saturating_add(1); }
        // Overlapping checks, GPU notifications and fallback make the
        // interval ambiguous. Do not score it as an eligible candidate.
        if !probe.exclusive || self.active.load(SeqCst) != 1
            || self.issued.load(SeqCst) != probe.ticket || self.epoch.load(SeqCst) != probe.epoch {
            s.unstable = s.unstable.saturating_add(1);
            return;
        }
        if probe.candidate {
            s.candidates = s.candidates.saturating_add(1);
            s.candidate_bytes = s.candidate_bytes.saturating_add(bytes);
            if selected != 0 {
                s.false_candidates = s.false_candidates.saturating_add(1);
                s.false_candidate_bytes = s.false_candidate_bytes.saturating_add(bytes);
                s.false_selected_bytes = s.false_selected_bytes.saturating_add(selected);
            }
            if stamp != probe.previous_stamp { s.stamp_changed = s.stamp_changed.saturating_add(1); }
        }
        s.last = Some(Last { ticket: probe.ticket, epoch: probe.epoch,
            from: probe.from, to: probe.to, clean: selected == 0, stamp });
    }

    pub(super) fn snapshot(&self) -> Option<Snapshot> {
        let s = self.state.try_lock().ok()?;
        Some(Snapshot {
            epoch: self.epoch.load(Relaxed),
            events: std::array::from_fn(|i| self.events[i].load(Relaxed)),
            missed: self.missed.load(Relaxed), journal_max: s.journal_max,
            checks: s.checks, checked_bytes: s.checked_bytes,
            selected_bytes: s.selected_bytes, selected_version: s.selected_version,
            unstable: s.unstable, candidates: s.candidates, candidate_bytes: s.candidate_bytes,
            false_candidates: s.false_candidates, false_candidate_bytes: s.false_candidate_bytes,
            false_selected_bytes: s.false_selected_bytes, stamp_changed: s.stamp_changed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_clean_range_is_only_a_hypothesis() {
        let p = VersionProfile::new();
        p.finish(p.begin(0, 4096).unwrap(), 7, 0);
        p.finish(p.begin(0, 4096).unwrap(), 7, 0);
        p.finish(p.begin(0, 4096).unwrap(), 8, 4096);
        let s = p.snapshot().unwrap();
        assert_eq!((s.candidates, s.false_candidates, s.stamp_changed), (2, 1, 1));
        assert_eq!((s.candidate_bytes, s.false_candidate_bytes, s.false_selected_bytes), (8192, 4096, 4096));
        assert_eq!(s.selected_version, 1);
    }
    #[test]
    fn gpu_events_and_fallback_invalidate_the_hypothesis() {
        let p = VersionProfile::new();
        for e in [Event::Declare, Event::Submit, Event::Retire, Event::Land, Event::Fallback] {
            p.finish(p.begin(0, 4096).unwrap(), 0, 0);
            p.event(e);
            let next = p.begin(0, 4096).unwrap();
            assert!(!next.candidate);
            p.finish(next, 0, 0);
        }
        assert_eq!(p.snapshot().unwrap().events, [1; EVENTS]);
    }
    #[test]
    fn different_ranges_and_new_instances_are_not_candidates() {
        let p = VersionProfile::new();
        p.finish(p.begin(0, 4096).unwrap(), 0, 0);
        assert!(!p.begin(4096, 8192).unwrap().candidate);
        assert!(!VersionProfile::new().begin(0, 4096).unwrap().candidate);
    }
    #[test]
    fn overlapping_checks_are_not_scored() {
        let p = VersionProfile::new();
        p.finish(p.begin(0, 4096).unwrap(), 0, 0);
        let a = p.begin(0, 4096).unwrap();
        let b = p.begin(0, 4096).unwrap();
        p.finish(a, 0, 0);
        p.finish(b, 0, 0);
        let s = p.snapshot().unwrap();
        assert_eq!((s.candidates, s.unstable), (0, 2));
    }
    #[test]
    fn notification_during_check_makes_result_unstable() {
        let p = VersionProfile::new();
        p.finish(p.begin(0, 4096).unwrap(), 0, 0);
        let a = p.begin(0, 4096).unwrap();
        p.event(Event::Submit);
        p.finish(a, 0, 0);
        assert_eq!(p.snapshot().unwrap().unstable, 1);
        assert!(!p.begin(0, 4096).unwrap().candidate);
    }
}
