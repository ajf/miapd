//! The SDK half of `EosControl` (design brief §10): interface addressing
//! plus agent status/config, via the `miapd-eos-sys` cxx bridge.
//!
//! *** ARCHITECTURAL GAP, BLOCKED ON PHASE 0 ***
//! `miapd-eos-sys::Agent` must only be touched from the OS thread running
//! the SDK's blocking main loop (design brief §6: "Keep all SDK object
//! access on the SDK thread"). Events flow out of that thread cleanly
//! (`AgentEvent` over an `mpsc` channel, already wired in
//! `miapd-eos-sys`). But calling *into* the agent (`ip_addr_add`,
//! `status_set`, ...) from this trait's async methods — which run on the
//! tokio core, not the SDK thread — needs some way to hand a command to
//! that thread while it's inside the SDK's blocking loop.
//!
//! Plausible mechanisms (an EOS SDK `timeout_handler`/periodic callback
//! that drains a queue when it fires on the SDK thread; a cooperative,
//! non-blocking loop-pump entry point instead of a fully blocking one;
//! something else the real headers expose) can't be distinguished without
//! them. Guessing here would mean three unverifiable layers stacked on
//! top of each other (C++ API shape → threading model → command-pump
//! mechanism) — exactly what design brief §6/§17 Phase 0 exists to avoid.
//! Once Phase 0 answers this on real hardware, replace the bodies below;
//! the method signatures already match what `EosControlImpl` needs.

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
