//! Diagnostic identity of a registered section lifetime and a byte range in it.
//! No OS physical-frame numbers, allocation ownership, content versions,
//! residency, lifetime leases or permission to omit copies/fences are implied.
//! All index mutations use the existing VIEWS lock; no additional lock.
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub(crate) const MAX_RESOURCES: usize = 512;
const MAX_SEGMENTS: usize = 64;
type Mappings = BTreeMap<usize, (usize, usize, u64)>;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PHYSICAL_IDENTITY").is_some_and(|v| v == "1"))
}

/// A point-in-time answer about notified mappings, not a binding or lease.
/// Even an equal backing identity does not establish synchronization or
/// equivalent data. A later mapping event can invalidate this observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalIdentitySnapshot {
    pub allocation_id: u64,
    pub offset: u64,
    pub length: u64,
    pub mapping_revision: u64,
}

#[derive(Clone, Copy)]
struct Allocation {
    id: u64,
    bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    Known(PhysicalIdentitySnapshot),
    Unknown,
    NonContiguous,
    Limit,
}

/// Sidecar metadata, not a second map of address ranges. A view stamp is
/// associated with the section lifetime at the notification, not its raw
/// handle. Reusing a handle cannot revive stamps for the old section.
pub(super) struct IdentityIndex {
    sections: BTreeMap<usize, Allocation>,
    stamps: BTreeMap<usize, u64>,
    next_id: u64,
    revision: u64,
}

impl IdentityIndex {
    pub(super) const fn new() -> Self {
        Self { sections: BTreeMap::new(), stamps: BTreeMap::new(), next_id: 1, revision: 0 }
    }

    fn changed(&mut self) {
        self.revision = self.revision.checked_add(1).expect("physical identity revision exhausted");
    }

    pub(super) fn section_open(&mut self, handle: usize, bytes: u64) {
        self.changed();
        self.sections.remove(&handle);
        if handle == 0 || bytes == 0 { return; }
        let id = self.next_id;
        self.next_id = id.checked_add(1).expect("physical identity exhausted");
        self.sections.insert(handle, Allocation { id, bytes });
    }

    pub(super) fn section_close(&mut self, handle: usize) {
        self.changed();
        self.sections.remove(&handle);
        // Existing stamps, if any, are now unresolvable. They are removed
        // at the actual view removal or replaced by a new notification.
    }

    pub(super) fn mapped(&mut self, at: usize, len: usize, handle: usize, offset: u64) {
        self.changed();
        self.stamps.remove(&at);
        if len == 0 || at.checked_add(len).is_none() { return; }
        if let Some(section) = self.sections.get(&handle)
            && offset.checked_add(len as u64).is_some_and(|end| end <= section.bytes)
        {
            self.stamps.insert(at, section.id);
        }
    }

    pub(super) fn unmapped(&mut self, base: usize) {
        self.changed();
        self.stamps.remove(&base);
    }

    fn resolve(&self, views: &Mappings, at: usize, len: usize) -> Resolution {
        let Some(end) = at.checked_add(len).filter(|&end| end > at) else {
            return Resolution::Unknown;
        };
        let mut cursor = at;
        let mut first: Option<PhysicalIdentitySnapshot> = None;
        for _ in 0..MAX_SEGMENTS {
            let Some((&base, &(bytes, handle, offset))) = views.range(..=cursor).next_back() else {
                return Resolution::Unknown;
            };
            let Some(stop) = base.checked_add(bytes).filter(|&stop| stop > cursor) else {
                return Resolution::Unknown;
            };
            // VIEWS is supposed to be disjoint; reject ambiguous neighbors
            // rather than infer identity from overlapping notifications.
            if views.range(..base).next_back().is_some_and(|(&prev, &(n, _, _))| {
                prev.checked_add(n).is_none_or(|stop| stop > base)
            }) || views.range((std::ops::Bound::Excluded(base), std::ops::Bound::Unbounded))
                .next().is_some_and(|(&next, _)| next < stop)
            {
                return Resolution::Unknown;
            }
            let Some(section) = self.sections.get(&handle) else { return Resolution::Unknown; };
            if self.stamps.get(&base) != Some(&section.id)
                || offset.checked_add(bytes as u64).is_none_or(|n| n > section.bytes)
            {
                return Resolution::Unknown;
            }
            let Some(physical) = offset.checked_add((cursor - base) as u64) else {
                return Resolution::Unknown;
            };
            if let Some(found) = first {
                if found.allocation_id != section.id
                    || found.offset.checked_add((cursor - at) as u64) != Some(physical)
                {
                    return Resolution::NonContiguous;
                }
            } else {
                first = Some(PhysicalIdentitySnapshot {
                    allocation_id: section.id, offset: physical, length: len as u64,
                    mapping_revision: self.revision,
                });
            }
            cursor = stop.min(end);
            if cursor == end { return Resolution::Known(first.unwrap()); }
        }
        Resolution::Limit
    }
}

