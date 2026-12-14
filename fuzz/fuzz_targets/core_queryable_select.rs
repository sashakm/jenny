#![no_main]

use jenny_fuzz::core::Selection;

libfuzzer_sys::fuzz_target!(|input: Selection| {
    jenny_core::fuzzing::queryable::select(&input.documents, &input.criteria);
});
