use std::{
    fmt::{Debug, Display, Formatter},
    time::SystemTime,
};

use chrono::Local;

use super::body::{OperationBody, OperationBodyProperties};

#[derive(Clone, PartialEq, Eq)]
pub struct Operation {
    pub lamport: u64,
    pub body: OperationBody,
    at: SystemTime,
}

impl Operation {
    pub(crate) fn size(&self) -> u64 {
        (size_of::<u64>() + size_of::<SystemTime>()) as u64 + self.body.size()
    }

    pub(crate) fn tombstone_key(&self) -> Option<&str> {
        self.body.tombstone_key()
    }

    pub fn new(body: OperationBody) -> Self {
        Self {
            lamport: Default::default(),
            body,
            at: SystemTime::now(),
        }
    }

    pub fn set_lamport(&mut self, lamport: u64) {
        self.lamport = lamport;
    }
}

impl Debug for Operation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.to_string().as_str())
    }
}

impl Display for Operation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!(
            "{}.{} {:?})",
            self.lamport,
            self.body,
            chrono::DateTime::<Local>::from(self.at)
        ))
    }
}

#[cfg(test)]
mod tests_operation {
    use std::time::SystemTime;

    use tracing::info;

    use super::*;

    #[test]
    fn can_new_and_print_operations() {
        let op = Operation::new_counter_increase(1);
        info!("{op} vs. {op:?}");
        let s = op.to_string();
        assert_eq!(s, format!("{op:?}"));

        let hello = String::from("hello");
        let hello_bytes: Box<[u8]> = hello.into_bytes().into_boxed_slice();
        let snap_op = Operation::new_snapshot(hello_bytes);
        assert_eq!(format!("{snap_op}"), format!("{snap_op:?}"));
        info!("{snap_op} vs. {snap_op:?}");
    }

    #[test]
    fn can_identify_the_target_of_a_tombstone_creating_operation() {
        let remove = Operation::new_map_remove("key".into());
        assert_eq!(remove.tombstone_key(), Some("key"));

        for operation in [
            Operation::new_map_put("key".into(), b"null".as_slice().try_into().unwrap()),
            Operation::new_counter_increase(1),
            Operation::new_variable_set(b"null".as_slice().try_into().unwrap()),
            Operation::new_snapshot(Box::default()),
        ] {
            assert_eq!(operation.tombstone_key(), None);
        }
    }

    #[test]
    fn can_measure_operation_size() {
        let constant_size = (size_of::<u64>() + size_of::<SystemTime>()) as u64;
        let op = Operation::new_counter_increase(1);
        assert_eq!(op.size(), constant_size + op.body.size());
    }
}
