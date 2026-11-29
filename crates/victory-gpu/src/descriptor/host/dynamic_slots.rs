//! Optional bounded free-run index for native shader-visible table slots.
//! All state is protected by the existing HostHeap::next mutex. The bitmap
//! remains authoritative and the cursor policy is identical to the old scan.
use std::collections::BTreeMap;
use std::sync::OnceLock;

mod bitmap;
use bitmap::Bitmap;

const MAX_RUNS: usize = 4096;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DESCRIPTOR_RANGES").is_some_and(|v| v == "1"))
}

pub(super) fn bitmap_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DESCRIPTOR_BITMAP").is_some_and(|v| v == "1"))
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
    bitmap: Option<Bitmap>,
}
impl DynamicSlots {
    pub(super) fn new(count: u32, indexed: bool) -> Self {
        let count = count as usize;
        Self { cursor: 0, taken: vec![false; count], runs: indexed.then(|| FreeRuns::new(count)), bitmap: None }
    }

    pub(super) fn new_bitmap(count: u32) -> Self {
        Self { cursor: 0, taken: Vec::new(), runs: None, bitmap: Some(Bitmap::new(count as usize)) }
    }

    /// Read-only diagnostic query of the authoritative occupancy bitmap.
    #[cfg(any(test, feature = "diagnostics"))]
    pub(super) fn is_taken(&self, index: usize) -> Option<bool> {
        match &self.bitmap {
            Some(bits) => bits.is_taken(index),
            None => self.taken.get(index).copied(),
        }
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
        if let Some(bits) = &self.bitmap { return bits.find(self.cursor, n); }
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
        if let Some(bits) = &mut self.bitmap {
            bits.take(first, n);
            self.cursor = (first + n) % bits.len();
            return;
        }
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
        if let Some(bits) = &mut self.bitmap { return bits.release(at, n); }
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

#[cfg(test)]
mod bitmap_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::hint::black_box;
    use std::time::Instant;

    fn reserve(slots: &mut DynamicSlots, n: usize) -> Option<usize> {
        let first = slots.find(n)?;
        slots.take(first, n);
        Some(first)
    }

    #[test]
    fn native_descriptor_bitmap_exhaustive_small() {
        for len in 0..=9u32 {
            for occupied in 0..1u32 << len {
                let mut legacy = DynamicSlots::new(len, false);
                let mut bits = DynamicSlots::new_bitmap(len);
                for at in 0..len as usize {
                    if occupied & (1 << at) != 0 {
                        legacy.take(at, 1);
                        bits.take(at, 1);
                    }
                }
                for cursor in 0..(len as usize).max(1) {
                    legacy.cursor = cursor;
                    bits.cursor = cursor;
                    for n in 0..=len as usize + 1 {
                        assert_eq!(legacy.find(n), bits.find(n), "len={len} mask={occupied} cursor={cursor} n={n}");
                    }
                }
            }
        }
    }

    #[test]
    fn native_descriptor_bitmap_matches_legacy() {
        let mut seed = 0x639d_eb21_7513_902fu64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        for count in [0u32, 1, 63, 64, 65, 127, 129, 257, 4095, 4096, 4097, 8193] {
            let mut legacy = DynamicSlots::new(count, false);
            let mut bits = DynamicSlots::new_bitmap(count);
            for i in 0..4000 {
                if next(3) != 0 {
                    let n = if next(5) == 0 { next(count as usize + 2) } else { next(130) };
                    assert_eq!(reserve(&mut legacy, n), reserve(&mut bits, n));
                } else {
                    let from = next(count as usize + 2) as u32;
                    let n = if next(32) == 0 { u32::MAX } else { next(200) as u32 };
                    assert_eq!(legacy.release(from, n), bits.release(from, n));
                }
                assert_eq!(legacy.cursor, bits.cursor);
                if i % 97 == 0 || i == 3999 {
                    for at in 0..=count as usize { assert_eq!(legacy.is_taken(at), bits.is_taken(at)); }
                }
            }
        }
    }

    #[test]
    fn native_descriptor_bitmap_summary_and_wrap() {
        let mut slots = DynamicSlots::new_bitmap(8193);
        assert_eq!(reserve(&mut slots, 8193), Some(0));
        assert_eq!(slots.release(4095, 66), Some(66));
        assert_eq!(slots.release(8192, 1), Some(1));
        assert_eq!(slots.find(67), None);
        assert_eq!(reserve(&mut slots, 65), Some(4095));
        assert_eq!(reserve(&mut slots, 1), Some(4160));
        assert_eq!(reserve(&mut slots, 1), Some(8192));
        assert_eq!(slots.release(60, 12), Some(12));
        slots.cursor = 66;
        assert_eq!(slots.find(12), Some(60)); // second pass may extend beyond cursor
        assert_eq!(slots.release(60, 12), Some(0));
        assert_eq!(slots.release(8193, u32::MAX), Some(0));
        assert_eq!(slots.release(8194, 0), None);
        assert_eq!(slots.is_taken(8193), None);
    }

    #[derive(Clone, Copy)]
    enum Op { Allocate(usize, Option<usize>), Release(u32, u32, Option<u32>) }

    fn allocation(slots: &mut DynamicSlots, trace: &mut Vec<Op>, n: usize) -> Option<usize> {
        let result = reserve(slots, n);
        trace.push(Op::Allocate(n, result));
        result
    }

    fn release(slots: &mut DynamicSlots, trace: &mut Vec<Op>, first: u32, n: u32) {
        let result = slots.release(first, n);
        trace.push(Op::Release(first, n, result));
    }

    // Deterministic synthetic traces generated once by the legacy oracle,
    // then replayed identically by all modes. No RNG or logging in timing.
    fn steady_trace() -> (u32, Vec<Op>) {
        let count = 65536;
        let mut slots = DynamicSlots::new(count, false);
        let mut trace = Vec::new();
        let mut live = VecDeque::new();
        for i in 0..100_000usize {
            if live.len() == 4096 {
                let (first, n) = live.pop_front().unwrap();
                release(&mut slots, &mut trace, first, n);
            }
            let n = (i.wrapping_mul(17) ^ (i >> 3)) % 16 + 1;
            let first = allocation(&mut slots, &mut trace, n).expect("steady trace must fit");
            live.push_back((first as u32, n as u32));
        }
        (count, trace)
    }

    fn fragmented_trace() -> (u32, Vec<Op>) {
        let count = 8192;
        let mut slots = DynamicSlots::new(count, false);
        let mut trace = Vec::new();
        for _ in 0..count / 8 { allocation(&mut slots, &mut trace, 8).unwrap(); }
        for at in (0..count).step_by(16) { release(&mut slots, &mut trace, at, 8); }
        for i in 0..4000 {
            let n = if i % 4 == 0 { 9 } else { (i % 8 + 1) as usize };
            if let Some(first) = allocation(&mut slots, &mut trace, n) {
                release(&mut slots, &mut trace, first as u32, n as u32);
            }
        }
        (count, trace)
    }

    #[test]
    #[ignore = "optimized CPU-only microbenchmark; run explicitly with --profile diag"]
    fn native_descriptor_bitmap_microbenchmark() {
        for (name, (count, trace)) in [("steady", steady_trace()), ("fragmented", fragmented_trace())] {
            let names = ["legacy", "btree", "bitmap"];
            let mut durations = [Vec::<f64>::new(), Vec::new(), Vec::new()];
            let requests = trace.iter().filter(|op| matches!(op, Op::Allocate(..))).count();
            for round in 0..6 {
                for k in 0..3 {
                    let mode = (k + round) % 3;
                    let mut slots = match mode {
                        0 => DynamicSlots::new(count, false),
                        1 => DynamicSlots::new(count, true),
                        _ => DynamicSlots::new_bitmap(count),
                    };
                    let start = Instant::now();
                    let mut mismatches = 0usize;
                    for op in black_box(&trace) {
                        match *op {
                            Op::Allocate(n, expected) => mismatches += (black_box(reserve(&mut slots, n)) != expected) as usize,
                            Op::Release(at, n, expected) => mismatches += (black_box(slots.release(at, n)) != expected) as usize,
                        }
                    }
                    let elapsed = start.elapsed().as_secs_f64() * 1e9 / trace.len() as f64;
                    assert_eq!(mismatches, 0, "{name} {}", names[mode]);
                    if round != 0 { durations[mode].push(elapsed); }
                }
            }
            for mode in 0..3 {
                durations[mode].sort_by(f64::total_cmp);
                eprintln!("descriptor-bitmap-bench scenario={name} mode={} slots={count} operations={} allocation_requests={requests} median_ns_per_op={:.3} min={:.3} max={:.3}", names[mode], trace.len(), durations[mode][2], durations[mode][0], durations[mode][4]);
            }
        }
    }

    #[test]
    #[ignore = "requires VICTORY_NATIVE_DESCRIPTOR_BITMAP=1 and D3D12 device"]
    fn native_descriptor_bitmap_real_heap() {
        assert!(bitmap_enabled());
        let heap = super::super::HostHeap::new(false, 4).expect("native descriptor heap");
        assert!(heap.next.lock().unwrap().bitmap.is_some());
        let first = heap.dynamic(63).unwrap();
        let cross = heap.dynamic(66).unwrap();
        let rest = heap.dynamic(heap.dynamic - 129).unwrap();
        assert_eq!((first, cross, rest), (4, 67, 133));
        assert_eq!(heap.dynamic(1), None);
        heap.release(cross, 66);
        assert_eq!(heap.dynamic(66), Some(cross));
        heap.release(first, 63);
        heap.release(first, 63);
        assert_eq!(heap.dynamic(64), None);
        assert_eq!(heap.dynamic(63), Some(first));
        assert_eq!(heap.free.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
