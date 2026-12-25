//! B+ tree over arena indices in caller-defined order.
//! Allocate indices consecutively from zero and remove each from the tree before reuse.

use super::arena_index::ArenaIndex;

type NodeId = usize;
const FANOUT: usize = 16;
const LEAF_SIZE: usize = 64;
const FIRST_LEAF_ID: NodeId = 0;
const _: () = assert!(LEAF_SIZE * 2 <= u128::BITS as usize);

#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
struct Leaf {
    /// Arena indices in sequence order, including hidden insertion anchors.
    indices: Vec<ArenaIndex>,
    /// Bit `i` marks `indices[i]` as visible. Extra bits allow temporary growth during splits and merges.
    live_bitmap: u128,
    /// Next leaf in sequence order for range scans.
    next: Option<NodeId>,
}

impl Leaf {
    fn visible_from(&self, pos: usize) -> impl Iterator<Item = ArenaIndex> + '_ {
        let mut bits = self.live_bitmap;
        for _ in 0..pos {
            bits &= bits - 1;
        }
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let at = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(self.indices[at])
        })
    }

    fn offset(&self, index: ArenaIndex) -> usize {
        if self.indices.last() == Some(&index) {
            return self.indices.len() - 1;
        }
        // Batch inserts and snapshot restoration usually allocate consecutive indices.
        let at = index.get().wrapping_sub(self.indices[0].get());
        if self.indices.get(at) == Some(&index) {
            return at;
        }
        self.indices
            .iter()
            .position(|&i| i == index)
            .expect("arena index in leaf")
    }

    fn insert(&mut self, at: usize, index: ArenaIndex, visible: bool) {
        self.indices.insert(at, index);
        let low = (1u128 << at) - 1;
        self.live_bitmap = (self.live_bitmap & low)
            | (u128::from(visible) << at)
            | ((self.live_bitmap & !low) << 1);
    }

    fn remove(&mut self, at: usize) {
        self.indices.remove(at);
        let low = (1u128 << at) - 1;
        self.live_bitmap = (self.live_bitmap & low) | ((self.live_bitmap >> 1) & !low);
    }
}

#[cfg_attr(test, derive(Clone))]
enum NodeKind {
    Leaf(Leaf),
    Branch(Vec<NodeId>),
}

#[cfg_attr(test, derive(Clone))]
struct Node {
    /// Link for propagating count changes upward. Only the root has no parent.
    parent: Option<NodeId>,
    /// Visible entries in this subtree. Lookups use this count to skip whole subtrees.
    live_count: usize,
    /// Ordered child IDs for a branch, or arena indices for a leaf.
    kind: NodeKind,
}

impl Node {
    fn occupancy(&self) -> (usize, usize) {
        match &self.kind {
            NodeKind::Leaf(leaf) => (leaf.indices.len(), LEAF_SIZE),
            NodeKind::Branch(children) => (children.len(), FANOUT),
        }
    }

    fn leaf_mut(&mut self) -> &mut Leaf {
        let NodeKind::Leaf(leaf) = &mut self.kind else {
            unreachable!()
        };
        leaf
    }

    fn children_mut(&mut self) -> &mut Vec<NodeId> {
        let NodeKind::Branch(children) = &mut self.kind else {
            unreachable!()
        };
        children
    }
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct SequenceBPlusTree {
    /// Storage for branches and leaves, indexed by `NodeId`.
    nodes: Vec<Node>,
    /// Node IDs available for reuse after merges or root collapse.
    free: Vec<NodeId>,
    /// Starting node for lookups. Its live count is the sequence length.
    root: NodeId,
    /// Maps each arena index to its leaf, including indices of hidden entries.
    leaf_by_index: Vec<NodeId>,
}

impl Default for SequenceBPlusTree {
    fn default() -> Self {
        Self {
            nodes: vec![Node {
                parent: None,
                live_count: 0,
                kind: NodeKind::Leaf(Leaf::default()),
            }],
            free: Vec::new(),
            root: FIRST_LEAF_ID,
            leaf_by_index: Vec::new(),
        }
    }
}

impl SequenceBPlusTree {
    pub(super) fn len(&self) -> usize {
        self.nodes[self.root].live_count
    }

