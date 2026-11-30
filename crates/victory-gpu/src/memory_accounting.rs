//! Porting-oriented memory accounting (diagnostics only).
//!
//! Periodic structured events join the existing frame-rate log. No rendering
//! policy changes, memory dumps, per-allocation logs or added dependencies.
//! Byte fields describe different scopes and must not be summed across events.
//! `VICTORY_MEMORY_ACCOUNTING=0` suppresses the periodic reports.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_ACCOUNTING").is_none_or(|v| v != "0"))
}

#[derive(Default)]
struct Sections {
    count: AtomicU64,
    capacity: AtomicU64,
    bitmap_committed: AtomicU64,
}

impl Sections {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            capacity: AtomicU64::new(0),
            bitmap_committed: AtomicU64::new(0),
        }
    }
    fn open(&self, bytes: u64) {
        self.count.fetch_add(1, Relaxed);
        self.capacity.fetch_add(bytes, Relaxed);
    }
    fn mark(&self, bytes: u64) {
        self.bitmap_committed.fetch_add(bytes, Relaxed);
    }
    fn close(&self, bytes: u64, marked: u64) {
        self.bitmap_committed.fetch_sub(marked, Relaxed);
        self.capacity.fetch_sub(bytes, Relaxed);
        self.count.fetch_sub(1, Relaxed);
    }
    fn sample(&self) -> [u64; 3] {
        [self.count.load(Relaxed), self.capacity.load(Relaxed), self.bitmap_committed.load(Relaxed)]
    }
}

static XMEM: Sections = Sections::new();

/// Called once when an XMem physical section wrapper is created.
pub fn xmem_section_open(bytes: u64) {
    XMEM.open(bytes);
}

/// Called only for a successful zero-to-one transition in its commit bitmap.
/// The bitmap does not necessarily cover every Windows commit path.
pub fn xmem_bitmap_commit(bytes: u64) {
    XMEM.mark(bytes);
}

/// Called once when the last reference to the XMem section wrapper is gone.
pub fn xmem_section_close(bytes: u64, marked: u64) {
    XMEM.close(bytes, marked);
}

pub(crate) struct Inputs {
    pub copies: [u64; 6],
    pub staged: [u64; 3],
    pub pool: [u64; 2],
    pub alive: [u64; 8],
    pub lists: [u64; 4],
    pub kept: [u64; 7],
    pub rust_heap_bytes: u64,
}

pub(crate) struct Traffic {
    pub frames: f64,
    pub copies: f64,
    pub copy_bytes: f64,
    pub refresh_bytes: f64,
    pub checked_bytes: f64,
    pub back_compared_bytes: f64,
    pub texture_hashed_bytes: f64,
    pub guard_faults: f64,
    pub watch_us: f64,
    pub snapshot_us: f64,
    pub back_sync_us: f64,
}

