//! Canonical identities for registered virtual resource lifetimes.
//! Not physical allocation identities: different virtual views may alias.
//! These tokens never authorize skipping a refresh or a fence wait.
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

static NEXT: AtomicU64 = AtomicU64::new(1);

struct Identity {
    id: u64,
    start: u64,
    end: u64,
    // 0 means registration retired; nonzero identifies a binding lifetime.
    generation: AtomicU64,
}

/// Single owner held by the existing registry entry, under its existing lock.
pub(super) struct Registration(Arc<Identity>);

/// A host copy may outlive the registration through a command list.
/// This token does not keep the Shadow, native resource or registry entry alive.
pub(super) struct Binding {
    identity: Arc<Identity>,
    generation: u64,
}

impl Registration {
    pub(super) fn new(start: u64, end: u64) -> Self {
        let id = NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .expect("registration identity exhausted");
        Self(Arc::new(Identity { id, start, end, generation: AtomicU64::new(1) }))
    }

    pub(super) fn bind(&self) -> Binding {
        Binding { identity: self.0.clone(), generation: self.0.generation.load(Ordering::Acquire) }
    }

    /// Point-in-time virtual registration identity, collected under BUFFERS.
    #[cfg(feature = "diagnostics")]
    pub(super) fn identity(&self) -> (u64, u64) {
        (self.0.id, self.0.generation.load(Ordering::Acquire))
    }

    /// Called under the registry write lock, before detaching a host copy.
    pub(super) fn invalidate_binding(&self) {
        self.0.generation.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |v| v.checked_add(1).filter(|_| v != 0)).expect("binding generation exhausted");
    }

    #[cfg(any(feature = "diagnostics", test))]
    pub(super) fn matches(&self, b: &Binding) -> bool {
        Arc::ptr_eq(&self.0, &b.identity) && b.is_current()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.0.generation.store(0, Ordering::Release);
    }
}

#[allow(dead_code)] // Consumed by diagnostics and subsequent dirty-range integration.
impl Binding {
    pub(super) fn id(&self) -> u64 { self.identity.id }
    pub(super) fn generation(&self) -> u64 { self.generation }
    pub(super) fn is_current(&self) -> bool {
        self.generation != 0 && self.identity.generation.load(Ordering::Acquire) == self.generation
    }
    /// Virtual containment only; not proof of physical identity or byte freshness.
    pub(super) fn contains(&self, start: u64, len: u64) -> bool {
        len != 0 && self.is_current() && start >= self.identity.start &&
            start.checked_add(len).is_some_and(|end| end <= self.identity.end)
    }
}

/// Linear union of the existing ordered registered spans. Overlap excess is
/// logical multiplicity beyond the virtual union, not physical duplicate bytes.
#[cfg(any(feature = "diagnostics", test))]
#[derive(Default)]
pub(super) struct Census {
    pub(super) registered: u64,
    pub(super) bound: u64,
    pub(super) invalid: u64,
    pub(super) logical_bytes: u64,
    pub(super) union_bytes: u64,
    end: u64,
}

#[cfg(any(feature = "diagnostics", test))]
impl Census {
    /// Caller supplies entries ordered by start, including identical starts.
    pub(super) fn add(&mut self, start: u64, end: u64, binding: Option<bool>) {
        self.registered += 1;
        if let Some(current) = binding {
            self.bound += 1;
            if !current { self.invalid += 1; }
        }
        if end <= start { return; }
        self.logical_bytes = self.logical_bytes.saturating_add(end - start);
        self.union_bytes = self.union_bytes.saturating_add(end.saturating_sub(start.max(self.end)));
        self.end = self.end.max(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_address_reused_gets_new_identity() {
        let r = Registration::new(100, 200);
        let old = r.bind();
        drop(r);
        let r = Registration::new(100, 200);
        let new = r.bind();
        assert_ne!(old.id(), new.id());
        assert!(!old.is_current());
        assert!(!r.matches(&old));
        assert!(r.matches(&new));
    }

    #[test]
    fn detached_copy_stays_invalid_after_reattach() {
        let r = Registration::new(10, 100);
        let old = r.bind();
        r.invalidate_binding();
        let new = r.bind();
        assert_eq!(old.id(), new.id());
        assert_ne!(old.generation(), new.generation());
        assert!(!old.is_current());
        assert!(new.is_current());
    }

    #[test]
    fn containment_is_half_open_and_rejects_overflow() {
        let r = Registration::new(100, 200);
        let b = r.bind();
        assert!(b.contains(100, 100));
        assert!(b.contains(199, 1));
        assert!(!b.contains(99, 1));
        assert!(!b.contains(200, 1));
        assert!(!b.contains(100, 0));
        assert!(!b.contains(100, u64::MAX));
        drop(r);
        assert!(!b.contains(100, 1));
    }

    #[test]
    fn overlap_is_not_identity() {
        let a = Registration::new(100, 200);
        let b = Registration::new(150, 250);
        assert!(!a.matches(&b.bind()));
        let mut c = Census::default();
        c.add(100, 200, Some(true));
        c.add(100, 120, None);
        c.add(150, 250, Some(false));
        c.add(300, 310, None);
        assert_eq!((c.registered, c.bound, c.invalid), (4, 2, 1));
        assert_eq!((c.logical_bytes, c.union_bytes), (230, 160));
    }
}
