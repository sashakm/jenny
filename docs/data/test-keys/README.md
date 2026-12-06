Throwaway private keys for the JWKS and signed-key tests (`crates/jenny-security`,
`crates/jenny-server/tests/signed_keys.rs`) and the signing key of `examples/kitchen-sink`, one per family the key policy
(ADR-023) knows: Ed25519, P-256, P-384, and a 1024-bit RSA key it must refuse. They
sign test tokens only and protect nothing. Regenerate with `openssl genpkey`.
