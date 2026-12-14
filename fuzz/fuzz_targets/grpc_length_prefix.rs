#![no_main]

use jenny_fuzz::grpc::Frames;

libfuzzer_sys::fuzz_target!(|input: Frames| {
    jenny_grpc::fuzzing::length_prefix(input.limit, &input.body, &input.cuts);
});
