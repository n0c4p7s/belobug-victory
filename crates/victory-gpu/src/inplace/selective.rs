//! Opt-in zero-copy buffers for explicitly owned, synchronized workloads.
//! Never open an arbitrary title address or infer ownership from a lookup.
use super::{K64, Placed, From, open, place, mem};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Resource, ID3D12Heap};

const MAX_BUFFER: u64 = 16 << 20;
const MAX_LIVE: u64 = 128 << 20;
// Match the ordinary upload arena and the loose-window grid. Keep a whole
// arena inside one window; a request for a larger arena stays copied.
pub(crate) const UPLOAD_ARENA: u64 = 4 << 20;
const UPLOAD_LOW: u64 = 1 << 32;
const UPLOAD_HIGH: u64 = 1 << 37;

fn valid_upload_range(start: u64, size: u64) -> bool {
    size == UPLOAD_ARENA && start >= UPLOAD_LOW && start.is_multiple_of(UPLOAD_ARENA)
        && start.checked_add(size).is_some_and(|end| end <= UPLOAD_HIGH)
}
/// The generic public binding remains synchronous. Only the specific
/// upload producer has leases carried through relay retirement.
pub(crate) fn upload_mode_allowed() -> bool {
    !crate::host::late() || upload_async_allowed(crate::upload::selective_async_enabled(),
        crate::host::late_free_present(), crate::host::relay_exact(), crate::queue::cuts())
}

fn upload_async_allowed(opt_in: bool, late_present: bool, relay_two: bool, cuts: bool) -> bool {
    opt_in && late_present && relay_two && cuts
}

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
    upload_arena: bool,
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
        Self::try_new_kind(size, false)
    }

    /// Only the ordinary, renderer-owned, process-lifetime upload arena.
    /// Never substitute this for the title's general allocator.
    pub(crate) fn try_new_upload_arena(size: u64) -> Result<Arc<Self>, ZeroCopyRefusal> {
        Self::try_new_kind(size, true)
    }

    fn try_new_kind(size: u64, upload_arena: bool) -> Result<Arc<Self>, ZeroCopyRefusal> {
        ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        if !valid_size(size) || (upload_arena && size != UPLOAD_ARENA) { return Err(ZeroCopyRefusal::Size); }
        let allowed = if upload_arena { upload_mode_allowed() } else { !crate::host::late() };
        if !allowed { return Err(ZeroCopyRefusal::AsyncSubmission); }
        let host = crate::host::host().ok_or(ZeroCopyRefusal::NoHost)?;
        let buffer = Self::new_on(&host.device, size, upload_arena)?;
        CREATED.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(buffer))
    }

    fn new_on(device: &ID3D12Device, size: u64, upload_arena: bool) -> Result<Self, ZeroCopyRefusal> {
        if !valid_size(size) || (upload_arena && size != UPLOAD_ARENA) { return Err(ZeroCopyRefusal::Size); }
        let reservation = Reservation::try_new(&LIVE, size, MAX_LIVE).ok_or(ZeroCopyRefusal::Budget)?;
        // SAFETY: anonymous committed section of a bounded size; no existing
        // allocation or protection is modified. The handle is owned below.
        let handle = unsafe {
            mem::CreateFileMappingW(windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0,
                size as u32, std::ptr::null())
        };
        if handle.is_null() {
            #[cfg(test)]
            if upload_arena { eprintln!("zero-copy: CreateFileMappingW: {}", std::io::Error::last_os_error()); }
            return Err(ZeroCopyRefusal::CreateSection);
        }
        let mut mapping = Mapping { handle: handle as usize, at: 0, _reservation: reservation };
        // SAFETY: view of our own live section, exactly its size. For an
        // upload arena the shader address directory also constrains the CPU
        // address. Never publish an unconstrained mapping as upload memory.
        let view = if upload_arena {
            let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: UPLOAD_LOW as usize as *mut _,
                HighestEndingAddress: (UPLOAD_HIGH - 1) as usize as *mut _,
                Alignment: UPLOAD_ARENA as usize,
            };
            let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
            parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
            // Reserve exactly one aligned placeholder first. Address
            // requirements are used only for VirtualAlloc2, not for the
            // subsequent replacement of that placeholder by the section.
            let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
            // SAFETY: reserve fresh address space, without committing pages.
            let base = unsafe {
                mem::VirtualAlloc2(process, std::ptr::null_mut(), size as usize,
                    mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS,
                    &mut parameter, 1)
            };
            if base.is_null() {
                #[cfg(test)]
                eprintln!("zero-copy: VirtualAlloc2 placeholder: {}", std::io::Error::last_os_error());
                return Err(ZeroCopyRefusal::MapSection);
            }
            // SAFETY: only release our own, still unmodified placeholder.
            let release_placeholder = || {
                if unsafe { mem::VirtualFree(base, 0, mem::MEM_RELEASE) } == 0 {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "zero-copy placeholder release failed");
                }
            };
            if !valid_upload_range(base as u64, size) {
                release_placeholder();
                return Err(ZeroCopyRefusal::MapSection);
            }
            // SAFETY: replace exactly the placeholder just reserved; no
            // extended address parameters are supplied with an explicit base.
            let view = unsafe {
                mem::MapViewOfFile3(handle, process, base.cast_const(), 0, size as usize,
                    mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0)
            };
            if view.Value.is_null() {
                // Capture the failure before cleanup changes GetLastError.
                #[cfg(test)]
                eprintln!("zero-copy: MapViewOfFile3 placeholder replacement: {}", std::io::Error::last_os_error());
                release_placeholder();
                return Err(ZeroCopyRefusal::MapSection);
            }
            // Replacement consumes the placeholder; Mapping owns the view
            // from here on and unmaps it normally, without preserving it.
            view
        } else {
            unsafe { mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, size as usize) }
        };
        if view.Value.is_null() {
            #[cfg(test)]
            if upload_arena { eprintln!("zero-copy: MapViewOfFile3: {}", std::io::Error::last_os_error()); }
            return Err(ZeroCopyRefusal::MapSection);
        }
        mapping.at = view.Value as usize;
        if upload_arena && !valid_upload_range(mapping.at as u64, size) {
            #[cfg(test)]
            eprintln!("zero-copy: mapped range rejected: start={:#x}, size={:#x}", mapping.at, size);
            return Err(ZeroCopyRefusal::MapSection);
        }
        #[cfg(test)]
        if upload_arena { eprintln!("zero-copy: mapped start={:#x}, size={:#x}", mapping.at, size); }
        let heap = open(device, From::Section(mapping.handle)).map_err(|_error| {
            #[cfg(test)]
            if upload_arena { eprintln!("zero-copy: OpenExistingHeapFromFileMapping: {:?} ({})", _error.code(), _error); }
            ZeroCopyRefusal::OpenHeap
        })?;
        let buffer = place(device, &heap, 0, size).map_err(|_error| {
            #[cfg(test)]
            if upload_arena { eprintln!("zero-copy: CreatePlacedResource: {:?} ({})", _error.code(), _error); }
            ZeroCopyRefusal::PlaceBuffer
        })?;
        Ok(Self { buffer, heap, mapping, size, claimed: AtomicBool::new(false), upload_arena })
    }

    /// Address of the owned CPU view. Dereferencing this raw pointer requires
    /// the caller to keep the owner alive and exclude conflicting GPU/CPU use.
    pub fn cpu_address(&self) -> *mut u8 { self.mapping.at as *mut u8 }
    pub fn size(&self) -> u64 { self.size }
    pub(crate) fn is_upload_arena(&self) -> bool { self.upload_arena }

    /// The upload producer has not published this pointer yet. Admission
    /// checks cached directory entries and creates the canonical binding
    /// under the registry lock. The producer keeps the mapping forever.
    pub(crate) fn admit_upload_arena(self: &Arc<Self>) -> bool {
        let bound = self.upload_arena && upload_mode_allowed()
            && crate::memory::admit_upload_arena(self);
        note_binding(bound);
        bound
    }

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
        note_binding(bound);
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

