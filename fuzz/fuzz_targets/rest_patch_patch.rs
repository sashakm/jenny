#![no_main]

use jenny_fuzz::rest::Patch;

libfuzzer_sys::fuzz_target!(|input: Patch| {
    jenny_rest::fuzzing::patch::patch(
        input.put,
        &input.initial,
        input.content_type.as_deref(),
        &input.body,
    );
});
