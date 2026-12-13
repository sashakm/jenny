#![no_main]

use jenny_fuzz::core::Message;

libfuzzer_sys::fuzz_target!(|message: Message| {
    jenny_core::fuzzing::codec::round_trip(&message.0);
});
