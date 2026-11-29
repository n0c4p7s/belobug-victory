//! Memory `allocate_upload` (`list.rs`) hands out: the title's CPU writes
//! it and its shaders read it at the same address (the structure builder's
//! instance descriptions lie there).
//!
//! The console's GPU addresses have 40 bits, and a translated shader that
//! reads by address has no more (`victory_shader`'s `Lower::memory`): memory
//! from the process heap lies above 2^40 and was read at another address, as
//! zeros. So this memory is taken in blocks of 64 KiB out of arenas in
//! [4 GiB, 2^37), as upstream VIctory 0f637570 and 6d021fe3 place it (there
//! an allocation of its own each). An arena is a title buffer to the host
//! copies ([`crate::shadow`]) and lives as long as the process: the directory
//! of memory by address ([`crate::memory`]) keeps the copy it found at an
//! address for good, so the same addresses must stay the same copy.
//! `VICTORY_UPLOAD_LOW=0`: from the process heap, as before.

use std::sync::{Arc, Mutex, OnceLock};
use crate::inplace::selective::{SelectiveZeroCopyBuffer, UPLOAD_ARENA};

/// What blocks are cut on: a page of the directory of memory by address.
const BLOCK: usize = 64 << 10;
/// An arena's size, if one request does not need more.
const ARENA: usize = 4 << 20;

struct Arena {
    at: usize,
    /// Per block whether it is handed out.
    taken: Vec<bool>,
    // The address directory retains its binding for the process lifetime.
    // Keep the section mapped even if a Shadow is ever detached.
    _owner: Option<Arc<SelectiveZeroCopyBuffer>>,
}

static ARENAS: Mutex<Vec<Arena>> = Mutex::new(Vec::new());
// Serialize only creation, not allocations from existing arenas. Do not
// hold ARENAS while admitting a section: Memory::named_in_upload takes it
// with the memory-directory mutex already held.
static NEW_ARENA: Mutex<()> = Mutex::new(());

/// Upload memory of one request, zeroed, given back when dropped.
pub(crate) struct Upload(Kind);

enum Kind {
    /// Address, bytes.
    Low(usize, usize),
    // The last recording/submission lease returns these blocks. The arena
    // itself stays mapped for the process lifetime, as before.
    Owned(Arc<OwnedUpload>),
    Heap(Vec<u8>),
}

struct OwnedUpload {
    at: usize,
    len: usize,
}

impl Drop for OwnedUpload {
    fn drop(&mut self) { give_back(self.at, self.len); }
}

fn low() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_LOW").is_none_or(|v| v != "0"))
}

/// Experimental CPU-written/GPU-read upload producer only.
/// Off by default. In particular, this does not turn the relay off.
pub(crate) fn selective_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SELECTIVE_ZERO_COPY_UPLOAD").is_some_and(|v| v == "1"))
}

/// Additional opt-in for controlled relay-2 workloads. No implicit changes
/// to the submission mode, and no opt-in for arbitrary owned buffers.
pub(crate) fn selective_async_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SELECTIVE_ZERO_COPY_ASYNC").is_some_and(|v| v == "1"))
}

/// The first place of `n` free blocks side by side.
fn gap(taken: &[bool], n: usize) -> Option<usize> {
    let mut free = 0;
    for (i, &t) in taken.iter().enumerate() {
        free = if t { 0 } else { free + 1 };
        if free == n {
            return Some(i + 1 - n);
        }
    }
    None
}

/// Fresh zeroed memory in [4 GiB, 2^37) (where the directory of memory by
/// address reaches, `MEMORY_PAGES`), write-watched as the title's own
/// pools are (copies then take only written pages).
pub(crate) fn reserve(len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_READWRITE, VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 32) as *mut _,
        HighestEndingAddress: ((1usize << 37) - 1) as *mut _,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh allocation; the parameter points at `requirements`,
    // which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    (at != 0).then_some(at)
}

/// Called with ARENAS held. The list owns these blocks until its existing
/// reset/retirement path drops Upload; neither reuse nor zeroing changes.
fn take(arenas: &mut [Arena], len: usize, n: usize) -> Option<Upload> {
    let (arena, first) = arenas.iter_mut().find_map(|arena| {
        let first = gap(&arena.taken, n)?;
        Some((arena, first))
    })?;
    arena.taken[first..first + n].fill(true);
    let at = arena.at + first * BLOCK;
    // SAFETY: the blocks are the arena's and nobody else's now.
    unsafe { std::ptr::write_bytes(at as *mut u8, 0, len) };
    let kind = if arena._owner.is_some() {
        Kind::Owned(Arc::new(OwnedUpload { at, len }))
    } else {
        Kind::Low(at, len)
    };
    Some(Upload(kind))
}

