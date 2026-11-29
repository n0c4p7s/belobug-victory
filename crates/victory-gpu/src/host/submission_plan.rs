//! Read-only refresh planning. One submission still owns the write-watch
//! snapshot and the GPU commit. Workers never read or change title bytes.
use super::{ByCopy, HostList, Step};
use crate::shadow::Shadow;
use std::sync::{Arc, OnceLock};

// Keep the original path for small submissions and do not change the
// default launch configuration. Large lists do their fold at close, on
// the existing recording/translation threads, not on the submission lane.
const MIN_STEPS: usize = 4096;
const MIN_LISTS: usize = 2;
const MIN_LIST_STEPS: usize = 128;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PARALLEL_SUBMISSION_PLAN").is_some_and(|v| v == "1"))
}

fn eligible(lists: usize, steps: usize) -> bool {
    lists >= MIN_LISTS && steps >= MIN_STEPS
}

// Keep first-touch order, not hash-map iteration order: the stale-under-
// flights path has a finite run budget and consumes it in that order.
struct Fold<T> {
    entries: Vec<(usize, T, usize, usize)>,
    index: ByCopy<usize>,
}
impl<T> Default for Fold<T> {
    fn default() -> Self {
        Self { entries: Vec::new(), index: ByCopy::default() }
    }
}
impl<T> Fold<T> {
    fn add(&mut self, key: usize, from: usize, to: usize, value: impl FnOnce() -> T) {
        if let Some(&i) = self.index.get(&key) {
            let entry = &mut self.entries[i];
            entry.2 = entry.2.min(from);
            entry.3 = entry.3.max(to);
        } else {
            self.index.insert(key, self.entries.len());
            self.entries.push((key, value(), from, to));
        }
    }

    fn merge(&mut self, entries: &[(usize, T, usize, usize)]) where T: Clone {
        for (key, value, from, to) in entries {
            self.add(*key, *from, *to, || value.clone());
        }
    }
}

fn append_steps(out: &mut Fold<Arc<Shadow>>, steps: &[Step]) {
    for step in steps {
        if let Step::Refresh(shadow, at, len) = step {
            out.add(Arc::as_ptr(shadow) as usize, *at, *at + *len, || shadow.clone());
        }
    }
}

/// A read-only summary of one closed recording. No COM objects or callbacks
/// are transferred to another worker, and no title bytes are accessed here.
pub(super) struct ListPlan {
    steps: usize,
    entries: Vec<(usize, Arc<Shadow>, usize, usize)>,
}
impl ListPlan {
    pub(super) fn capture(steps: &[Step]) -> Option<Box<Self>> {
        if steps.len() < MIN_LIST_STEPS { return None; }
        let _span = crate::timeline::span("list: refresh planning at close");
        let mut out = Fold::default();
        append_steps(&mut out, steps);
        Some(Box::new(Self { steps: steps.len(), entries: out.entries }))
    }

    fn current(&self, steps: &[Step]) -> bool {
        // Recording/reset paths invalidate the summary when refreshes are
        // changed. Any other change in the step count also forces a rescan.
        self.steps == steps.len()
    }
}

pub(super) struct Plan {
    spans: Vec<(usize, Arc<Shadow>, usize, usize)>,
}
impl Plan {
    /// Called under Host::submitted, after the closed lists and any
    /// card-steps list are selected. Read their already-folded metadata in
    /// submission order. Short or invalidated lists are folded on demand.
    pub(super) fn collect(runs: &[&HostList]) -> Option<Self> {
        if !enabled() || !super::wide_refresh() || runs.len() < MIN_LISTS {
            return None;
        }
        let (mut steps, mut cached) = (0usize, false);
        for list in runs {
            let d = list.deferred();
            steps = steps.saturating_add(d.copies.len());
            cached |= d.refresh_plan.as_ref().is_some_and(|p| p.current(&d.copies));
        }
        if !cached || !eligible(runs.len(), steps) { return None; }
        let _span = crate::timeline::span("submission: ordered refresh plan merge");
        let mut all = Fold::default();
        for list in runs {
            let d = list.deferred();
            if let Some(p) = d.refresh_plan.as_ref().filter(|p| p.current(&d.copies)) {
                all.merge(&p.entries);
            } else {
                append_steps(&mut all, &d.copies);
            }
        }
        Some(Self { spans: all.entries })
    }

    /// Eligibility is live state, not a cached worker decision. This map is
    /// built in the original first-touch order using the original hash type.
    /// The journal is asked only by the submission owner.
    pub(super) fn asked_ranges(&self) -> Vec<(usize, usize)> {
        let mut spans: ByCopy<(usize, usize)> = ByCopy::default();
        for (key, shadow, from, to) in &self.spans {
            if shadow.asked_ahead() { spans.insert(*key, (*from, *to)); }
        }
        spans.into_values().collect()
    }

