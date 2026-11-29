//! Ordered byte-range hazards for deferred CPU fills. This is not a GPU
//! barrier planner: distinct virtual addresses can still alias physical
//! memory. The existing fill ownership/alias contract remains required.
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub(super) mod dependency_graph;

const MAX_FILLS: usize = 16_384;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RESOURCE_HAZARDS").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Hazards(u8);
impl Hazards {
    const RAW: u8 = 1;
    const WAR: u8 = 2;
    const WAW: u8 = 4;
    const UNKNOWN: u8 = 8;

    fn add(&mut self, flag: u8) { self.0 |= flag; }
    fn independent(self) -> bool { self.0 == 0 }
}

/// Disjoint, coalesced half-open intervals. A query needs only the last
/// interval starting before the query's end. Adjacent intervals may be
/// joined without introducing any unaccessed bytes.
#[derive(Default)]
struct Ranges(BTreeMap<usize, usize>);
impl Ranges {
    fn overlaps(&self, from: usize, to: usize) -> bool {
        from < to && self.0.range(..to).next_back().is_some_and(|(_, end)| *end > from)
    }

    fn add(&mut self, mut from: usize, mut to: usize) {
        if from >= to { return; }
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

/// Accumulates earlier operations in recorded order. Compare both sides of
/// an operation before publishing either; RAR alone is not a dependency.
/// The interval index is independent of resource/Shadow pointer identity.
#[derive(Default)]
struct Tracker {
    reads: Ranges,
    writes: Ranges,
}
impl Tracker {
    fn observe_copy(&mut self, dst: usize, src: usize, len: usize) -> Hazards {
        let mut h = Hazards::default();
        if len == 0 { return h; }
        let (Some(read_end), Some(write_end)) = (src.checked_add(len), dst.checked_add(len)) else {
            h.add(Hazards::UNKNOWN);
            return h;
        };
        // Null and self-overlapping operands are not admitted to the
        // parallel path. We do not change copy_mapped's existing semantics.
        if src == 0 || dst == 0 || (src < write_end && dst < read_end) {
            h.add(Hazards::UNKNOWN);
        }
        if self.writes.overlaps(src, read_end) { h.add(Hazards::RAW); }
        if self.reads.overlaps(dst, write_end) { h.add(Hazards::WAR); }
        if self.writes.overlaps(dst, write_end) { h.add(Hazards::WAW); }
        self.reads.add(src, read_end);
        self.writes.add(dst, write_end);
        h
    }
}

/// Only a finite batch of explicitly known CPU copy operands is admitted.
/// Unknown/over-budget inputs keep the existing recorded order. This does
/// not certify that different virtual ranges lack hidden physical aliases.
fn classify(fills: &[(usize, usize, usize)]) -> Hazards {
    if fills.len() > MAX_FILLS { return Hazards(Hazards::UNKNOWN); }
    let mut tracker = Tracker::default();
    let mut hazards = Hazards::default();
    for &(dst, src, len) in fills {
        hazards.add(tracker.observe_copy(dst, src, len).0);
        if hazards.0 & Hazards::UNKNOWN != 0 { break; }
    }
    hazards
}

pub(super) fn parallel_allowed(fills: &[(usize, usize, usize)]) -> bool {
    let _planning = crate::timeline::span("submission: fill byte-range hazards");
    classify(fills).independent()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_hazards_raw_war_waw_rar_and_touching() {
        let first = (200, 100, 16);
        assert_eq!(classify(&[first, (300, 208, 8)]), Hazards(Hazards::RAW));
        assert_eq!(classify(&[first, (108, 300, 8)]), Hazards(Hazards::WAR));
        assert_eq!(classify(&[first, (208, 300, 8)]), Hazards(Hazards::WAW));
        assert!(classify(&[first, (300, 108, 8)]).independent());
        assert!(classify(&[first, (216, 116, 16)]).independent());
        assert_eq!(classify(&[first, (100, 200, 16)]), Hazards(Hazards::RAW | Hazards::WAR));
    }

    #[test]
    fn resource_hazards_unknown_and_bounds() {
        for fills in [vec![(1, usize::MAX, 2)], vec![(usize::MAX, 1, 2)], vec![(0, 100, 8)], vec![(100, 0, 8)], vec![(100, 104, 8)]] {
            assert_eq!(classify(&fills), Hazards(Hazards::UNKNOWN));
        }
        assert!(classify(&[(0, usize::MAX, 0)]).independent());
        assert!(!classify(&vec![(100, 200, 0); MAX_FILLS + 1]).independent());
    }

    #[test]
    fn resource_hazards_interval_union_matches_byte_oracle() {
        let mut seed = 0x1763_ee24_cafe_4a11u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        for _ in 0..1000 {
            let mut tracker = Tracker::default();
            let (mut read, mut written) = ([false; 256], [false; 256]);
            for _ in 0..64 {
                let (src, dst, len) = (1 + next(224), 1 + next(224), next(32));
                let (r, w) = (src..src + len, dst..dst + len);
                let mut expected = Hazards::default();
                if len > 0 && src < dst + len && dst < src + len { expected.add(Hazards::UNKNOWN); }
                if written[r.clone()].iter().any(|b| *b) { expected.add(Hazards::RAW); }
                if read[w.clone()].iter().any(|b| *b) { expected.add(Hazards::WAR); }
                if written[w.clone()].iter().any(|b| *b) { expected.add(Hazards::WAW); }
                assert_eq!(tracker.observe_copy(dst, src, len), expected);
                read[r].fill(true);
                written[w].fill(true);
            }
        }
    }

    /// Exercises the actual Batch::fill path, including a RAW dependency
    /// spanning different 64-fill work chunks. No D3D12 device is needed.
    #[test]
    #[ignore = "requires VICTORY_RESOURCE_HAZARDS=1 in an isolated process"]
    fn resource_hazards_batch_fill_order() {
        assert!(enabled(), "enable hazard tracking explicitly");
        let mut memory = vec![0u8; 4096];
        let at = memory.as_mut_ptr() as usize;
        memory[0] = 0x59;
        let mut batch = super::super::Batch::default();
        // 128 copies with distinct destinations and shared source. Safe
        // under the test's single-allocation, non-aliasing contract.
        for n in 0..128 { batch.fills.push((at + 256 + n, at, 1)); }
        assert!(parallel_allowed(&batch.fills));
        batch.fill();
        assert!(memory[256..384].iter().all(|b| *b == 0x59));
        assert!(batch.fills.is_empty());
        // The second chunk reads a byte written by the first, then writes
        // the same destination. Order matters and must not be parallel.
        memory[0] = 0x73;
        memory[1] = 0x84;
        memory[512] = 0;
        batch.fills.push((at + 512, at, 1));
        for n in 0..63 { batch.fills.push((at + 768 + n, at + 1, 1)); }
        batch.fills.push((at + 513, at + 512, 1));
        for n in 0..63 { batch.fills.push((at + 900 + n, at + 1, 1)); }
        batch.fills.push((at + 512, at + 1, 1));
        assert!(!parallel_allowed(&batch.fills));
        batch.fill();
        assert_eq!((memory[512], memory[513]), (0x84, 0x73));
        assert!(batch.fills.is_empty());
    }
}
