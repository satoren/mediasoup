//! Collection of entities that knows which ones must be attended.

use slotmap::{Key, SlotMap};
use std::collections::VecDeque;
use std::ops::{Index, IndexMut};

struct Entry<V> {
    entity: V,
    /// Whether it is in the queue. It may also be there without this, which means nothing.
    pending: bool,
}

/// Whoever modifies an entity may make it have events to be handled or another deadline, so getting
/// it mutably marks it as pending. The Router flushes the ones that are pending before it finishes
/// with whatever it was told, so there is no need to remember to do it.
pub(super) struct Tracked<K: Key, V> {
    entries: SlotMap<K, Entry<V>>,
    pending: VecDeque<K>,
}

impl<K: Key, V> Default for Tracked<K, V> {
    fn default() -> Self {
        Self {
            entries: SlotMap::with_key(),
            pending: VecDeque::new(),
        }
    }
}

impl<K: Key, V> Tracked<K, V> {
    /// The new entity is pending.
    pub(super) fn try_insert_with_key<E>(
        &mut self,
        create: impl FnOnce(K) -> Result<V, E>,
    ) -> Result<K, E> {
        let key = self.entries.try_insert_with_key(|key| {
            create(key).map(|entity| Entry {
                entity,
                pending: true,
            })
        })?;

        self.pending.push_back(key);

        Ok(key)
    }

    pub(super) fn remove(&mut self, key: K) -> Option<V> {
        self.entries.remove(key).map(|entry| entry.entity)
    }

    pub(super) fn contains_key(&self, key: K) -> bool {
        self.entries.contains_key(key)
    }

    pub(super) fn get(&self, key: K) -> Option<&V> {
        self.entries.get(key).map(|entry| &entry.entity)
    }

    pub(super) fn get_mut(&mut self, key: K) -> Option<&mut V> {
        let entry = self.entries.get_mut(key)?;

        if !entry.pending {
            entry.pending = true;
            self.pending.push_back(key);
        }

        Some(&mut entry.entity)
    }

    /// Gets an entity without marking it as pending, which is only for the code that flushes it and for
    /// what does not make it have events nor a sooner deadline.
    ///
    /// # Panics
    /// If it does not exist.
    pub(super) fn get_mut_unmarked(&mut self, key: K) -> &mut V {
        &mut self.entries[key].entity
    }

    /// To be called when it is about to be flushed.
    pub(super) fn unmark(&mut self, key: K) {
        self.entries[key].pending = false;
    }

    /// Takes the next one that is pending.
    pub(super) fn pop_pending(&mut self) -> Option<K> {
        while let Some(key) = self.pending.pop_front() {
            // NOTE: It may have been removed or flushed in the meantime.
            if self.entries.get(key).is_some_and(|entry| entry.pending) {
                return Some(key);
            }
        }

        None
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (K, &V)> {
        self.entries.iter().map(|(key, entry)| (key, &entry.entity))
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.values().map(|entry| &entry.entity)
    }

    /// They are not marked as pending.
    pub(super) fn values_mut_unmarked(&mut self) -> impl Iterator<Item = &mut V> {
        self.entries.values_mut().map(|entry| &mut entry.entity)
    }
}

impl<K: Key, V> Index<K> for Tracked<K, V> {
    type Output = V;

    fn index(&self, key: K) -> &V {
        &self.entries[key].entity
    }
}

impl<K: Key, V> IndexMut<K> for Tracked<K, V> {
    fn index_mut(&mut self, key: K) -> &mut V {
        self.get_mut(key).expect("the entity does not exist")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::DefaultKey;

    fn insert(entities: &mut Tracked<DefaultKey, u32>, value: u32) -> DefaultKey {
        entities
            .try_insert_with_key(|_| Ok::<_, ()>(value))
            .unwrap()
    }

    fn flush_all(entities: &mut Tracked<DefaultKey, u32>) -> Vec<DefaultKey> {
        let mut flushed = Vec::new();

        while let Some(key) = entities.pop_pending() {
            entities.unmark(key);
            flushed.push(key);
        }

        flushed
    }

    #[test]
    fn new_and_modified_entities_are_pending_once() {
        let mut entities = Tracked::default();
        let first = insert(&mut entities, 1);
        let second = insert(&mut entities, 2);

        assert_eq!(flush_all(&mut entities), [first, second]);
        assert_eq!(flush_all(&mut entities), []);

        entities[second] += 1;
        entities[first] += 1;
        entities[second] += 1;

        assert_eq!(flush_all(&mut entities), [second, first]);
        assert_eq!((entities[first], entities[second]), (2, 4));
    }

    #[test]
    fn reading_or_flushing_an_entity_does_not_make_it_pending() {
        let mut entities = Tracked::default();
        let key = insert(&mut entities, 1);

        flush_all(&mut entities);
        assert_eq!(entities[key], 1);
        *entities.get_mut_unmarked(key) += 1;

        assert_eq!(flush_all(&mut entities), []);
    }

    #[test]
    fn removed_and_already_flushed_entities_are_not_pending() {
        let mut entities = Tracked::default();
        let removed = insert(&mut entities, 1);
        let flushed = insert(&mut entities, 2);
        let modified_again = insert(&mut entities, 3);

        entities.remove(removed);
        entities.unmark(flushed);
        entities.unmark(modified_again);
        entities[modified_again] += 1;

        assert_eq!(flush_all(&mut entities), [modified_again]);
    }
}
