#![no_main]

use jenny_fuzz::security::ClaimPath;

libfuzzer_sys::fuzz_target!(|input: ClaimPath| {
    jenny_security::fuzzing::identity::claim_path(&input.text, &input.claims);
});
