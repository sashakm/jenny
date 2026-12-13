#![no_main]

libfuzzer_sys::fuzz_target!(|query: &str| {
    jenny_persistence::fuzzing::build_from_query(query);
});
