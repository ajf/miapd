//! The SDK half of `EosControl` (design brief §10): interface addressing
//! plus agent status/config, via the `miapd-eos-sys` cxx bridge.
//!
//! *** STUB — Phase 0's blocking question is resolved, this isn't wired up yet ***
//! Phase 0 (design brief §17), run against real hardware on 2026-07-21,
//! found the answer to "how do async-core calls reach the agent while
//! `run()` blocks on its own thread": `eos::sdk_scoped_lock` (eos/sdk.h) is
//! the SDK's own sanctioned mechanism for calling into manager objects
//! from a thread other than the one running `main_loop`, and
//! `miapd-eos-sys`'s shim already takes one in every `Agent` method but
//! `run()`. `crates/phase0-smoke/src/main.rs` validates the resulting
//! pattern end to end: a dedicated thread runs `Agent::run()`, while a raw
//! pointer to the same `Agent` (wrapped in a justified `unsafe impl Send +
//! Sync`, see `miapd-eos-sys`'s `bridge.rs`) lets other threads call its
//! other methods safely.
//!
//! This file still just returns "not yet implemented" — the next step is
//! porting `phase0-smoke`'s `AgentHandle` pattern here for real, spawning
//! `Agent::run()` on construction and implementing each method below by
//! calling through the handle. See `docs/design.md` §6, `crates/miapd-eos-sys/README.md`.

use miapd_core::error::EosError;
use miapd_core::types::{DownstreamInterface, PrefixLen};
use std::net::Ipv6Addr;

pub struct SdkBackend {
    agent_name: String,
}

impl SdkBackend {
    pub fn new(agent_name: impl Into<String>) -> Self {
        Self {
            agent_name: agent_name.into(),
        }
    }

    fn not_yet_implemented(&self, op: &str) -> EosError {
        EosError::Sdk(format!(
            "{op} on agent {:?}: SDK command dispatch not yet implemented — see this file's \
             module doc; blocked on Phase 0 (docs/design.md §6, §17)",
            self.agent_name
        ))
    }

    pub async fn add_address(
        &self,
        _interface: &DownstreamInterface,
        _address: Ipv6Addr,
        _prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        Err(self.not_yet_implemented("add_address"))
    }

    pub async fn remove_address(
        &self,
        _interface: &DownstreamInterface,
        _address: Ipv6Addr,
        _prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        Err(self.not_yet_implemented("remove_address"))
    }

    pub async fn current_addresses(
        &self,
        _interface: &DownstreamInterface,
    ) -> Result<Vec<(Ipv6Addr, PrefixLen)>, EosError> {
        Err(self.not_yet_implemented("current_addresses"))
    }

    pub async fn status_set(&self, _key: &str, _value: &str) -> Result<(), EosError> {
        Err(self.not_yet_implemented("status_set"))
    }

    pub async fn agent_option(&self, _key: &str) -> Result<Option<String>, EosError> {
        Err(self.not_yet_implemented("agent_option"))
    }
}
