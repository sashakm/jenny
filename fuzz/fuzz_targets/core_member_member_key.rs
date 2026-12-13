#![no_main]

use jenny_fuzz::core::Member;

libfuzzer_sys::fuzz_target!(|member: Member| {
    jenny_core::fuzzing::member::member_key(member.kind, &member.id);
});
