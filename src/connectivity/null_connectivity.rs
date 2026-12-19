use std::sync::Arc;

use crossbeam_channel::Sender;

use crate::{
    CollectionInfo, DatatypeState,
    connectivity::Connectivity,
    datatypes::{event_loop::Event, wired::WiredDatatype},
    errors::{connectivity::ConnectivityError, messages::sync as msg, push_pull::PushPullError},
    types::{checkpoint::CheckPoint, push_pull_pack::PushPullPack, uid::Cuid},
};

#[derive(Debug)]
pub struct NullConnectivity {}

impl NullConnectivity {
    pub fn new() -> Self {
        Self {}
    }

    fn push_transaction(&self, pushed: &PushPullPack, pulled: &mut PushPullPack) {
        pulled.checkpoint = CheckPoint::new(pushed.checkpoint.cseq, pushed.checkpoint.cseq);
    }

    fn set_illegal_push_request(&self, pulled: &mut PushPullPack, reason: &str) {
        pulled.error = Some(PushPullError::ProtocolViolation(reason.to_owned()));
        pulled.state = DatatypeState::Disabled;
    }
}

impl Connectivity for NullConnectivity {
    fn open_client(
        &self,
        _collection: &str,
        _cuid: &Cuid,
    ) -> Result<Arc<CollectionInfo>, ConnectivityError> {
        Ok(Arc::new(CollectionInfo::default()))
    }

    fn register(
        &self,
        _wired: Arc<WiredDatatype>,
        _sender: Sender<Event>,
    ) -> Result<(), ConnectivityError> {
        Ok(())
    }

    fn push_pull(&self, pushed: &PushPullPack) -> Result<PushPullPack, ConnectivityError> {
        let mut pulled = pushed.get_pulled_stub();

        match pushed.state {
            DatatypeState::Creating | DatatypeState::SubscribingOrCreating => {
                if pushed.is_readonly {
                    pulled.error = Some(PushPullError::ReadonlyViolation);
                    pulled.state = DatatypeState::Disabled;
                    return Ok(pulled);
                }
                pulled.state = DatatypeState::Subscribed;
                self.push_transaction(pushed, &mut pulled);
            }
            DatatypeState::Subscribing => {
                if !pushed.transactions.is_empty() {
                    self.set_illegal_push_request(&mut pulled, msg::SUBSCRIBE_WITH_TRANSACTIONS);
                    return Ok(pulled);
                }
                pulled.state = DatatypeState::Subscribed;
            }
            DatatypeState::Subscribed => {
                pulled.state = DatatypeState::Subscribed;
                self.push_transaction(pushed, &mut pulled);
            }
            DatatypeState::Unsubscribing => {
                if !pushed.has_more {
                    pulled.state = DatatypeState::Disabled;
                }
                self.push_transaction(pushed, &mut pulled);
            }
            DatatypeState::Destroying => {
                pulled.state = DatatypeState::Disabled;
            }
            DatatypeState::Disabled => {
                unreachable!("this cannot be happened")
            }
        }
        Ok(pulled)
    }

    fn is_realtime(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests_null_connectivity {
    use std::{sync::Arc, time::Duration};

    use crate::{
        Client, DataType, Datatype, DatatypeState,
        connectivity::{Connectivity, null_connectivity::NullConnectivity},
        datatypes::common::new_attribute,
        errors::push_pull::PushPullError,
        operations::transaction::Transaction,
        types::{operation_id::OperationId, push_pull_pack::PushPullPack},
        utils::test_utils::{get_test_collection_name, get_test_func_name},
    };

    #[test]
    fn can_deal_with_edge_cases_in_null_connectivity() {
        let null_connectivity = NullConnectivity {};
        let attr = new_attribute!(DataType::Counter);

        let mut pushed1 = PushPullPack::new(&attr, DatatypeState::Creating);
        pushed1.is_readonly = true;
        let res1 = null_connectivity.push_pull(&pushed1);
        assert!(res1.is_ok());
        let pulled1 = res1.unwrap();
        assert_eq!(pulled1.error.unwrap(), PushPullError::ReadonlyViolation);

        let mut pushed2 = PushPullPack::new(&attr, DatatypeState::Subscribing);
        let mut op_id = OperationId::new();
        let cseq = op_id.next_cseq();
        pushed2
            .transactions
            .push(Arc::new(Transaction::new(&op_id.cuid, cseq)));
        let res2 = null_connectivity.push_pull(&pushed2);
        assert!(res2.is_ok());
        let pulled2 = res2.unwrap();
        assert_eq!(
            pulled2.error.unwrap(),
            PushPullError::ProtocolViolation(String::new())
        );

        let mut pushed3 = PushPullPack::new(&attr, DatatypeState::Unsubscribing);
        let cseq = op_id.next_cseq();
        pushed3
            .transactions
            .push(Arc::new(Transaction::new(&op_id.cuid, cseq)));
        let res3 = null_connectivity.push_pull(&pushed3);
        assert!(res3.is_ok());
        let pulled3 = res3.unwrap();
        assert_eq!(pulled3.state, DatatypeState::Disabled);
        assert_eq!(pulled3.checkpoint.cseq, pushed3.checkpoint.cseq);
    }

    #[test]
    fn can_destroy_a_standalone_datatype() {
        let client = Client::builder(get_test_collection_name!(), "standalone")
            .build_and_open()
            .unwrap();
        let key = get_test_func_name!();
        let counter = client
            .create_datatype(key.as_str())
            .build_counter()
            .unwrap();
        counter.increase().unwrap();
        counter.sync().unwrap();

        counter.destroy().unwrap();
        awaitility::at_most(Duration::from_secs(2)).until(|| {
            counter.get_state() == DatatypeState::Disabled && client.get_datatype(&key).is_none()
        });

        let replacement = client
            .create_datatype(key.as_str())
            .build_counter()
            .unwrap();
        replacement.sync().unwrap();
        assert_eq!(replacement.get_value(), 0);
    }
}