    /// Recheck the pending predicate on every pass, including after a
    /// settle. No cached fence, dirty bit, or data freshness decision.
    pub(super) fn pending_ranges(&self) -> Vec<(Arc<Shadow>, usize, usize)> {
        self.spans.iter().filter(|(_, shadow, ..)| shadow.writes_pending())
            .map(|(_, shadow, from, to)| (shadow.clone(), *from, *to)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(input: &[(usize, usize, usize)]) -> Fold<()> {
        let mut f = Fold::default();
        for &(key, from, to) in input { f.add(key, from, to, || ()); }
        f
    }

    #[test]
    fn parallel_submission_plan_admission_is_bounded() {
        assert!(!eligible(1, MIN_STEPS * 2));
        assert!(!eligible(2, MIN_STEPS - 1));
        assert!(eligible(2, MIN_STEPS));
    }

    #[test]
    fn parallel_submission_plan_keeps_first_touch_and_distinct_alias_keys() {
        let inputs = vec![vec![(7, 100, 120), (2, 100, 120)], vec![(7, 90, 99), (1, 80, 81)], vec![(2, 110, 150), (7, 140, 160)]];
        let mut result = Fold::default();
        for input in &inputs { result.merge(&fold(input).entries); }
        assert_eq!(result.entries, vec![(7, (), 90, 160), (2, (), 100, 150), (1, (), 80, 81)]);
    }

    #[test]
    fn parallel_submission_plan_matches_serial_for_random_lists() {
        let mut seed = 0x83c9_1274_ef18_7a21u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        // Repeated keys, overlapping ranges, empty lists and duplicate
        // lists. Reference scans every step; list folds join in order.
        for _ in 0..100 {
            let mut input = Vec::new();
            for _ in 0..2 + next(12) {
                let mut list = Vec::new();
                for _ in 0..next(300) {
                    let key = 1 + next(32);
                    let from = next(4096);
                    list.push((key, from, from + 1 + next(1024)));
                }
                input.push(list);
            }
            input.push(input[0].clone());
            let mut expected: Vec<(usize, (), usize, usize)> = Vec::new();
            for &(key, from, to) in input.iter().flatten() {
                if let Some(entry) = expected.iter_mut().find(|e| e.0 == key) {
                    entry.2 = entry.2.min(from);
                    entry.3 = entry.3.max(to);
                } else { expected.push((key, (), from, to)); }
            }
            let mut actual = Fold::default();
            for list in &input { actual.merge(&fold(list).entries); }
            assert_eq!(actual.entries, expected);
        }
    }

    /// Real closed lists, actual deferred refreshes and the enabled submit
    /// path. Run in its own process on a real D3D12 device or WARP.
    #[test]
    #[ignore = "requires VICTORY_PARALLEL_SUBMISSION_PLAN=1 and D3D12 in a separate process"]
    fn parallel_submission_plan_real_lists() {
        assert!(enabled());
        let host = super::super::host().expect("D3D12 device");
        const LEN: usize = 4 << 20;
        let at = crate::upload::reserve(LEN).expect("write-watched test allocation");
        crate::shadow::register(at, at as u64, LEN as u64);
        let shadow = crate::shadow::find(at as u64, LEN as u64).expect("test shadow");
        // SAFETY: fresh committed storage, no GPU work in flight.
        unsafe { (at as *mut u8).write_bytes(0x59, LEN); }
        let a = host.new_list().unwrap();
        let b = host.new_list().unwrap();
        let c = host.new_list().unwrap();
        // Intentionally many distinct ranges; don't depend on the recording
        // dedup policy to reach the threshold.
        for (list, first) in [(&a, 0), (&b, LEN / 2)] {
            for i in 0..MIN_STEPS / 2 {
                shadow.refresh(list, (at + first + i * 256) as u64, 256);
            }
            list.close();
        }
        // The short list has no cached fold and must participate in the
        // ordered merge through the ordinary step scan.
        let tail = 3 * LEN / 4;
        shadow.refresh(&c, (at + tail) as u64, 256);
        c.close();
        assert!(a.deferred().refresh_plan.is_some() && b.deferred().refresh_plan.is_some());
        assert!(c.deferred().refresh_plan.is_none());
        let plan = Plan::collect(&[&a, &b, &c]).expect("parallel path selected");
        assert_eq!(plan.asked_ranges(), vec![(at, at + tail + 256)]);
        assert!(plan.pending_ranges().is_empty());
        host.execute(&[&a, &b, &c]);
        // Verify actual shared host bytes via D3D12 readback, not just the plan.
        let mut rig = crate::inplace::Rig::new(&host.device).unwrap();
        let size = (MIN_STEPS / 2) * 256;
        for offset in [0, LEN / 2] {
            assert!(rig.fetch(&shadow.buffer, shadow.offset((at + offset) as u64), size).unwrap().iter().all(|&b| b == 0x59));
        }
        assert!(rig.fetch(&shadow.buffer, shadow.offset((at + tail) as u64), 256).unwrap().iter().all(|&b| b == 0x59));
        drop(plan);
        a.reset();
        b.reset();
        c.reset();
        assert!(a.deferred().refresh_plan.is_none() && b.deferred().refresh_plan.is_none());
        assert!(Plan::collect(&[&a, &b]).is_none());
        crate::shadow::unregister(at, at as u64);
        // Test memory lives for this isolated process; directory/caches may
        // still remember its address, so do not return it to the allocator.
        eprintln!("parallel submission plan: real lists and GPU bytes verified");
    }
}