    pub(super) fn reserve(&mut self, additional: usize) {
        self.leaf_by_index.reserve(additional);
    }

    fn leaves_from(&self, first: NodeId) -> impl Iterator<Item = &Leaf> {
        let mut next = Some(first);
        std::iter::from_fn(move || {
            let NodeKind::Leaf(leaf) = &self.nodes[next?].kind else {
                unreachable!()
            };
            next = leaf.next;
            Some(leaf)
        })
    }

    pub(super) fn collect_visible<T>(&self, read: impl Fn(ArenaIndex) -> T) -> Vec<T> {
        let mut values = Vec::with_capacity(self.len());
        if self.len() == 0 {
            return values;
        }
        for leaf in self.leaves_from(FIRST_LEAF_ID) {
            if leaf.live_bitmap.count_ones() as usize == leaf.indices.len() {
                values.extend(leaf.indices.iter().copied().map(&read));
            } else {
                values.extend(leaf.visible_from(0).map(&read));
            }
        }
        values
    }

    pub(super) fn visible_from(&self, mut pos: usize) -> impl Iterator<Item = ArenaIndex> + '_ {
        let mut id = self.root;
        while let NodeKind::Branch(children) = &self.nodes[id].kind {
            id = *children
                .iter()
                .find(|&&child| {
                    let count = self.nodes[child].live_count;
                    if pos < count {
                        return true;
                    }
                    pos -= count;
                    false
                })
                .expect("validated visible position");
        }
        self.leaves_from(id)
            .flat_map(move |leaf| leaf.visible_from(std::mem::take(&mut pos)))
    }

    pub(super) fn insert(&mut self, prev: Option<ArenaIndex>, index: ArenaIndex, visible: bool) {
        // Splits always keep the left half and merges always retain the left sibling.
        let id = prev.map_or(FIRST_LEAF_ID, |i| self.leaf_by_index[i.get()]);
        let leaf = self.nodes[id].leaf_mut();
        let at = prev.map_or(0, |i| leaf.offset(i) + 1);
        leaf.insert(at, index, visible);
        if index.get() == self.leaf_by_index.len() {
            self.leaf_by_index.push(id);
        } else {
            self.leaf_by_index[index.get()] = id;
        }
        if visible {
            self.adjust(id, true);
        }
        self.split_overflow(id);
    }

    pub(super) fn toggle(&mut self, index: ArenaIndex) {
        let id = self.leaf_by_index[index.get()];
        let leaf = self.nodes[id].leaf_mut();
        let bit = 1u128 << leaf.offset(index);
        leaf.live_bitmap ^= bit;
        let visible = leaf.live_bitmap & bit != 0;
        self.adjust(id, visible);
    }

    pub(super) fn remove(&mut self, index: ArenaIndex) {
        let id = self.leaf_by_index[index.get()];
        let leaf = self.nodes[id].leaf_mut();
        let at = leaf.offset(index);
        let visible = leaf.live_bitmap & (1 << at) != 0;
        leaf.remove(at);
        if visible {
            self.adjust(id, false);
        }
        self.rebalance(id);
    }

    fn adjust(&mut self, mut id: NodeId, added: bool) {
        loop {
            let node = &mut self.nodes[id];
            if added {
                node.live_count += 1;
            } else {
                node.live_count -= 1;
            }
            let Some(parent) = node.parent else { break };
            id = parent;
        }
    }

    fn allocate(&mut self, node: Node) -> NodeId {
        if let Some(id) = self.free.pop() {
            self.nodes[id] = node;
            id
        } else {
            self.nodes.push(node);
            self.nodes.len() - 1
        }
    }

