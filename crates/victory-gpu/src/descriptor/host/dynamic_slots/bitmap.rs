//! Compact free-bit map with a summary of nonempty words. Padding bits are
//! permanently unavailable; the cursor never wraps a contiguous allocation.
const BITS: usize = 64;

pub(super) struct Bitmap {
    len: usize,
    free: Vec<u64>,
    summary: Vec<u64>,
}

fn low(n: usize) -> u64 {
    if n == BITS { u64::MAX } else { (1u64 << n) - 1 }
}

impl Bitmap {
    pub(super) fn new(len: usize) -> Self {
        let words = len.div_ceil(BITS);
        let mut free = vec![u64::MAX; words];
        if len % BITS != 0 { free[words - 1] = low(len % BITS); }
        let mut summary = vec![u64::MAX; words.div_ceil(BITS)];
        if words % BITS != 0 { let last = summary.len() - 1; summary[last] = low(words % BITS); }
        Self { len, free, summary }
    }

    pub(super) fn len(&self) -> usize { self.len }

    #[cfg(any(test, feature = "diagnostics"))]
    pub(super) fn is_taken(&self, at: usize) -> Option<bool> {
        (at < self.len).then(|| self.free[at / BITS] & (1 << (at % BITS)) == 0)
    }

    fn next_free(&self, at: usize) -> Option<usize> {
        if at >= self.len { return None; }
        let word = at / BITS;
        let bits = self.free[word] & (u64::MAX << (at % BITS));
        if bits != 0 { return Some(word * BITS + bits.trailing_zeros() as usize); }
        let next = word + 1;
        for s in next / BITS..self.summary.len() {
            let mask = if s == next / BITS { u64::MAX << (next % BITS) } else { u64::MAX };
            let bits = self.summary[s] & mask;
            if bits != 0 {
                let w = s * BITS + bits.trailing_zeros() as usize;
                return Some(w * BITS + self.free[w].trailing_zeros() as usize);
            }
        }
        None
    }

    // Return the first occupied slot in [from, to), which must be in bounds.
    fn first_taken(&self, from: usize, to: usize) -> Option<usize> {
        let mut at = from;
        while at < to {
            let word = at / BITS;
            let offset = at % BITS;
            let count = (to - at).min(BITS - offset);
            let blocked = !self.free[word] & (low(count) << offset);
            if blocked != 0 { return Some(word * BITS + blocked.trailing_zeros() as usize); }
            at += count;
        }
        None
    }

    fn find_from(&self, mut at: usize, start_limit: usize, n: usize) -> Option<usize> {
        while at < start_limit {
            let first = self.next_free(at)?;
            if first >= start_limit || n > self.len - first { return None; }
            match self.first_taken(first, first + n) {
                None => return Some(first),
                // No start at or before this occupied slot can fit n slots.
                Some(blocked) => at = blocked + 1,
            }
        }
        None
    }

    pub(super) fn find(&self, cursor: usize, n: usize) -> Option<usize> {
        if n == 0 || n > self.len { return None; }
        self.find_from(cursor, self.len, n).or_else(|| self.find_from(0, cursor, n))
    }

    // Update free bits and the summary only when a word changes availability.
    // No heap allocation on find, take or release.
    fn set(&mut self, from: usize, to: usize, release: bool) -> u32 {
        let mut at = from;
        let mut changed = 0;
        while at < to {
            let w = at / BITS;
            let offset = at % BITS;
            let count = (to - at).min(BITS - offset);
            let mask = low(count) << offset;
            let old = self.free[w];
            let new = if release { old | mask } else { old & !mask };
            changed += ((old ^ new) & mask).count_ones();
            self.free[w] = new;
            if (old == 0) != (new == 0) {
                let bit = 1u64 << (w % BITS);
                if new == 0 { self.summary[w / BITS] &= !bit; }
                else { self.summary[w / BITS] |= bit; }
            }
            at += count;
        }
        changed
    }

    pub(super) fn take(&mut self, first: usize, n: usize) {
        debug_assert!(n > 0 && first <= self.len && n <= self.len - first);
        let changed = self.set(first, first + n, false);
        debug_assert_eq!(changed as usize, n);
    }

    pub(super) fn release(&mut self, at: u32, n: u32) -> Option<u32> {
        let from = at as usize;
        if from > self.len { return None; }
        let to = from.saturating_add(n as usize).min(self.len);
        Some(self.set(from, to, true))
    }
}
