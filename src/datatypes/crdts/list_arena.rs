use std::{collections::HashMap, num::NonZeroUsize};

use super::{
    garbage_collector::{EditDirection, GarbageCollector},
    timed_node::TimedNode,
};
use crate::{QValue, types::element_id::ElementId};

/// One-based so an optional link fits in one machine word. Slots never leave the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotId(NonZeroUsize);

impl SlotId {
    fn index(self) -> usize {
        self.0.get() - 1
    }
}

#[cfg_attr(test, derive(Clone))]
struct Entry {
    id: ElementId,
    node: TimedNode,
    prev: Option<SlotId>,
    next: Option<SlotId>,
}

/// Links define RGA order, including tombstones. Only unlinked slots can be reused.
#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct ListArena {
    slots: Vec<Option<Entry>>,
    free: Vec<SlotId>,
    mapping: HashMap<ElementId, SlotId>,
    head: Option<SlotId>,
    tail: Option<SlotId>,
    gc: GarbageCollector<SlotId>,
}

impl ListArena {
    pub(super) fn len(&self) -> usize {
        self.mapping.len()
    }

    fn entry_at_slot(&self, slot: SlotId) -> &Entry {
        self.slots[slot.index()]
            .as_ref()
            .expect("occupied list slot")
    }

    fn entry_at_slot_mut(&mut self, slot: SlotId) -> &mut Entry {
        self.slots[slot.index()]
            .as_mut()
            .expect("occupied list slot")
    }

    pub(super) fn slot_for_id(&self, id: &ElementId) -> Option<SlotId> {
        self.mapping.get(id).copied()
    }

    pub(super) fn node_by_id(&self, id: &ElementId) -> Option<&TimedNode> {
        self.slot_for_id(id)
            .map(|slot| &self.entry_at_slot(slot).node)
    }

    pub(super) fn swap_node(
        &mut self,
        id: &ElementId,
        replacement: &mut TimedNode,
        change: EditDirection,
    ) {
        let slot = self.mapping[id];
        let current = &mut self.entry_at_slot_mut(slot).node;
        let old = current.sseq;
        let new = replacement.sseq;
        std::mem::swap(current, replacement);
        self.gc.track(&slot, old, new, change);
    }

    pub(super) fn mark_tombstone_for_gc(&mut self, id: &ElementId, sseq: u64) {
        let Some(slot) = self.slot_for_id(id) else {
            return;
        };
        let node = &mut self.entry_at_slot_mut(slot).node;
        debug_assert!(node.v.is_none());
        // The last accepted deletion need not have the greatest timestamp.
        if node.sseq.is_none_or(|previous| previous < sseq) {
            node.sseq = Some(sseq);
            self.gc.bury(sseq, slot);
        }
    }

    fn next_slot_after(&self, previous: Option<SlotId>) -> Option<SlotId> {
        match previous {
            Some(slot) => self.entry_at_slot(slot).next,
            None => self.head,
        }
    }

    fn entries_from_slot(
        &self,
        mut cursor: Option<SlotId>,
    ) -> impl Iterator<Item = (SlotId, &Entry)> {
        std::iter::from_fn(move || {
            let slot = cursor?;
            let entry = self.entry_at_slot(slot);
            cursor = entry.next;
            Some((slot, entry))
        })
    }

    pub(super) fn successors_after_slot(
        &self,
        previous: Option<SlotId>,
    ) -> impl Iterator<Item = (SlotId, &ElementId)> {
        self.entries_from_slot(self.next_slot_after(previous))
            .map(|(slot, entry)| (slot, &entry.id))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&ElementId, &TimedNode)> {
        self.entries_from_slot(self.head)
            .map(|(_, entry)| (&entry.id, &entry.node))
    }

    /// Seek from the nearer visible end, then yield the range in forward order.
    pub(super) fn visible_entries(
        &self,
        pos: usize,
        live_count: usize,
    ) -> impl Iterator<Item = (&ElementId, &QValue)> {
        let from_tail = live_count - 1 - pos;
        let (start, skip) = if pos <= from_tail {
            (self.head, pos)
        } else {
            let start = std::iter::successors(self.tail, |&slot| self.entry_at_slot(slot).prev)
                .filter(|&slot| self.entry_at_slot(slot).node.v.is_some())
                .nth(from_tail);
            (start, 0)
        };
        self.entries_from_slot(start)
            .filter_map(|(_, entry)| Some((&entry.id, entry.node.v.as_ref()?)))
            .skip(skip)
    }

