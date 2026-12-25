mod support;

use std::{ptr, slice};

use qortoo::{DataType, DatatypeState};
use qortoo_ffi::*;
use support::{
    ClientGuard, assert_err, assert_ok, new_err, new_manual_sync_client, take_code,
    take_code_and_message, unique_cstring,
};

struct ListGuard(*mut QortooList);

impl Drop for ListGuard {
    fn drop(&mut self) {
        unsafe { qortoo_list_free(self.0) }
    }
}

fn create_list(client: &ClientGuard) -> ListGuard {
    let mut err = new_err();
    let list = ListGuard(unsafe {
        qortoo_list_create(
            client.0,
            unique_cstring("list").as_ptr(),
            ptr::null(),
            &mut err,
        )
    });
    assert_ok(&mut err, "create list");
    list
}

fn check_bytes(out: QortooOwnedBytes, expected: &[u8]) {
    assert!(!out.data.is_null());
    unsafe {
        assert_eq!(slice::from_raw_parts(out.data, out.len), expected);
        qortoo_owned_bytes_free(out);
    }
}

fn check_batch(out: QortooOwnedBatch, data: &[u8], lengths: &[usize]) {
    assert!(!out.bytes.data.is_null() && !out.lengths.is_null());
    unsafe {
        assert_eq!(slice::from_raw_parts(out.bytes.data, out.bytes.len), data);
        assert_eq!(slice::from_raw_parts(out.lengths, out.count), lengths);
        qortoo_owned_batch_free(out);
    }
}

#[test]
fn can_return_independently_owned_list_buffers_with_exact_element_boundaries() {
    let client = new_manual_sync_client();
    let list = create_list(&client);
    let mut err = new_err();
    let mut input = *b" 1.00 null";
    let mut lengths = [6, 4];
    let mut read = QortooOwnedBatch::default();
    let mut old = QortooOwnedBatch::default();
    let mut removed = QortooOwnedBatch::default();
    unsafe {
        qortoo_list_insert_many(
            list.0,
            0,
            input.as_ptr(),
            input.len(),
            lengths.as_ptr(),
            2,
            &mut err,
        );
        assert_ok(&mut err, "insert batch");
        input.fill(0);
        lengths.fill(0);
        qortoo_list_get_many(list.0, 0, 2, &mut read, &mut err);
        assert_ok(&mut err, "read batch");
        let replacement = br#"[2]"\u0041""#;
        qortoo_list_update_many(
            list.0,
            0,
            replacement.as_ptr(),
            replacement.len(),
            [3, 8].as_ptr(),
            2,
            &mut old,
            &mut err,
        );
        assert_ok(&mut err, "update batch");
        qortoo_list_delete_many(list.0, 0, 2, &mut removed, &mut err);
        assert_ok(&mut err, "delete batch");
        drop(list);
        drop(client);
        check_batch(old, b" 1.00 null", &[6, 4]);
        check_batch(read, b" 1.00 null", &[6, 4]);
        check_batch(removed, replacement, &[3, 8]);
    }
}

