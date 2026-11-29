//! Recording-local fresh-table reuse. The existing State owns every slot;
//! this cache never releases a table or changes submission/fence ownership.
use super::{FreshTable, RecordHash};
use crate::descriptor::VIEW_TAG;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::OnceLock;

const MAX_TABLE: usize = 128;
const MAX_ENTRIES: usize = 1024;
const MAX_RECORDS: usize = 8192;

type LegacyKey = (u64, u32, u64);
type ScopedLegacyKey = (usize, usize, u64, u32, u64);
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct ExactKey {
    heap: (usize, usize),
    // None is reserved for all-null tables wholly outside mirrored slots.
    table: Option<u64>,
    records: Vec<[u32; 3]>,
}

pub(super) enum Key {
    Legacy(LegacyKey),
    ScopedLegacy(ScopedLegacyKey),
    Exact(ExactKey),
}

#[derive(Default)]
pub(super) struct FreshTables {
    legacy: HashMap<LegacyKey, FreshTable, BuildHasherDefault<crate::host::AddressHash>>,
    // No extra hash maps or heap allocation in the default path.
    scoped: Option<Box<Scoped>>,
}

#[derive(Default)]
struct Scoped {
    legacy: HashMap<ScopedLegacyKey, FreshTable, BuildHasherDefault<crate::host::AddressHash>>,
    exact: HashMap<ExactKey, FreshTable>,
    records: usize,
}

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_TABLE_REUSE").is_some_and(|v| v == "1"))
}

impl FreshTables {
    /// A None identity preserves the original address/hash policy. The
    /// opt-in scopes keys by title heap and native heap identity. For small
    /// tables, retain exact record equality, normalizing only records that
    /// view()/record_at() both treat as absent. No descriptor bytes beyond
    /// the original three words are read. The existing recording contract
    /// still requires those records not to be concurrently rewritten.
    pub(super) fn key(&self, identity: Option<(usize, usize)>, table: u64, n: u32,
                      outside_mirror: bool, mut read: impl FnMut(u32) -> [u32; 3]) -> Key {
        let (heap, native) = identity.unwrap_or_default();
        let mut raw = RecordHash::default();
        if identity.is_none() || n as usize > MAX_TABLE {
            for i in 0..n { raw.add(read(i)); }
            return if identity.is_none() {
                Key::Legacy((table, n, raw.0))
            } else {
                Key::ScopedLegacy((heap, native, table, n, raw.0))
            };
        }
        let full = self.scoped.as_ref().is_some_and(|s|
            s.exact.len() >= MAX_ENTRIES || s.records + n as usize > MAX_RECORDS);
        let mut records = Vec::with_capacity(n as usize);
        for i in 0..n {
            let words = read(i);
            if full { raw.add(words); }
            records.push(if words[0] == VIEW_TAG { words } else { [0; 3] });
        }
        let alias = outside_mirror && records.iter().all(|r| *r == [0; 3]);
        let exact = ExactKey { heap: (heap, native), table: (!alias).then_some(table), records };
        // Do not evict owned slots or disable existing exact hits at cap.
        // New over-budget keys retain the legacy address/hash behavior.
        if full && !self.scoped.as_ref().is_some_and(|s| s.exact.contains_key(&exact)) {
            Key::ScopedLegacy((heap, native, table, n, raw.0))
        } else {
            Key::Exact(exact)
        }
    }

    pub(super) fn get_mut(&mut self, key: &Key) -> Option<&mut FreshTable> {
        match key {
            Key::Legacy(k) => self.legacy.get_mut(k),
            Key::ScopedLegacy(k) => self.scoped.as_mut()?.legacy.get_mut(k),
            Key::Exact(k) => self.scoped.as_mut()?.exact.get_mut(k),
        }
    }

