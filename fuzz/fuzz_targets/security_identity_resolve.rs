#![no_main]

use jenny_fuzz::security::Resolve;

libfuzzer_sys::fuzz_target!(|input: Resolve| {
    jenny_security::fuzzing::identity::resolve(
        &input.declared,
        &input.claims,
        &input.claimed,
        input
            .profile
            .as_ref()
            .map(|(attributes, claimed)| (attributes, claimed)),
        input.via,
    );
});
