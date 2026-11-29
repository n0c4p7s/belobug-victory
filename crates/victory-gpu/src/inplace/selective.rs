//! Opt-in zero-copy buffers for explicitly owned, synchronized workloads.
//! Never open an arbitrary title address or infer ownership from a lookup.
use super::{K64, Placed, From, open, place, mem};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Resource, ID3D12Heap};

const MAX_BUFFER: u64 = 16 << 20;
const MAX_LIVE: u64 = 128 << 20;
static LIVE: AtomicU64 = AtomicU64::new(0);
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static CREATED: AtomicU64 = AtomicU64::new(0);
static BOUND: AtomicU64 = AtomicU64::new(0);
static BIND_REFUSED: AtomicU64 = AtomicU64::new(0);

/// A refusal leaves the caller free to use its ordinary copied buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZeroCopyRefusal {
    Size,
    Budget,
    AsyncSubmission,
    NoHost,
    CreateSection,
    MapSection,
    OpenHeap,
    PlaceBuffer,
}

fn valid_size(size: u64) -> bool {
    size != 0 && size <= MAX_BUFFER && size % K64 as u64 == 0
}

/// Reserve the entire section before allocating; all failures release it.
struct Reservation<'a> { live: &'a AtomicU64, bytes: u64 }
impl<'a> Reservation<'a> {
    fn try_new(live: &'a AtomicU64, bytes: u64, limit: u64) -> Option<Self> {
        live.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(bytes).filter(|&end| end <= limit)
        }).ok()?;
        Some(Self { live, bytes })
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) { self.live.fetch_sub(self.bytes, Ordering::AcqRel); }
}

struct Mapping {
    handle: usize,
    at: usize,
    _reservation: Reservation<'static>,
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this object owns exactly one view and one section handle.
        unsafe {
            if self.at != 0 {
                mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: self.at as *mut c_void });
            }
            windows_sys::Win32::Foundation::CloseHandle(self.handle as _);
        }
    }
}

/// One dedicated committed section, CPU view and D3D12 placed buffer.
/// No upload/readback shadow is needed for the same bytes. The allocation is
/// not itself a synchronization primitive. Only an explicit owner may bind it.
pub struct SelectiveZeroCopyBuffer {
    // Drop these before the CPU mapping and its reservation.
    buffer: ID3D12Resource,
    heap: ID3D12Heap,
    mapping: Mapping,
    size: u64,
    claimed: AtomicBool,
}

// SAFETY: D3D12 objects are free-threaded. The mapping is only exposed as a
// raw pointer; accessing it and synchronizing CPU/GPU usage is the caller's
// unsafe responsibility. No Rust references to the mapped bytes are exported.
unsafe impl Send for SelectiveZeroCopyBuffer {}
unsafe impl Sync for SelectiveZeroCopyBuffer {}

