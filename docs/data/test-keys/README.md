Throwaway private keys for `crates/jenny-security/tests/jwks_test.rs`, one per family the key policy
(ADR-023) knows: Ed25519, P-256, P-384, and a 1024-bit RSA key it must refuse. They
sign test tokens only and protect nothing. Regenerate with `openssl genpkey`.
