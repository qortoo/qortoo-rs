use std::num::NonZeroUsize;

/// One-based internally so an optional arena index fits in one machine word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ArenaIndex(NonZeroUsize);

impl ArenaIndex {
    pub(super) fn new(index: usize) -> Self {
        Self(NonZeroUsize::new(index + 1).expect("arena index fits in a machine word"))
    }

    pub(super) fn get(self) -> usize {
        self.0.get() - 1
    }
}
