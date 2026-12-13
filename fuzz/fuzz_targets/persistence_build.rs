#![no_main]

use jenny_fuzz::persistence::SqlCriteria;

libfuzzer_sys::fuzz_target!(|criteria: SqlCriteria| {
    jenny_persistence::fuzzing::build(&criteria.0);
});
