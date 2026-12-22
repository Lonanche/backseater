//! FIFO-bounded deduplication and lookup collections for platform adapters and
//! caches.
//!
//! When an insertion would exceed `capacity`, the oldest inserted key is
//! evicted in O(1) amortized time. Updating an existing key in [`BoundedMap`]
//! or re-inserting an existing element in [`BoundedSet`] preserves its original
//! insertion position and does not duplicate queue entries.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

/// A hash set capped at `capacity` elements, evicting the oldest inserted
/// element (FIFO) once full.
#[derive(Clone, Debug)]
pub struct BoundedSet<T> {
    capacity: usize,
    set: HashSet<T>,
    order: VecDeque<T>,
}

impl<T> BoundedSet<T> {
    /// Creates an empty set that retains at most `capacity` elements.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Maximum number of elements retained before FIFO eviction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of elements in the set.
    pub fn len(&self) -> usize {
        self.set.len()
    }

    /// Whether the set holds no elements.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Removes all elements from the set.
    pub fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }

    /// Iterates over elements in FIFO insertion order (oldest first).
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.order.iter()
    }
}

impl<T: Eq + Hash> BoundedSet<T> {
    /// Returns whether `value` is currently present.
    pub fn contains<Q>(&self, value: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.set.contains(value)
    }

    /// Removes `value` if present, returning whether it was in the set.
    pub fn remove<Q>(&mut self, value: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if !self.set.remove(value) {
            return false;
        }
        if let Some(pos) = self.order.iter().position(|item| item.borrow() == value) {
            self.order.remove(pos);
        }
        true
    }
}

impl<T: Eq + Hash + Clone> BoundedSet<T> {
    /// Inserts `value`, returning `true` if it was newly added or `false` if it
    /// was already present (or if `capacity == 0`).
    ///
    /// Evicts the oldest element *before* inserting when already at capacity to
    /// match [`BoundedMap`] and avoid a 2× hash-table rehash at capacity.
    pub fn insert(&mut self, value: T) -> bool {
        if self.capacity == 0 || self.set.contains(&value) {
            return false;
        }
        while self.order.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.order.push_back(value.clone());
        self.set.insert(value);
        true
    }
}

/// A hash map capped at `capacity` entries, evicting the oldest inserted key
/// (FIFO) once full.
#[derive(Clone, Debug)]
pub struct BoundedMap<K, V> {
    capacity: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> BoundedMap<K, V> {
    /// Creates an empty map that retains at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Maximum number of entries retained before FIFO eviction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of entries in the map.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the map holds no entries.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Removes all entries from the map.
    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    /// Iterates over `(key, value)` pairs in arbitrary hash-map order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.map.iter()
    }
}

impl<K: Eq + Hash, V> BoundedMap<K, V> {
    /// Returns whether `key` is currently present.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.contains_key(key)
    }

    /// Returns a shared reference to the value stored for `key`, if any.
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get(key)
    }

    /// Returns a mutable reference to the value stored for `key`, if any.
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get_mut(key)
    }

    /// Removes `key` if present, returning its stored value.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let value = self.map.remove(key)?;
        if let Some(pos) = self.order.iter().position(|item| item.borrow() == key) {
            self.order.remove(pos);
        }
        Some(value)
    }
}

