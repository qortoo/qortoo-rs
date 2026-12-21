use std::fmt::{Debug, Display, Formatter};

use crate::types::uid::{Cuid, UID_LEN};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct Timestamp {
    lamport: u64,
    cuid: Cuid,
}

impl Timestamp {
    /// Logical bytes for the Lamport clock and writer CUID.
    pub(crate) const LOGICAL_BYTES: u64 = size_of::<u64>() as u64 + UID_LEN as u64;

    /// Returns the synthetic timestamp used by CRDT initial states.
    ///
    /// CRDTs that use this sentinel must reserve Lamport zero and require
    /// positive Lamport values for their real modification operations.
    pub(crate) fn initial() -> Self {
        Self {
            lamport: 0,
            cuid: Cuid::new_nil(),
        }
    }

    pub(crate) fn new(lamport: u64, cuid: &Cuid) -> Self {
        Self {
            lamport,
            cuid: cuid.clone(),
        }
    }

    pub(crate) fn lamport(&self) -> u64 {
        self.lamport
    }

    pub(crate) fn cuid(&self) -> &Cuid {
        &self.cuid
    }

    pub(crate) fn is_initial(&self) -> bool {
        self == &Self::initial()
    }
}

impl Debug for Timestamp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self, f)
    }
}

impl Display for Timestamp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}:{}]", self.lamport, self.cuid)
    }
}

#[cfg(test)]
mod tests_timestamp {
    use std::collections::HashSet;

    use super::*;

    fn new_cuid(value: &str) -> Cuid {
        Cuid::try_from(value).unwrap()
    }

    #[test]
    fn can_create_a_timestamp() {
        let cuid = new_cuid("0000000000000001");
        let ts = Timestamp::new(1, &cuid);

        assert_eq!(ts.lamport(), 1);
        assert_eq!(ts.cuid(), &cuid);
    }

    #[test]
    fn can_create_an_initial_timestamp_older_than_real_operations() {
        let initial_ts = Timestamp::initial();
        let real_ts = Timestamp::new(1, &new_cuid("----------------"));

        assert!(initial_ts.is_initial());
        assert_eq!(initial_ts.lamport(), 0);
        assert_eq!(initial_ts.cuid(), &Cuid::new_nil());
        assert!(initial_ts < real_ts);
        assert!(!real_ts.is_initial());
    }

    #[test]
    fn can_compare_timestamp_identity() {
        let cuid = new_cuid("0000000000000001");
        let ts = Timestamp::new(1, &cuid);

        assert_eq!(ts, ts.clone());
        assert_ne!(ts, Timestamp::new(2, &cuid));
    }

    #[test]
    fn can_hash_timestamp_identity() {
        let cuid = new_cuid("0000000000000001");
        let ts = Timestamp::new(1, &cuid);
        let timestamps = HashSet::from([ts.clone(), ts]);

        assert_eq!(timestamps.len(), 1);
    }

    #[test]
    fn can_order_timestamps_by_lamport() {
        let cuid = new_cuid("0000000000000001");
        let earlier_ts = Timestamp::new(1, &cuid);
        let later_ts = Timestamp::new(2, &cuid);

        assert!(earlier_ts < later_ts);
        assert!(later_ts > earlier_ts);
    }

    #[test]
    fn can_break_timestamp_ordering_ties_by_cuid() {
        let lower_ts = Timestamp::new(1, &new_cuid("0000000000000001"));
        let higher_ts = Timestamp::new(1, &new_cuid("0000000000000002"));

        assert!(lower_ts < higher_ts);
        assert!(higher_ts > lower_ts);
    }

    #[test]
    fn can_compare_lamport_boundaries_without_overflow() {
        let cuid = new_cuid("0000000000000001");
        let oldest_ts = Timestamp::new(0, &cuid);
        let newest_ts = Timestamp::new(u64::MAX, &cuid);

        assert!(oldest_ts < newest_ts);
        assert!(newest_ts > oldest_ts);
    }

    #[test]
    fn can_display_a_timestamp() {
        let ts = Timestamp::new(1, &new_cuid("0000000000000001"));

        assert_eq!(ts.to_string(), "[1:0000000000000001]");
        assert_eq!(format!("{ts:?}"), ts.to_string());
    }
}
