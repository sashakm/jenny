#![no_main]

use jenny_fuzz::security::Scopes;

libfuzzer_sys::fuzz_target!(|case: Scopes| {
    jenny_security::fuzzing::cedar::scoped(&case.0);
});
