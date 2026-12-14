#![no_main]

use jenny_fuzz::rest::Posted;

libfuzzer_sys::fuzz_target!(|input: Posted| {
    jenny_rest::fuzzing::body::body(input.content_type.as_deref(), &input.bytes);
});
