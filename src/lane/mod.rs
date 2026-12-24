//! Lanes: the result a finished lane reports, the verdict of a proof lane and
//! the cross-model review lane (#557 family grouping).
//!
//! The crate root re-exports each part under its old name (`lane_result`,
//! `lane_verdict`, `review_lane`), so existing paths still work.

pub mod result;
pub(crate) mod review;
pub mod verdict;
