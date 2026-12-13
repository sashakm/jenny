#![no_main]

use jenny_fuzz::core::Params;

libfuzzer_sys::fuzz_target!(|params: Params| {
    jenny_core::fuzzing::criteria::from_params(&params.0);
});
