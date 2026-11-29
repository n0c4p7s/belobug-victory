//! Optional bounded free-run index for native shader-visible table slots.
//! All state is protected by the existing HostHeap::next mutex. The bitmap
//! remains authoritative and the cursor policy is identical to the old scan.
use std::collections::BTreeMap;
use std::sync::OnceLock;

const MAX_RUNS: usize = 4096;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DESCRIPTOR_RANGES").is_some_and(|v| v == "1"))
}

// Disjoint maximal free intervals [start, end). Never join across the
// physical end of a heap. An index too fragmented is dropped for this heap.
struct FreeRuns(BTreeMap<usize, usize>);
impl FreeRuns {
    fn new(count: usize) -> Self {
        let mut runs = BTreeMap::new();
        if count != 0 { runs.insert(0, count); }
        Self(runs)
    }

    fn find(&self, cursor: usize, n: usize) -> Option<usize> {
        // First pass: a run beginning at/containing the cursor, then
        // runs starting after it. Second pass: the earliest complete run
        // starting before the cursor (it may extend past the cursor).
        if let Some((_, &end)) = self.0.range(..=cursor).next_back() {
            if end.saturating_sub(cursor) >= n { return Some(cursor); }
        }
        for (&from, &to) in self.0.range(cursor..) {
            if to - from >= n { return Some(from); }
        }
        self.0.range(..cursor).find_map(|(&from, &to)| (to - from >= n).then_some(from))
    }

    fn take(&mut self, from: usize, to: usize) {
        let (&start, &end) = self.0.range(..=from).next_back().expect("free run for allocation");
        debug_assert!(start <= from && from < to && to <= end);
        self.0.remove(&start);
        if start < from { self.0.insert(start, from); }
        if to < end { self.0.insert(to, end); }
    }

    fn release(&mut self, mut from: usize, mut to: usize) {
        if from == to { return; }
        if let Some((&start, &end)) = self.0.range(..=from).next_back() {
            if end >= from {
                from = start;
                to = to.max(end);
                self.0.remove(&start);
            }
        }
        while let Some((&start, &end)) = self.0.range(from..=to).next() {
            to = to.max(end);
            self.0.remove(&start);
        }
        self.0.insert(from, to);
    }
}

pub(super) struct DynamicSlots {
    cursor: usize,
    taken: Vec<bool>,
    runs: Option<FreeRuns>,
}
impl DynamicSlots {
    pub(super) fn new(count: u32, indexed: bool) -> Self {
        let count = count as usize;
        Self { cursor: 0, taken: vec![false; count], runs: indexed.then(|| FreeRuns::new(count)) }
    }

    /// Read-only diagnostic query of the authoritative occupancy bitmap.
    #[cfg(feature = "diagnostics")]
    pub(super) fn is_taken(&self, index: usize) -> Option<bool> {
        self.taken.get(index).copied()
    }

    fn scan(&self, n: usize) -> Option<usize> {
        let cursor = self.cursor;
        let end = self.taken.len();
        let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
        let mut run = 0;
        let mut last = usize::MAX;
        for at in (cursor..end).chain(0..second_end) {
            if at != last.wrapping_add(1) { run = 0; }
            last = at;
            run = if self.taken[at] { 0 } else { run + 1 };
            if run == n { return Some(at + 1 - n); }
        }
        None
    }

    pub(super) fn find(&self, n: usize) -> Option<usize> {
        if n == 0 || n > self.taken.len() { return None; }
        match &self.runs {
            Some(runs) => runs.find(self.cursor, n),
            None => self.scan(n),
        }
    }

    fn cap_index(&mut self) {
        if self.runs.as_ref().is_some_and(|runs| runs.0.len() > MAX_RUNS) {
            self.runs = None;
        }
    }

    pub(super) fn take(&mut self, first: usize, n: usize) {
        let end = first + n;
        debug_assert!(self.taken[first..end].iter().all(|&taken| !taken));
        if let Some(runs) = &mut self.runs { runs.take(first, end); }
        self.taken[first..end].fill(true);
        self.cursor = end % self.taken.len();
        self.cap_index();
    }

