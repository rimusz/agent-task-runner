//! Proof lanes: what one tests, where it may start, how its flows are scoped,
//! watched and credited (#557 family grouping).
//!
//! The crate root re-exports each part under its old name (`proof_target`,
//! `proof_scope`, ...), so existing paths still work.

pub(crate) mod attempt;
pub(crate) mod credit;
pub(crate) mod evidence;
pub(crate) mod preflight;
pub(crate) mod scope;
pub mod target;
pub(crate) mod tree;
