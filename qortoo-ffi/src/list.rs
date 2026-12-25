//! List handle construction, raw JSON operations, and transaction callbacks.

use std::{ffi::c_char, ptr};

use qortoo::{
    BoxedError, ClientError, DatatypeBuilder, DatatypeError, DatatypeSet, List, QJson, QValue,
};

use crate::{
    client::QortooClient,
    datatype::{self, BuildMode, DatatypeHandle, QortooDatatype, QortooDatatypeOptions},
    error::{QORTOO_ERR_INVALID_ARGUMENT, QortooError, clear_err, set_err},
    messages::ffi as msg,
    util::{
        QortooOwnedBytes, ffi_guard, init_owned_out, into_owned_bytes, qortoo_owned_bytes_free,
        require_owned_out, slice_arg,
    },
};

/// Opaque handle to a `qortoo::List`. Cheap to clone on the Rust side; every handle
/// shares the same underlying datatype.
pub struct QortooList {
    shared: QortooDatatype,
}

impl DatatypeHandle for QortooList {
    type Inner = List;
    const NAME: &'static str = "list";

    fn wrap(inner: List) -> Self {
        Self {
            shared: QortooDatatype::new(inner.into()),
        }
    }

    fn shared(&self) -> &QortooDatatype {
        &self.shared
    }

    fn inner(&self) -> Option<&List> {
        match self.shared.datatype_set() {
            DatatypeSet::List(list) => Some(list),
            _ => None,
        }
    }

    fn build(builder: DatatypeBuilder<'_>) -> Result<List, ClientError> {
        builder.build_list()
    }

    fn run_transaction<F>(inner: &List, tag: String, body: F) -> Result<(), DatatypeError>
    where
        F: FnOnce(List) -> Result<(), BoxedError> + Send + Sync + 'static,
    {
        inner.transaction(tag, body)
    }
}

/// Required transaction body. Receives a transaction-scoped list (owned by Rust — do NOT
/// free) and the userdata given to `qortoo_list_transaction`. Return 0 to commit,
/// non-zero to roll back.
pub type QortooListTxCallback = extern "C" fn(tx_list: *mut QortooList, userdata: usize) -> i32;

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// Builds a list in `Creating` state (writable). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_create(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooList {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::Create) }
}

/// Builds a list in `Subscribing` state (read-only until synced). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_subscribe(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooList {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::Subscribe) }
}

/// Builds a list in `SubscribingOrCreating` state (writable). `options` may be null.
/// The handler `userdata_drop` (if provided) fires exactly once even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_subscribe_or_create(
    client: *const QortooClient,
    key: *const c_char,
    options: *const QortooDatatypeOptions,
    err_out: *mut QortooError,
) -> *mut QortooList {
    unsafe { datatype::build_datatype(client, key, options, err_out, BuildMode::SubscribeOrCreate) }
}

/// Releases this list handle; the underlying datatype lives on inside the client.
/// Any shared handle obtained from `qortoo_list_as_datatype` dies with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_free(list: *mut QortooList) {
    unsafe { datatype::free(list) }
}

/// Returns this list as the shared handle the `qortoo_datatype_*` entry points
/// take — those cover synchronization, metadata, and handlers.
///
/// The result borrows `list`: it is a pointer to a field of the list handle, valid
/// for exactly as long as that handle. It is not a second handle and is never released
/// on its own — `qortoo_list_free` releases the allocation exactly once, and this
/// pointer dies with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_as_datatype(list: *const QortooList) -> *const QortooDatatype {
    unsafe { datatype::as_datatype(list) }
}

/// Returns the number of live elements, or zero for a null handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_len(list: *const QortooList) -> usize {
    unsafe {
        ffi_guard(ptr::null_mut(), 0, || {
            list.as_ref()
                .and_then(DatatypeHandle::inner)
                .map_or(0, List::len)
        })
    }
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

