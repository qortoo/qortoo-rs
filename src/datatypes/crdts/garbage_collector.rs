use std::collections::BTreeMap;

/// Local candidates grouped by deletion sequence. A later edit may supersede a
/// candidate, so the owner checks the current node before reclaiming it.
#[cfg_attr(test, derive(Clone))]
pub(super) struct GarbageCollector<K> {
    /// A cemetery for tombstone candidates with server-assigned sequences (sseq).
    semetery: BTreeMap<u64, Vec<K>>,
}

pub(super) enum EditDirection {
    Apply,
    Rollback,
}

impl<K> Default for GarbageCollector<K> {
    fn default() -> Self {
        Self {
            semetery: BTreeMap::new(),
        }
    }
}

impl<K> GarbageCollector<K> {
    pub(super) fn bury(&mut self, sseq: u64, key: K) {
        self.semetery.entry(sseq).or_default().push(key);
    }

    pub(super) fn track(
        &mut self,
        key: &K,
        old: Option<u64>,
        new: Option<u64>,
        change: EditDirection,
    ) where
        K: Clone + Eq,
    {
        if old == new {
            return;
        }
        match change {
            EditDirection::Apply => {
                if let Some(sseq) = new {
                    self.bury(sseq, key.clone());
                }
            }
            EditDirection::Rollback => {
                // The original candidate survives until GC, which cannot run inside a batch.
                // Undo only the tentative append so rejected retries never accumulate.
                if let Some(sseq) = old {
                    let group = self.semetery.get_mut(&sseq).expect("registered deletion");
                    assert!(
                        group.pop().as_ref() == Some(key),
                        "rollback follows reverse registration order"
                    );
                    if group.is_empty() {
                        self.semetery.remove(&sseq);
                    }
                }
            }
        }
    }

    /// Removes the earliest eligible group. The caller verifies each candidate.
    pub(super) fn sweep(&mut self, safe_sseq: u64) -> Option<(u64, Vec<K>)> {
        let first = self.semetery.first_entry()?;
        (*first.key() <= safe_sseq).then(|| first.remove_entry())
    }

    #[cfg(test)]
    pub(super) fn candidates(&self) -> impl Iterator<Item = (u64, &K)> {
        self.semetery
            .iter()
            .flat_map(|(&seq, keys)| keys.iter().map(move |key| (seq, key)))
    }
}
