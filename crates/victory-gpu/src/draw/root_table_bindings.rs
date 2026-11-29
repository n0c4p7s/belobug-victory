//! Bounded, recording-local cache of native root descriptor table writes.
//! Collisions cause additional writes, never false hits. The owner clears
//! entries when native root signatures/heaps or recording state change.

pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DESCRIPTOR_BINDING").is_some_and(|v| v == "1"))
}

#[derive(Default)]
pub(super) struct RootTableBindings {
    // Graphics and compute are separate native root argument namespaces.
    entries: [[Option<(u32, u64)>; 8]; 2],
}

impl RootTableBindings {
    pub(super) fn clear(&mut self) {
        self.entries = [[None; 8]; 2];
    }

    pub(super) fn clear_stage(&mut self, compute: bool) {
        self.entries[usize::from(compute)] = [None; 8];
    }

    #[inline]
    pub(super) fn write_if_changed(&mut self, compute: bool, param: u32, handle: u64, write: impl FnOnce()) {
        let entry = &mut self.entries[usize::from(compute)][param as usize % 8];
        if *entry != Some((param, handle)) {
            // Publish only after the native recording operation returned.
            // If the callback unwinds, no prior value may be trusted.
            *entry = None;
            write();
            *entry = Some((param, handle));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_descriptor_binding_exact_handles_and_collisions() {
        let mut cache = RootTableBindings::default();
        let mut writes = 0;
        for (compute, param, handle) in [
            (false, 1, 100), (false, 1, 100), (false, 2, 200),
            (false, 1, 100), (true, 1, 100), (true, 1, 100),
            (false, 1, 101), (false, 9, 101), (false, 1, 101),
            (false, 1, 101), (false, 1, 0), (false, 1, 0),
        ] {
            cache.write_if_changed(compute, param, handle, || writes += 1);
        }
        assert_eq!(writes, 7);
    }

    #[test]
    fn native_descriptor_binding_invalidation() {
        let mut cache = RootTableBindings::default();
        for compute in [false, true] {
            cache.write_if_changed(compute, 3, 123, || {});
        }
        cache.clear_stage(true);
        cache.write_if_changed(false, 3, 123, || panic!("graphics invalidated"));
        let mut writes = 0;
        cache.write_if_changed(true, 3, 123, || writes += 1);
        cache.clear();
        for compute in [false, true] {
            cache.write_if_changed(compute, 3, 123, || writes += 1);
        }
        assert_eq!(writes, 3);
    }

    #[test]
    fn native_descriptor_binding_state_boundaries() {
        let mut state = super::super::State::default();
        let seed = |state: &mut super::super::State| {
            state.root_table_bindings.write_if_changed(false, 0, 7, || {});
            state.root_table_bindings.write_if_changed(true, 0, 7, || {});
        };
        let check = |state: &mut super::super::State| {
            let mut writes = 0;
            for compute in [false, true] {
                state.root_table_bindings.write_if_changed(compute, 0, 7, || writes += 1);
            }
            assert_eq!(writes, 2);
        };
        seed(&mut state);
        state.external_compute();
        check(&mut state);
        state.set_heaps(&[]);
        check(&mut state);
        state.tables_done();
        check(&mut state);
    }

    #[test]
    fn native_descriptor_binding_randomized_oracle() {
        let mut cache = RootTableBindings::default();
        let mut oracle = [[None; 64]; 2];
        let mut native = [[None; 64]; 2];
        let mut rng = 0x12345678u32;
        for _ in 0..20000 {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let stage = (rng & 1) as usize;
            let param = ((rng >> 1) & 63) as usize;
            let handle = u64::from((rng >> 7) & 15);
            match (rng >> 11) & 31 {
                0 => {
                    cache.clear();
                    native = [[None; 64]; 2];
                    oracle = native;
                }
                1 => {
                    cache.clear_stage(stage != 0);
                    native[stage] = [None; 64];
                    oracle[stage] = [None; 64];
                }
                _ => {
                    oracle[stage][param] = Some(handle);
                    cache.write_if_changed(stage != 0, param as u32, handle, || {
                        native[stage][param] = Some(handle);
                    });
                }
            }
            assert_eq!(native, oracle);
        }
    }
}
