#![no_main]

libfuzzer_sys::fuzz_target!(|query: &str| {
    jenny_core::fuzzing::criteria::from_query(query);
});
