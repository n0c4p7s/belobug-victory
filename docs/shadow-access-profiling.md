# Shadow access profiling v1

Observation-only extension to the diagnostic baseline. Build with `diagnostics` and set `VICTORY_SHADOW_PROFILE=1` using `play.ps1 -More`. With the switch unset the inline counters are not updated. A diagnostic build still has additional fields on each shadow. Use authorized synthetic workloads and compare profiler-off and profiler-on runs of the same workload before interpreting performance.

## What the profile measures

A shadow ID identifies a host copy, not a title allocation or a physical page. Large copies (at least 16 MiB) and every sixteenth ID are selected. Every ten seconds or later, at the next existing memory report, up to 128 selected live copies in the registered, loose and exact registries are reported. The largest cumulative refresh demand or span ranks first. No Arc is cloned for reporting. Registry locks are held separately for scalar snapshots; log formatting is outside them. Objects held only by lists/descriptors or destroyed between reports may be missing. Sampled creation/retirement counters cover selected objects, not all resources. Counts of registry entries can include duplicate references. No log of raw memory contents or absolute virtual addresses is added.

- `known_lookups_total`, `unsized_lookups_total`: successful lookup calls, not actual GPU access sizes. Exact-copy requests are counted separately through the same counters; the classification is the lookup convention, not a proof of bounds.
- `refresh_requested_bytes_total`, `refreshes_total`: recorded refresh requests after clamping by the existing code; duplicates may be merged or eliminated later.
- `gpu_write_declared_bytes_total`: raw declared possible write span, including in-place cases; not the bytes changed by shaders.
- `watch_checked_bytes_total`: logical bytes passed through the watched update-free path; `watch_selected_bytes_total` is the logical span selected by its existing copy algorithm, not physical writes or PCIe traffic. Some selections include comparison or echo elimination.
- `fallback_bytes_total`: logical bytes of completed full-range fallback in `update_free`; not every copy path in the renderer.
- `clean_fast_bytes_total`: bytes accepted by the existing `nothing_new` shortcut (a decision, not proof of shader access).
- `landing_notified_bytes_total`: ranges notified by `note_landing`, not total readback traffic or distinct bytes.
- `refresh_envelope_bytes`: enclosing requested range within the copy; not actual access coverage or unused memory.

All object counters are cumulative, approximate relaxed-atomic snapshots. Do not sum across overlapping copies, extrapolate the selected sample, or subtract unrelated pipeline stages. Existing Memory Accounting provides aggregate overlap and transfer-related metrics. This profiler does not track actual CPU reads, section generations, physical aliases, exact shader ranges, or submission dependency IDs. Those require separate instrumentation and synthetic validation. No copying, resource placement, barriers, descriptors, or fences are changed.

Run the existing GPU unit tests and the diagnostic build. Collect profiler-off and profiler-on Standard sessions; capture Deep timeline separately. Audit each ZIP with `py -3 scripts/shadow-profile-audit.py <session.zip>` (Python 3.9+). The analyzer compares cumulative counters only for IDs observed at both ends of an interval and ranks the sampled logical work; it cannot infer data for missing or retired objects. Do not use these measurements to shrink unsized views or skip synchronization without independent correctness evidence.
