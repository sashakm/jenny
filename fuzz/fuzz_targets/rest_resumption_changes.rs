#![no_main]

use jenny_fuzz::rest::Resume;

libfuzzer_sys::fuzz_target!(|input: Resume| {
    jenny_rest::fuzzing::resumption::changes(input.last_event_id.as_deref(), &input.query);
});