    fn adopt_children(&mut self, id: NodeId) {
        let NodeKind::Branch(children) = &mut self.nodes[id].kind else {
            unreachable!()
        };
        let children = std::mem::take(children);
        for &child in &children {
            self.nodes[child].parent = Some(id);
        }
        self.nodes[id].kind = NodeKind::Branch(children);
    }

    fn split_overflow(&mut self, mut id: NodeId) {
        loop {
            let (len, max) = self.nodes[id].occupancy();
            if len <= max {
                return;
            }
            let mid = len / 2;
            let parent = self.nodes[id].parent.unwrap_or_else(|| {
                self.root = self.allocate(Node {
                    parent: None,
                    live_count: self.nodes[id].live_count,
                    kind: NodeKind::Branch(vec![id]),
                });
                self.nodes[id].parent = Some(self.root);
                self.root
            });
            let kind = match &mut self.nodes[id].kind {
                NodeKind::Leaf(leaf) => {
                    let right = Leaf {
                        indices: leaf.indices.split_off(mid),
                        live_bitmap: leaf.live_bitmap >> mid,
                        next: leaf.next,
                    };
                    leaf.live_bitmap &= (1 << mid) - 1;
                    NodeKind::Leaf(right)
                }
                NodeKind::Branch(children) => NodeKind::Branch(children.split_off(mid)),
            };
            let live_count = match &kind {
                NodeKind::Leaf(leaf) => leaf.live_bitmap.count_ones() as usize,
                NodeKind::Branch(children) => {
                    children.iter().map(|&c| self.nodes[c].live_count).sum()
                }
            };
            self.nodes[id].live_count -= live_count;
            let right = self.allocate(Node {
                parent: Some(parent),
                live_count,
                kind,
            });
            match &self.nodes[right].kind {
                NodeKind::Leaf(leaf) => {
                    for index in &leaf.indices {
                        self.leaf_by_index[index.get()] = right;
                    }
                    self.nodes[id].leaf_mut().next = Some(right);
                }
                NodeKind::Branch(_) => self.adopt_children(right),
            }
            let children = self.nodes[parent].children_mut();
            let at = children.iter().position(|&c| c == id).unwrap();
            children.insert(at + 1, right);
            id = parent;
        }
    }

    fn rebalance(&mut self, mut id: NodeId) {
        while let Some(parent) = self.nodes[id].parent {
            let (len, max) = self.nodes[id].occupancy();
            if len >= max / 2 {
                return;
            }
            let siblings = self.nodes[parent].children_mut();
            let at = siblings
                .iter()
                .position(|&c| c == id)
                .unwrap()
                .saturating_sub(1);
            let left = siblings[at];
            let right = siblings.remove(at + 1);
            self.merge(left, right);
            // If both siblings cannot fit, redistribute by splitting the combined node.
            self.split_overflow(left);
            id = parent;
        }
        if let NodeKind::Branch(children) = &self.nodes[id].kind
            && children.len() == 1
        {
            self.root = children[0];
            self.nodes[self.root].parent = None;
            self.free.push(id);
        }
    }

    fn merge(&mut self, left: NodeId, right: NodeId) {
        let [a, b] = self.nodes.get_disjoint_mut([left, right]).unwrap();
        a.live_count += b.live_count;
        match (&mut a.kind, &mut b.kind) {
            (NodeKind::Leaf(l), NodeKind::Leaf(r)) => {
                for index in &r.indices {
                    self.leaf_by_index[index.get()] = left;
                }
                l.live_bitmap |= r.live_bitmap << l.indices.len();
                l.indices.append(&mut r.indices);
                l.next = r.next;
            }
            (NodeKind::Branch(l), NodeKind::Branch(r)) => {
                l.append(r);
                self.adopt_children(left);
            }
            _ => unreachable!(),
        }
        self.free.push(right);
    }
}

#[cfg(test)]
#[path = "tests/sequence_b_plus_tree.rs"]
mod tests;
