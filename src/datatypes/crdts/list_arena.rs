use std::collections::HashMap;

use super::{
    arena_index::ArenaIndex,
    garbage_collector::{EditDirection, GarbageCollector},
    sequence_b_plus_tree::SequenceBPlusTree,
    timed_node::TimedNode,
};
use crate::{QValue, types::element_id::ElementId};

#[cfg_attr(test, derive(Clone))]
struct Entry {
    id: ElementId,
    node: TimedNode,
    prev: Option<ArenaIndex>,
    next: Option<ArenaIndex>,
}

/// Links define RGA order, including tombstones. An arena index can be reused only after its entry is unlinked.
#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct ListArena {
    entries: Vec<Option<Entry>>,
    free: Vec<ArenaIndex>,
    mapping: HashMap<ElementId, ArenaIndex>,
    head: Option<ArenaIndex>,
    tail: Option<ArenaIndex>,
    positions: SequenceBPlusTree,
    gc: GarbageCollector<ArenaIndex>,
}

impl ListArena {
    pub(super) fn len(&self) -> usize {
        self.mapping.len()
    }

    fn entry(&self, index: ArenaIndex) -> &Entry {
        self.entries[index.get()]
            .as_ref()
            .expect("occupied arena entry")
    }

    fn entry_mut(&mut self, index: ArenaIndex) -> &mut Entry {
        self.entries[index.get()]
            .as_mut()
            .expect("occupied arena entry")
    }

    pub(super) fn index_of(&self, id: &ElementId) -> Option<ArenaIndex> {
        self.mapping.get(id).copied()
    }

    pub(super) fn node_by_id(&self, id: &ElementId) -> Option<&TimedNode> {
        self.index_of(id).map(|index| &self.entry(index).node)
    }

    pub(super) fn swap_node(
        &mut self,
        id: &ElementId,
        replacement: &mut TimedNode,
        change: EditDirection,
    ) {
        let index = self.mapping[id];
        let current = &mut self.entry_mut(index).node;
        let old = current.sseq;
        let new = replacement.sseq;
        let visibility_changed = current.v.is_some() != replacement.v.is_some();
        std::mem::swap(current, replacement);
        if visibility_changed {
            self.positions.toggle(index);
        }
        self.gc.track(&index, old, new, change);
    }

    pub(super) fn mark_tombstone_for_gc(&mut self, id: &ElementId, sseq: u64) {
        let Some(index) = self.index_of(id) else {
            return;
        };
        let node = &mut self.entry_mut(index).node;
        debug_assert!(node.v.is_none());
        // The last accepted deletion need not have the greatest timestamp.
        if node.sseq.is_none_or(|previous| previous < sseq) {
            node.sseq = Some(sseq);
            self.gc.bury(sseq, index);
        }
    }

    fn next_index(&self, previous: Option<ArenaIndex>) -> Option<ArenaIndex> {
        match previous {
            Some(index) => self.entry(index).next,
            None => self.head,
        }
    }

    fn entries_from(
        &self,
        mut cursor: Option<ArenaIndex>,
    ) -> impl Iterator<Item = (ArenaIndex, &Entry)> {
        std::iter::from_fn(move || {
            let index = cursor?;
            let entry = self.entry(index);
            cursor = entry.next;
            Some((index, entry))
        })
    }

    pub(super) fn successors_after(
        &self,
        previous: Option<ArenaIndex>,
    ) -> impl Iterator<Item = (ArenaIndex, &ElementId)> {
        self.entries_from(self.next_index(previous))
            .map(|(index, entry)| (index, &entry.id))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&ElementId, &TimedNode)> {
        self.entries_from(self.head)
            .map(|(_, entry)| (&entry.id, &entry.node))
    }

    pub(super) fn live_count(&self) -> usize {
        self.positions.len()
    }

    pub(super) fn shared_live_values(&self) -> Vec<QValue> {
        self.positions.collect_visible(|index| {
            self.entry(index)
                .node
                .shared_value()
                .expect("indexed live entry")
        })
    }

    pub(super) fn visible_entries(
        &self,
        pos: usize,
    ) -> impl Iterator<Item = (&ElementId, &QValue)> {
        self.positions.visible_from(pos).map(|index| {
            let entry = self.entry(index);
            (
                &entry.id,
                entry.node.v.as_ref().expect("indexed live entry"),
            )
        })
    }

    pub(super) fn reserve(&mut self, count: usize) {
        self.mapping.reserve(count);
        let additional = count.saturating_sub(self.free.len());
        self.entries.reserve(additional);
        self.positions.reserve(additional);
    }

    pub(super) fn append(&mut self, id: ElementId, node: TimedNode) {
        self.insert_after(self.tail, id, node);
    }

    pub(super) fn insert_after(
        &mut self,
        prev: Option<ArenaIndex>,
        id: ElementId,
        node: TimedNode,
    ) -> ArenaIndex {
        let next = self.next_index(prev);
        let index = self.free.pop().unwrap_or_else(|| {
            let index = ArenaIndex::new(self.entries.len());
            self.entries.push(None);
            index
        });
        self.positions.insert(prev, index, node.v.is_some());
        let old = self.mapping.insert(id.clone(), index);
        debug_assert!(old.is_none());
        // Snapshot restore can insert an already approved tombstone.
        if let Some(seq) = node.sseq {
            self.gc.bury(seq, index);
        }
        self.entries[index.get()] = Some(Entry {
            id,
            node,
            prev,
            next,
        });
        if let Some(left) = prev {
            self.entry_mut(left).next = Some(index);
        } else {
            self.head = Some(index);
        }
        if let Some(right) = next {
            self.entry_mut(right).prev = Some(index);
        } else {
            self.tail = Some(index);
        }
        index
    }

    /// Later insertions have already been rolled back, so this batch is contiguous.
    pub(super) fn unlink_batch_from_id(&mut self, first: &ElementId, count: usize) {
        self.unlink(self.mapping[first], count);
    }

    pub(super) fn collect_tombstones(&mut self, safe_sseq: u64) -> usize {
        let mut count = 0;
        while let Some((seq, indices)) = self.gc.sweep(safe_sseq) {
            for index in indices {
                if self.entries[index.get()]
                    .as_ref()
                    .is_some_and(|entry| entry.node.matches_tombstone_sseq(seq))
                {
                    count += 1;
                    self.unlink(index, 1);
                }
            }
        }
        count
    }

    fn unlink(&mut self, start: ArenaIndex, count: usize) {
        let prev = self.entry(start).prev;
        let mut next = Some(start);
        for _ in 0..count {
            let index = next.expect("inserted batch remains linked");
            let entry = self.entries[index.get()]
                .take()
                .expect("occupied arena entry");
            self.positions.remove(index);
            self.mapping.remove(&entry.id);
            self.free.push(index);
            next = entry.next;
        }
        if let Some(left) = prev {
            self.entry_mut(left).next = next;
        } else {
            self.head = next;
        }
        if let Some(right) = next {
            self.entry_mut(right).prev = prev;
        } else {
            self.tail = prev;
        }
    }
}

// Arena indices and free space are local to each replica.
impl PartialEq for ListArena {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for ListArena {}

#[cfg(test)]
#[path = "tests/list_arena.rs"]
mod tests;