impl<K: Eq + Hash + Clone, V> BoundedMap<K, V> {
    /// Inserts `(key, value)`, returning the previous value if `key` was
    /// already present. Updating an existing key preserves its FIFO position.
    ///
    /// If inserting a new key exceeds `capacity`, the oldest entry is evicted.
    /// If `capacity == 0`, the entry is not stored and `None` is returned.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.insert_returning_evicted(key, value).0
    }

    /// Inserts `(key, value)`, returning `(previous_value, evicted_entry)`.
    ///
    /// Useful for callers that maintain a secondary/reverse index and need to
    /// clean up when the oldest entry falls out of the map.
    pub fn insert_returning_evicted(&mut self, key: K, value: V) -> (Option<V>, Option<(K, V)>) {
        use std::collections::hash_map::Entry;
        if self.capacity == 0 {
            return (None, None);
        }
        if self.order.len() < self.capacity {
            return match self.map.entry(key) {
                Entry::Occupied(mut e) => (Some(e.insert(value)), None),
                Entry::Vacant(e) => {
                    self.order.push_back(e.key().clone());
                    e.insert(value);
                    (None, None)
                }
            };
        }
        if let Some(existing) = self.map.get_mut(&key) {
            let prev = std::mem::replace(existing, value);
            return (Some(prev), None);
        }
        let evicted = self
            .order
            .pop_front()
            .and_then(|oldest| self.map.remove(&oldest).map(|v| (oldest, v)));
        self.order.push_back(key.clone());
        self.map.insert(key, value);
        (None, evicted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_set_evicts_fifo_and_deduplicates() {
        let mut set = BoundedSet::new(3);
        assert!(set.is_empty());
        assert_eq!(set.capacity(), 3);

        assert!(set.insert("a".to_string()));
        assert!(set.insert("b".to_string()));
        assert!(!set.insert("a".to_string()), "duplicate must return false");
        assert!(set.insert("c".to_string()));
        assert_eq!(set.len(), 3);

        // Next unique insert evicts "a", not "b".
        assert!(set.insert("d".to_string()));
        assert_eq!(set.len(), 3);
        assert!(!set.contains("a"));
        assert!(set.contains("b"));
        assert!(set.contains("c"));
        assert!(set.contains("d"));
        assert_eq!(
            set.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["b", "c", "d"]
        );
    }

    #[test]
    fn bounded_set_remove_and_reinsert_preserves_invariant() {
        let mut set = BoundedSet::new(2);
        assert!(set.insert("a".to_string()));
        assert!(set.insert("b".to_string()));
        assert!(set.remove("a"));
        assert!(!set.contains("a"));
        assert_eq!(set.len(), 1);

        // Re-inserting "a" puts it behind "b", so "b" evicts next, not "a".
        assert!(set.insert("a".to_string()));
        assert!(set.insert("c".to_string()));
        assert!(!set.contains("b"));
        assert!(set.contains("a"));
        assert!(set.contains("c"));
    }

    #[test]
    fn bounded_set_zero_capacity_never_stores() {
        let mut set = BoundedSet::<String>::new(0);
        assert!(!set.insert("a".to_string()));
        assert!(set.is_empty());
        assert!(!set.contains("a"));
    }

    #[test]
    fn bounded_map_evicts_fifo_and_updates_in_place() {
        let mut map = BoundedMap::new(2);
        assert_eq!(map.insert("a".to_string(), 1), None);
        assert_eq!(map.insert("b".to_string(), 2), None);
        // Updating "a" returns previous value and does NOT refresh its FIFO order.
        assert_eq!(map.insert("a".to_string(), 10), Some(1));
        assert_eq!(map.get("a"), Some(&10));
        assert_eq!(map.len(), 2);

        let (prev, evicted) = map.insert_returning_evicted("c".to_string(), 3);
        assert_eq!(prev, None);
        assert_eq!(evicted, Some(("a".to_string(), 10)));
        assert!(!map.contains_key("a"));
        assert_eq!(map.get("b"), Some(&2));
        assert_eq!(map.get("c"), Some(&3));
    }

    #[test]
    fn bounded_map_remove_clear_and_zero_capacity() {
        let mut map = BoundedMap::new(2);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        assert_eq!(map.remove("a"), Some(1));
        assert_eq!(map.insert("a".to_string(), 10), None);
        assert_eq!(map.insert("c".to_string(), 3), None);
        assert!(!map.contains_key("b"));
        assert_eq!(map.get("a"), Some(&10));
        assert_eq!(map.get("c"), Some(&3));

        if let Some(v) = map.get_mut("c") {
            *v = 30;
        }
        assert_eq!(map.get("c"), Some(&30));

        map.clear();
        assert!(map.is_empty());

        let mut zero = BoundedMap::<String, u32>::new(0);
        assert_eq!(zero.insert("x".to_string(), 1), None);
        assert!(zero.is_empty());
    }
}
