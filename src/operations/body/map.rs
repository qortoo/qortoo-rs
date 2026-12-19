use std::{
    fmt::{Debug, Formatter},
    sync::Arc,
};

use derive_more::Display;

use super::{OperationBody, OperationBodyProperties};
use crate::{operations::Operation, utils::json::JsonBytes};

#[derive(Clone, Display, PartialEq, Eq)]
#[display("(key_size:{}, value_size:{})", key.len(), value.len())]
pub struct MapPutBody {
    pub key: Arc<str>,
    pub(crate) value: JsonBytes,
}

#[derive(Clone, Display, PartialEq, Eq)]
#[display("(key_size:{})", key.len())]
pub struct MapRemoveBody {
    pub key: Arc<str>,
}

impl Debug for MapPutBody {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapPutBody")
            .field("key_size", &self.key.len())
            .field("value_size", &self.value.len())
            .finish()
    }
}

impl Debug for MapRemoveBody {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapRemoveBody")
            .field("key_size", &self.key.len())
            .finish()
    }
}

impl OperationBodyProperties for MapPutBody {
    fn size(&self) -> u64 {
        (self.key.len() + self.value.len()) as u64
    }

    fn tombstone_key(&self) -> Option<&str> {
        None
    }
}

impl OperationBodyProperties for MapRemoveBody {
    fn size(&self) -> u64 {
        self.key.len() as u64
    }

    fn tombstone_key(&self) -> Option<&str> {
        Some(&self.key)
    }
}

impl Operation {
    pub(crate) fn new_map_put(key: Arc<str>, value: JsonBytes) -> Self {
        Self::new(OperationBody::MapPut(MapPutBody { key, value }))
    }

    pub fn new_map_remove(key: Arc<str>) -> Self {
        Self::new(OperationBody::MapRemove(MapRemoveBody { key }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_measure_map_operations_without_logging_keys_or_values() {
        let key = "한글-secret-key";
        let value = br#""secret-value""#;
        let operations = [
            Operation::new_map_put(key.into(), value.as_slice().try_into().unwrap()),
            Operation::new_map_remove(key.into()),
        ];
        assert_eq!(operations[0].body.size(), (key.len() + value.len()) as u64);
        assert_eq!(operations[1].body.size(), key.len() as u64);
        for operation in operations {
            for text in [
                format!("{operation}"),
                format!("{operation:?}"),
                format!("{:?}", operation.body),
            ] {
                assert!(!text.contains("secret"));
            }
        }
    }
}
