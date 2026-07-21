//! Raw `miapd-eos-sys` bridge smoke test (design brief §6): register a
//! trivial agent, read one agent-option, publish one `status_set` value
//! (visible in `show daemon bridgesmoke`), and add + remove one IPv6
//! address on a scratch interface (verify with `show ipv6 interface
//! <name>`).
//!
//! Run via `daemon bridgesmoke` / `exec <path>` / `no shutdown` on the
//! switch, with agent-options:
//!   - `option interface value <scratch-interface-name>` (e.g. `Loopback999`)
//!   - `option address value <ipv6-address>` (e.g. `2001:db8:beef::1`)
//!
//! It runs the SDK's main loop on a dedicated thread (design brief §6)
//! and drives the actual smoke actions from a second, foreground thread,
//! to validate the same cross-thread pattern the real daemon needs —
//! `eos::sdk_scoped_lock`, taken inside every `Agent` method but `run()`
//! (see `cpp/shim.cc`) — rather than only the simpler single-thread,
//! callback-driven pattern EOS SDK examples typically use.

#[cfg(feature = "sdk")]
mod smoke {
    use miapd_eos_sys::{AgentEvent, install_event_sender, new_agent};
    use std::pin::Pin;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A raw pointer to the `Agent`, usable from any thread.
    ///
    /// SAFETY: every `Agent` method but `run()` takes an
    /// `eos::sdk_scoped_lock` in its C++ implementation (cpp/shim.cc) —
    /// the SDK's own documented mechanism (eos/sdk.h) for safe concurrent
    /// access from a thread other than the one running the main loop.
    /// `run()` itself is only ever called from `main`'s dedicated thread
    /// below. The `UniquePtr<Agent>` this points into outlives every use
    /// of this handle (kept alive on `main`'s stack for the process's
    /// lifetime).
    #[derive(Clone, Copy)]
    struct AgentHandle(*mut miapd_eos_sys::Agent);

    unsafe impl Send for AgentHandle {}
    unsafe impl Sync for AgentHandle {}

    impl AgentHandle {
        fn pin(self) -> Pin<&'static mut miapd_eos_sys::Agent> {
            unsafe { Pin::new_unchecked(&mut *self.0) }
        }
    }

    pub fn run() {
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        install_event_sender(tx);

        let mut agent = new_agent("bridgesmoke");
        // `Agent` is a cxx opaque C++ type, so it's `!Unpin` — use the
        // unchecked variant to get `&mut Agent` out from under the Pin,
        // then a raw pointer out from under that.
        let inner: &mut miapd_eos_sys::Agent =
            unsafe { Pin::into_inner_unchecked(agent.pin_mut()) };
        let handle = AgentHandle(inner as *mut _);

        let args: Vec<String> = std::env::args().collect();
        let run_thread = std::thread::spawn(move || {
            handle.pin().run(args);
        });

        eprintln!("[bridge-smoke] waiting for on_initialized...");
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(AgentEvent::Initialized) => break,
                Ok(other) => eprintln!("[bridge-smoke] event before Initialized: {other:?}"),
                Err(_) => {
                    eprintln!("[bridge-smoke] timed out waiting for on_initialized");
                    return;
                }
            }
        }
        eprintln!("[bridge-smoke] initialized");

        let interface = handle.pin().agent_option("interface");
        let address = handle.pin().agent_option("address");
        eprintln!("[bridge-smoke] option interface={interface:?} address={address:?}");

        if interface.is_empty() || address.is_empty() {
            handle.pin().status_set(
                "error",
                "missing 'interface' or 'address' option — set both via the daemon config",
            );
            eprintln!("[bridge-smoke] missing required options, see 'show daemon bridgesmoke'");
        } else {
            handle
                .pin()
                .status_set("progress", "reading agent-options: ok");

            let added = handle.pin().ip_addr_add(&interface, &address, 64);
            handle.pin().status_set(
                "ip_addr_add",
                &format!("{address}/64 on {interface}: {added}"),
            );
            eprintln!("[bridge-smoke] ip_addr_add({interface}, {address}/64) -> {added}");

            // ip_intf_mgr writes go through Sysdb asynchronously — give it
            // a moment before reading back, rather than racing it.
            std::thread::sleep(Duration::from_secs(3));
            let addrs_after_add = handle.pin().ip_addrs(&interface);
            eprintln!("[bridge-smoke] ip_addrs({interface}) after add: {addrs_after_add:?}");

            let removed = handle.pin().ip_addr_del(&interface, &address, 64);
            handle.pin().status_set(
                "ip_addr_del",
                &format!("{address}/64 on {interface}: {removed}"),
            );
            eprintln!("[bridge-smoke] ip_addr_del({interface}, {address}/64) -> {removed}");

            std::thread::sleep(Duration::from_secs(3));
            let addrs_after_del = handle.pin().ip_addrs(&interface);
            eprintln!("[bridge-smoke] ip_addrs({interface}) after del: {addrs_after_del:?}");

            handle.pin().status_set(
                "progress",
                &format!(
                    "done — added={added} removed={removed} addrs_after_add={addrs_after_add:?} addrs_after_del={addrs_after_del:?}"
                ),
            );
        }

        // Idle rather than exit: this process is registered as a `daemon
        // <name>` under ProcMgr's control, which restarts it on exit
        // (found the hard way on real hardware — calling `stop()` here
        // caused an unwanted restart loop since the daemon config was
        // still `no shutdown`). A real daemon never reaches this point at
        // all; it just keeps running.
        eprintln!("[bridge-smoke] smoke sequence complete, idling");
        let _ = run_thread.join();
    }
}

#[cfg(feature = "sdk")]
fn main() {
    smoke::run();
}

#[cfg(not(feature = "sdk"))]
fn main() {
    eprintln!(
        "bridge-smoke requires --features sdk and EOS_SDK_DIR; see crates/miapd-eos-sys/README.md"
    );
    std::process::exit(1);
}
