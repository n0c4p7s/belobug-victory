//! Opt-in, per-worker PSO timing. No new locks or driver calls.
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    cfg!(feature = "diagnostics") && *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PSO_PROFILE").is_some_and(|v| v == "1")
    })
}

#[derive(Clone, Copy)]
pub(crate) enum Stage { Shaders, Open, LoadGuard, Load, Create, StoreGuard, Store }
const N: usize = 7;
thread_local! {
    static TIMES: Cell<[u64; N]> = const { Cell::new([0; N]) };
}

pub(crate) struct Timer { stage: Stage, began: Option<Instant> }
impl Timer {
    pub(crate) fn new(stage: Stage) -> Self {
        Self { stage, began: on().then(Instant::now) }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(began) = self.began {
            TIMES.with(|times| {
                let mut t = times.get();
                let i = self.stage as usize;
                t[i] = t[i].saturating_add(began.elapsed().as_micros() as u64);
                times.set(t);
            });
        }
    }
}

pub(super) fn begin_job(slot: usize, key: &str, queued: u64, requested: u64, screens_only: bool) -> Option<Instant> {
    if !on() { return None; }
    TIMES.with(|t| t.set([0; N]));
    let now = crate::host::now_us().saturating_add(1);
    let queue_us = if queued == 0 { None } else { Some(now.saturating_sub(queued)) };
    let requested_queue_us = if requested == 0 { None } else { Some(now.saturating_sub(requested)) };
    tracing::info!(target: "victory_pipeline::profile", slot, key, screens_only,
        os_tid = crate::host::thread_id(), ?queue_us, ?requested_queue_us, "PSO job begin");
    Some(Instant::now())
}

pub(super) fn end_job(began: Option<Instant>, slot: usize, key: &str, ready: bool) {
    let Some(began) = began else { return };
    let [shader_us, open_us, load_guard_us, load_us, create_us, store_guard_us, store_us] = TIMES.with(|t| t.replace([0; N]));
    tracing::info!(target: "victory_pipeline::profile", slot, key, ready,
        os_tid = crate::host::thread_id(), total_us = began.elapsed().as_micros() as u64,
        shader_us, open_us, load_guard_us, load_us, create_us, store_guard_us, store_us,
        "PSO job end");
}

pub(super) fn after_save(began: Option<Instant>, slot: usize) {
    let Some(began) = began else { return };
    let elapsed_us = began.elapsed().as_micros() as u64;
    if elapsed_us >= 1000 {
        tracing::info!(target: "victory_pipeline::profile", slot,
            os_tid = crate::host::thread_id(), elapsed_us, "PSO worker post-job save");
    }
}
