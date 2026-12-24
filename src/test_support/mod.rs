//! Helpers for the library tests: fake executables ([`exec`]) and log capture
//! ([`trace`]) (#557 family grouping).
//!
//! The crate root re-exports them under their old names (`test_exec`,
//! `test_trace`), so existing paths still work. The integration tests include
//! `exec.rs` by path.

pub(crate) mod exec;
mod exec_tests;
pub(crate) mod trace;
mod trace_tests;
