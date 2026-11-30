mod support;

use std::ptr;

use qortoo_ffi::{
    QORTOO_ERR_INVALID_ARGUMENT, QortooOwnedBytes, qortoo_client_new, qortoo_map_create,
    qortoo_map_free, qortoo_map_get_raw, qortoo_map_put_raw, qortoo_map_remove_raw,
    qortoo_owned_bytes_free,
};
use support::{ClientGuard, assert_err, assert_ok, new_err, unique_cstring};

#[test]
fn can_preserve_map_entry_keys_and_distinguish_absence_from_json_null() {
    let mut err = new_err();
    let collection = unique_cstring("map");
    let alias = unique_cstring("client");
    let name = unique_cstring("map");
    let client = ClientGuard(unsafe {
        qortoo_client_new(collection.as_ptr(), alias.as_ptr(), ptr::null(), &mut err)
    });
    assert_ok(&mut err, "open client");
    let map = unsafe { qortoo_map_create(client.0, name.as_ptr(), ptr::null(), &mut err) };
    assert_ok(&mut err, "create map");

    let mut out = QortooOwnedBytes {
        data: ptr::null_mut(),
        len: 0,
    };
    let key = b"a\0b";
    unsafe {
        qortoo_map_put_raw(
            map,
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

    unsafe { qortoo_map_get_raw(map, key.as_ptr(), 1, &mut out, &mut err) };
    assert_ok(&mut err, "read prefix");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);

    unsafe { qortoo_map_remove_raw(map, key.as_ptr(), key.len(), &mut out, &mut err) };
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
    unsafe { qortoo_map_get_raw(map, [0xff].as_ptr(), 1, &mut out, &mut err) };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "invalid UTF-8 key");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);

    unsafe { qortoo_map_get_raw(map, key.as_ptr(), usize::MAX, &mut out, &mut err) };
    assert_err(
        &mut err,
        QORTOO_ERR_INVALID_ARGUMENT,
        "oversized key length",
    );
    unsafe { qortoo_map_get_raw(map, ptr::null(), 1, &mut out, &mut err) };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "null non-empty key");
    unsafe { qortoo_map_get_raw(map, key.as_ptr(), key.len(), ptr::null_mut(), &mut err) };
    assert_err(&mut err, QORTOO_ERR_INVALID_ARGUMENT, "null value output");
    unsafe { qortoo_map_put_raw(map, ptr::null(), 0, b"bad".as_ptr(), 3, &mut out, &mut err) };
    assert_err(&mut err, 214, "malformed JSON for empty key");
    assert!(out.data.is_null());
    assert_eq!(out.len, 0);
    unsafe { qortoo_map_free(map) };
}
