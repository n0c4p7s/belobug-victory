//! Dirty range planning over the existing write journal and per-copy stamps.
//! No additional source of truth for CPU writes, GPU writes or physical aliases.
use crate::watch::PAGE;

pub(super) struct Scan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) now: u64,
    pub(super) ranged: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) runs: Vec<(usize, usize, bool)>,
    pub(super) again_at: Vec<(usize, u64)>,
    pub(super) sparse: bool,
    pub(super) examined: usize,
}

impl Scan {
    pub(super) fn pages(&self) -> usize {
        (self.to - 1) / PAGE - self.from / PAGE + 1
    }

    /// The old dense loop and the sparse loop have the same stale predicate.
    /// An absent journal page has write=0. With ranged>0, it cannot be stale.
    /// Never apply this reasoning to uncovered ranges (ranged=0), or to a
    /// journal answer that does not satisfy its ordered, unique page contract.
    pub(super) fn select(&self, copied: &mut [u64], written: &[(usize, u64)], allow_sparse: bool) -> Plan {
        debug_assert!(self.start <= self.from && self.from < self.to && self.to <= self.end);
        let first = self.from / PAGE;
        let last = (self.to - 1) / PAGE;
        let sparse = allow_sparse && self.ranged != 0 && written.len() < self.pages() / 2
            && written.first().is_none_or(|w| w.0 >= first)
            && written.last().is_none_or(|w| w.0 <= last)
            && written.windows(2).all(|w| w[0].0 < w[1].0);
        let examined = if sparse { written.len() } else { self.pages() };
        let mut plan = Plan { sparse, examined, ..Default::default() };
        if sparse {
            for &(page, write) in written {
                self.page(copied, page, write, &mut plan);
            }
        } else {
            // Preserve the original dense traversal, even when the sparse
            // preconditions fail. No extra assumptions about journal validity.
            let mut writes = written.iter().peekable();
            for page in first..=last {
                let write = match writes.peek() {
                    Some(&&(p, w)) if p == page => { writes.next(); w }
                    _ => 0,
                };
                self.page(copied, page, write, &mut plan);
            }
        }
        plan
    }

    fn page(&self, copied: &mut [u64], page: usize, write: u64, plan: &mut Plan) {
        let at = &mut copied[page - self.start / PAGE];
        let taken = (*at).max(self.ranged);
        if taken != 0 && write <= taken { return; }
        let page_start = page * PAGE;
        let page_end = (page + 1) * PAGE;
        // A partial page stays stale outside the refreshed interval.
        if page_start.max(self.start) >= self.from && page_end.min(self.end) <= self.to {
            *at = self.now;
        }
        let known = taken != 0;
        if known { plan.again_at.push((page, taken)); }
        let from = page_start.max(self.from);
        let to = page_end.min(self.to);
        // Join only adjacent runs with identical prior-copy status.
        match plan.runs.last_mut() {
            Some((_, end, was_known)) if *end == from && *was_known == known => *end = to,
            _ => plan.runs.push((from, to, known)),
        }
    }
}

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
#[cfg(feature = "diagnostics")]
static COUNTERS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

#[cfg(feature = "diagnostics")]
pub(super) fn note((sparse, pages, examined): (bool, usize, usize), runs: usize, bytes: usize) {
    if !super::access_profile::enabled() { return; }
    for (counter, value) in COUNTERS.iter().zip([1, sparse as u64, pages as u64, examined as u64, runs as u64, bytes as u64]) {
        counter.fetch_add(value, Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
pub(super) fn report(elapsed_ms: u64, frame: u64) {
    let [plans_total, sparse_plans_total, range_pages_total, examined_pages_total, selected_runs_total, selected_bytes_total] =
        std::array::from_fn(|i| COUNTERS[i].load(Relaxed));
    tracing::info!(target: "victory_memory::dirty_ranges", schema = 1u64, elapsed_ms, frame,
        plans_total, sparse_plans_total, range_pages_total, examined_pages_total,
        selected_runs_total, selected_bytes_total, "shadow.dirty.summary");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(ranged: u64) -> Scan {
        Scan { start: 0, end: 32 * PAGE, from: 11, to: 32 * PAGE - 7, now: 200, ranged }
    }

    #[test]
    fn sparse_matches_dense_and_keeps_partial_pages() {
        let s = scan(10);
        let writes = [(0, 11), (1, 11), (3, 4), (10, 40), (31, 90)];
        let mut dense = vec![0; 32];
        let mut sparse = dense.clone();
        let a = s.select(&mut dense, &writes, false);
        let b = s.select(&mut sparse, &writes, true);
        assert!(b.sparse);
        assert_eq!(a.runs, b.runs);
        assert_eq!(a.again_at, b.again_at);
        assert_eq!(dense, sparse);
        assert_eq!(b.examined, writes.len());
        assert_eq!(b.runs, [(11, 2 * PAGE, true), (10 * PAGE, 11 * PAGE, true), (31 * PAGE, s.to, true)]);
        assert_eq!((sparse[0], sparse[1], sparse[31]), (0, 200, 0));
    }

    #[test]
    fn first_use_needs_dense_even_without_writes() {
        let s = scan(0);
        let mut copied = vec![0; 32];
        let p = s.select(&mut copied, &[], true);
        assert!(!p.sparse);
        assert_eq!(p.runs, [(s.from, s.to, false)]);
        assert!(p.again_at.is_empty());
        assert_eq!((copied[0], copied[1], copied[31]), (0, 200, 0));
    }

    #[test]
    fn empty_journal_with_covered_range_has_no_page_decisions() {
        let s = scan(1);
        let mut copied = vec![0; 32];
        let p = s.select(&mut copied, &[], true);
        assert!(p.sparse && p.examined == 0 && p.runs.is_empty());
        assert_eq!(copied, vec![0; 32]);
    }

    #[test]
    fn ineligible_journal_or_high_density_falls_back() {
        let s = scan(1);
        for writes in [vec![(2, 3), (2, 4)], vec![(2, 3), (1, 4)], vec![(32, 3)],
                       (0..16).map(|p| (p, 3)).collect()] {
            let mut a = vec![0; 32];
            let mut b = a.clone();
            assert_eq!(s.select(&mut a, &writes, true), s.select(&mut b, &writes, false));
            assert_eq!(a, b);
        }
    }

    #[test]
    fn mixed_prior_coverage_never_joins_new_and_known() {
        let s = Scan { start: PAGE, end: 4 * PAGE, from: PAGE, to: 4 * PAGE, now: 200, ranged: 0 };
        let mut copied = [0, 10, 0];
        let p = s.select(&mut copied, &[(2, 11)], true);
        assert_eq!(p.runs, [(PAGE, 2*PAGE, false), (2*PAGE, 3*PAGE, true), (3*PAGE, 4*PAGE, false)]);
        assert_eq!(p.again_at, [(2, 10)]);
        assert_eq!(copied, [200; 3]);
    }

    #[test]
    fn randomized_sparse_and_dense_are_equivalent() {
        let mut seed = 123u64;
        let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); seed >> 32 };
        for _ in 0..1000 {
            let s = scan(1 + next() % 100);
            let mut a: Vec<u64> = (0..32).map(|_| next() % 200).collect();
            let mut b = a.clone();
            let writes: Vec<(usize, u64)> = (0..32).filter_map(|p| (next() % 8 == 0).then(|| (p, next() % 200))).collect();
            let dense = s.select(&mut a, &writes, false);
            let sparse = s.select(&mut b, &writes, true);
            assert_eq!((dense.runs, dense.again_at, a), (sparse.runs, sparse.again_at, b));
        }
    }
}
