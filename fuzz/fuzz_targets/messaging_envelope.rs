#![no_main]

use jenny_fuzz::core::Caller;

libfuzzer_sys::fuzz_target!(|caller: Caller| {
    jenny_messaging::fuzzing::envelope(&caller.subject, caller.actor.as_deref());
});