pub(crate) fn report(input: Inputs, traffic: Traffic) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static PEAK_PRIVATE: AtomicU64 = AtomicU64::new(0);
    static PEAK_WORKING: AtomicU64 = AtomicU64::new(0);
    let sample = NEXT.fetch_add(1, Relaxed) + 1;
    let elapsed_ms = crate::host::now_ms();
    let frame = crate::queue::presented();
    crate::roadmap_profile::report(sample, elapsed_ms, frame);
    let schema = 1u64;
    if let Some((working, private, free, commit, total, limit)) = crate::host::ram_sample() {
        PEAK_PRIVATE.fetch_max(private, Relaxed);
        PEAK_WORKING.fetch_max(working, Relaxed);
        tracing::info!(schema, sample, elapsed_ms, frame, working_set_bytes = working,
            private_commit_bytes = private, free_physical_bytes = free,
            available_commit_bytes = commit, total_physical_bytes = total,
            reported_commit_limit_bytes = limit,
            sampled_peak_private_bytes = PEAK_PRIVATE.load(Relaxed),
            sampled_peak_working_bytes = PEAK_WORKING.load(Relaxed), "memory.accounting.os");
    } else {
        tracing::warn!(schema, sample, elapsed_ms, frame, "memory.accounting.os_unavailable");
    }
    if let Some([local, nonlocal]) = crate::host::host().and_then(|h| h.video_memory_groups()) {
        tracing::info!(schema, sample, elapsed_ms, frame,
            local_budget_bytes = local[0], local_usage_bytes = local[1],
            nonlocal_budget_bytes = nonlocal[0], nonlocal_usage_bytes = nonlocal[1],
            "memory.accounting.dxgi");
    } else {
        tracing::warn!(schema, sample, elapsed_ms, frame, "memory.accounting.dxgi_unavailable");
    }
    let [sections, capacity, marked] = XMEM.sample();
    let [inplace_windows, inplace_window_bytes, inplace_buffers, inplace_buffer_bytes] = crate::inplace::accounting();
    tracing::info!(schema, sample, elapsed_ms, frame, xmem_sections = sections,
        xmem_section_capacity_bytes = capacity, xmem_bitmap_marked_bytes = marked,
        inplace_windows, inplace_window_span_bytes = inplace_window_bytes,
        inplace_buffers, inplace_buffer_span_bytes = inplace_buffer_bytes,
        "memory.accounting.title");

    let windows = crate::shadow::window_accounting();
    let [local_buffer_bytes, local_bvh_bytes] = crate::shadow::vram_breakdown();
    tracing::info!(schema, sample, elapsed_ms, frame,
        live_shadow_count = input.copies[0], live_shadow_span_bytes = input.copies[1],
        loose_objects = windows.objects, loose_alias_keys = windows.alias_keys,
        loose_copy_span_bytes = windows.copy_bytes, loose_copy_union_bytes = windows.copy_union_bytes,
        loose_overlap_span_bytes = windows.copy_bytes.saturating_sub(windows.copy_union_bytes),
        loose_shared_span_bytes = windows.shared_bytes, loose_paired_span_bytes = windows.paired_bytes,
        loose_mapped_local_span_bytes = windows.mapped_local_bytes,
        loose_inplace_span_bytes = windows.in_place_bytes,
        loose_unsized_copy_span_bytes = windows.unsized_copy_bytes,
        loose_request_envelope_bytes = windows.request_envelope_bytes,
        local_buffer_bytes, local_bvh_bytes,
        "memory.accounting.shadows");

    crate::inplace::physical_identity::report(sample, elapsed_ms, frame);

    let (idle_lists, idle_scratch) = crate::list::idle_accounting();
    let (thin_backs, thin_cold_backs, thin_words, thin_bytes, thin_ready) = crate::list::thin::pool_accounting();
    let (started, finished) = crate::host::submissions();
    tracing::info!(schema, sample, elapsed_ms, frame,
        host_lists_alive = input.alive[0], host_lists_created_total = input.lists[0],
        preludes_created_total = input.lists[1], host_lists_never_reset = input.lists[3],
        list_creation_private_delta_total = input.lists[2] as i64,
        idle_lists, idle_list_scratch_bytes = idle_scratch,
        thin_back_lists = thin_backs, thin_cold_back_lists = thin_cold_backs,
        thin_hot_back_lists = thin_backs - thin_cold_backs, thin_word_buffers = thin_words,
        thin_word_capacity_bytes = thin_bytes, thin_ready_recordings = thin_ready,
        scratch_live_bytes = input.alive[2], scratch_spare_bytes = input.alive[4],
        other_list_upload_bytes = input.alive[7], queued_submissions = crate::queue::queued(),
        submissions_started = started, submissions_finished = finished,
        "memory.accounting.commands");
    tracing::info!(schema, sample, elapsed_ms, frame,
        texture_staging_live_bytes = input.staged[1], texture_staging_live_count = input.staged[0],
        texture_staging_cached_count = input.staged[2], texture_pool_bytes = input.pool[0] << 20,
        staging_pool_bytes = input.pool[1] << 20,
        snapshot_pool_capacity_bytes = input.copies[5],
        shader_container_bytes = input.kept[1], shader_translation_bytes = input.kept[3],
        pipeline_library_file_bytes = input.kept[4], rust_heap_requested_bytes = input.rust_heap_bytes,
        "memory.accounting.caches");
    if traffic.frames.is_finite() && traffic.frames > 0.0 {
        tracing::info!(schema, sample, elapsed_ms, frame, interval_frames = traffic.frames,
            title_copies_per_frame = traffic.copies, title_copy_bytes_per_frame = traffic.copy_bytes,
            refresh_bytes_per_frame = traffic.refresh_bytes, checked_bytes_per_frame = traffic.checked_bytes,
            back_compared_bytes_per_frame = traffic.back_compared_bytes,
            texture_hashed_bytes_per_frame = traffic.texture_hashed_bytes,
            guard_faults_per_frame = traffic.guard_faults, watch_us_per_frame = traffic.watch_us,
            snapshot_us_per_frame = traffic.snapshot_us, back_sync_us_per_frame = traffic.back_sync_us,
            "memory.accounting.traffic");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_accounting_returns_to_zero_after_close() {
        let s = Sections::new();
        s.open(4 * 65536);
        s.open(2 * 65536);
        s.mark(65536);
        s.mark(2 * 65536);
        assert_eq!(s.sample(), [2, 6 * 65536, 3 * 65536]);
        s.close(4 * 65536, 2 * 65536);
        assert_eq!(s.sample(), [1, 2 * 65536, 65536]);
        s.close(2 * 65536, 65536);
        assert_eq!(s.sample(), [0; 3]);
    }
}
