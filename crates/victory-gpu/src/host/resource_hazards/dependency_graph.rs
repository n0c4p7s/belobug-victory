//! A bounded DAG of contiguous CPU fill chunks. Every edge points forward
//! in recorded order. The graph is implicit: longest predecessor depth
//! yields waves without storing an adjacency matrix or moving GPU work.
//! Distinct virtual ranges still require the existing no-hidden-alias
//! contract of the fill producer. This is not a GPU dependency graph.
use super::{MAX_FILLS, Ranges};
use std::sync::{Arc, OnceLock};

type Fill = (usize, usize, usize);
const MAX_NODES: usize = 256;
const MAX_WAVES: usize = 16;
const MAX_CHECKS: usize = 1_000_000;

pub(in crate::host) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMISSION_DEPENDENCY_GRAPH").is_some_and(|v| v == "1"))
}

#[derive(Default)]
struct Chunk {
    reads: Ranges,
    writes: Ranges,
}
impl Chunk {
    fn collect(fills: &[Fill]) -> Option<Self> {
        let mut out = Self::default();
        for &(dst, src, len) in fills {
            if len == 0 { continue; }
            let (r, w) = (src.checked_add(len)?, dst.checked_add(len)?);
            if src == 0 || dst == 0 || (src < w && dst < r) { return None; }
            out.reads.add(src, r);
            out.writes.add(dst, w);
        }
        Some(out)
    }
}

/// Both inputs are disjoint, ordered unions. A two-way scan visits at
/// most their combined interval count; charge every comparison to a
/// shared work budget. Touching endpoints are not a conflict.
fn intersects(a: &Ranges, b: &Ranges, budget: &mut usize) -> Option<bool> {
    let (mut ai, mut bi) = (a.0.iter(), b.0.iter());
    let (mut x, mut y) = (ai.next(), bi.next());
    while let (Some((&af, &at)), Some((&bf, &bt))) = (x, y) {
        *budget = budget.checked_sub(1)?;
        if af < bt && bf < at { return Some(true); }
        if at <= bf { x = ai.next(); } else { y = bi.next(); }
    }
    Some(false)
}

fn depends(earlier: &Chunk, later: &Chunk, budget: &mut usize) -> Option<bool> {
    // RAW, WAR, WAW. Read/read does not introduce an edge.
    Some(intersects(&earlier.writes, &later.reads, budget)?
        || intersects(&earlier.reads, &later.writes, budget)?
        || intersects(&earlier.writes, &later.writes, budget)?)
}

pub(in crate::host) struct Plan {
    part: usize,
    waves: Vec<Vec<usize>>,
}
impl Plan {
    /// Only useful, fully known schedules are admitted. Every conflict
    /// between chunks is ordered, including transitive dependencies.
    /// On any refusal the caller retains the original serial batch.
    pub(in crate::host) fn build(fills: &[Fill], part: usize) -> Option<Self> {
        let _planning = crate::timeline::span("submission: fill dependency graph");
        if part == 0 || fills.len() > MAX_FILLS { return None; }
        let n = fills.len().div_ceil(part);
        if !(2..=MAX_NODES).contains(&n) { return None; }
        let chunks: Vec<Chunk> = fills.chunks(part).map(Chunk::collect).collect::<Option<_>>()?;
        let mut levels = vec![0usize; n];
        let mut waves: Vec<Vec<usize>> = Vec::new();
        let mut budget = MAX_CHECKS;
        for j in 0..n {
            let mut level = 0;
            for i in 0..j {
                // All earlier conflicting chunks must finish first. This
                // preserves their relative order without keeping O(n^2)
                // edges in memory.
                if depends(&chunks[i], &chunks[j], &mut budget)? {
                    level = level.max(levels[i] + 1);
                }
            }
            if level >= MAX_WAVES { return None; }
            levels[j] = level;
            if waves.len() <= level { waves.resize_with(level + 1, Vec::new); }
            waves[level].push(j);
        }
        if !waves.iter().any(|w| w.len() > 1) { return None; }
        Some(Self { part, waves })
    }

    /// Reuses the existing workers. wide_each joins all work before the
    /// next wave starts. The caller still owns the submission and journal.
    pub(in crate::host) fn execute(self, fills: Vec<Fill>) {
        let fills = Arc::new(fills);
        let part = self.part;
        for wave in self.waves {
            if wave.len() == 1 {
                copy_chunk(&fills, part, wave[0]);
                continue;
            }
            let fills = fills.clone();
            crate::shadow::wide_each(wave.len(), move |i| copy_chunk(&fills, part, wave[i]));
        }
    }
}

