use super::ListArena;

impl ListArena {
    pub(in super::super) fn check_invariants(&self) {
        self.check_approvals();
        self.check_links();
        self.positions.check(
            self.entries_from(self.head)
                .map(|(index, entry)| (index, entry.node.v.is_some())),
        );
    }

    pub(in super::super) fn candidate_count(&self) -> usize {
        self.gc.candidates().count()
    }

    fn check_approvals(&self) {
        let mut approved = self
            .gc
            .candidates()
            .filter(|(seq, index)| {
                self.entries[index.get()]
                    .as_ref()
                    .and_then(|entry| entry.node.sseq)
                    == Some(*seq)
            })
            .map(|(seq, index)| (seq, index.get()))
            .collect::<Vec<_>>();
        approved.sort_unstable();
        approved.dedup();
        let mut expected = Vec::new();

        for (i, entry) in self.entries.iter().enumerate() {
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
        for (index, id) in self.successors_after(None) {
            assert_eq!(self.index_of(id), Some(index));
            assert_eq!(self.entry(index).prev, previous);
            previous = Some(index);
            count += 1;
            assert!(count <= self.len());
        }
        assert_eq!(previous, self.tail);
        assert_eq!(count, self.len());
        assert_eq!(self.free.len() + count, self.entries.len());
        let mut vacant = self
            .free
            .iter()
            .map(|index| index.get())
            .collect::<Vec<_>>();
        vacant.sort_unstable();
        assert!(
            vacant.into_iter().eq(self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| e.is_none().then_some(i)))
        );
    }
}
