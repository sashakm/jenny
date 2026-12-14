#![no_main]

use jenny_fuzz::core::SelectionQuery;

libfuzzer_sys::fuzz_target!(|input: SelectionQuery| {
    jenny_core::fuzzing::queryable::select_from_query(&input.documents, &input.query);
});
