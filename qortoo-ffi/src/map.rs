//! Map handle construction, raw JSON operations, and transaction callbacks.

use std::{ffi::c_char, ptr};

use qortoo::{BoxedError, ClientError, DatatypeBuilder, DatatypeError, DatatypeSet, Map};

use crate::{
    client::QortooClient,
    datatype::{self, BuildMode, DatatypeHandle, QortooDatatype, QortooDatatypeOptions},
    error::{QORTOO_ERR_INVALID_ARGUMENT, QortooError, clear_err, set_err},
    messages::ffi as msg,
    util::{
        QortooOwnedBytes, bytes_arg, ffi_guard, init_owned_out, into_owned_bytes, require_owned_out,
    },
};

/// Opaque handle to a `qortoo::Map`. Cheap to clone on the Rust side; every handle
/// shares the same underlying datatype.
pub struct QortooMap {
    shared: QortooDatatype,
}

impl DatatypeHandle for QortooMap {
    type Inner = Map;
    const NAME: &'static str = "map";

    fn wrap(inner: Map) -> Self {
        Self {
            shared: QortooDatatype::new(inner.into()),
        }
    }

    fn shared(&self) -> &QortooDatatype {
        &self.shared
    }

    fn inner(&self) -> Option<&Map> {
        match self.shared.datatype_set() {
            DatatypeSet::Map(map) => Some(map),
            _ => None,
        }
    }

    fn build(builder: DatatypeBuilder<'_>) -> Result<Map, ClientError> {
        builder.build_map()
    }

    fn run_transaction<F>(inner: &Map, tag: String, body: F) -> Result<(), DatatypeError>
    where
        F: FnOnce(Map) -> Result<(), BoxedError> + Send + Sync + 'static,
    {
        inner.transaction(tag, body)
    }
}

/// Transaction body. Receives a transaction-scoped map (owned by Rust — do NOT
/// free) and the userdata given to `qortoo_map_transaction`. Return 0 to commit,
/// non-zero to roll back.
pub type QortooMapTxCallback = extern "C" fn(tx_map: *mut QortooMap, userdata: usize) -> i32;

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// Builds a map in `Creating` state (writable). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_create(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooMap {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::Create) }
}

/// Builds a map in `Subscribing` state (read-only until synced). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_subscribe(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooMap {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::Subscribe) }
}

/// Builds a map in `SubscribingOrCreating` state (writable). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_subscribe_or_create(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooMap {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::SubscribeOrCreate) }
}

/// Releases this map handle; the underlying datatype lives on inside the client.
/// Any shared handle obtained from `qortoo_map_as_datatype` dies with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_free(map: *mut QortooMap) {
    unsafe { datatype::free(map) }
}

/// Returns this map as the shared handle the `qortoo_datatype_*` entry points
/// take — those cover synchronization, metadata, and handlers.
///
/// The result borrows `map`: it is a pointer to a field of the map handle, valid
/// for exactly as long as that handle. It is not a second handle and is never released
/// on its own — `qortoo_map_free` releases the allocation exactly once, and this
/// pointer dies with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_as_datatype(map: *const QortooMap) -> *const QortooDatatype {
    unsafe { datatype::as_datatype(map) }
}

/// Returns the number of live entries, or zero for a null handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_len(map: *const QortooMap) -> usize {
    unsafe {
        ffi_guard(ptr::null_mut(), 0, || {
            map.as_ref()
                .and_then(DatatypeHandle::inner)
                .map_or(0, Map::len)
        })
    }
}

