//! The inputs of jenny's libFuzzer targets (ADR-036).
//!
//! Each target in `fuzz_targets/` calls one function of a crate's hidden `fuzzing`
//! module, which holds the invariants; this library only turns libFuzzer's bytes into
//! that function's arguments, through `arbitrary`, inside the domain the function
//! documents. Never published, never part of jenny's workspace.

pub mod core;
pub mod generate;
pub mod grpc;
pub mod persistence;
pub mod rest;
pub mod security;
