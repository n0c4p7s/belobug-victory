# Existing Renderer Ports Architectural Audit v1

Base: `diagnostic-baseline`, `db9292a6023c5daccfdc2af82f5895d82c2ce726`.
Scope: read-only audit of existing Victory source and M3 gameplay command-accounting samples. No title binary modification, new runtime policy, or production switch activation. Further work assumes authorized material and synthetic or authorized workloads.

## Evidence and limits

- Remote branch and context verified at the base SHA. Source inspection is selective: it covers the ports, their admission/ownership assumptions, the launcher, submission fill path and existing command pools, not an exhaustive correctness proof of the repository.
- `Benchmark-M3-Roadmap-Gameplay.zip`: `session.json` identifies the same SHA, clean tracked tree and executable SHA-256 `29C2CEC8D15617015CCDC33EE5EDF1FE519542926012DB1AD7E086BED5FBBB19`. Gameplay UTC markers 18:02:50.5605718–18:05:56.5445212 on 2026-11-30 (185.984 s). Startup excluded from gameplay statistics.
- None of the five principal PORT switches, or general INPLACE, is recorded in the settings. Their source defaults are off; the launcher clears inherited VICTORY variables other than configured paths. This supports an off baseline, not a proof of every effective configuration source.
- Selective upload and async explicitly 0; relay 2, thin 1, card steps 2, hazards/graph/ready queue 1. No inference of benefit for disabled paths.

## Existing paths and gating

