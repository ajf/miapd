//! The `cxx` bridge itself. Everything on the Rust side of this file sees
//! only plain strings/bools/vectors — all EOS SDK type mapping happens in
//! `cpp/shim.cc`, which is the only file that touches the SDK's C++ API
//! directly (see `cpp/shim.h` for why, and this crate's README for the
//! on-hardware validation behind it).

use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

/// Events forwarded from the EOS SDK's callback thread (`agent_handler`
/// overrides, invoked on the SDK's own event loop thread) into whatever
/// async core installed a sender. Per the design brief §6: keep all SDK
/// object access on the SDK thread; bridge events out via a channel rather
/// than calling back into the async world directly.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    Initialized,
    Enabled(bool),
    OptionChanged {
        name: String,
        value: String,
    },
    /// Sysdb applied an IP address on a watched interface (see
    /// `Agent::watch_intf`) — the authoritative "the write actually took
    /// effect" signal, as opposed to polling `ip_addrs`.
    IpAddrAdded {
        intf: String,
        addr: String,
    },
    /// Sysdb removed an IP address on a watched interface.
    IpAddrRemoved {
        intf: String,
        addr: String,
    },
}

static EVENT_SENDER: OnceLock<Mutex<Sender<AgentEvent>>> = OnceLock::new();

/// Install the channel the SDK callback thread forwards events into. Must
/// be called once, before `Agent::run` starts the SDK main loop.
pub fn install_event_sender(sender: Sender<AgentEvent>) {
    let _ = EVENT_SENDER.set(Mutex::new(sender));
}

fn send_event(event: AgentEvent) {
    if let Some(sender) = EVENT_SENDER.get() {
        let _ = sender
            .lock()
            .expect("agent event sender mutex poisoned")
            .send(event);
    }
}

// Invoked by the C++ `Agent` shim (see cpp/shim.cc) from the SDK's
// `agent_handler` overrides. Defined here, at module scope, so the
// `extern "Rust"` block below can bind to them.
fn on_initialized() {
    send_event(AgentEvent::Initialized);
}

fn on_agent_enabled(enabled: bool) {
    send_event(AgentEvent::Enabled(enabled));
}

fn on_agent_option(name: &str, value: &str) {
    send_event(AgentEvent::OptionChanged {
        name: name.to_string(),
        value: value.to_string(),
    });
}

fn on_ip_addr_add(intf: &str, addr: &str) {
    send_event(AgentEvent::IpAddrAdded {
        intf: intf.to_string(),
        addr: addr.to_string(),
    });
}

fn on_ip_addr_del(intf: &str, addr: &str) {
    send_event(AgentEvent::IpAddrRemoved {
        intf: intf.to_string(),
        addr: addr.to_string(),
    });
}

#[cxx::bridge(namespace = "miapd::shim")]
mod ffi {
    extern "Rust" {
        fn on_initialized();
        fn on_agent_enabled(enabled: bool);
        fn on_agent_option(name: &str, value: &str);
        fn on_ip_addr_add(intf: &str, addr: &str);
        fn on_ip_addr_del(intf: &str, addr: &str);
    }

    unsafe extern "C++" {
        include!("miapd-eos-sys/cpp/shim.h");

        type Agent;

        /// Construct (but do not yet run) the agent, registering it under
        /// `name` with the EOS SDK — this becomes `daemon <name>` in
        /// running-config.
        fn new_agent(name: &str) -> UniquePtr<Agent>;

        /// Enter the SDK's blocking `agent_main_loop`. Run this on its own
        /// dedicated thread (design brief §6). `args` should be this
        /// process's own `argc`/`argv` (e.g. `std::env::args().collect()`)
        /// — the SDK's `main_loop` asserts on an empty argv internally
        /// (confirmed the hard way on real hardware: `main_loop(0,
        /// nullptr)` aborts with SIGABRT inside
        /// `eos::sdk::SdkImpl::main_loop`).
        fn run(self: Pin<&mut Agent>, args: Vec<String>);
        fn stop(self: Pin<&mut Agent>);

        // Every SDK-touching method below is declared `Result` so that
        // C++ exceptions the SDK throws (eos::address_overlap_error,
        // eos::no_such_interface_error, ...) surface as `Err` on the
        // Rust side. Without this, an SDK exception unwinds through the
        // cxx boundary into `std::terminate` — observed on hardware as
        // a SIGABRT ProcMgr crash loop when an address add overlapped
        // stale config.

        /// Read a `daemon <name>` agent-option.
        fn agent_option(self: &Agent, name: &str) -> Result<String>;

        /// Publish a `show daemon <name>` status field.
        fn status_set(self: Pin<&mut Agent>, key: &str, value: &str) -> Result<()>;

        /// Delete a previously published status field (they otherwise
        /// persist in Sysdb, even across daemon deregistration).
        fn status_del(self: Pin<&mut Agent>, key: &str) -> Result<()>;

        /// Whether `intf_name` is known/usable for IP configuration
        /// (`ip_intf_mgr::exists`).
        fn intf_exists(self: &Agent, intf_name: &str) -> Result<bool>;

        /// Read/set whether this agent's address config merges with other
        /// sources (CLI, other agents) or is arbitrated replace-style by
        /// source priority — the default, `false` (see eos/ip_intf.h and
        /// design brief §18's open question).
        fn ip_addr_merge_mode(self: &Agent, intf_name: &str) -> Result<bool>;
        fn ip_addr_merge_mode_is(self: Pin<&mut Agent>, intf_name: &str, merge: bool)
        -> Result<()>;

        /// Subscribe/unsubscribe to `IpAddrAdded`/`IpAddrRemoved` events
        /// for `intf_name`.
        fn watch_intf(self: Pin<&mut Agent>, intf_name: &str, watch: bool) -> Result<()>;

        /// Idempotently add/remove an IPv6 address on an interface via
        /// `ip_intf_mgr`. `addr` is the address only (no prefix length);
        /// `prefix_len` is passed separately since it's always exactly 64
        /// for our downstream /64s but the shim itself stays general.
        fn ip_addr_add(
            self: Pin<&mut Agent>,
            intf_name: &str,
            addr: &str,
            prefix_len: u8,
        ) -> Result<bool>;
        fn ip_addr_del(
            self: Pin<&mut Agent>,
            intf_name: &str,
            addr: &str,
            prefix_len: u8,
        ) -> Result<bool>;

        /// Read back the addresses currently configured on an interface,
        /// each as `"<addr>/<prefix_len>"`.
        fn ip_addrs(self: &Agent, intf_name: &str) -> Result<Vec<String>>;
    }
}

pub use ffi::{Agent, new_agent};

// SAFETY: every `Agent` method but `run()` takes an `eos::sdk_scoped_lock`
// in its C++ implementation (cpp/shim.cc) — the SDK's own documented
// mechanism (eos/sdk.h) for safely calling into manager objects from a
// thread other than the one running `main_loop`. `run()` itself must only
// ever be invoked from the single dedicated thread that owns it; callers
// are responsible for that invariant (see `SdkBackend`'s `AgentHandle`
// in `miapd-eos` for the pattern).
unsafe impl Send for Agent {}
unsafe impl Sync for Agent {}
