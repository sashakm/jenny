#![no_main]

use jenny_fuzz::security::SignedKey;

libfuzzer_sys::fuzz_target!(|input: SignedKey| {
    jenny_security::fuzzing::signed_key::signed_key(input.signer, &input.mint, &input.mutation);
});
