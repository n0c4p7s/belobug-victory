//! A bounded DAG of contiguous CPU fill chunks. Every edge points forward
//! in recorded order. Longest predecessor depth yields fallback waves;
//! optional bounded successor lists unlock ready CPU chunks individually.
//! Distinct virtual ranges still require the existing no-hidden-alias
//! contract of the fill producer. This is not a GPU dependency graph.
use super::{MAX_FILLS, Ranges};
use std::sync::{Arc, OnceLock};

type Fill = (usize, usize, usize);
const MAX_NODES: usize = 256;
const MAX_WAVES: usize = 16;
const MAX_CHECKS: usize = 1_000_000;
const MAX_EDGES: usize = 8192;

pub(in crate::host) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMISSION_DEPENDENCY_GRAPH").is_some_and(|v| v == "1"))
}

fn ready_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMISSION_READY_QUEUE").is_some_and(|v| v == "1"))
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

/// Explicit edges, only retained for the optional ready scheduler. Root
/// and successor batches prefer longer remaining dependency chains; this
/// is a local FIFO insertion preference, not a global priority queue.
struct ReadyPlan {
    successors: Vec<Vec<usize>>,
    roots: Vec<usize>,
    pending: Vec<usize>,
}
impl ReadyPlan {
    fn new(mut successors: Vec<Vec<usize>>) -> Self {
        let n = successors.len();
        let mut depth = vec![1usize; n];
        let mut pending = vec![0usize; n];
        for i in (0..n).rev() {
            for &j in &successors[i] {
                depth[i] = depth[i].max(depth[j] + 1);
                pending[j] += 1;
            }
        }
        let priority = |i: &usize| (std::cmp::Reverse(depth[*i]), *i);
        for next in &mut successors { next.sort_unstable_by_key(priority); }
        let mut roots: Vec<_> = (0..n).filter(|&i| pending[i] == 0).collect();
        roots.sort_unstable_by_key(priority);
        Self { successors, roots, pending }
    }
}

pub(in crate::host) struct Plan {
    part: usize,
    waves: Vec<Vec<usize>>,
    ready: Option<ReadyPlan>,
}
impl Plan {
    /// Only useful, fully known schedules are admitted. Every conflict
    /// between chunks is ordered, including transitive dependencies.
    /// On any refusal the caller retains the original serial batch.
    pub(in crate::host) fn build(fills: &[Fill], part: usize) -> Option<Self> {
        Self::build_mode(fills, part, ready_enabled(), MAX_EDGES)
    }

    fn build_mode(fills: &[Fill], part: usize, ready: bool, edge_limit: usize) -> Option<Self> {
        let _planning = crate::timeline::span("submission: fill dependency graph");
        if part == 0 || fills.len() > MAX_FILLS { return None; }
        let n = fills.len().div_ceil(part);
        if !(2..=MAX_NODES).contains(&n) { return None; }
        let chunks: Vec<Chunk> = fills.chunks(part).map(Chunk::collect).collect::<Option<_>>()?;
        let mut levels = vec![0usize; n];
        let mut waves: Vec<Vec<usize>> = Vec::new();
        let mut budget = MAX_CHECKS;
        let mut successors = ready.then(|| vec![Vec::new(); n]);
        let mut edge_count = 0;
        for j in 0..n {
            let mut level = 0;
            for i in 0..j {
                // All earlier conflicting chunks must finish first. This
                // preserves their relative order. Retain explicit edges
                // only within the extra ready-queue memory budget.
                if depends(&chunks[i], &chunks[j], &mut budget)? {
                    level = level.max(levels[i] + 1);
                    if successors.is_some() {
                        edge_count += 1;
                        if edge_count > edge_limit {
                            successors = None; // keep the v3 wave plan
                        } else if let Some(edges) = &mut successors {
                            edges[i].push(j);
                        }
                    }
                }
            }
            if level >= MAX_WAVES { return None; }
            levels[j] = level;
            if waves.len() <= level { waves.resize_with(level + 1, Vec::new); }
            waves[level].push(j);
        }
        if !waves.iter().any(|w| w.len() > 1) { return None; }
        // One wave already has no barriers; avoid the extra queue there.
        let ready = successors.filter(|_| waves.len() > 1).map(ReadyPlan::new);
        Some(Self { part, waves, ready })
    }

