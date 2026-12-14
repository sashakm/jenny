#![no_main]

use jenny_fuzz::rest::LastEventId;

libfuzzer_sys::fuzz_target!(|input: LastEventId| {
    jenny_rest::fuzzing::resumption::events(input.0.as_deref());
});
