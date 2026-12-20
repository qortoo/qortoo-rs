use std::fmt::{Debug, Display, Formatter};

use crate::{
    DataType,
    operations::{Operation, body::OperationBody},
    types,
    types::{operation_id::OperationId, uid::Cuid},
};

const TRANSACTION_CONSTANT_SIZE: u64 = (size_of::<Vec<Operation>>() // operations
    + types::uid::UID_LEN // cuid
    + size_of::<Option<String>>() // tag
    + size_of::<u64>() // cseq
    + size_of::<u64>() // sseq
    + size_of::<bool>())  // event
    as u64;

#[derive(Clone, PartialEq, Eq, Default)]
pub struct Transaction {
    pub cuid: Cuid,
    pub cseq: u64,
    pub sseq: u64,
    pub tag: Option<String>,
    pub event: bool,
    pub operations: Vec<Operation>,
}

impl Transaction {
    pub(crate) fn size(&self) -> u64 {
        let op_size: u64 = self.operations.iter().map(|op| op.size()).sum();
        let tag_size: u64 = match &self.tag {
            Some(s) => s.len() as u64,
            None => 0,
        };
        TRANSACTION_CONSTANT_SIZE + tag_size + op_size
    }

    pub fn new(cuid: &Cuid, cseq: u64) -> Self {
        Self {
            cuid: cuid.clone(),
            cseq,
            sseq: 0,
            tag: None,
            event: false,
            operations: vec![],
        }
    }

    pub fn new_with_cuid(cuid: &Cuid) -> Self {
        Self {
            cuid: cuid.clone(),
            operations: vec![],
            ..Default::default()
        }
    }

    pub fn get_op_id(&self) -> OperationId {
        let mut op_id = OperationId::new_with_cuid(&self.cuid);
        op_id.cseq = self.cseq;
        op_id
    }

    pub fn set_tag(&mut self, tag: Option<String>) {
        self.tag = tag;
    }

    pub fn set_event(&mut self, event: bool) {
        self.event = event;
    }

    pub fn push_operation(&mut self, op: Operation) {
        self.operations.push(op);
    }

    pub(crate) fn has_operations_for(&self, datatype: DataType) -> bool {
        !self.operations.is_empty()
            && self.iter().all(|op| {
                matches!(
                    (datatype, &op.body),
                    (DataType::Counter, OperationBody::CounterIncrease(_))
                        | (DataType::Variable, OperationBody::VariableSet(_))
                        | (
                            DataType::Map,
                            OperationBody::MapPut(_) | OperationBody::MapRemove(_)
                        )
                        | (
                            DataType::List,
                            OperationBody::ListInsert(_)
                                | OperationBody::ListUpdate(_)
                                | OperationBody::ListRemove(_)
                        )
                )
            })
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Operation> {
        self.operations.iter()
    }

    #[cfg(test)]
    pub fn new_arc_for_test(cuid: &Cuid, cseq: u64) -> std::sync::Arc<Self> {
        let operations = vec![Operation::new_counter_increase(1)];
        std::sync::Arc::new(Self {
            cuid: cuid.clone(),
            cseq,
            sseq: 0,
            tag: None,
            event: false,
            operations,
        })
    }
}

impl Debug for Transaction {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl Display for Transaction {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let tag_arg = match &self.tag {
            Some(tag) => format!("🔖:{tag}"),
            None => String::new(),
        };
        let event_arg = if self.event { " ✅ " } else { " " };
        let mut lamport_arg = String::from("[]");
        if !self.operations.is_empty() {
            let first = &self.operations[0];
            if self.operations.len() > 1 {
                if let Some(last) = self.operations.last() {
                    lamport_arg = format!("[{}-{}]", first, last)
                }
            } else {
                lamport_arg = format!("[{}]", first)
            }
        }
        f.write_fmt(format_args!(
            "TX({}{}{}:{}:{}:{})",
            tag_arg, event_arg, self.cuid, self.cseq, self.sseq, lamport_arg,
        ))
    }
}

#[cfg(test)]
mod tests_transaction {
    use tracing::info;

    use super::{OperationId, TRANSACTION_CONSTANT_SIZE, Transaction};
    use crate::operations::Operation;

    #[test]
    fn can_debug_and_display_transaction() {
        let mut op_id = OperationId::new();
        let cseq = op_id.next_cseq();
        let mut tx = Transaction::new(&op_id.cuid, cseq);
        info!("{tx}");
        tx.set_tag(Some("tag1".to_string()));
        tx.set_event(true);
        info!("{tx}");
        let mut op1 = Operation::new_counter_increase(1);
        op1.lamport = 1;
        let mut op2 = Operation::new_counter_increase(2);
        op2.lamport = 2;
        tx.operations.push(op1);
        info!("{tx:?}");
        tx.set_event(false);
        tx.operations.push(op2);
        info!("{tx}");

        let op_id_tx = tx.get_op_id();
        info!("{op_id_tx}");
        assert_eq!(op_id, op_id_tx);
    }

    #[test]
    fn can_measure_transaction_size() {
        let mut op_id = OperationId::new();
        let cseq = op_id.next_cseq();
        let mut tx = Transaction::new(&op_id.cuid, cseq);
        assert_eq!(tx.size(), TRANSACTION_CONSTANT_SIZE);
        tx.set_tag(Some("1234567890".to_string()));
        assert_eq!(tx.size(), TRANSACTION_CONSTANT_SIZE + 10);
        let op = Operation::new_counter_increase(1);
        tx.push_operation(op.clone());
        assert_eq!(tx.size(), TRANSACTION_CONSTANT_SIZE + 10 + op.size());
        tx.push_operation(op.clone());
        assert_eq!(tx.size(), TRANSACTION_CONSTANT_SIZE + 10 + op.size() * 2);
    }
}
