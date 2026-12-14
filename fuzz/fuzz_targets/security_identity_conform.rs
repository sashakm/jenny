#![no_main]

use jenny_fuzz::security::Conform;

libfuzzer_sys::fuzz_target!(|input: Conform| {
    jenny_security::fuzzing::identity::conform(&input.kind, &input.value);
});
