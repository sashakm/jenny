#![no_main]

use jenny_fuzz::security::Token;

libfuzzer_sys::fuzz_target!(|input: Token| {
    jenny_security::fuzzing::jwt::verify_token(
        input.signer,
        &input.claims,
        &input.set,
        &input.mutation,
    );
});
