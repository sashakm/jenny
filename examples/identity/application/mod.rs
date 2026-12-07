//! Use cases: orchestration, and the authorization questions that depend on the data.
//! They see a caller as a [`Principal`](jenny::Principal) and its attributes, never a
//! token, a key or a header. The rules are in `domain/` and `policies/`; where the
//! state lives is decided in `main.rs`.

pub mod accounts;
pub mod reports;
