use super::{ArenaIndex, NodeId, NodeKind, SequenceBPlusTree};

impl SequenceBPlusTree {
    pub(in super::super) fn check(&self, expected: impl Iterator<Item = (ArenaIndex, bool)>) {
        let mut leaves = Vec::new();
        self.check_node(self.root, None, &mut leaves);
        let mut expected = expected;
        for (i, &id) in leaves.iter().enumerate() {
            let NodeKind::Leaf(leaf) = &self.nodes[id].kind else {
                unreachable!()
            };
            assert_eq!(leaf.next, leaves.get(i + 1).copied());
            assert_eq!(leaf.live_bitmap >> leaf.indices.len(), 0);
            for (offset, &index) in leaf.indices.iter().enumerate() {
                assert_eq!(self.leaf_by_index[index.get()], id);
                assert_eq!(
                    expected.next(),
                    Some((index, leaf.live_bitmap & (1 << offset) != 0))
                );
            }
        }
        assert_eq!(expected.next(), None);
    }

    fn check_node(&self, id: NodeId, parent: Option<NodeId>, leaves: &mut Vec<NodeId>) -> usize {
        let node = &self.nodes[id];
        assert_eq!(node.parent, parent);
        let (len, max) = node.occupancy();
        assert!(len <= max && (parent.is_none() || len >= max / 2));
        match &node.kind {
            NodeKind::Branch(children) => {
                assert!(children.len() >= 2);
                let mut height = None;
                for &child in children {
                    let h = self.check_node(child, Some(id), leaves);
                    assert_eq!(*height.get_or_insert(h), h);
                }
                assert_eq!(
                    node.live_count,
                    children
                        .iter()
                        .map(|&c| self.nodes[c].live_count)
                        .sum::<usize>()
                );
                1 + height.unwrap()
            }
            NodeKind::Leaf(leaf) => {
                assert_eq!(node.live_count, leaf.live_bitmap.count_ones() as usize);
                leaves.push(id);
                0
            }
        }
    }
}

#[test]
fn can_preserve_ranks_through_splits_visibility_changes_merges_and_reuse() {
    let mut tree = SequenceBPlusTree::default();
    let mut order = Vec::<(ArenaIndex, bool)>::new();
    let mut seed = 42u32;
    let mut choose = |len| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed as usize % len
    };
    let verify = |tree: &SequenceBPlusTree, entries: &[(ArenaIndex, bool)]| {
        tree.check(entries.iter().copied());
        let visible = entries
            .iter()
            .filter_map(|&(index, live)| live.then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(tree.len(), visible.len());
        assert_eq!(tree.collect_visible(|index| index), visible);
        if !visible.is_empty() {
            assert!(tree.visible_from(0).eq(visible.iter().copied()));
            for (pos, &index) in visible.iter().enumerate() {
                assert_eq!(tree.visible_from(pos).next(), Some(index));
            }
        }
    };
    for _ in 0..2 {
        for i in 1..=4096 {
            let at = choose(order.len() + 1);
            let index = ArenaIndex::new(i - 1);
            let prev = at.checked_sub(1).map(|p| order[p].0);
            tree.insert(prev, index, i % 3 != 0);
            order.insert(at, (index, i % 3 != 0));
        }
        verify(&tree, &order);
        for (index, live) in &mut order[100..3900] {
            if *live {
                tree.toggle(*index);
                *live = false;
            }
        }
        verify(&tree, &order);
        for (index, live) in order.iter_mut().step_by(7) {
            tree.toggle(*index);
            *live = !*live;
        }
        while !order.is_empty() {
            tree.remove(order.remove(choose(order.len())).0);
            if order.len().is_multiple_of(127) {
                verify(&tree, &order);
            }
        }
    }
}
