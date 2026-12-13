#![no_main]

use jenny_fuzz::core::Forwarded;

libfuzzer_sys::fuzz_target!(|input: Forwarded| {
    jenny_core::fuzzing::credentials::forwarded_certificate(
        input.format,
        &input.values,
        input.expected.as_ref().map(Option::as_deref),
    );
});
