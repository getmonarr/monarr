//! Bounded, process-local verification results for Inspect and Pin.
//! No descriptors, authorization, file contents or tree levels are retained.
//! Indexed by physical identity so hardlinks share one entry. A change to
//! either timestamp or size invalidates the entry even on the same inode.
use super::{Hash, Stamp};
use std::collections::{HashMap, VecDeque};

type Identity = (u64, u64);
const CAPACITY: usize = 4096;

#[derive(Default)]
pub(super) struct VerifiedDigests {
    entries: HashMap<Identity, (Stamp, Hash, Hash)>,
    order: VecDeque<Identity>,
}

impl VerifiedDigests {
    pub fn get(&self, stamp: Stamp) -> Option<(Hash, Hash)> {
        let &(known, root, sha) = self.entries.get(&(stamp.dev, stamp.ino))?;
        (known == stamp).then_some((root, sha))
    }

    pub fn remember(&mut self, stamp: Stamp, root: Hash, sha: Hash) {
        let id = (stamp.dev, stamp.ino);
        if !self.entries.contains_key(&id) {
            if self.order.len() == CAPACITY {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                }
            }
            self.order.push_back(id);
        }
        self.entries.insert(id, (stamp, root, sha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_by_inode_even_across_changes() -> std::io::Result<()> {
        let original = Stamp::from(&tempfile::tempfile()?)?;
        let mut cache = VerifiedDigests::default();
        for index in 0..=CAPACITY {
            let mut stamp = original;
            stamp.ino = index as u64;
            cache.remember(stamp, [1; 32], [2; 32]);
            let mut next = stamp;
            next.size += 1;
            assert!(cache.get(next).is_none());
            cache.remember(next, [3; 32], [4; 32]);
            assert!(cache.get(stamp).is_none());
            assert_eq!(cache.get(next), Some(([3; 32], [4; 32])));
        }
        assert_eq!(cache.entries.len(), CAPACITY);
        assert_eq!(cache.order.len(), CAPACITY);
        assert!(!cache.entries.contains_key(&(original.dev, 0)));
        assert!(cache.entries.contains_key(&(original.dev, 1)));
        Ok(())
    }
}