#[test]
fn can_reject_invalid_list_buffers_before_mutation_and_clear_outputs() {
    let client = new_manual_sync_client();
    let list = create_list(&client);
    let mut err = new_err();
    let mut batch = QortooOwnedBatch {
        bytes: QortooOwnedBytes {
            data: ptr::dangling_mut(),
            len: 1,
        },
        lengths: ptr::dangling_mut(),
        count: 1,
    };
    let data = b"12".as_ptr();
    unsafe {
        qortoo_list_insert_many(list.0, 0, data, 2, [1, 1].as_ptr(), 2, &mut err);
        assert_ok(&mut err, "seed");
        for sizes in [[1, 0], [1, 2], [usize::MAX, 3]] {
            qortoo_list_update_many(list.0, 0, data, 2, sizes.as_ptr(), 2, &mut batch, &mut err);
            assert_eq!(
                take_code_and_message(&mut err),
                (
                    998,
                    Some("[E998] element lengths must sum to the data length".into())
                )
            );
            assert!(batch.bytes.data.is_null() && batch.lengths.is_null());
            assert_eq!((batch.bytes.len, batch.count), (0, 0));
        }
        qortoo_list_insert_many(list.0, 0, data, 2, ptr::null(), 2, &mut err);
        assert_err(&mut err, 998, "null lengths");
        qortoo_list_insert_many(list.0, 0, data, 2, [2].as_ptr(), usize::MAX, &mut err);
        assert_err(&mut err, 998, "oversized lengths array");
        qortoo_list_insert(list.0, 0, ptr::null(), 1, &mut err);
        assert_err(&mut err, 998, "null data");
        qortoo_list_update_many(
            list.0,
            0,
            b"3\xff".as_ptr(),
            2,
            [1, 1].as_ptr(),
            2,
            &mut batch,
            &mut err,
        );
        assert_err(&mut err, 214, "invalid UTF-8 in second value");
        qortoo_list_get_many(list.0, 0, 0, &mut batch, &mut err);
        assert_err(&mut err, 215, "empty range");
        qortoo_list_delete_many(list.0, 0, 2, ptr::null_mut(), &mut err);
        assert_err(&mut err, 998, "null batch output");
        qortoo_list_delete(list.0, 0, ptr::null_mut(), &mut err);
        assert_err(&mut err, 998, "null single output");
        qortoo_owned_batch_free(batch);
        let mut out = QortooOwnedBytes {
            data: ptr::dangling_mut(),
            len: 1,
        };
        qortoo_list_get(ptr::null(), 0, &mut out, &mut err);
        assert_err(&mut err, 998, "null list");
        assert!(out.data.is_null() && out.len == 0);
        qortoo_list_get(list.0, 0, &mut out, &mut err);
        assert_ok(&mut err, "read after rejected writes");
        check_bytes(out, b"1");
        assert_eq!(qortoo_list_len(list.0), 2);
    }
}

extern "C" fn insert_null(tx: *mut QortooList, userdata: usize) -> i32 {
    let mut err = new_err();
    unsafe { qortoo_list_insert(tx, 0, b"null".as_ptr(), 4, &mut err) };
    match take_code(&mut err) {
        0 => userdata as i32,
        code => code,
    }
}

#[test]
fn can_marshal_list_callbacks_and_return_raw_previous_values() {
    let client = new_manual_sync_client();
    let list = create_list(&client);
    let mut err = new_err();
    let tag = c"list".as_ptr();
    unsafe {
        qortoo_list_transaction(list.0, tag, insert_null, 0, &mut err);
        assert_ok(&mut err, "commit");
        qortoo_list_transaction_with_context(
            list.0,
            tag,
            ptr::null(),
            ptr::null(),
            insert_null,
            7,
            &mut err,
        );
        let (code, message) = take_code_and_message(&mut err);
        assert_eq!(code, 201);
        assert!(
            message
                .unwrap()
                .contains("aborted by foreign callback (code 7)")
        );
        assert_eq!(qortoo_list_len(list.0), 1);
        let mut old = QortooOwnedBytes::default();
        qortoo_list_update(list.0, 0, b"1e2".as_ptr(), 3, &mut old, &mut err);
        assert_ok(&mut err, "update");
        check_bytes(old, b"null");
        let mut removed = QortooOwnedBytes::default();
        qortoo_list_delete(list.0, 0, &mut removed, &mut err);
        assert_ok(&mut err, "delete");
        check_bytes(removed, b"1e2");
    }
}

#[test]
fn can_project_list_subscription_handles_to_shared_metadata() {
    let client = new_manual_sync_client();
    let mut err = new_err();
    unsafe {
        for (build, state) in [
            (
                qortoo_list_subscribe as unsafe extern "C" fn(_, _, _, _) -> _,
                DatatypeState::Subscribing,
            ),
            (
                qortoo_list_subscribe_or_create,
                DatatypeState::SubscribingOrCreating,
            ),
        ] {
            let list = ListGuard(build(
                client.0,
                unique_cstring("list").as_ptr(),
                ptr::null(),
                &mut err,
            ));
            assert_ok(&mut err, "subscribe");
            let shared = qortoo_list_as_datatype(list.0);
            assert_eq!(qortoo_datatype_get_type(shared), DataType::List as i32);
            assert_eq!(qortoo_datatype_get_state(shared), state as i32);
        }
    }
}
