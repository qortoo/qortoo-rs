use std::{
    fmt::{Debug, Formatter},
    sync::{Arc, Weak},
};

use parking_lot::RwLock;

use crate::{
    DataType,
    clients::common::ClientCommon,
    datatypes::{
        option::DatatypeOption, target::DatatypeTarget, transactional::TransactionalDatatype,
    },
    types::{
        common::{ArcStr, ResourceID},
        uid::{Cuid, Duid},
    },
};

macro_rules! datatype_instrument {
    ($(#[$attr:meta])* $vis:vis fn $name:ident $($rest:tt)*) => {
        $(#[$attr])*
        #[tracing::instrument(skip_all,
            fields(
                collection=%self.datatype.core.attr.client_common.collection,
                client=%self.datatype.core.attr.client_common.alias,
                cuid=%self.datatype.core.attr.client_common.cuid,
                data_key=%self.datatype.core.attr.key,
                duid=%self.datatype.core.attr.get_duid(),
            )
        )]
        $vis fn $name $($rest)*
    };
}

macro_rules! internal_datatype_instrument {
    ($span_name:expr, $(#[$attr:meta])* $vis:vis fn $name:ident $($rest:tt)*) => {
        $(#[$attr])*
        #[tracing::instrument(skip_all,
            name = $span_name,
            fields(
                collection=%self.core.attr.client_common.collection,
                client=%self.core.attr.client_common.alias,
                cuid=%self.core.attr.client_common.cuid,
                data_key=%self.core.attr.key,
                duid=%self.core.attr.get_duid(),
            )
        )]
        $vis fn $name $($rest)*
    };
}

pub(crate) use datatype_instrument;
pub(crate) use internal_datatype_instrument;

pub struct Attribute {
    pub key: ArcStr,
    pub r#type: DataType,
    pub duid: RwLock<Duid>,
    pub client_common: Arc<ClientCommon>,
    pub option: Arc<DatatypeOption>,
    pub is_readonly: bool,
    pub weak_transactional: RwLock<Option<Weak<TransactionalDatatype>>>,
}

impl Debug for Attribute {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Datatype")
            .field("client", &self.client_common)
            .field("key", &self.key)
            .field("type", &self.r#type)
            .field("duid", &self.duid.read().to_string())
            .field("option", &self.option)
            .finish()
    }
}

impl Attribute {
    pub fn new(
        key: ArcStr,
        r#type: DataType,
        client_common: Arc<ClientCommon>,
        option: DatatypeOption,
        is_readonly: bool,
    ) -> Self {
        Self {
            key,
            r#type,
            duid: RwLock::new(Duid::new()),
            client_common,
            option: Arc::new(option),
            is_readonly,
            weak_transactional: RwLock::new(None),
        }
    }

    pub fn resource_id(&self) -> ResourceID {
        format!("{}/{}", self.client_common.collection, self.key)
    }

    #[cfg(test)]
    pub fn new_for_test_with_connectivity(
        mut paths: std::collections::VecDeque<String>,
        r#type: DataType,
        connectivity: Arc<dyn crate::connectivity::Connectivity>,
    ) -> Arc<Self> {
        let key = paths.pop_back().unwrap_or(format!("{type}")).into();
        let client_alias = paths.pop_back().unwrap_or("client".into()).into();
        let collection = paths.pop_back().unwrap_or("collection".to_owned()).into();
        let client_common =
            ClientCommon::new_arc(collection, client_alias, connectivity, Default::default());
        Arc::new(Self {
            key,
            r#type,
            duid: RwLock::new(Duid::new()),
            client_common,
            option: Default::default(),
            is_readonly: false,
            weak_transactional: RwLock::new(None),
        })
    }

    #[cfg(test)]
    pub fn new_for_test(paths: std::collections::VecDeque<String>, r#type: DataType) -> Arc<Self> {
        Self::new_for_test_with_connectivity(
            paths,
            r#type,
            Arc::new(crate::connectivity::null_connectivity::NullConnectivity::new()),
        )
    }

