//! Idle shutdown of the virtual devices atr started: the shared part
//! ([`idle`]), iOS simulators ([`sim`]) and Android emulators ([`emu`])
//! (#557 family grouping).
//!
//! The crate root re-exports them under their old names (`devidle`,
//! `simidle`, `emuidle`), so existing paths still work.

pub(crate) mod emu;
pub(crate) mod idle;
pub(crate) mod sim;
