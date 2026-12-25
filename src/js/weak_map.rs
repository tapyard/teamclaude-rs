//! `WeakMap`: something remembered beside an object, which it does not keep alive.

use std::rc::Weak;

/// Few keys (accounts), so a list; entries of objects that are gone are dropped at the next write.
pub struct WeakMap<K, V>(Vec<(Weak<K>, V)>);

impl<K, V> Default for WeakMap<K, V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<K, V> WeakMap<K, V> {
    pub fn get(&self, key: &Weak<K>) -> Option<&V> {
        self.0.iter().find(|(k, _)| Weak::ptr_eq(k, key)).map(|(_, v)| v)
    }

    pub fn set(&mut self, key: Weak<K>, value: V) {
        self.0.retain(|(k, _)| k.strong_count() > 0 && !Weak::ptr_eq(k, &key));
        self.0.push((key, value));
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    #[test]
    fn entries_go_with_their_objects_and_by_identity() {
        let (a, b) = (Rc::new(1), Rc::new(1));
        let mut map = WeakMap::default();
        map.set(Rc::downgrade(&a), "a");
        assert_eq!((map.get(&Rc::downgrade(&a)), map.get(&Rc::downgrade(&b))), (Some(&"a"), None));
        drop(a);
        map.set(Rc::downgrade(&b), "b");
        map.set(Rc::downgrade(&b), "c");
        assert_eq!((map.0.len(), map.get(&Rc::downgrade(&b))), (1, Some(&"c")));
    }
}
