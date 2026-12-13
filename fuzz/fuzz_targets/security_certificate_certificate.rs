#![no_main]

use jenny_fuzz::security::{Certificate, Change};

libfuzzer_sys::fuzz_target!(|input: Certificate| {
    let (der, leaf) = match input.change {
        Change::Bytes(bytes) => (bytes, None),
        change => {
            // A leaf `rcgen` will not issue (a name it cannot encode) is no input.
            let Some(mut der) = jenny_security::fuzzing::certificate::issue(&input.leaf) else {
                return;
            };
            match change {
                Change::Byte(at, byte) if der[at % der.len()] != byte => {
                    let at = at % der.len();
                    der[at] = byte;
                    (der, None)
                }
                _ => (der, Some(&input.leaf)),
            }
        }
    };
    jenny_security::fuzzing::certificate::certificate(&der, leaf, input.field, input.proxy);
});
