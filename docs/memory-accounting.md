# Memory accounting: porting, not emulating

The diagnostics build emits versioned `memory.accounting.*` tracing events
alongside the existing frame-rate statistics (normally every few seconds of
rendering). Set `VICTORY_MEMORY_ACCOUNTING=0` to disable these additional
reports. The existing diagnostics and logger remain in place. No renderer
switch, allocator limit or texture policy is changed by this patch.

Each event carries schema, sample, elapsed_ms (host clock) and frame (title
present-call count). The sample ID is process-local. Join it with the process
ID/session recorded by the external telemetry logger. `traffic` measures the
existing interval counters per frame, not physical bus traffic. An OS or DXGI
sampling error is explicit, not an invented zero. Samples are not atomic across
subsystems; racing allocations can cause short-lived differences. Peaks are
sampled peaks, not lifetime maxima.

| Event | Meaning |
| --- | --- |
| os | Windows working set, private commit, available physical and commit, sampled peaks |
| dxgi | Local/nonlocal process usage and budgets; distinct from OS working set |
| title | XMem section-wrapper capacity, commit bitmap marks, in-place logical spans |
| shadows | Unique loose objects, copy-span union/overlap, mapped/local, paired and shared spans |
| commands | Host lists and idle pools, scratch, queue depth, creation delta |
| caches | Staging, texture pools, snapshot capacity, shader data and Rust heap requests |
| traffic | Copy/refresh/check/compare/hash volumes, guard faults, and measured work per frame |

## Interpret correctly

* XMem capacity is not physical RAM. Bitmap marks cover the successful
  commit paths that update the existing bitmap, not all host commit paths or
  Wine SEC_COMMIT sections. Closing a section wrapper does not prove that
  Windows immediately releases its backing pages. Other title heaps are not
  accounted for by this counter.
* In-place spans can alias or overlap and do not represent extra allocated
  RAM. The same backing memory may be pinned. Shadow span bytes describe
  logical buffers, not physical memory; paired windows have a CPU staging
  side and GPU copy. Loose overlap is based on title virtual addresses, not
  physical pages. The request envelope is the distance between minimum and
  maximum observed requested addresses, not the number of actually used bytes.
* Idle list counts do not reveal the opaque D3D12 driver allocator size.
  Creation private delta is cumulative, noisy, signed, and not live memory.
* Staging pool bytes and live staging can overlap; Rust heap includes some of
  these categories; mapped library file size is not residency. Never sum
  these fields into a claimed total or subtract them from OS private commit.
* The existing memory map can be expensive and is not made more frequent here.
  The extra loose-window scan uses the existing read lock, deduplicates objects,
  and releases the lock before sorting. No per-draw tracing is added.

## Compare changes

Use identical scene, console profile, shader cache state, driver, resolution,
ray tracing off, and capture duration. Keep diagnostics configuration constant.
Compare steady-state and peak working set/private commit, nonlocal usage,
copy/checked/compared bytes per frame, and frame-time percentiles from the
telemetry logger. Change one port at a time. A successful port should remove
copy/synchronization work, not merely move memory into paging or increase VRAM
pressure. Validate visuals, physics, and device stability. If the baseline
fails to complete, retain its partial log and compare only equivalent windows.
