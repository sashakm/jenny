#![no_main]

use jenny_fuzz::core::Members;

libfuzzer_sys::fuzz_target!(|members: Members| {
    let Members(a, b) = members;
    jenny_core::fuzzing::member::member_keys((a.kind, &a.id), (b.kind, &b.id));
});
