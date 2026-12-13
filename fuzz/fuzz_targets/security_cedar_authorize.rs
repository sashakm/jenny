#![no_main]

use jenny_fuzz::security::Authorize;

libfuzzer_sys::fuzz_target!(|request: Authorize| {
    jenny_security::fuzzing::cedar::authorize(&request.0);
});