    pub(super) fn insert(&mut self, key: Key, value: FreshTable) {
        match key {
            Key::Legacy(k) => { self.legacy.insert(k, value); }
            Key::ScopedLegacy(k) => { self.scoped.get_or_insert_with(Default::default).legacy.insert(k, value); }
            Key::Exact(k) => {
                let len = k.records.len();
                let s = self.scoped.get_or_insert_with(Default::default);
                if s.exact.insert(k, value).is_none() { s.records += len; }
                debug_assert!(s.exact.len() <= MAX_ENTRIES && s.records <= MAX_RECORDS);
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.legacy.clear();
        self.scoped = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fresh(first: u32) -> FreshTable { FreshTable { first, epoch: 0, ready: Vec::new() } }
    fn key(cache: &FreshTables, heap: (usize, usize), table: u64, outside: bool, records: &[[u32; 3]]) -> Key {
        cache.key(Some(heap), table, records.len() as u32, outside, |i| records[i as usize])
    }
    fn hit(cache: &mut FreshTables, heap: (usize, usize), table: u64, outside: bool, records: &[[u32; 3]]) -> Option<u32> {
        let k = key(cache, heap, table, outside, records);
        cache.get_mut(&k).map(|v| v.first)
    }

    #[test]
    fn native_descriptor_table_reuse_exact_words_and_identity() {
        let mut cache = FreshTables::default();
        let records = [[VIEW_TAG, 5, 7], [11, 22, 33]];
        let k = key(&cache, (1, 2), 64, false, &records);
        cache.insert(k, fresh(42));
        assert_eq!(hit(&mut cache, (1, 2), 64, false, &[[VIEW_TAG, 5, 7], [0, 99, 11]]), Some(42));
        for (heap, table, r) in [((1, 3), 64, records), ((3, 2), 64, records), ((1, 2), 96, records),
            ((1, 2), 64, [[VIEW_TAG, 5, 8], records[1]]), ((1, 2), 64, [[VIEW_TAG, 6, 7], records[1]]),
            ((1, 2), 64, [[0, 5, 7], records[1]])] {
            assert_eq!(hit(&mut cache, heap, table, false, &r), None);
        }
        assert_eq!(hit(&mut cache, (1, 2), 64, false, &records[..1]), None);
        cache.clear();
        assert_eq!(hit(&mut cache, (1, 2), 64, false, &records), None);
        assert!(cache.scoped.is_none());
    }

    #[test]
    fn native_descriptor_table_reuse_null_alias_only_outside_mirror() {
        let mut cache = FreshTables::default();
        let r = [[0, 3, 9], [5, 7, 9]];
        let k = key(&cache, (1, 2), 64, true, &r);
        cache.insert(k, fresh(17));
        assert_eq!(hit(&mut cache, (1, 2), 96, true, &[[0; 3]; 2]), Some(17));
        assert_eq!(hit(&mut cache, (1, 2), 96, false, &r), None);
        assert_eq!(hit(&mut cache, (1, 3), 96, true, &r), None);
        assert_eq!(hit(&mut cache, (1, 2), 96, true, &[[VIEW_TAG, 3, 9], r[1]]), None);
        let k = key(&cache, (1, 2), 128, true, &[[VIEW_TAG, 3, 9], r[1]]);
        cache.insert(k, fresh(18));
        assert_eq!(hit(&mut cache, (1, 2), 160, true, &[[VIEW_TAG, 3, 9], r[1]]), None);
    }

    #[test]
    fn native_descriptor_table_reuse_bounds_and_legacy() {
        let mut cache = FreshTables::default();
        let r = [[VIEW_TAG, 1, 2]; MAX_TABLE];
        for i in 0..MAX_RECORDS / MAX_TABLE {
            let k = key(&cache, (1, 2), 64 + i as u64 * 4096, false, &r);
            cache.insert(k, fresh(i as u32));
        }
        assert_eq!(cache.scoped.as_ref().unwrap().records, MAX_RECORDS);
        assert_eq!(hit(&mut cache, (1, 2), 64, false, &r), Some(0));
        let k = key(&cache, (1, 2), 999999, false, &r);
        assert!(matches!(&k, Key::ScopedLegacy(_)));
        cache.insert(k, fresh(99));
        assert_eq!(hit(&mut cache, (1, 2), 999999, false, &r), Some(99));
        assert!(matches!(key(&cache, (1, 2), 64, false, &[[0; 3]; MAX_TABLE + 1]), Key::ScopedLegacy(_)));
        cache.clear();
        for i in 0..MAX_ENTRIES {
            let k = key(&cache, (1, 2), 64 + i as u64 * 32, false, &r[..1]);
            cache.insert(k, fresh(i as u32));
        }
        assert!(matches!(key(&cache, (1, 2), 999999, false, &r[..1]), Key::ScopedLegacy(_)));
        let old = cache.key(None, 64, 1, false, |_| r[0]);
        let mut h = RecordHash::default(); h.add(r[0]);
        assert!(matches!(old, Key::Legacy((64, 1, hash)) if hash == h.0));
    }
}