/// Executes `callback` atomically. The callback runs inline on the calling thread with a
/// transaction-scoped list handle owned by Rust (do NOT free it, do NOT keep it
/// after returning). A non-zero return rolls back every operation performed inside.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_transaction(
    list: *const QortooList,
    tag: *const c_char,
    callback: QortooListTxCallback,
    userdata: usize,
    err_out: *mut QortooError,
) {
    unsafe { datatype::transaction(list, tag, callback, userdata, err_out) }
}

/// `qortoo_list_transaction` continuing the caller's trace.
///
/// `traceparent`/`tracestate` carry the W3C trace context of the calling span (both
/// nullable); the commit and any sync it triggers become children of that span.
///
/// This is a separate entry point rather than an extension of
/// `qortoo_list_transaction` so a caller that does not propagate context pays for
/// none of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_transaction_with_context(
    list: *const QortooList,
    tag: *const c_char,
    traceparent: *const c_char,
    tracestate: *const c_char,
    callback: QortooListTxCallback,
    userdata: usize,
    err_out: *mut QortooError,
) {
    unsafe {
        datatype::transaction_with_context(
            list,
            tag,
            traceparent,
            tracestate,
            callback,
            userdata,
            err_out,
        )
    }
}

/// Caller-owned batch of raw JSON values in list order. The `count` entries in
/// `lengths` partition `bytes` into consecutive byte slices, without separators. On error
/// both pointers are null and both sizes are zero. Release the entire batch
/// once with qortoo_owned_batch_free. Never free its fields separately.
#[repr(C)]
#[derive(Default)]
pub struct QortooOwnedBatch {
    pub bytes: QortooOwnedBytes,
    pub lengths: *mut usize,
    pub count: usize,
}

impl From<Vec<QValue>> for QortooOwnedBatch {
    fn from(values: Vec<QValue>) -> Self {
        let lengths: Box<[_]> = values.iter().map(|v| v.as_bytes().len()).collect();
        let mut data = Vec::with_capacity(lengths.iter().sum());
        for value in values {
            data.extend_from_slice(value.as_bytes());
        }
        Self {
            bytes: into_owned_bytes(data),
            count: lengths.len(),
            lengths: Box::into_raw(lengths).cast(),
        }
    }
}

/// Releases an unchanged batch returned by this library. A zeroed batch is safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_owned_batch_free(batch: QortooOwnedBatch) {
    unsafe {
        qortoo_owned_bytes_free(batch.bytes);
        if !batch.lengths.is_null() {
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                batch.lengths,
                batch.count,
            )));
        }
    }
}

unsafe fn batch_arg<'a>(
    data: *const u8,
    len: usize,
    lengths: *const usize,
    count: usize,
    err_out: *mut QortooError,
) -> Option<impl ExactSizeIterator<Item = QJson<&'a [u8]>>> {
    let mut bytes = unsafe { slice_arg(data, len, "data", err_out)? };
    let sizes = unsafe { slice_arg(lengths, count, "lengths", err_out)? };
    if sizes
        .iter()
        .try_fold(0usize, |sum, &size| sum.checked_add(size))
        != Some(len)
    {
        unsafe {
            set_err(
                err_out,
                QORTOO_ERR_INVALID_ARGUMENT,
                msg::LIST_LENGTH_MISMATCH,
            )
        };
        return None;
    }
    Some(sizes.iter().map(move |&size| {
        let (value, rest) = bytes.split_at(size);
        bytes = rest;
        QJson(value)
    }))
}

// None means input validation already reported a boundary error through err_out.
// Otherwise the core result determines the error code.
unsafe fn with_list(
    list: *const QortooList,
    err_out: *mut QortooError,
    apply: impl FnOnce(&List) -> Option<Result<(), DatatypeError>>,
) {
    unsafe {
        clear_err(err_out);
        ffi_guard(err_out, (), || {
            if let Some(result) = datatype::datatype_ref(list, err_out).and_then(apply) {
                datatype::report_datatype_result(result, err_out);
            }
        });
    }
}