    pub fn get_cuid(&self) -> Cuid {
        self.client_common.cuid.clone()
    }

    pub fn get_duid(&self) -> Duid {
        self.duid.read().clone()
    }

    pub fn set_duid(&self, new_duid: Duid) {
        *self.duid.write() = new_duid;
    }

    pub fn set_transactional(&self, weak: Weak<TransactionalDatatype>) {
        *self.weak_transactional.write() = Some(weak);
    }

    pub(crate) fn datatype_target(&self) -> Option<DatatypeTarget> {
        Some(DatatypeTarget::new(
            self.weak_transactional.read().as_ref()?.clone(),
        ))
    }
}

#[cfg(test)]
macro_rules! new_attribute {
    ($enum_variant:path) => {{
        let paths = crate::utils::test_utils::caller_path!();
        crate::datatypes::common::Attribute::new_for_test(paths, $enum_variant)
    }};
}

#[cfg(test)]
pub(crate) use new_attribute;

pub enum ReturnType {
    None,
    Counter(i64),
    Variable(Arc<[u8]>),
    Map(Option<Arc<[u8]>>),
    List(Vec<Arc<[u8]>>),
}

impl Debug for ReturnType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ReturnType::None => f.write_str("None"),
            ReturnType::Counter(value) => f.debug_tuple("Counter").field(value).finish(),
            ReturnType::List(values) => f
                .debug_struct("List")
                .field("count", &values.len())
                .finish(),
            ReturnType::Map(value) => f
                .debug_struct("Map")
                .field("value_size", &value.as_ref().map(|value| value.len()))
                .finish(),
            ReturnType::Variable(value) => f
                .debug_struct("Variable")
                .field("value_size", &value.len())
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests_attribute {
    use std::sync::Arc;

    use tracing::info;

    use crate::{DataType, types::uid::Duid, utils::test_utils::caller_path};

    #[test]
    fn can_new_attribute_for_test() {
        let attr = new_attribute!(DataType::Counter);
        info!("{:?}", attr);
        let mut caller_path = caller_path!();
        assert_eq!(attr.r#type, DataType::Counter);
        assert_eq!(attr.key.as_ref(), caller_path.pop_back().unwrap());
        assert_ne!(
            attr.client_common.alias.to_string(),
            caller_path.pop_back().unwrap()
        );
        assert_eq!(
            attr.client_common.collection.to_string(),
            caller_path.pop_back().unwrap()
        );
        assert_eq!(
            format!("{}/{}", attr.client_common.collection, attr.key),
            attr.resource_id()
        );
    }

    #[test]
    fn can_use_get_and_set_duid() {
        let attr = new_attribute!(DataType::Counter);
        let new_duid = Duid::new();
        attr.set_duid(new_duid.clone());
        let got_duid = attr.get_duid();
        assert_eq!(new_duid, got_duid);
        assert_eq!(new_duid.as_ptr(), got_duid.as_ptr());
        info!("{}: {}", new_duid, new_duid.as_ptr() as u64);
        info!("{}: {}", got_duid, got_duid.as_ptr() as u64);
    }

    #[test]
    fn can_debug_return_type() {
        assert_eq!(format!("{:?}", super::ReturnType::None), "None");
        assert_eq!(
            format!("{:?}", super::ReturnType::Counter(42)),
            "Counter(42)"
        );
        let value: Arc<[u8]> = Arc::from(b"do-not-log".as_slice());
        let debug = format!("{:?}", super::ReturnType::Variable(value));
        assert_eq!(debug, "Variable { value_size: 10 }");
        assert!(!debug.contains("do-not-log"));
        let map_value: Arc<[u8]> = Arc::from(b"do-not-log".as_slice());
        let debug_map = format!("{:?}", super::ReturnType::Map(Some(map_value)));
        assert_eq!(debug_map, "Map { value_size: Some(10) }");
        assert!(!debug_map.contains("do-not-log"));
        assert_eq!(
            format!("{:?}", super::ReturnType::Map(None)),
            "Map { value_size: None }"
        );
    }
}