fn copy_chunk(fills: &[Fill], part: usize, i: usize) {
    let start = i * part;
    for &(dst, src, len) in &fills[start..start.saturating_add(part).min(fills.len())] {
        crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meets(a: (usize, usize), b: (usize, usize)) -> bool {
        a.0 < a.1 && b.0 < b.1 && a.0 < b.1 && b.0 < a.1
    }
    fn conflict(a: Fill, b: Fill) -> bool {
        let (ad, ar, al) = a;
        let (bd, br, bl) = b;
        meets((ad, ad + al), (br, br + bl))
            || meets((ar, ar + al), (bd, bd + bl))
            || meets((ad, ad + al), (bd, bd + bl))
    }

    #[test]
    fn submission_dependency_graph_orders_raw_war_waw_and_rar() {
        let fills = [(200, 100, 8), (300, 200, 8), (500, 100, 8), (200, 600, 8)];
        let plan = Plan::build(&fills, 1).unwrap();
        assert_eq!(plan.waves, vec![vec![0, 2], vec![1], vec![3]]);
        let touching = [(200, 100, 8), (208, 100, 8)];
        assert_eq!(Plan::build(&touching, 1).unwrap().waves, vec![vec![0, 1]]);
        // RAR only, no edge; a zero-length copy touches nothing.
        assert_eq!(Plan::build(&[(200, 100, 8), (0, usize::MAX, 0)], 1).unwrap().waves, vec![vec![0, 1]]);
    }

    #[test]
    fn submission_dependency_graph_refuses_unknown_and_expensive_work() {
        for bad in [(0, 1, 1), (1, 0, 1), (usize::MAX, 2, 2), (2, usize::MAX, 2), (10, 11, 4)] {
            assert!(Plan::build(&[(200, 100, 8), bad], 1).is_none());
        }
        assert!(Plan::build(&[(2, 1, 1)], 1).is_none());
        assert!(Plan::build(&[(2, 1, 1); 2], 0).is_none());
        assert!(Plan::build(&vec![(2, 1, 1); MAX_FILLS + 1], 64).is_none());
        assert!(Plan::build(&vec![(2, 1, 1); MAX_NODES + 1], 1).is_none());
        // A serial-only chain and a chain exceeding the wave cap.
        assert!(Plan::build(&[(2, 1, 1), (3, 2, 1)], 1).is_none());
        let mut chain: Vec<Fill> = (1..=MAX_WAVES + 1).map(|i| (i + 1, i, 1)).collect();
        chain.push((1000, 999, 1));
        assert!(Plan::build(&chain, 1).is_none());
        let mut a = Ranges::default();
        let mut b = Ranges::default();
        a.add(1, 2);
        b.add(3, 4);
        assert_eq!(intersects(&a, &b, &mut 0), None);
    }

    #[test]
    fn submission_dependency_graph_matches_pairwise_and_serial_bytes() {
        let mut seed = 0x7ac6_9271_25f8_ee01u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        let mut admitted = 0;
        for _ in 0..1000 {
            let part = 1 + next(8);
            let fills: Vec<Fill> = (0..(16 + next(80))).map(|_| {
                let (src, dst, len) = (1 + next(240), 1 + next(240), next(16));
                (dst, src, if meets((src, src + len), (dst, dst + len)) { 0 } else { len })
            }).collect();
            let Some(plan) = Plan::build(&fills, part) else { continue; };
            admitted += 1;
            let mut levels = vec![usize::MAX; fills.len().div_ceil(part)];
            for (level, wave) in plan.waves.iter().enumerate() {
                for &i in wave {
                    assert_eq!(levels[i], usize::MAX);
                    levels[i] = level;
                }
            }
            assert!(levels.iter().all(|&v| v != usize::MAX));
            for (j, later) in fills.iter().enumerate() {
                for (i, earlier) in fills[..j].iter().enumerate() {
                    if i / part != j / part && conflict(*earlier, *later) {
                        assert!(levels[i / part] < levels[j / part]);
                    }
                }
            }
            let mut serial: Vec<u8> = (0..=255).collect();
            let mut scheduled = serial.clone();
            let apply = |memory: &mut Vec<u8>, (dst, src, len): Fill| {
                memory.copy_within(src..src + len, dst);
            };
            for &fill in &fills { apply(&mut serial, fill); }
            // Reverse each wave to exercise a different valid ordering.
            for wave in &plan.waves {
                for &i in wave.iter().rev() {
                    for &fill in &fills[i * part..((i + 1) * part).min(fills.len())] {
                        apply(&mut scheduled, fill);
                    }
                }
            }
            assert_eq!(serial, scheduled);
        }
        assert!(admitted > 100, "the randomized test must exercise admitted plans");
    }

    /// Actual Batch::fill with a mixed dependency graph. No D3D12 needed.
    #[test]
    #[ignore = "requires both hazard and dependency-graph switches in a separate process"]
    fn submission_dependency_graph_batch_fill() {
        assert!(enabled() && super::super::enabled());
        const PART: usize = 64;
        let mut memory = vec![0u8; 4096];
        memory[0] = 0x59;
        memory[1] = 0x73;
        let at = memory.as_mut_ptr() as usize;
        let mut batch = crate::host::Batch::default();
        for i in 0..4 * PART {
            let (dst, src) = match i {
                0 => (512, 0),
                64 => (513, 512),
                192 => (512, 1),
                _ => (1024 + i, 1),
            };
            batch.fills.push((at + dst, at + src, 1));
        }
        assert!(!super::super::parallel_allowed(&batch.fills));
        let plan = Plan::build(&batch.fills, PART).expect("mixed graph admitted");
        assert_eq!(plan.waves, vec![vec![0, 2], vec![1], vec![3]]);
        let mut expected = memory.clone();
        for &(dst, src, len) in &batch.fills {
            expected.copy_within(src - at..src - at + len, dst - at);
        }
        batch.fill();
        assert_eq!(memory, expected);
        assert!(batch.fills.is_empty());
        eprintln!("submission dependency graph: mixed waves and ordered CPU bytes verified");
    }
}
