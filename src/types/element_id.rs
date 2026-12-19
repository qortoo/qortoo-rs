use std::fmt::{Debug, Display, Formatter};

use crate::types::{timestamp::Timestamp, uid::UID_LEN};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct ElementId {
    ts: Timestamp,
    /// Zero-based position within the insertion that created this element.
    ordinal: u32,
}

impl ElementId {
    /// Logical payload bytes for Lamport, CUID and ordinal.
    pub(crate) const SIZE: u64 = (size_of::<u64>() + UID_LEN + size_of::<u32>()) as u64;

    pub(crate) fn new(ts: &Timestamp, ordinal: u32) -> Self {
        Self {
            ts: ts.clone(),
            ordinal,
        }
    }

    pub(crate) fn timestamp(&self) -> &Timestamp {
        &self.ts
    }

    pub(crate) fn ordinal(&self) -> u32 {
        self.ordinal
    }
}

impl Debug for ElementId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self, f)
    }
}

impl Display for ElementId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}:{}:{}]",
            self.timestamp().lamport(),
            self.timestamp().cuid(),
            self.ordinal()
        )
    }
}

#[cfg(test)]
mod tests_element_id {
    use std::collections::HashSet;

    use super::*;
    use crate::types::uid::Cuid;

    fn new_timestamp(lamport: u64, cuid: &str) -> Timestamp {
        Timestamp::new(lamport, &Cuid::try_from(cuid).unwrap())
    }

    #[test]
    fn can_create_an_element_id() {
        let ts = new_timestamp(1, "0000000000000001");
        let element_id = ElementId::new(&ts, 2);

        assert_eq!(element_id.timestamp(), &ts);
        assert_eq!(element_id.ordinal(), 2);
    }

    #[test]
    fn can_compare_exact_element_identity() {
        let ts = new_timestamp(1, "0000000000000001");
        let first = ElementId::new(&ts, 1);
        let second = ElementId::new(&ts, 2);

        assert_ne!(first, second);
    }

    #[test]
    fn can_hash_exact_element_identity() {
        let ts = new_timestamp(1, "0000000000000001");
        let first = ElementId::new(&ts, 1);
        let second = ElementId::new(&ts, 2);
        let element_ids = HashSet::from([first, second]);

        assert_eq!(element_ids.len(), 2);
    }

    #[test]
    fn can_order_element_ids_by_timestamp_then_ordinal() {
        let earlier_ts = new_timestamp(1, "0000000000000001");
        let later_ts = new_timestamp(2, "0000000000000001");

        assert!(ElementId::new(&earlier_ts, u32::MAX) < ElementId::new(&later_ts, 0));
        assert!(ElementId::new(&earlier_ts, 1) < ElementId::new(&earlier_ts, 2));
    }

    #[test]
    fn can_display_an_element_id() {
        let element_id = ElementId::new(&new_timestamp(1, "0000000000000001"), 2);

        assert_eq!(element_id.to_string(), "[1:0000000000000001:2]");
        assert_eq!(format!("{element_id:?}"), element_id.to_string());
    }
}
