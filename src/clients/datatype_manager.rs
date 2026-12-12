use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    sync::Arc,
};

use crate::{
    ClientError, DataType, DatatypeState,
    clients::common::ClientCommon,
    datatypes::{datatype_set::DatatypeSet, option::DatatypeOption},
    errors::{messages::client as msg, with_err_out},
    types::common::ArcStr,
};

pub struct DatatypeManager {
    common: Arc<ClientCommon>,
    datatypes: HashMap<ArcStr, DatatypeSet>,
}

impl DatatypeManager {
    pub fn new(common: Arc<ClientCommon>) -> Self {
        Self {
            datatypes: HashMap::new(),
            common,
        }
    }

    pub fn get_datatype(&self, key: &str) -> Option<DatatypeSet> {
        self.datatypes.get(key).cloned()
    }

    pub fn remove_if_same_instance(
        &mut self,
        key: &str,
        instance_addr: usize,
    ) -> Option<DatatypeSet> {
        if self
            .datatypes
            .get(key)
            .is_some_and(|dt| dt.instance_addr() == instance_addr)
        {
            self.datatypes.remove(key)
        } else {
            None
        }
    }

    pub fn subscribe_or_create_datatype(
        &mut self,
        key: &str,
        r#type: DataType,
        state: DatatypeState,
        option: DatatypeOption,
        is_readonly: bool,
        handlers: BTreeMap<usize, crate::DatatypeHandler>,
    ) -> Result<DatatypeSet, ClientError> {
        let arc_key: ArcStr = key.into();
        match self.datatypes.entry(arc_key.clone()) {
            Entry::Occupied(entry) => {
                let existing = entry.get();
                // This table-locked method checks membership and type only. State effects
                // detach after releasing mutable state; table operations remain independent
                // of per-datatype mutable locks.
                Err(with_err_out!(
                    ClientError::FailedToSubscribeOrCreateDatatype(msg::datatype_already_managed(
                        r#type,
                        key,
                        state,
                        existing.get_type()
                    ))
                ))
            }
            Entry::Vacant(entry) => {
                let dt = DatatypeSet::new(
                    r#type,
                    arc_key,
                    state,
                    self.common.clone(),
                    option,
                    is_readonly,
                    handlers,
                )
                .map_err(|error| {
                    ClientError::FailedToSubscribeOrCreateDatatype(error.to_string())
                })?;
                entry.insert(dt.clone());
                Ok(dt)
            }
        }
    }
}

#[cfg(test)]
mod tests_datatype_manager {
    use tracing::instrument;

    use crate::{
        ClientError, DataType, DatatypeState,
        clients::{common::new_client_common, datatype_manager::DatatypeManager},
    };

    #[test]
    #[instrument]
    fn can_use_subscribe_or_create_datatype() {
        let mut dm = DatatypeManager::new(new_client_common!());
        let res1 = dm.subscribe_or_create_datatype(
            "k1",
            DataType::Counter,
            DatatypeState::Creating,
            Default::default(),
            false,
            Default::default(),
        );
        assert!(res1.is_ok());
        let dt1 = res1.unwrap();
        assert_eq!(dt1.get_state(), DatatypeState::Creating);
        assert_eq!(dt1.get_type(), DataType::Counter);

        let res2 = dm.subscribe_or_create_datatype(
            "k1",
            DataType::Map,
            DatatypeState::Creating,
            Default::default(),
            false,
            Default::default(),
        );
        assert_eq!(
            res2.err().unwrap(),
            ClientError::FailedToSubscribeOrCreateDatatype("".into())
        );

        let res3 = dm.subscribe_or_create_datatype(
            "k1",
            DataType::Counter,
            DatatypeState::SubscribingOrCreating,
            Default::default(),
            false,
            Default::default(),
        );
        assert_eq!(
            res3.err().unwrap(),
            ClientError::FailedToSubscribeOrCreateDatatype("".into())
        );
    }
}
