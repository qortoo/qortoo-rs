mod counter_crdt;
mod crdt;
mod timed_node;
mod variable_crdt;

pub(super) fn permutations(items: &mut [usize], index: usize, action: &mut impl FnMut(&[usize])) {
    if index == items.len() {
        action(items);
        return;
    }
    for next in index..items.len() {
        items.swap(index, next);
        permutations(items, index + 1, action);
        items.swap(index, next);
    }
}