fn new_arena(blocks: usize) -> Option<Arena> {
    let bytes = blocks.checked_mul(BLOCK)?;
    // Only standard-sized, fresh arenas. No conversion of a published
    // address, no arbitrary alias, no change to the title's own allocator.
    if selective_enabled() && bytes as u64 == UPLOAD_ARENA {
        match SelectiveZeroCopyBuffer::try_new_upload_arena(bytes as u64) {
            Ok(owner) if owner.admit_upload_arena() => {
                let at = owner.cpu_address() as usize;
                tracing::info!(at = format_args!("{at:#x}"), bytes, "selective zero-copy upload arena bound");
                return Some(Arena { at, taken: vec![false; blocks], _owner: Some(owner) });
            }
            Ok(_) => {
                #[cfg(test)]
                eprintln!("zero-copy: allocation succeeded, admission refused; ordinary upload arena");
                tracing::info!(bytes, "selective zero-copy upload admission refused; ordinary upload arena");
            }
            Err(reason) => {
                #[cfg(test)]
                eprintln!("zero-copy: allocation refused: {reason:?}; ordinary upload arena");
                tracing::info!(?reason, bytes, "selective zero-copy upload allocation refused; ordinary upload arena");
            }
        }
    }
    let at = reserve(bytes)?;
    crate::shadow::register(at, at as u64, bytes as u64);
    tracing::info!(at = format_args!("{at:#x}"), bytes, "memory for lists' uploads, where shaders reach it by address");
    Some(Arena { at, taken: vec![false; blocks], _owner: None })
}

impl Upload {
    pub(crate) fn new(len: usize) -> Option<Upload> {
        if !low() {
            return Some(Upload(Kind::Heap(vec![0; len])));
        }
        let n = len.max(1).div_ceil(BLOCK);
        // Preserve the original lock order and fast path with the feature off.
        if !selective_enabled() {
            let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(upload) = take(&mut arenas, len, n) { return Some(upload); }
            arenas.push(new_arena(n.max(ARENA / BLOCK))?);
            return take(&mut arenas, len, n);
        }
        {
            let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(upload) = take(&mut arenas, len, n) { return Some(upload); }
        }
        let _creating = NEW_ARENA.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(upload) = take(&mut arenas, len, n) { return Some(upload); }
        }
        // No ARENAS lock here: admission takes MEMORY, then the shadow maps.
        let arena = new_arena(n.max(ARENA / BLOCK))?;
        let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
        arenas.push(arena);
        take(&mut arenas, len, n)
    }

    pub(crate) fn start(&mut self) -> *mut u8 {
        match &mut self.0 {
            Kind::Low(at, _) => *at as *mut u8,
            Kind::Owned(lease) => lease.at as *mut u8,
            Kind::Heap(block) => block.as_mut_ptr(),
        }
    }

    /// Another lifetime-only reference to a shared upload range. Ordinary
    /// copied uploads retain their existing, single-owner path. The caller
    /// must not write through a retained reference while work may read it.
    pub(crate) fn retain_owned(&self) -> Option<Self> {
        match &self.0 {
            Kind::Owned(lease) => Some(Upload(Kind::Owned(lease.clone()))),
            _ => None,
        }
    }

    pub(crate) fn is_owned(&self) -> bool { matches!(&self.0, Kind::Owned(_)) }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Kind::Low(at, len) = &self.0 { give_back(*at, *len); }
        // Kind::Owned returns its range only when the last Arc drops.
    }
}

fn give_back(at: usize, len: usize) {
    let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(arena) = arenas.iter_mut().find(|a| (a.at..a.at + a.taken.len() * BLOCK).contains(&at)) {
        let first = (at - arena.at) / BLOCK;
        arena.taken[first..first + len.max(1).div_ceil(BLOCK)].fill(false);
    }
}

/// The block handed out that holds `address`: its start and bytes (whole
/// [`BLOCK`]s).
pub(crate) fn block(address: usize) -> Option<(usize, usize)> {
    let arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let arena = arenas.iter().find(|a| (a.at..a.at + a.taken.len() * BLOCK).contains(&address))?;
    let first = (address - arena.at) / BLOCK;
    let n = arena.taken[first..].iter().take_while(|t| **t).count();
    (n > 0).then_some((arena.at + first * BLOCK, n * BLOCK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_lie_below_40_bits_and_are_used_again_zeroed() {
        let mut a = Upload::new(100).unwrap();
        let mut b = Upload::new(BLOCK + 1).unwrap();
        let (pa, pb) = (a.start(), b.start());
        assert!((pa as usize) >= 1 << 32 && (pb as usize) + 2 * BLOCK <= 1 << 40);
        assert!((pa as usize).is_multiple_of(BLOCK) && pa != pb);
        // SAFETY: 100 bytes were handed out.
        unsafe { pa.write_bytes(0xab, 100) };
        drop(a);
        // The lowest free place (another test may have taken it meanwhile;
        // zeroed either way).
        let mut c = Upload::new(100).unwrap();
        // SAFETY: as above.
        assert!(unsafe { std::slice::from_raw_parts(c.start(), 100) }.iter().all(|&x| x == 0));
        // More than an arena.
        let mut d = Upload::new(ARENA + 1).unwrap();
        // SAFETY: the bytes were handed out.
        unsafe { d.start().add(ARENA).write(1) };
        drop(b);
    }

    #[test]
    fn a_gap_is_blocks_side_by_side() {
        assert_eq!(gap(&[true, false, true, false, false, true], 1), Some(1));
        assert_eq!(gap(&[true, false, true, false, false, true], 2), Some(3));
        assert_eq!(gap(&[true, false, true, false, false, true], 3), None);
    }
}
