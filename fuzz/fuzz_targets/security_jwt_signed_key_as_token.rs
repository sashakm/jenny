#![no_main]

use jenny_fuzz::security::KeyOwner;

libfuzzer_sys::fuzz_target!(|input: KeyOwner| {
    jenny_security::fuzzing::jwt::signed_key_as_token(input.signer, &input.owner);
});