unsafe fn with_output<T: Default, V: Into<T>>(
    list: *const QortooList,
    out: *mut T,
    name: &str,
    err_out: *mut QortooError,
    apply: impl FnOnce(&List) -> Option<Result<V, DatatypeError>>,
) {
    unsafe {
        init_owned_out(out);
        with_list(list, err_out, |list| {
            let out = require_owned_out(out, name, err_out)?;
            Some(apply(list)?.map(|value| *out = value.into()))
        });
    }
}

/// Inserts one UTF-8 JSON value at zero-based pos. The input is borrowed for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_insert(
    list: *const QortooList,
    pos: usize,
    data: *const u8,
    len: usize,
    err_out: *mut QortooError,
) {
    unsafe {
        with_list(list, err_out, |list| {
            Some(list.insert(pos, QJson(slice_arg(data, len, "data", err_out)?)))
        })
    }
}

/// Inserts count values at zero-based pos in one operation. Supply non-null
/// pointers to len concatenated bytes and count element lengths in bytes.
/// Each slice must contain one UTF-8 JSON value. Both inputs are borrowed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_insert_many(
    list: *const QortooList,
    pos: usize,
    data: *const u8,
    len: usize,
    lengths: *const usize,
    count: usize,
    err_out: *mut QortooError,
) {
    unsafe {
        with_list(list, err_out, |list| {
            Some(list.insert_many(pos, batch_arg(data, len, lengths, count, err_out)?))
        })
    }
}

/// Reads one element at zero-based pos.
/// Release the returned value once with qortoo_owned_bytes_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_get(
    list: *const QortooList,
    pos: usize,
    value_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, value_out, "value_out", err_out, |list| {
            Some(list.get(pos))
        })
    }
}

/// Reads count elements starting at zero-based pos.
/// Release the returned values once with qortoo_owned_batch_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_get_many(
    list: *const QortooList,
    pos: usize,
    count: usize,
    value_out: *mut QortooOwnedBatch,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, value_out, "value_out", err_out, |list| {
            Some(list.get_many(pos, count))
        })
    }
}

/// Replaces one element at zero-based pos. Inputs follow qortoo_list_insert.
/// Release the returned previous value once with qortoo_owned_bytes_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_update(
    list: *const QortooList,
    pos: usize,
    data: *const u8,
    len: usize,
    previous_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, previous_out, "previous_out", err_out, |list| {
            Some(list.update(pos, QJson(slice_arg(data, len, "data", err_out)?)))
        })
    }
}

/// Replaces count elements starting at zero-based pos. Inputs follow qortoo_list_insert_many.
/// Release the returned previous values once with qortoo_owned_batch_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_update_many(
    list: *const QortooList,
    pos: usize,
    data: *const u8,
    len: usize,
    lengths: *const usize,
    count: usize,
    previous_out: *mut QortooOwnedBatch,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, previous_out, "previous_out", err_out, |list| {
            Some(list.update_many(pos, batch_arg(data, len, lengths, count, err_out)?))
        })
    }
}

/// Deletes one element at zero-based pos.
/// Release the returned previous value once with qortoo_owned_bytes_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_delete(
    list: *const QortooList,
    pos: usize,
    previous_out: *mut QortooOwnedBytes,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, previous_out, "previous_out", err_out, |list| {
            Some(list.delete(pos))
        })
    }
}

/// Deletes count elements starting at zero-based pos.
/// Release the returned previous values once with qortoo_owned_batch_free.
/// The required output is zeroed on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn qortoo_list_delete_many(
    list: *const QortooList,
    pos: usize,
    count: usize,
    previous_out: *mut QortooOwnedBatch,
    err_out: *mut QortooError,
) {
    unsafe {
        with_output(list, previous_out, "previous_out", err_out, |list| {
            Some(list.delete_many(pos, count))
        })
    }
}
