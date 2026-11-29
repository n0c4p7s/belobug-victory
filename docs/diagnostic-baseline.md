# Diagnostic baseline: correctness and critical path

Keep the original renderer, advanced telemetry, and memory accounting. Do not enable native list/pool experiments, PSO serialization, or experimental renderer ports for the baseline. This is an observation-only phase: no changes to command recording, resource contents, fences, shader translation, or queue policies.

## Renderer Correctness (initial validation gate)

- Run the existing GPU unit tests (`cargo test --locked -p victory-gpu --features diagnostics --lib`) on Windows. Tests alone do not validate a rendered scene.
- Use a lawful test workload and a fixed scene, resolution, graphics settings, driver, and cache state. Repeat at least three times; record cold and warm cache separately.
- Inspect the same checkpoints visually, including loading, lighting, textures, transitions and dynamic objects. Keep screenshots outside the source checkout. Record pass/fail explicitly.
- Audit every ZIP using `py -3 scripts/diagnostic-audit.py <session.zip> --start 120 --end 270`. Add `--visual pass` only after manual approval. Audit flags are review prompts, not a proof of correctness or a pass certificate. Compare drop reasons individually; disabled ray tracing can intentionally drop operations.
- If a session hangs, retain partial logs and obtain thread stacks using ordinary debugging tools on a lawful test workload. No Present means no measured FPS, not proof of a specific deadlock.

## Critical Path Profiler (initial collection)

`play.ps1 -Telemetry Standard` is the performance reference. `-Telemetry Deep` already sets `VICTORY_TIMELINE` to three 3-frame captures around 30, 90 and 180 seconds (unless explicitly overridden). It records spans, waits, wakes and GPU timestamps; the original implementation also samples threads and can perturb timings. Use separate Deep diagnostic runs, not for baseline FPS comparisons. If Present never returns, a frame-triggered trace may not finish.

Inspect the native timeline `.txt` chain and Chrome trace `.json` in Perfetto. Do not add thread-time counters or assume every GPU idle interval is CPU-caused. The offline audit summarizes frame intervals, PSO pending/wait, GPU unqueued, refresh spans, copy traffic, and memory accounting from existing reports; it does not reconstruct a dependency DAG.

## Shadow Memory Redesign: next gate

Before changing memory behavior, collect resource identity/lifetime, alias generation, known vs unsized request spans, CPU/GPU dirty ranges, refresh decisions, transfer traffic, and submission/fence IDs. Add a bounded, sampled observation-only profiler first. Unknown bounds and ambiguous aliases must retain the original conservative behavior. Use synthetic, independently owned D3D12 test resources for differential correctness tests (overlap, remap, read-after-write, reuse, and concurrent access). No allocation or synchronization change is authorized by this diagnostic phase.
