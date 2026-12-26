use crate::{Client, Datatype, DatatypeError, utils::test_utils::local_connectivity};

#[test]
fn can_keep_only_successful_operations_pending_after_callback_errors() {
    let backend = local_connectivity();
    backend.set_realtime(false);
    let client = Client::builder("list-callback", "writer")
        .with_connectivity(backend)
        .build_and_open()
        .unwrap();
    let list = client.create_datatype("items").build_list().unwrap();
    list.transaction("keep", |tx| {
        tx.insert_many(0, [crate::QJson("1"), crate::QJson("1e400")])?;
        assert!(matches!(
            tx.update_many(0, [crate::QJson("2"), crate::QJson("invalid")]),
            Err(DatatypeError::ValueConversion(_))
        ));
        assert!(matches!(
            tx.update_many(0, [2, 3])?[1].to_value(),
            Err(DatatypeError::ValueConversion(_))
        ));
        assert!(matches!(
            tx.delete(2),
            Err(DatatypeError::InvalidArgument(_))
        ));
        tx.insert(2, crate::QJson("1e400"))?;
        Ok(())
    })
    .unwrap();
    let before = list.get_many(0, 3).unwrap();
    assert_eq!(&*before[0], b"2");
    assert_eq!(&*before[1], b"3");
    let result = list.transaction("abort", |tx| {
        tx.delete(0)?;
        tx.update(0, crate::QJson("9"))?;
        tx.delete_many(0, 2)?[1].to_value()?;
        Ok(())
    });
    assert!(matches!(result, Err(DatatypeError::TransactionFailed(_))));
    assert_eq!(list.get_many(0, 3).unwrap(), before);
    {
        let state = list.datatype.core.mutable.read();
        assert_eq!(state.op_id.lamport, 3);
        assert_eq!(state.op_id.cseq, 1);
        let mut pending = state.push_buffer.iter();
        let tx = pending.next().unwrap();
        assert_eq!(tx.tag.as_deref(), Some("keep"));
        assert_eq!(tx.operations.len(), 3);
        assert!(pending.next().is_none());
    }
    list.sync().unwrap();
    assert_eq!(list.get_synced_client_version(), 1);
    assert_eq!(&*list.delete(2).unwrap(), b"1e400");
}