impl SelectiveZeroCopyBuffer {
    /// Explicit allocation on the renderer's device. No ordinary allocation
    /// is silently redirected. Callers can fall back on any refusal.
    pub fn try_new(size: u64) -> Result<Arc<Self>, ZeroCopyRefusal> {
        ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        if !valid_size(size) { return Err(ZeroCopyRefusal::Size); }
        if crate::host::late() { return Err(ZeroCopyRefusal::AsyncSubmission); }
        let host = crate::host::host().ok_or(ZeroCopyRefusal::NoHost)?;
        let buffer = Self::new_on(&host.device, size)?;
        CREATED.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(buffer))
    }

    fn new_on(device: &ID3D12Device, size: u64) -> Result<Self, ZeroCopyRefusal> {
        if !valid_size(size) { return Err(ZeroCopyRefusal::Size); }
        let reservation = Reservation::try_new(&LIVE, size, MAX_LIVE).ok_or(ZeroCopyRefusal::Budget)?;
        // SAFETY: anonymous committed section of a bounded size; no existing
        // allocation or protection is modified. The handle is owned below.
        let handle = unsafe {
            mem::CreateFileMappingW(windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0,
                size as u32, std::ptr::null())
        };
        if handle.is_null() { return Err(ZeroCopyRefusal::CreateSection); }
        let mut mapping = Mapping { handle: handle as usize, at: 0, _reservation: reservation };
        // SAFETY: view of our own live section, exactly its size.
        let view = unsafe { mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, size as usize) };
        if view.Value.is_null() { return Err(ZeroCopyRefusal::MapSection); }
        mapping.at = view.Value as usize;
        let heap = open(device, From::Section(mapping.handle)).map_err(|_| ZeroCopyRefusal::OpenHeap)?;
        let buffer = place(device, &heap, 0, size).map_err(|_| ZeroCopyRefusal::PlaceBuffer)?;
        Ok(Self { buffer, heap, mapping, size, claimed: AtomicBool::new(false) })
    }

    /// Address of the owned CPU view. Dereferencing this raw pointer requires
    /// the caller to keep the owner alive and exclude conflicting GPU/CPU use.
    pub fn cpu_address(&self) -> *mut u8 { self.mapping.at as *mut u8 }
    pub fn size(&self) -> u64 { self.size }

    /// Attach this allocation to an existing registered buffer, before its
    /// first host lookup. A refusal leaves the normal copy path available.
    ///
    /// # Safety
    /// The caller owns the resource registration and must ensure that its
    /// only backing is this allocation, that no loose/exact/other aliases or
    /// cached views refer to these bytes, and that it is never remapped,
    /// freed or protected externally. CPU access and GPU accesses must be
    /// ordered by the caller's fences; no unsynchronized access or reuse.
    /// All GPU work and external references must finish before releasing
    /// ownership. The renderer retains an Arc while a Shadow is alive.
    pub unsafe fn bind_registered(self: &Arc<Self>, resource: usize) -> bool {
        // SAFETY: the public caller supplies the ownership and fence contract.
        let bound = !crate::host::late() && unsafe { crate::shadow::bind_owned_zero_copy(resource, self) };
        if bound { BOUND.fetch_add(1, Ordering::Relaxed); }
        else { BIND_REFUSED.fetch_add(1, Ordering::Relaxed); }
        bound
    }

    // A mapping is never rebound to another resource, including after detach.
    pub(crate) fn claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn placed(&self) -> Placed {
        // SAFETY: a live D3D12 buffer on the same renderer device.
        let gpu = unsafe { self.buffer.GetGPUVirtualAddress() };
        Placed { buffer: self.buffer.clone(), heap: self.heap.clone(), gpu, bias: 0 }
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn report(elapsed_ms: u64, frame: u64) {
    tracing::info!(target: "victory_memory::selective_zero_copy", schema = 1u64, elapsed_ms, frame,
        allocation_attempts_total = ATTEMPTS.load(Ordering::Relaxed),
        allocations_total = CREATED.load(Ordering::Relaxed),
        bindings_total = BOUND.load(Ordering::Relaxed),
        binding_refusals_total = BIND_REFUSED.load(Ordering::Relaxed),
        live_owned_bytes = LIVE.load(Ordering::Relaxed),
        "shadow.selective_zero_copy.summary");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_zero_copy_size_is_bounded_and_aligned() {
        assert!(valid_size(K64 as u64));
        assert!(valid_size(MAX_BUFFER));
        for size in [0, 1, K64 as u64 - 1, MAX_BUFFER + K64 as u64, u64::MAX] {
            assert!(!valid_size(size));
        }
    }

    #[test]
    fn selective_zero_copy_budget_is_released_and_never_wraps() {
        let live = AtomicU64::new(0);
        let a = Reservation::try_new(&live, 64, 128).unwrap();
        let b = Reservation::try_new(&live, 64, 128).unwrap();
        assert!(Reservation::try_new(&live, 1, 128).is_none());
        assert!(Reservation::try_new(&live, u64::MAX, u64::MAX).is_none());
        drop(a);
        let c = Reservation::try_new(&live, 64, 128).unwrap();
        drop(b);
        drop(c);
        assert_eq!(live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn selective_zero_copy_warp_shared_bytes_and_single_claim() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = super::super::tests::warp() else {
            eprintln!("selective zero-copy: WARP unavailable; device test not exercised");
            return;
        };
        let owned = SelectiveZeroCopyBuffer::new_on(&device, K64 as u64).unwrap();
        let mut rig = super::super::Rig::new(&device).unwrap();
        let src = owned.cpu_address();
        // SAFETY: test owns the section; Rig's fetch and store wait for
        // their GPU work before returning, so no accesses overlap.
        unsafe { std::ptr::write_bytes(src, 0x39, K64); }
        let got = rig.fetch(&owned.buffer, 0, K64).unwrap();
        assert!(got.iter().all(|&b| b == 0x39));
        rig.store(&owned.buffer, 16, &[0xa5; 64]).unwrap();
        // SAFETY: the GPU store has completed and the view is still owned.
        assert!(unsafe { std::slice::from_raw_parts(src.add(16), 64) }.iter().all(|&b| b == 0xa5));
        assert!(owned.claim());
        assert!(!owned.claim());
    }
}