    /// Same clipped partial/idempotent release as the old allocator. Return
    /// only the slots that were actually held, not the length of the range.
    pub(super) fn release(&mut self, at: u32, n: u32) -> Option<u32> {
        let from = at as usize;
        let to = from.saturating_add(n as usize).min(self.taken.len());
        let slots = self.taken.get_mut(from..to)?;
        let given = slots.iter().filter(|&&taken| taken).count() as u32;
        slots.fill(false);
        if let Some(runs) = &mut self.runs { runs.release(from, to); }
        self.cap_index();
        Some(given)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reserve(slots: &mut DynamicSlots, n: usize) -> Option<usize> {
        let first = slots.find(n)?;
        slots.take(first, n);
        Some(first)
    }

    #[test]
    fn native_descriptor_dynamic_index_matches_bitmap() {
        let mut seed = 0x28d3_5a79_4c6e_111bu64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        for count in [0u32, 1, 2, 17, 64, 257, 1024] {
            let mut indexed = DynamicSlots::new(count, true);
            let mut bitmap = DynamicSlots::new(count, false);
            for _ in 0..6000 {
                if next(3) != 0 {
                    let n = next(count as usize + 3);
                    assert_eq!(reserve(&mut indexed, n), reserve(&mut bitmap, n));
                } else {
                    let from = next(count as usize + 2) as u32;
                    let n = if next(32) == 0 { u32::MAX } else { next(count as usize + 2) as u32 };
                    assert_eq!(indexed.release(from, n), bitmap.release(from, n));
                }
                assert_eq!(indexed.cursor, bitmap.cursor);
                assert_eq!(indexed.taken, bitmap.taken);
                // Verify the index covers exactly the free bitmap, including
                // release of only part of a table or a repeated release.
                let mut free = vec![false; count as usize];
                let mut end = None;
                for (&a, &b) in &indexed.runs.as_ref().unwrap().0 {
                    assert!(a < b && b <= free.len());
                    assert!(end.is_none_or(|prev| prev < a));
                    free[a..b].fill(true);
                    end = Some(b);
                }
                assert!(free.iter().zip(&bitmap.taken).all(|(&f, &t)| f != t));
            }
        }
    }

    #[test]
    fn native_descriptor_dynamic_index_fallback_preserves_slots() {
        let count = (2 * MAX_RUNS + 2) as u32;
        let mut indexed = DynamicSlots::new(count, true);
        assert_eq!(reserve(&mut indexed, count as usize), Some(0));
        for at in (0..count).step_by(2) { assert_eq!(indexed.release(at, 1), Some(1)); }
        assert!(indexed.runs.is_none(), "fragmentation cap must drop the index");
        assert_eq!(indexed.find(2), None);
        assert_eq!(reserve(&mut indexed, 1), Some(0));
        assert_eq!(indexed.release(0, 4), Some(3));
        assert_eq!(indexed.release(0, 4), Some(0));
        assert_eq!(reserve(&mut indexed, 4), Some(1));
        assert_eq!(indexed.find(2), None);
    }

    #[test]
    #[ignore = "requires VICTORY_NATIVE_DESCRIPTOR_RANGES=1 and a D3D12 device"]
    fn native_descriptor_dynamic_index_real_heap() {
        assert!(enabled());
        let heap = super::super::HostHeap::new(false, 4).expect("native descriptor heap");
        assert!(heap.next.lock().unwrap().runs.is_some());
        let first = heap.dynamic(1).unwrap();
        let left = heap.dynamic(2).unwrap();
        let right = heap.dynamic(2).unwrap();
        let rest = heap.dynamic(heap.dynamic - 5).unwrap();
        assert_eq!((first, left, right, rest), (4, 5, 7, 9));
        heap.release(left, 2);
        assert_eq!(heap.dynamic(2), Some(left));
        heap.release(left, 2);
        heap.release(right, 2);
        assert_eq!(heap.dynamic(4), Some(left));
        assert_eq!(heap.dynamic(1), None);
        heap.release(first, 1);
        heap.release(first, 1);
        heap.release(first + heap.dynamic - 1, 1);
        assert_eq!(heap.dynamic(2), None);
        assert_eq!(heap.free.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(heap.next.lock().unwrap().runs.is_some());
        eprintln!("native descriptor index: real heap next-fit, cursor crossing and release verified");
    }
}
