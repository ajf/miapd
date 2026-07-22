//! The SDK half of `EosControl` (design brief §10): interface addressing
//! plus agent status/config, via the `miapd-eos-sys` cxx bridge.
//!
//! Validated end-to-end on real hardware (2026-07-21 — see
//! `crates/miapd-eos-sys/README.md`). Uses the `AgentHandle` pattern
//! validated there: a dedicated OS thread runs
//! `Agent::run()` (the SDK's blocking main loop) while every other call
//! goes through
//! `tokio::task::spawn_blocking`, `.await`ed before returning, so the
//! raw pointer inside never outlives the `Agent` it points into (the
//! `.await` ties its lifetime back to `&self`'s borrow).
//!
//! **A debugging note worth keeping, since it nearly led to a much more
//! complicated (and unnecessary) design:** while porting this, real
//! hardware testing seemed to show every architecture *except* a
//! `current_thread` tokio runtime with direct, non-threaded calls
//! silently failing — `ip_addr_add` reporting success while
//! `show ipv6 interface` never showed the address. That pointed at a
//! (surprising, undocumented) thread-affinity requirement in the EOS
//! SDK. It wasn't real. The actual cause: the scratch `Loopback999`
//! interface used for every test that session had been created,
//! reconfigured, and torn down roughly ten times in quick succession,
//! and had accumulated some stale internal state (never root-caused —
//! plausibly something in EOS's own ND/DAD/Sysdb bookkeeping for that
//! specific interface) that made `ip_addr_add` silently no-op
//! regardless of which Rust threading model called it. The tell: the
//! *exact* original `tokio::task::spawn_blocking`-per-call design,
//! re-run against a brand new scratch interface, worked immediately.
//! Lesson for next time: when a real-hardware test misbehaves in a way
//! that "shouldn't be possible" for a given code change, rule out
//! accumulated state on whatever piece of switch config is being reused
//! *before* concluding the code is at fault — especially after many
//! rapid iterations against the same scratch object.
//!
//! Two real bugs *were* found and fixed during this investigation,
//! unrelated to the false lead above:
//!   - `SdkBackend::new` now blocks until `on_initialized` fires before
//!     returning (eos/agent.h: manager methods "should not be called
//!     before this event" — confirmed the hard way: skipping the wait
//!     let `ip_addr_add` silently no-op on at least one run).
//!   - `Agent::on_agent_enabled` (cpp/shim.cc) now calls
//!     `agent_shutdown_complete_is(true)` when disabled — overriding
//!     the virtual method replaces the SDK's default implementation,
//!     which does this automatically; without it, `daemon <name> /
//!     shutdown` hung forever (confirmed on real hardware: ProcMgr kept
//!     the process in "shutting down" indefinitely).

use miapd_core::error::EosError;
use miapd_core::types::{DownstreamInterface, PrefixLen};
use miapd_eos_sys::{Agent, AgentEvent, install_event_sender, new_agent};
use std::net::Ipv6Addr;
use std::pin::Pin;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

/// A raw pointer to the `Agent`, usable from any thread.
///
/// SAFETY: every `Agent` method but `run()` takes an
/// `eos::sdk_scoped_lock` in its C++ implementation (cpp/shim.cc) —
/// the SDK's own documented mechanism (eos/sdk.h) for safe concurrent
/// access from a thread other than the one running `run()`.
#[derive(Clone, Copy)]
struct AgentHandle(*mut Agent);

unsafe impl Send for AgentHandle {}
unsafe impl Sync for AgentHandle {}

impl AgentHandle {
    fn pin(self) -> Pin<&'static mut Agent> {
        // SAFETY: `self.0` is derived from the `UniquePtr<Agent>` that
        // `SdkBackend` keeps alive for its entire lifetime; every use
        // goes through a `spawn_blocking` call `.await`ed before the
        // borrow of `&self` that produced it ends (see `call`).
        unsafe { Pin::new_unchecked(&mut *self.0) }
    }
}

pub struct SdkBackend {
    // Never touched again after construction — kept only so the `Agent`
    // it owns stays alive for as long as `handle` points into it.
    _agent: cxx::UniquePtr<Agent>,
    handle: AgentHandle,
    _run_thread: JoinHandle<()>,
    // Post-initialization AgentEvents, claimable once via `take_events`.
    events: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<AgentEvent>>>,
}

/// How long to wait for `on_initialized` before giving up. On-hardware
/// testing found calling agent_mgr/ip_intf_mgr methods before that event
/// fires silently no-ops rather than erroring — eos/agent.h warns
/// "should not be called before this event" but doesn't say what happens
/// if you do.
const INITIALIZED_TIMEOUT: Duration = Duration::from_secs(30);