/// Stores exactly one UTF-8 JSON value and writes the previous value to
/// `previous_out`. The key is `key_len` UTF-8 bytes and may contain NUL; a zero
/// length denotes the empty key. A missing previous entry or an error leaves
/// `{NULL, 0}`. A stored JSON null returns the bytes `null`. Release returned
/// buffers with `qortoo_owned_bytes_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_put_raw(
    map: *const QortooMap,
    key: *const u8,
    key_len: usize,
    data: *const u8,
    len: usize,
    previous_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_entry(
            map,
            key,
            key_len,
            previous_out,
            "previous_out",
            err_out,
            |map, key| {
                let Some(json) = bytes_arg(data, len, "data", err_out) else {
                    return Ok(None);
                };
                map.put(key, qortoo::QJson(json))
            },
        )
    }
}

/// Reads the local value into `value_out`. The key and output buffer follow the
/// same rules as `qortoo_map_put_raw`. A missing entry returns `{NULL, 0}`
/// with success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_get_raw(
    map: *const QortooMap,
    key: *const u8,
    key_len: usize,
    value_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_entry(
            map,
            key,
            key_len,
            value_out,
            "value_out",
            err_out,
            |map, key| Ok(map.get(key)),
        )
    }
}

/// Removes a live entry and writes its previous value to `previous_out`.
/// The key and output buffer follow the same rules as `qortoo_map_put_raw`.
/// An absent entry returns `{NULL, 0}` with success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_remove_raw(
    map: *const QortooMap,
    key: *const u8,
    key_len: usize,
    previous_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_entry(
            map,
            key,
            key_len,
            previous_out,
            "previous_out",
            err_out,
            Map::remove,
        )
    }
}

unsafe fn with_entry(
    map: *const QortooMap,
    key: *const u8,
    key_len: usize,
    out: *mut QortooOwnedBytes,
    out_name: &str,
    err_out: *mut QortooError,
    apply: impl FnOnce(&Map, &str) -> Result<Option<qortoo::QValue>, DatatypeError>,
) {
    unsafe {
        clear_err(err_out);
        init_owned_out(out);
        ffi_guard(err_out, (), || {
            let Some(map) = datatype::datatype_ref(map, err_out) else {
                return;
            };
            let Some(out) = require_owned_out(out, out_name, err_out) else {
                return;
            };
            let bytes = if key_len == 0 {
                &[]
            } else {
                let Some(bytes) = bytes_arg(key, key_len, "key", err_out) else {
                    return;
                };
                bytes
            };
            let Ok(key) = std::str::from_utf8(bytes) else {
                set_err(
                    err_out,
                    QORTOO_ERR_INVALID_ARGUMENT,
                    &msg::invalid_utf8_argument("key"),
                );
                return;
            };
            match apply(map, key) {
                Ok(Some(value)) => *out = into_owned_bytes(value.as_bytes()),
                Ok(None) => {}
                Err(err) => set_err(err_out, err.code(), &err.to_string()),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

/// Executes `callback` atomically. The callback runs inline on the calling thread with a
/// transaction-scoped map handle owned by Rust (do NOT free it, do NOT keep it
/// after returning). A non-zero return rolls back every operation performed inside.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_transaction(
    map: *const QortooMap,
    tag: *const c_char,
    callback: QortooMapTxCallback,
    userdata: usize,
    err_out: *mut QortooError,
) {
    unsafe { datatype::transaction(map, tag, callback, userdata, err_out) }
}

/// `qortoo_map_transaction` continuing the caller's trace.
///
/// `traceparent`/`tracestate` carry the W3C trace context of the calling span (both
/// nullable); the commit and any sync it triggers become children of that span.
///
/// This is a separate entry point rather than an extension of
/// `qortoo_map_transaction` so a caller that does not propagate context pays for
/// none of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_map_transaction_with_context(
    map: *const QortooMap,
    tag: *const c_char,
    traceparent: *const c_char,
    tracestate: *const c_char,
    callback: QortooMapTxCallback,
    userdata: usize,
    err_out: *mut QortooError,
) {
    unsafe {
        datatype::transaction_with_context(
            map,
            tag,
            traceparent,
            tracestate,
            callback,
            userdata,
            err_out,
        )
    }
}
