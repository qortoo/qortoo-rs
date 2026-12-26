use tracing::info;

use crate::{datatypes::option::DatatypeOption, defaults::LOWER_MAX_MEM_SIZE_OF_PUSH_BUFFER};

#[test]
fn can_use_datatype_option() {
    let option = DatatypeOption::new(LOWER_MAX_MEM_SIZE_OF_PUSH_BUFFER - 100);
    info!("{option:?}");
    assert_eq!(
        option.max_mem_size_of_push_buffer,
        LOWER_MAX_MEM_SIZE_OF_PUSH_BUFFER
    );
}