impl SdkBackend {
    /// Register as `daemon <name>` and start the SDK's main loop on a
    /// dedicated thread, blocking until `on_initialized` fires before
    /// returning.
    pub fn new(name: &str) -> Self {
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        install_event_sender(tx);

        let mut agent = new_agent(name);
        // `Agent` is a cxx opaque C++ type, so it's `!Unpin` — use the
        // unchecked variant to get `&mut Agent` out from under the Pin,
        // then a raw pointer out from under that (see AgentHandle).
        let inner: &mut Agent = unsafe { Pin::into_inner_unchecked(agent.pin_mut()) };
        let handle = AgentHandle(inner as *mut _);

        let args: Vec<String> = std::env::args().collect();
        let run_thread = std::thread::spawn(move || {
            handle.pin().run(args);
        });

        tracing::debug!("waiting for EOS SDK on_initialized");
        loop {
            match rx.recv_timeout(INITIALIZED_TIMEOUT) {
                Ok(AgentEvent::Initialized) => break,
                Ok(other) => tracing::debug!(?other, "EOS SDK agent event before on_initialized"),
                Err(_) => {
                    tracing::error!("timed out waiting for EOS SDK on_initialized");
                    break;
                }
            }
        }
        tracing::debug!("EOS SDK initialized");

        // Forward subsequent AgentEvents (option changes, enable/disable,
        // watched-interface address applies) to whoever claims them via
        // `take_events`, logging each along the way. The tokio channel is
        // unbounded so this plain thread can send without a runtime.
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for event in rx {
                tracing::debug!(?event, "EOS SDK agent event");
                let _ = event_tx.send(event);
            }
        });

        Self {
            _agent: agent,
            handle,
            _run_thread: run_thread,
            events: std::sync::Mutex::new(Some(event_rx)),
        }
    }

    /// Claim the stream of post-initialization [`AgentEvent`]s (option
    /// changes, enable/disable, watched-interface address applies).
    /// Returns `None` if already claimed.
    pub fn take_events(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AgentEvent>> {
        self.events.lock().expect("events mutex poisoned").take()
    }

    /// Run `f` against the agent on a blocking-pool thread, `.await`ing
    /// it before returning — see module doc for why this keeps the raw
    /// pointer inside `f` from outliving the `Agent` it points into.
    /// `f` returns the bridge's `Result` — an `Err` is an SDK C++
    /// exception (e.g. `eos::address_overlap_error`) caught at the cxx
    /// boundary instead of aborting the process.
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(Pin<&'static mut Agent>) -> Result<T, cxx::Exception> + Send + 'static,
    ) -> Result<T, EosError> {
        let handle = self.handle;
        tokio::task::spawn_blocking(move || f(handle.pin()))
            .await
            .map_err(|e| EosError::Sdk(format!("SDK call panicked: {e}")))?
            .map_err(|e| EosError::Sdk(format!("EOS SDK: {e}")))
    }

    pub async fn add_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        let intf = interface.name().as_str().to_string();
        let addr = address.to_string();
        let len = prefix_len.get();
        tracing::debug!(%interface, %address, len, "ip_addr_add: issuing");
        let ok = self
            .call(move |agent| agent.ip_addr_add(&intf, &addr, len))
            .await?;
        tracing::debug!(%interface, %address, len, ok, "ip_addr_add: returned");
        if ok {
            Ok(())
        } else {
            Err(EosError::Sdk(format!(
                "ip_addr_add({interface}, {address}/{len}) failed"
            )))
        }
    }

    pub async fn remove_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        let intf = interface.name().as_str().to_string();
        let addr = address.to_string();
        let len = prefix_len.get();
        tracing::debug!(%interface, %address, len, "ip_addr_del: issuing");
        let ok = self
            .call(move |agent| agent.ip_addr_del(&intf, &addr, len))
            .await?;
        tracing::debug!(%interface, %address, len, ok, "ip_addr_del: returned");
        if ok {
            Ok(())
        } else {
            Err(EosError::Sdk(format!(
                "ip_addr_del({interface}, {address}/{len}) failed"
            )))
        }
    }

    pub async fn current_addresses(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(Ipv6Addr, PrefixLen)>, EosError> {
        let intf = interface.name().as_str().to_string();
        let raw = self.call(move |agent| agent.ip_addrs(&intf)).await?;
        tracing::debug!(%interface, ?raw, "ip_addrs: returned");
        raw.into_iter()
            // `ip_intf_mgr::ip_addrs` is address-family-agnostic: a
            // dual-stack interface returns its IPv4 addresses too
            // (observed live on a production SVI) — skip those rather
            // than treating them as corrupt IPv6.
            .filter(|entry| {
                entry
                    .split('/')
                    .next()
                    .is_none_or(|addr| addr.parse::<std::net::Ipv4Addr>().is_err())
            })
            .map(|entry| Self::parse_addr_mask(&entry))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| EosError::Sdk(format!("parsing ip_addrs({interface}) entry: {e}")))
    }

    /// Whether `interface` is known/usable for IP configuration
    /// (`ip_intf_mgr::exists`).
    pub async fn interface_exists(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<bool, EosError> {
        let intf = interface.name().as_str().to_string();
        let exists = self.call(move |agent| agent.intf_exists(&intf)).await?;
        tracing::debug!(%interface, exists, "intf_exists");
        Ok(exists)
    }

    /// Read this agent's address merge mode for `interface` — `false`
    /// (the EOS default) means replace-style arbitration by source
    /// priority against CLI/other agents; `true` means merge.
    pub async fn merge_mode(&self, interface: &DownstreamInterface) -> Result<bool, EosError> {
        let intf = interface.name().as_str().to_string();
        let merge = self
            .call(move |agent| agent.ip_addr_merge_mode(&intf))
            .await?;
        tracing::debug!(%interface, merge, "ip_addr_merge_mode");
        Ok(merge)
    }

    /// Set this agent's address merge mode for `interface` (design brief
    /// §18's open question — see `merge_mode`).
    pub async fn set_merge_mode(
        &self,
        interface: &DownstreamInterface,
        merge: bool,
    ) -> Result<(), EosError> {
        let intf = interface.name().as_str().to_string();
        tracing::debug!(%interface, merge, "ip_addr_merge_mode_is");
        self.call(move |agent| agent.ip_addr_merge_mode_is(&intf, merge))
            .await
    }

    /// Subscribe to `IpAddrAdded`/`IpAddrRemoved` events (via
    /// [`Self::take_events`]) for `interface` — Sysdb's authoritative
    /// signal that a write actually took effect, as opposed to polling
    /// [`Self::current_addresses`].
    pub async fn watch_interface(
        &self,
        interface: &DownstreamInterface,
        watch: bool,
    ) -> Result<(), EosError> {
        let intf = interface.name().as_str().to_string();
        tracing::debug!(%interface, watch, "watch_intf");
        self.call(move |agent| agent.watch_intf(&intf, watch)).await
    }

    pub async fn status_set(&self, key: &str, value: &str) -> Result<(), EosError> {
        let key = key.to_string();
        let value = value.to_string();
        self.call(move |agent| agent.status_set(&key, &value)).await
    }

    pub async fn status_del(&self, key: &str) -> Result<(), EosError> {
        let key = key.to_string();
        self.call(move |agent| agent.status_del(&key)).await
    }

    pub async fn agent_option(&self, key: &str) -> Result<Option<String>, EosError> {
        let key_owned = key.to_string();
        let value = self
            .call(move |agent| agent.agent_option(&key_owned))
            .await?;
        tracing::debug!(key, %value, "agent_option read");
        Ok(if value.is_empty() { None } else { Some(value) })
    }

    /// Parse the shim's `"<addr>/<prefix_len>"` format (see
    /// `Agent::ip_addrs` in `cpp/shim.cc`).
    fn parse_addr_mask(entry: &str) -> Result<(Ipv6Addr, PrefixLen), String> {
        let (addr, len) = entry
            .split_once('/')
            .ok_or_else(|| format!("expected \"<addr>/<len>\", got {entry:?}"))?;
        let addr: Ipv6Addr = addr.parse().map_err(|e| format!("{addr:?}: {e}"))?;
        let len: u8 = len.parse().map_err(|e| format!("{len:?}: {e}"))?;
        let len = PrefixLen::new(len).map_err(|e| e.to_string())?;
        Ok((addr, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_addr_mask_reads_address_and_length() {
        let (addr, len) = SdkBackend::parse_addr_mask("2001:db8:abcd::1/64").unwrap();
        assert_eq!(addr, "2001:db8:abcd::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(len.get(), 64);
    }

    #[test]
    fn parse_addr_mask_rejects_malformed_entries() {
        assert!(SdkBackend::parse_addr_mask("not-an-address").is_err());
        assert!(SdkBackend::parse_addr_mask("2001:db8::1/not-a-number").is_err());
    }
}
