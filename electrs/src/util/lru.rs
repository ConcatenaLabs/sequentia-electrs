use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// A cache bounded both by its number of entries and by their total weight
/// (a size the caller gives each entry). When either bound is passed, the
/// entries used least recently are dropped, one at a time, so a full cache
/// keeps what is in use instead of starting over empty.
pub struct LruCache<K, V> {
    entries: HashMap<K, Entry<V>>,
    /// The keys by when they were last used, oldest first.
    by_use: BTreeMap<u64, K>,
    clock: u64,
    weight: usize,
    max_entries: usize,
    max_weight: usize,
}

struct Entry<V> {
    value: V,
    weight: usize,
    used: u64,
}

impl<K: Hash + Eq + Clone, V> LruCache<K, V> {
    pub fn new(max_entries: usize, max_weight: usize) -> Self {
        LruCache {
            entries: HashMap::new(),
            by_use: BTreeMap::new(),
            clock: 0,
            weight: 0,
            max_entries,
            max_weight,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The total weight of the entries held.
    pub fn weight(&self) -> usize {
        self.weight
    }

    /// The value held for `key`, which then counts as just used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let entry = self.entries.get_mut(key)?;
        self.clock += 1;
        self.by_use.remove(&entry.used);
        self.by_use.insert(self.clock, key.clone());
        entry.used = self.clock;
        Some(&entry.value)
    }

    /// Hold `value` for `key`, in place of any value held for it, dropping
    /// the entries used least recently until the bounds are met again. A value
    /// heavier than the whole cache may be is not held.
    pub fn insert(&mut self, key: K, value: V, weight: usize) {
        self.remove(&key);
        if weight > self.max_weight || self.max_entries == 0 {
            return;
        }
        self.clock += 1;
        self.weight += weight;
        self.by_use.insert(self.clock, key.clone());
        self.entries.insert(
            key,
            Entry {
                value,
                weight,
                used: self.clock,
            },
        );
        while self.entries.len() > self.max_entries || self.weight > self.max_weight {
            match self.by_use.keys().next().copied() {
                Some(oldest) => {
                    if let Some(key) = self.by_use.remove(&oldest) {
                        self.forget(&key);
                    }
                }
                None => break,
            }
        }
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let entry = self.forget(key)?;
        self.by_use.remove(&entry.used);
        Some(entry.value)
    }

    fn forget(&mut self, key: &K) -> Option<Entry<V>> {
        let entry = self.entries.remove(key)?;
        self.weight -= entry.weight;
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_the_least_recently_used() {
        let mut cache = LruCache::new(3, usize::MAX);
        cache.insert("a", 1, 1);
        cache.insert("b", 2, 1);
        cache.insert("c", 3, 1);
        // "a" is used again, so "b" is now the oldest.
        assert_eq!(cache.get(&"a"), Some(&1));
        cache.insert("d", 4, 1);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"c"), Some(&3));
        assert_eq!(cache.get(&"d"), Some(&4));

        // One entry goes at a time: the cache never empties to make room.
        for n in 0..100 {
            cache.insert("e", n, 1);
            cache.insert("f", n, 1);
            assert_eq!(cache.len(), 3);
        }
        assert_eq!(cache.weight(), 3);
    }

    #[test]
    fn is_bounded_by_weight() {
        let mut cache = LruCache::new(100, 10);
        cache.insert(1, "one", 4);
        cache.insert(2, "two", 4);
        assert_eq!(cache.weight(), 8);
        // Too heavy to fit beside both: the older one goes.
        cache.insert(3, "three", 4);
        assert_eq!(cache.get(&1), None);
        assert_eq!((cache.len(), cache.weight()), (2, 8));
        // Heavy enough to need the whole cache.
        cache.insert(4, "four", 10);
        assert_eq!((cache.len(), cache.weight()), (1, 10));
        assert_eq!(cache.get(&4), Some(&"four"));
        // Heavier than the cache may be: not held, and nothing is dropped for it.
        cache.insert(5, "five", 11);
        assert_eq!(cache.get(&5), None);
        assert_eq!(cache.get(&4), Some(&"four"));
    }

    #[test]
    fn replaces_and_removes() {
        let mut cache = LruCache::new(2, 100);
        cache.insert("a", 1, 30);
        cache.insert("a", 2, 50);
        assert_eq!((cache.len(), cache.weight()), (1, 50));
        assert_eq!(cache.get(&"a"), Some(&2));
        assert_eq!(cache.remove(&"a"), Some(2));
        assert_eq!(cache.remove(&"a"), None);
        assert!(cache.is_empty());
        assert_eq!(cache.weight(), 0);

        // A cache that may hold nothing holds nothing.
        let mut none = LruCache::new(0, 100);
        none.insert("a", 1, 1);
        assert!(none.is_empty());
    }
}