| Path | Intended work removed | Gate / limitation | Decision |
|---|---|---|---|
| `port.rs` (#1, PORT_CONSTANTS) | Refresh/copyback of admitted shared backing | Address/section admission is not a proof of CPU/GPU ownership. Source explicitly assumes CPU readers do not require outstanding GPU writes. Remapping forgets regions; extra view lifetime and locked RAM matter. | Keep off; prove backing lifetime, CPU access and GPU completion on synthetic cases first. |
| `port_cbv.rs` (#5, PORT_CBV) | Some per-binding constant copies | Shader ABI and native binding must agree; ring reuse must honor GPU reads. `PORT_CBV_PLACE` controls in-place path; fallback copies remain. Shader-cache key already distinguishes raw CBV mode. | Treat shader ABI and direct placement separately; no blanket enable. |
| `port_descriptors.rs` (#2, PORT_DESCRIPTORS) | Broad scans of changed heap pages | Source documents partial fallback scans, missed records and assumption about non-view overwrites. Detection after a consumer read is not proof of correctness. | Keep off; use authorized write producers and complete coverage tests. |
| `watch.rs` (#6, PORT_GUARD) | Global lock contention during faults and refresh | Shared lock and per-block claims; exclusive remap operations; separate optional refresh planning. Historical timing is from different workload. | Verify concurrent writes/remap with existing tests before performance evaluation. |
| `watch.rs` / `port_journal.rs` (#7, PORT_JOURNAL) | Journal serialization and late heap-sync waits | Two effects under one switch. Ordering of publication and heap records is critical; source explicitly excludes shader writes landing in heap memory from its guarantee. | Keep off until no-lost-write and publication invariants are verified. |
| `inplace.rs` | General shared-memory buffers | Stage 2 assumes no early CPU reads of outstanding shader writes; source warns against late wait. Opened pages can be pinned; tiled mapping is unsafe for this class. | Do not enable generic stage 2 in async baseline. |
| `inplace/selective.rs` / `upload.rs` | Copies of explicitly owned upload arenas | Admission, bounded size/budget, async mode and relay retirement conditions. | Preserve opt-in and fallback; validate producer leases with native GPU readback. |
| `host/card_steps.rs` | Some CPU waits by executing dependent copies on GPU | Active in baseline; requires known common backing and ordering; conservatively falls back where conditions fail. | Preserve existing ordering; no duplicate implementation. |

Source references (base SHA): `port.rs:46–122,252–285`, `port_cbv.rs:1–52`, `port_descriptors.rs:1–44,227–251,408–440`, `watch.rs:421–478,1458–1527`, `port_journal.rs:1–38`, `inplace.rs:67–101`, `inplace/selective.rs` admission and lease logic, `shader_cache.rs:136–140`, `scripts/play.ps1:21–64` (all paths under `crates/victory-gpu/src/` except launcher).

## Command lifecycle: avoid reinventing a pool

`list.rs:223–312` already pools completed native HostLists, with 512 idle-list and 256 MiB retained scratch caps. `recycle` resets a completed list before retaining it. `list/thin.rs:160–181` has distinct BACKS, WORDS and READY structures. `host.rs` creates allocator/list pairs plus optional preludes. The current pool and thin pools are different populations; no claim that their counters form a disjoint census of all native objects.

36 periodic `memory.accounting.commands` samples within the UTC gameplay window, from elapsed_ms 133890 to 315364 and frame 2130 to 5081:

| Counter | Minimum | Median | Maximum |
|---|---:|---:|---:|
| host_lists_alive | 2066 | 2102 | 2112 |
| idle_lists | 83 | 195.5 | 344 |
| thin_back_lists | 100 | 277 | 329 |
| thin_ready_recordings | 0 | 28 | 262 |
| idle_list_scratch_bytes | 0 | 0 | 0 |
| scratch_live_bytes | 484704256 | 618921984 | 618921984 |
| scratch_spare_bytes | 113246208 | 270925824 | 463732736 |

Host-list creation total rose 2066 to 2112 (+46); prelude creations 1633 to 1719 (+86). These counts suggest that creation is not the sustained dominant operation in gameplay; substantial idle/backing populations coexist with work in flight. They do not establish which lists could be released, or how much native allocator memory can be recovered. The process-private delta accumulated around list creation is not a measurement of live driver allocator bytes. Do not equate pool cap with observed live object count.

## Submission planning

`host.rs:8750–8815`: `fill` has a serial threshold of 96, an opt-in byte-range hazard check, optional bounded graph for batches which would serialize, and parallel chunks of 64 in the pre-existing independent path. Virtual-range checks do not prove physical nonaliasing. Turning the hazard switch off is not a correctness-neutral comparison for potentially conflicting fills; do not remove it simply because a span costs time. Validate ordering with overlapping and disjoint synthetic cases; do not equate CPU fill DAG with a native GPU resource graph.

## Next implementation decision

P0: Native Command Allocator Lifecycle — contract verification on the existing pool, not another pool. This can advance independently of new title-specific RE. First inspect reset/recycle/detach/retirement paths; distinguish logical list, native list, allocator, prelude, recording and flight. Define one owner and explicit state transitions (recording, submitted, GPU completed, recyclable, reused, destroyed). Include split/cancel, delayed fence, resubmission and allocation failure. Add deterministic synthetic tests for completion-gated reuse and reset, then evaluate deferred reset or a bounded retention policy with a controlled workload. Do not change the default caps or reset order before the tests. No new general gameplay benchmark for this audit.

Parallel research prerequisite for resource ownership: identity of backing + generation, mapping changes, alias relationships, CPU access, GPU access, exact completion/retirement. Existing canonical registry is virtual registration identity, not proof of physical identity. Unclassified accesses must keep the conservative path. Native GPU resource admission must be justified by semantics and validation, not a static classification or a telemetry count alone.

## Acceptance criteria

- Synthetic GPU readback checks, not just allocation success; no premature reuse or destruction, including delayed fence and split/cancel cases.
- No lost writes or invalid resource bindings. WARP functional checks plus hardware tests; clean suites and diag build for code changes.
- Subsequent gameplay comparison uses explicit launcher parameters, same settings/cache/scene as feasible, actual gameplay markers, visual review and longer stability runs. Report timing distributions and memory pressure; no guarantee of 30 FPS or equivalent native renderer.

This audit is documentation-only; no compilation or runtime test has been performed for it, and no existing source optimization has been enabled or reverted.