    pub(super) fn reserve(&mut self, count: usize) {
        self.mapping.reserve(count);
        self.slots.reserve(count.saturating_sub(self.free.len()));
    }

    pub(super) fn append(&mut self, id: ElementId, node: TimedNode) {
        self.insert_after_slot(self.tail, id, node);
    }

    pub(super) fn insert_after_slot(
        &mut self,
        prev: Option<SlotId>,
        id: ElementId,
        node: TimedNode,
    ) -> SlotId {
        let next = self.next_slot_after(prev);
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            SlotId(NonZeroUsize::new(self.slots.len()).unwrap())
        });
        let old = self.mapping.insert(id.clone(), slot);
        debug_assert!(old.is_none());
        // Snapshot restore can insert an already approved tombstone.
        if let Some(seq) = node.sseq {
            self.gc.bury(seq, slot);
        }
        self.slots[slot.index()] = Some(Entry {
            id,
            node,
            prev,
            next,
        });
        if let Some(left) = prev {
            self.entry_at_slot_mut(left).next = Some(slot);
        } else {
            self.head = Some(slot);
        }
        if let Some(right) = next {
            self.entry_at_slot_mut(right).prev = Some(slot);
        } else {
            self.tail = Some(slot);
        }
        slot
    }

    /// Later insertions have already been rolled back, so this batch is contiguous.
    pub(super) fn unlink_batch_from_id(&mut self, first: &ElementId, count: usize) {
        self.unlink(self.mapping[first], count);
    }

    pub(super) fn collect_tombstones(&mut self, safe_sseq: u64) -> usize {
        let mut count = 0;
        while let Some((seq, slots)) = self.gc.sweep(safe_sseq) {
            for slot in slots {
                if self.slots[slot.index()]
                    .as_ref()
                    .is_some_and(|entry| entry.node.matches_tombstone_sseq(seq))
                {
                    count += 1;
                    self.unlink(slot, 1);
                }
            }
        }
        count
    }

    fn unlink(&mut self, start: SlotId, count: usize) {
        let prev = self.entry_at_slot(start).prev;
        let mut next = Some(start);
        for _ in 0..count {
            let slot = next.expect("inserted batch remains linked");
            let entry = self.slots[slot.index()].take().expect("occupied list slot");
            self.mapping.remove(&entry.id);
            self.free.push(slot);
            next = entry.next;
        }
        if let Some(left) = prev {
            self.entry_at_slot_mut(left).next = next;
        } else {
            self.head = next;
        }
        if let Some(right) = next {
            self.entry_at_slot_mut(right).prev = prev;
        } else {
            self.tail = prev;
        }
    }
}

// Slot assignment and free space are local to each replica.
impl PartialEq for ListArena {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for ListArena {}

#[cfg(test)]
impl ListArena {
    pub(super) fn check_invariants(&self) {
        self.check_approvals();
        self.check_links();
    }

    pub(super) fn candidate_count(&self) -> usize {
        self.gc.candidates().count()
    }

    fn check_approvals(&self) {
        let mut approved = self
            .gc
            .candidates()
            .filter(|(seq, slot)| {
                self.slots[slot.index()]
                    .as_ref()
                    .and_then(|entry| entry.node.sseq)
                    == Some(*seq)
            })
            .map(|(seq, slot)| (seq, slot.index()))
            .collect::<Vec<_>>();
        approved.sort_unstable();
        approved.dedup();
        let mut expected = Vec::new();

        for (i, entry) in self.slots.iter().enumerate() {
            if let Some(entry) = entry
                && let Some(seq) = entry.node.sseq
            {
                assert!(entry.node.v.is_none());
                expected.push((seq, i));
            }
        }
        expected.sort_unstable();
        assert_eq!(approved, expected);
    }

    fn check_links(&self) {
        let mut previous = None;
        let mut count = 0;
        for (slot, id) in self.successors_after_slot(None) {
            assert_eq!(self.slot_for_id(id), Some(slot));
            assert_eq!(self.entry_at_slot(slot).prev, previous);
            previous = Some(slot);
            count += 1;
            assert!(count <= self.len());
        }
        assert_eq!(previous, self.tail);
        assert_eq!(count, self.len());
        assert_eq!(self.free.len() + count, self.slots.len());
        let mut vacant = self.free.iter().map(|s| s.index()).collect::<Vec<_>>();
        vacant.sort_unstable();
        assert!(
            vacant.into_iter().eq(self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(i, e)| e.is_none().then_some(i)))
        );
    }
}
