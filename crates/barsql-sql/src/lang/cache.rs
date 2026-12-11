use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

// Keys are whole statements, so a few huge ones are bounded by size as well as count.
const MAX_KEY_BYTES: usize = 4 << 20;

// Eviction by size scans for the oldest entry, which is rare.
#[derive(Debug)]
pub(crate) struct Lru<K, V> {
    map: HashMap<K, (V, u64)>,
    tick: u64,
    capacity: usize,
    key_bytes: usize,
}

impl<K: Eq + Hash + Clone + Borrow<str>, V: Clone> Lru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { map: HashMap::new(), tick: 0, capacity, key_bytes: 0 }
    }

    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(key).map(|(value, used)| {
            *used = tick;
            value.clone()
        })
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.tick += 1;
        let size = Borrow::<str>::borrow(&key).len();
        if self.map.insert(key, (value, self.tick)).is_none() {
            self.key_bytes += size;
        }
        // Drops an eighth at once, so a full cache doesn't scan every entry on each insert.
        if self.map.len() > self.capacity.max(1) {
            let mut ticks: Vec<u64> = self.map.values().map(|(_, used)| *used).collect();
            let drop = self.map.len() - self.capacity.max(1) + self.capacity / 8;
            let cutoff = *ticks.select_nth_unstable(drop - 1).1;
            let key_bytes = &mut self.key_bytes;
            self.map.retain(|k, (_, used)| {
                let keep = *used > cutoff;
                if !keep {
                    *key_bytes -= Borrow::<str>::borrow(k).len();
                }
                keep
            });
        }
        while self.map.len() > 1
            && self.key_bytes > MAX_KEY_BYTES
            && let Some(oldest) = self.map.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone())
        {
            self.map.remove::<K>(&oldest);
            self.key_bytes -= Borrow::<str>::borrow(&oldest).len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_keys_are_bounded_by_size() {
        let mut lru: Lru<String, usize> = Lru::new(256);
        let big = |i: usize| format!("{i:07}").repeat(1 << 17);
        for i in 0..20 {
            lru.insert(big(i), i);
        }
        assert!(lru.key_bytes <= MAX_KEY_BYTES && lru.map.len() == 4, "{} keys", lru.map.len());
        assert_eq!(lru.get(big(19).as_str()), Some(19));
        assert_eq!(lru.key_bytes, lru.map.keys().map(String::len).sum::<usize>());
        lru.insert("x".into(), 1);
        lru.insert("x".into(), 2);
        assert_eq!(lru.key_bytes, lru.map.keys().map(String::len).sum::<usize>());
    }

    #[test]
    fn a_full_cache_drops_its_oldest_eighth() {
        let mut lru: Lru<String, usize> = Lru::new(64);
        for i in 0..64 {
            lru.insert(i.to_string(), i);
        }
        lru.get("0");
        lru.insert("64".into(), 64);
        assert_eq!(lru.map.len(), 56);
        assert_eq!(lru.get("0"), Some(0));
        assert!((1..=9).all(|i| lru.get(i.to_string().as_str()).is_none()));
        assert_eq!(lru.get("10"), Some(10));
        assert_eq!(lru.get("64"), Some(64));
        assert_eq!(lru.key_bytes, lru.map.keys().map(String::len).sum::<usize>());
    }
}
