#![no_main]

use jenny_fuzz::security::Jws;

libfuzzer_sys::fuzz_target!(|text: Jws| {
    jenny_security::fuzzing::signed_key::is_signed(&text.0);
});
