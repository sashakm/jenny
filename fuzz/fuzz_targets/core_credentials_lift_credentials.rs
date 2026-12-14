#![no_main]

use jenny_fuzz::core::Lift;

libfuzzer_sys::fuzz_target!(|input: Lift| {
    jenny_core::fuzzing::credentials::lift_credentials(
        &input.headers,
        input.peer,
        input.certificate.as_deref(),
        input.forwarding.as_ref(),
    );
});