    /// Reuses the existing workers; ready mode joins only at the end.
    /// The caller still owns the submission and journal.
    pub(in crate::host) fn execute(self, fills: Vec<Fill>) {
        let fills = Arc::new(fills);
        let part = self.part;
        if let Some(ready) = self.ready {
            crate::shadow::wide_dag(ready.successors, ready.roots, ready.pending,
                move |i| copy_chunk(&fills, part, i));
            return;
        }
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

    #[test]
    fn submission_dependency_graph_ready_edges_and_budget() {
        let fills = [(200, 100, 8), (300, 200, 8), (500, 100, 8), (200, 600, 8)];
        let plan = Plan::build_mode(&fills, 1, true, MAX_EDGES).unwrap();
        let ready = plan.ready.unwrap();
        assert_eq!(ready.successors, vec![vec![1, 3], vec![3], vec![], vec![]]);
        assert_eq!(ready.roots, vec![0, 2]);
        assert_eq!(ready.pending, vec![0, 1, 0, 2]);
        let bounded = Plan::build_mode(&fills, 1, true, 2).unwrap();
        assert!(bounded.ready.is_none());
        assert_eq!(bounded.waves, vec![vec![0, 2], vec![1], vec![3]]);
        assert!(Plan::build_mode(&fills, 1, false, MAX_EDGES).unwrap().ready.is_none());
        assert!(Plan::build_mode(&[(200, 100, 8), (208, 100, 8)], 1, true, MAX_EDGES).unwrap().ready.is_none());
    }

    #[test]
    fn submission_dependency_graph_ready_orders_match_serial() {
        let mut seed = 0x81a5_7234_891e_0123u64;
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
            let Some(plan) = Plan::build_mode(&fills, part, true, MAX_EDGES) else { continue; };
            let Some(mut ready) = plan.ready else { continue; };
            admitted += 1;
            let mut serial: Vec<u8> = (0..=255).collect();
            let mut actual = serial.clone();
            for &(dst, src, len) in &fills { serial.copy_within(src..src + len, dst); }
            let n = ready.pending.len();
            let mut done = vec![false; n];
            while !ready.roots.is_empty() {
                let i = ready.roots.swap_remove(next(ready.roots.len()));
                assert!(!done[i]);
                assert_eq!(ready.pending[i], 0);
                // Independent oracle: every earlier conflicting chunk is done.
                for j in 0..i {
                    let previous = &fills[j * part..((j + 1) * part).min(fills.len())];
                    let current = &fills[i * part..((i + 1) * part).min(fills.len())];
                    if previous.iter().any(|&a| current.iter().any(|&b| conflict(a, b))) {
                        assert!(done[j]);
                    }
                }
                for &(dst, src, len) in &fills[i * part..((i + 1) * part).min(fills.len())] {
                    actual.copy_within(src..src + len, dst);
                }
                done[i] = true;
                for &j in &ready.successors[i] {
                    ready.pending[j] -= 1;
                    if ready.pending[j] == 0 { ready.roots.push(j); }
                }
            }
            assert!(done.iter().all(|&v| v));
            assert_eq!(actual, serial);
        }
        assert!(admitted > 100);
    }

    /// A slow independent node is deliberately held until a successor of
    /// another root finishes. A global wave barrier cannot pass this test.
    /// Timeout is a failure, never a reason to silently accept a wave.
    #[test]
    #[ignore = "isolated real worker-pool synchronization test"]
    fn submission_dependency_graph_ready_without_wave_barrier() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flags = Arc::new([AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false)]);
        let work = flags.clone();
        let wait = |flag: &AtomicBool| {
            let start = std::time::Instant::now();
            while !flag.load(Ordering::Acquire) && start.elapsed() < std::time::Duration::from_secs(5) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(flag.load(Ordering::Acquire), "ready node failed to run before independent node finished");
        };
        crate::shadow::wide_dag(vec![vec![1], vec![], vec![]], vec![0, 2], vec![0, 1, 0], move |i| {
            match i {
                0 => wait(&work[0]),
                1 => { assert!(work[0].load(Ordering::Acquire)); work[1].store(true, Ordering::Release); }
                2 => { work[0].store(true, Ordering::Release); wait(&work[1]); work[2].store(true, Ordering::Release); }
                _ => unreachable!(),
            }
        });
        assert!(flags.iter().all(|f| f.load(Ordering::Acquire)));
    }

    #[test]
    fn submission_dependency_graph_ready_panic_drains_and_pool_survives() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = Arc::new(AtomicUsize::new(0));
        let work = count.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            crate::shadow::wide_dag(vec![vec![1], vec![]], vec![0], vec![0, 1], move |i| {
                work.fetch_add(1, Ordering::Relaxed);
                assert_ne!(i, 0, "synthetic leaf failure");
            });
        }));
        assert!(result.is_err());
        assert_eq!(count.load(Ordering::Relaxed), 1); // failed node's successor skipped
        let work = count.clone();
        crate::shadow::wide_dag(vec![vec![1], vec![]], vec![0], vec![0, 1], move |_| {
            work.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 3);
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
        assert_eq!(plan.ready.is_some(), ready_enabled());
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
