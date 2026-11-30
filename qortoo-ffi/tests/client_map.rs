mod support;

use std::ptr;

use qortoo::{DataType, DatatypeState};
use qortoo_ffi::{
    QORTOO_ERR_INVALID_ARGUMENT, QortooMap, QortooOwnedBytes, qortoo_client_new,
    qortoo_datatype_get_state, qortoo_datatype_get_type, qortoo_local_connectivity_new,
    qortoo_local_connectivity_set_realtime, qortoo_map_as_datatype, qortoo_map_create,
    qortoo_map_free, qortoo_map_get_raw, qortoo_map_len, qortoo_map_put_raw, qortoo_map_remove_raw,
    qortoo_map_subscribe, qortoo_map_subscribe_or_create, qortoo_map_transaction,
    qortoo_map_transaction_with_context, qortoo_owned_bytes_free,
};
use support::{
    ClientGuard, ConnGuard, assert_err, assert_ok, new_err, take_code_and_message, unique_cstring,
};

struct MapGuard(*mut QortooMap);

impl Drop for MapGuard {
    fn drop(&mut self) {
        unsafe { qortoo_map_free(self.0) };
    }
}

fn new_client() -> ClientGuard {
    let mut err = new_err();
    let collection = unique_cstring("map");
    let alias = unique_cstring("client");
    let connectivity = ConnGuard(qortoo_local_connectivity_new());
    unsafe { qortoo_local_connectivity_set_realtime(connectivity.0, false) };
    let client = ClientGuard(unsafe {
        qortoo_client_new(
            collection.as_ptr(),
            alias.as_ptr(),
            connectivity.0,
            &mut err,
        )
    });
    assert_ok(&mut err, "open client");
    client
}

fn create_map(client: &ClientGuard) -> MapGuard {
    let mut err = new_err();
    let name = unique_cstring("map");
    let map =
        MapGuard(unsafe { qortoo_map_create(client.0, name.as_ptr(), ptr::null(), &mut err) });
    assert_ok(&mut err, "create map");
    map
}

fn empty_out() -> QortooOwnedBytes {
    QortooOwnedBytes {
        data: ptr::null_mut(),
        len: 0,
    }
}

#[test]
fn can_preserve_map_entry_keys_and_distinguish_absence_from_json_null() {
    let client = new_client();
    let map = create_map(&client);
    let map_handle = map.0;
    let mut err = new_err();
    let mut out = empty_out();
    let key = b"a\0b";
    unsafe {
        qortoo_map_put_raw(
            map_handle,
            key.as_ptr(),
            key.len(),
            b"null".as_ptr(),
            4,
            &mut out,
            &mut err,
        );
    }
    assert_ok(&mut err, "insert new key");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);

    unsafe { qortoo_map_get_raw(map_handle, key.as_ptr(), 1, &mut out, &mut err) };
    assert_ok(&mut err, "read prefix");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);

    unsafe { qortoo_map_remove_raw(map_handle, key.as_ptr(), key.len(), &mut out, &mut err) };
    assert_ok(&mut err, "remove stored null");
    assert!(!out.data.is_null());
    assert_eq!(
        unsafe { std::slice::from_raw_parts(out.data, out.len) },
        b"null"
    );
    unsafe { qortoo_owned_bytes_free(out) };

    let mut out = QortooOwnedBytes {
        data: ptr::dangling_mut(),
        len: 1,
    };
    unsafe { qortoo_map_get_raw(map_handle, [0xff].as_ptr(), 1, &mut out, &mut err) };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "invalid UTF-8 key");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);

    unsafe { qortoo_map_get_raw(map_handle, key.as_ptr(), usize::MAX, &mut out, &mut err) };
    let (code, message) = take_code_and_message(&mut err);
    assert_eq!(code, QORTOO_ERR_INVALID_ARGUMENT);
    assert_eq!(
        message.as_deref(),
        Some("[E998] key length exceeds the maximum buffer size")
    );
    unsafe { qortoo_map_get_raw(map_handle, ptr::null(), 1, &mut out, &mut err) };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "null non-empty key");
    unsafe {
        qortoo_map_get_raw(
            map_handle,
            key.as_ptr(),
            key.len(),
            ptr::null_mut(),
            &mut err,
        )
    };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "null value output");
    unsafe {
        qortoo_map_put_raw(
            map_handle,
            ptr::null(),
            0,
            b"bad".as_ptr(),
            3,
            &mut out,
            &mut err,
        )
    };
    assert_err(&mut err, 214, "malformed JSON for empty key");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);
}

#[test]
fn can_project_map_subscription_handles_to_the_shared_datatype() {
    let client = new_client();
    let mut err = new_err();
    let subscribed = MapGuard(unsafe {
        qortoo_map_subscribe(
            client.0,
            unique_cstring("subscribe").as_ptr(),
            ptr::null(),
            &mut err,
        )
    });
    assert_ok(&mut err, "subscribe");
    let subscribe_or_create = MapGuard(unsafe {
        qortoo_map_subscribe_or_create(
            client.0,
            unique_cstring("subscribe-or-create").as_ptr(),
            ptr::null(),
            &mut err,
        )
    });
    assert_ok(&mut err, "subscribe or create");

    for (handle, expected) in [
        (subscribed.0, DatatypeState::Subscribing),
        (subscribe_or_create.0, DatatypeState::SubscribingOrCreating),
    ] {
        let shared = unsafe { qortoo_map_as_datatype(handle) };
        assert!(!shared.is_null());
        assert_eq!(
            unsafe { qortoo_datatype_get_type(shared) },
            DataType::Map as i32
        );
        assert_eq!(
            unsafe { qortoo_datatype_get_state(shared) },
            expected as i32
        );
    }
}

extern "C" fn write_map_entry(tx: *mut QortooMap, userdata: usize) -> i32 {
    let mut err = new_err();
    let mut out = empty_out();
    let key: &[u8] = if userdata == 0 {
        b"committed"
    } else {
        b"aborted"
    };
    unsafe {
        qortoo_map_put_raw(
            tx,
            key.as_ptr(),
            key.len(),
            b"true".as_ptr(),
            4,
            &mut out,
            &mut err,
        );
        qortoo_owned_bytes_free(out);
    }
    let code = support::take_code(&mut err);
    if code != 0 { code } else { userdata as i32 }
}

#[test]
fn can_marshal_map_transaction_handles_and_callback_status() {
    let client = new_client();
    let map = create_map(&client);
    let tag = c"map-transaction";
    let mut err = new_err();
    assert_eq!(unsafe { qortoo_map_len(ptr::null()) }, 0);

    unsafe { qortoo_map_transaction(map.0, tag.as_ptr(), write_map_entry, 0, &mut err) };
    assert_ok(&mut err, "commit through callback");
    assert_eq!(unsafe { qortoo_map_len(map.0) }, 1);

    unsafe {
        qortoo_map_transaction_with_context(
            map.0,
            tag.as_ptr(),
            ptr::null(),
            ptr::null(),
            write_map_entry,
            7,
            &mut err,
        );
    }
    let (code, message) = take_code_and_message(&mut err);
    assert_eq!(code, 201);
    assert!(
        message
            .unwrap()
            .contains("aborted by foreign callback (code 7)")
    );
    assert_eq!(unsafe { qortoo_map_len(map.0) }, 1);
}