fn note_binding(bound: bool) {
    if bound { BOUND.fetch_add(1, Ordering::Relaxed); }
    else { BIND_REFUSED.fetch_add(1, Ordering::Relaxed); }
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
    fn selective_zero_copy_async_requires_all_mode_conditions() {
        for bits in 0u32..16 {
            assert_eq!(upload_async_allowed(bits & 1 != 0, bits & 2 != 0,
                bits & 4 != 0, bits & 8 != 0), bits == 15);
        }
    }

    #[test]
    fn selective_zero_copy_upload_address_bounds_and_alignment() {
        assert!(valid_upload_range(UPLOAD_LOW, UPLOAD_ARENA));
        assert!(valid_upload_range(UPLOAD_HIGH - UPLOAD_ARENA, UPLOAD_ARENA));
        assert!(!valid_upload_range(UPLOAD_LOW - UPLOAD_ARENA, UPLOAD_ARENA));
        assert!(!valid_upload_range(UPLOAD_LOW + K64 as u64, UPLOAD_ARENA));
        assert!(!valid_upload_range(UPLOAD_HIGH, UPLOAD_ARENA));
        assert!(!valid_upload_range(UPLOAD_LOW, 2 * UPLOAD_ARENA));
        assert!(!valid_upload_range(u64::MAX - UPLOAD_ARENA + 1, UPLOAD_ARENA));
    }

    /// Exercise the actual Upload producer, canonical lookup and GPU read.
    /// Must run in its own process, with the opt-in switch and no late work.
    #[test]
    #[ignore = "requires VICTORY_SELECTIVE_ZERO_COPY_UPLOAD=1 and synchronous submission in its own process"]
    fn selective_zero_copy_upload_producer_reads_and_reuses_the_same_backing() {
        assert!(crate::upload::selective_enabled());
        assert!(!crate::host::late());
        let host = crate::host::host().expect("a D3D12 device is required");
        let mut upload = crate::upload::Upload::new(K64).expect("upload allocation");
        let at = upload.start();
        let shadow = crate::shadow::find(at as u64, K64 as u64).expect("registered upload");
        assert!(shadow.owned_upload(), "driver or admission refused direct backing; see fallback log");
        assert!(valid_upload_range(shadow.span().0, shadow.span().1));
        assert!(shadow.nothing_new(at as usize, K64));
        // SAFETY: owned upload range; no GPU work is in flight.
        unsafe { at.write_bytes(0x59, K64); }
        assert_eq!(shadow.update(at as usize, K64), 0);
        let mut rig = super::super::Rig::new(&host.device).unwrap();
        assert!(rig.fetch(&shadow.buffer, shadow.offset(at as u64), K64).unwrap().iter().all(|&b| b == 0x59));
        // Rig::fetch has waited for the GPU. Reusing the arena must not
        // change its canonical shadow or expose bytes of the last request.
        drop(upload);
        let mut again = crate::upload::Upload::new(K64).unwrap();
        assert_eq!(again.start(), at);
        let same = crate::shadow::find(at as u64, K64 as u64).unwrap();
        assert!(Arc::ptr_eq(&shadow, &same));
        assert!(rig.fetch(&same.buffer, same.offset(at as u64), K64).unwrap().iter().all(|&b| b == 0));
        eprintln!("selective zero-copy upload producer: direct GPU read and reuse verified");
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
        let owned = SelectiveZeroCopyBuffer::new_on(&device, K64 as u64, false).unwrap();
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
