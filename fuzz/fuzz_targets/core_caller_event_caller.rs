#![no_main]

use jenny_fuzz::core::Caller;

libfuzzer_sys::fuzz_target!(|caller: Caller| {
    jenny_core::fuzzing::caller::event_caller(&caller.subject, caller.actor.as_deref());
});
