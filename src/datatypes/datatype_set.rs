use std::{collections::BTreeMap, sync::Arc};

use crate::{
    Counter, DataType, Datatype, DatatypeState, List, Map, Variable,
    clients::common::ClientCommon,
    datatypes::{
        common::Attribute, datatype::DatatypeBlanket, option::DatatypeOption,
        transactional::TransactionalDatatype,
    },
    errors::connectivity::ConnectivityError,
    types::common::ArcStr,
};

/// A concrete datatype handle returned by client lookups and passed to handlers.
///
/// Match the variant to access the datatype's methods. Cloning this enum
/// clones the contained handle, which shares the same local value and state.
#[derive(Clone)]
pub enum DatatypeSet {
    /// A counter handle.
    Counter(Counter),
    /// A variable handle.
    Variable(Variable),
    /// A map handle.
    Map(Map),
    /// A list handle.
    List(List),
}

impl DatatypeSet {
    /// Returns the kind of the contained datatype.
    pub fn get_type(&self) -> DataType {
        match self {
            DatatypeSet::Counter(_) => DataType::Counter,
            DatatypeSet::Variable(_) => DataType::Variable,
            DatatypeSet::Map(_) => DataType::Map,
            DatatypeSet::List(_) => DataType::List,
        }
    }

    /// Returns the contained datatype's current lifecycle state.
    pub fn get_state(&self) -> DatatypeState {
        match self {
            DatatypeSet::Counter(cnt) => cnt.get_state(),
            DatatypeSet::Variable(var) => var.get_state(),
            DatatypeSet::Map(map) => map.get_state(),
            DatatypeSet::List(list) => list.get_state(),
        }
    }

    /// Returns the contained datatype's [logical state size in bytes](Datatype::get_state_bytes).
    pub fn get_state_bytes(&self) -> u64 {
        match self {
            Self::Counter(counter) => counter.get_state_bytes(),
            Self::Variable(variable) => variable.get_state_bytes(),
            Self::Map(map) => map.get_state_bytes(),
            Self::List(list) => list.get_state_bytes(),
        }
    }

    pub(crate) fn instance_addr(&self) -> usize {
        match self {
            DatatypeSet::Counter(cnt) => cnt.get_core() as *const TransactionalDatatype as usize,
            DatatypeSet::Variable(var) => var.get_core() as *const TransactionalDatatype as usize,
            DatatypeSet::Map(map) => map.get_core() as *const TransactionalDatatype as usize,
            DatatypeSet::List(list) => list.get_core() as *const TransactionalDatatype as usize,
        }
    }

    pub(crate) fn unsubscribe(&self) -> Result<(), crate::DatatypeError> {
        match self {
            DatatypeSet::Counter(cnt) => cnt.unsubscribe(),
            DatatypeSet::Variable(var) => var.unsubscribe(),
            DatatypeSet::Map(map) => map.unsubscribe(),
            DatatypeSet::List(list) => list.unsubscribe(),
        }
    }

    /// Schedules deletion of the entire subscribed datatype.
    pub fn destroy(&self) -> Result<(), crate::DatatypeError> {
        match self {
            Self::Counter(counter) => counter.destroy(),
            Self::Variable(variable) => variable.destroy(),
            Self::Map(map) => map.destroy(),
            Self::List(list) => list.destroy(),
        }
    }

    /// Consumes this wrapper, returning the [`Counter`] it holds, or `None` if it
    /// holds a different datatype.
    pub(crate) fn into_counter(self) -> Option<Counter> {
        match self {
            DatatypeSet::Counter(cnt) => Some(cnt),
            _ => None,
        }
    }

    /// Consumes this wrapper, returning the [`Variable`] it holds, or `None` if it
    /// holds a different datatype.
    pub(crate) fn into_variable(self) -> Option<Variable> {
        match self {
            DatatypeSet::Variable(var) => Some(var),
            _ => None,
        }
    }

    pub(crate) fn into_map(self) -> Option<Map> {
        match self {
            DatatypeSet::Map(map) => Some(map),
            _ => None,
        }
    }

    pub(crate) fn into_list(self) -> Option<List> {
        match self {
            DatatypeSet::List(list) => Some(list),
            _ => None,
        }
    }

    /// Creates a new [`DatatypeSet`] instance for the given `type` and `key`.
    ///
    /// This is primarily used by the client internals to construct
    /// a concrete datatype variant tied to a specific client context.
    pub(crate) fn new(
        r#type: DataType,
        key: ArcStr,
        state: DatatypeState,
        client_common: Arc<ClientCommon>,
        option: DatatypeOption,
        is_readonly: bool,
        handlers: BTreeMap<usize, crate::DatatypeHandler>,
    ) -> Result<Self, ConnectivityError> {
        let attr = Arc::new(Attribute::new(
            key,
            r#type,
            client_common,
            option,
            is_readonly,
        ));
        TransactionalDatatype::new_arc(attr, state, handlers).map(Self::from_core)
    }

    pub(crate) fn from_core(datatype: Arc<TransactionalDatatype>) -> Self {
        match datatype.core.attr.r#type {
            DataType::Counter => DatatypeSet::Counter(Counter::new(datatype)),
            DataType::Variable => DatatypeSet::Variable(Variable::new(datatype)),
            DataType::Map => DatatypeSet::Map(Map::new(datatype)),
            DataType::List => DatatypeSet::List(List::new(datatype)),
        }
    }
}

impl From<Counter> for DatatypeSet {
    fn from(value: Counter) -> Self {
        Self::Counter(value)
    }
}

impl From<Variable> for DatatypeSet {
    fn from(value: Variable) -> Self {
        Self::Variable(value)
    }
}

impl From<Map> for DatatypeSet {
    fn from(value: Map) -> Self {
        Self::Map(value)
    }
}

impl From<List> for DatatypeSet {
    fn from(value: List) -> Self {
        Self::List(value)
    }
}

#[cfg(test)]
#[path = "tests/datatype_set.rs"]
mod tests;