/// Read-only query of one fully covered, contiguous registered section run.
/// None also includes private/unknown memory, gaps, non-contiguous ranges,
/// disabled diagnostics and the segment cap. No live ownership is returned.
pub fn physical_identity_for_range(at: u64, len: u64) -> Option<PhysicalIdentitySnapshot> {
    if !enabled() { return None; }
    let (at, len) = (usize::try_from(at).ok()?, usize::try_from(len).ok()?);
    let v = super::views();
    match v.identity.resolve(&v.views, at, len) {
        Resolution::Known(result) => Some(result),
        _ => None,
    }
}

/// Virtual registration lifetime, not a native D3D12 resource reference.
#[derive(Clone, Copy)]
pub(crate) struct ResourceSample {
    pub registration: (u64, u64), // id, binding generation
    pub start: u64,
    pub length: u64,
    pub bound: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Summary {
    known: u64,
    bound_known: u64,
    exact_repeat: u64,
    logical: u64,
    virtual_union: u64,
    backing_union: u64,
}

/// Half-open union by identity. Callers supply nonempty checked ranges.
fn union(mut spans: Vec<(u64, u64, u64)>) -> u64 {
    spans.sort_unstable();
    let mut group = None;
    let (mut stop, mut bytes) = (0u64, 0u64);
    for (id, from, to) in spans {
        if group != Some(id) { group = Some(id); stop = 0; }
        bytes = bytes.saturating_add(to.saturating_sub(from.max(stop)));
        stop = stop.max(to);
    }
    bytes
}

fn summarize(mut known: Vec<(ResourceSample, PhysicalIdentitySnapshot)>) -> Summary {
    known.sort_unstable_by_key(|(r, b)| (b.allocation_id, b.offset, b.length, r.registration));
    let mut s = Summary { known: known.len() as u64, ..Default::default() };
    let mut last = None;
    let mut virtual_spans = Vec::with_capacity(known.len());
    let mut backing_spans = Vec::with_capacity(known.len());
    for (r, b) in known {
        let key = (b.allocation_id, b.offset, b.length);
        if last == Some(key) { s.exact_repeat += 1; }
        last = Some(key);
        s.bound_known += u64::from(r.bound);
        s.logical = s.logical.saturating_add(b.length);
        virtual_spans.push((0, r.start, r.start + b.length));
        backing_spans.push((b.allocation_id, b.offset, b.offset + b.length));
    }
    s.virtual_union = union(virtual_spans);
    s.backing_union = union(backing_spans);
    s
}

/// Bounded prefix of the registered buffer registry, not a resource census
/// of the whole title. No nested BUFFERS/VIEWS locks. The registration epoch
/// is checked again after the map observation. Maps are notified in pieces;
/// an intermediate map/unmap can still be observed. No resource is modified.
pub(crate) fn report(sample: u64, elapsed_ms: u64, frame: u64) {
    if !enabled() { return; }
    let started = std::time::Instant::now();
    let (inputs, registered, registry_revision) = crate::shadow::physical_identity_inputs(MAX_RESOURCES);
    let sampled = inputs.len();
    let (mut unknown, mut discontinuous, mut limited) = (0u64, 0u64, 0u64);
    let mut known = Vec::with_capacity(sampled);
    let (mapping_revision, sections, stamped_views) = {
        let v = super::views();
        for input in inputs {
            let result = match (usize::try_from(input.start), usize::try_from(input.length)) {
                (Ok(at), Ok(len)) => v.identity.resolve(&v.views, at, len),
                _ => Resolution::Unknown,
            };
            match result {
                Resolution::Known(backing) => known.push((input, backing)),
                Resolution::Unknown => unknown += 1,
                Resolution::NonContiguous => discontinuous += 1,
                Resolution::Limit => limited += 1,
            }
        }
        (v.identity.revision, v.identity.sections.len(), v.identity.stamps.len())
    };
    if !crate::shadow::physical_identity_registry_unchanged(registry_revision) {
        tracing::info!(schema = 1u64, sample, elapsed_ms, frame, "memory.accounting.physical_identity_unavailable");
        return;
    }
    let s = summarize(known);
    tracing::info!(schema = 1u64, sample, elapsed_ms, frame, mapping_revision,
        registered_buffers = registered as u64, sampled_buffers = sampled as u64,
        omitted_buffers = registered.saturating_sub(sampled) as u64,
        live_section_identities = sections as u64, stamped_views = stamped_views as u64,
        known_buffers = s.known, bound_known_buffers = s.bound_known,
        unknown_buffers = unknown, noncontiguous_prefix_buffers = discontinuous,
        segment_limit_buffers = limited, exact_backing_repeats = s.exact_repeat,
        known_logical_bytes = s.logical, known_virtual_union_bytes = s.virtual_union,
        known_backing_union_bytes = s.backing_union,
        virtual_overlap_bytes = s.logical.saturating_sub(s.virtual_union),
        physical_alias_excess_bytes = s.virtual_union.saturating_sub(s.backing_union),
        census_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
        "memory.accounting.physical_identity");
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: usize = 65536;

    fn put(index: &mut IdentityIndex, views: &mut Mappings, at: usize, len: usize, section: usize, offset: u64) {
        index.mapped(at, len, section, offset);
        views.insert(at, (len, section, offset));
    }
    fn known(index: &IdentityIndex, views: &Mappings, at: usize, len: usize) -> PhysicalIdentitySnapshot {
        match index.resolve(views, at, len) { Resolution::Known(k) => k, other => panic!("expected known: {other:?}") }
    }

    #[test]
    fn physical_identity_aliases_offsets_and_handle_reuse() {
        let (mut i, mut v) = (IdentityIndex::new(), Mappings::new());
        i.section_open(7, (3 * P) as u64);
        put(&mut i, &mut v, P, 2 * P, 7, 0);
        put(&mut i, &mut v, 4 * P, P, 7, P as u64);
        let a = known(&i, &v, 2 * P + 11, 16);
        let b = known(&i, &v, 4 * P + 11, 16);
        assert_eq!(a, b);
        assert_eq!(a.offset, P as u64 + 11);
        i.section_close(7);
        assert_eq!(i.resolve(&v, 4 * P, P), Resolution::Unknown);
        i.section_open(7, (3 * P) as u64);
        assert_eq!(i.resolve(&v, 4 * P, P), Resolution::Unknown);
        put(&mut i, &mut v, 4 * P, P, 7, P as u64);
        let new = known(&i, &v, 4 * P + 11, 16);
        assert_ne!(a.allocation_id, new.allocation_id);
        assert!(new.mapping_revision > a.mapping_revision);
        assert_eq!(i.resolve(&v, 2 * P, P), Resolution::Unknown);
    }

    #[test]
    fn physical_identity_split_holes_and_invalid_ranges() {
        let (mut i, mut v) = (IdentityIndex::new(), Mappings::new());
        i.section_open(1, (4 * P) as u64);
        put(&mut i, &mut v, P, P, 1, 0);
        put(&mut i, &mut v, 2 * P, P, 1, P as u64);
        let before = known(&i, &v, P + 7, P);
        assert_eq!(before.offset, 7);
        i.unmapped(2 * P); v.remove(&(2 * P));
        assert_eq!(i.resolve(&v, P + 7, P), Resolution::Unknown);
        put(&mut i, &mut v, 2 * P, P, 1, (2 * P) as u64);
        assert_eq!(i.resolve(&v, P + 7, P), Resolution::NonContiguous);
        put(&mut i, &mut v, 2 * P, P, 1, (4 * P) as u64);
        assert_eq!(i.resolve(&v, 2 * P, P), Resolution::Unknown);
        assert_eq!(i.resolve(&v, P, 0), Resolution::Unknown);
        assert_eq!(i.resolve(&v, usize::MAX, 2), Resolution::Unknown);
        put(&mut i, &mut v, P + P / 2, P, 1, 0);
        assert_eq!(i.resolve(&v, P, P), Resolution::Unknown);
    }

    #[test]
    fn physical_identity_segment_cap_and_union() {
        let (mut i, mut v) = (IdentityIndex::new(), Mappings::new());
        i.section_open(1, ((MAX_SEGMENTS + 1) * P) as u64);
        for n in 0..=MAX_SEGMENTS { put(&mut i, &mut v, (n + 1) * P, P, 1, (n * P) as u64); }
        assert_eq!(known(&i, &v, P, MAX_SEGMENTS * P).length, (MAX_SEGMENTS * P) as u64);
        assert_eq!(i.resolve(&v, P, (MAX_SEGMENTS + 1) * P), Resolution::Limit);
        let backing = known(&i, &v, P, P);
        let make = |id, start| (ResourceSample { registration: (id, 1), start, length: P as u64, bound: true }, backing);
        let s = summarize(vec![make(1, P as u64), make(2, (2 * P) as u64), make(3, P as u64)]);
        assert_eq!((s.known, s.bound_known, s.exact_repeat), (3, 3, 2));
        assert_eq!((s.logical, s.virtual_union, s.backing_union), ((3 * P) as u64, (2 * P) as u64, P as u64));
        assert_eq!(union(vec![(1, 0, 10), (1, 4, 20), (2, 0, 10)]), 30);
    }
}
