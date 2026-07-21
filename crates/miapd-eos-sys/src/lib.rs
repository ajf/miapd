//! `cxx` bridge to the EOS SDK C++ shim. Gated behind the `sdk` feature,
//! which is off by default so the workspace builds without the SDK present
//! (see this crate's README and `docs/design.md` §6, §15, §17 phase 0).

#[cfg(feature = "sdk")]
mod bridge;

#[cfg(feature = "sdk")]
pub use bridge::{Agent, AgentEvent, install_event_sender, new_agent};
