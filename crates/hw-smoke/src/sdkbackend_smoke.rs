//! Validates `miapd_eos::SdkBackend` on real hardware under miapd's real
//! architecture (default multi-thread tokio runtime + `spawn_blocking`),
//! with evidence-preserving methodology this time:
//!
//! - Confirmation is event-driven (`IpAddrAdded`/`IpAddrRemoved` from a
//!   watched interface — Sysdb's authoritative "the write took effect"
//!   signal) *and* poll-based (`current_addresses` every 500ms), each
//!   with a 30s deadline and measured latency — no fixed sleeps, so
//!   "never applied" and "applied slowly" are distinguishable.
//! - After the add is confirmed, the test *pauses with the address
//!   installed* so it can be verified externally via
//!   `show ipv6 interface` before anything is deleted. Set
//!   `option proceed value go` on the daemon to continue to the delete.
//! - `intf_exists` and `ip_addr_merge_mode` are logged up front.
//!
//! Agent-options: `interface` (a scratch interface), `address` (an IPv6
//! address to add/remove on it), and later `proceed` (any value) to
//! trigger the delete step.

#[cfg(feature = "sdk")]
mod smoke {
    use miapd_core::types::{DownstreamInterface, InterfaceName, PrefixLen};
    use miapd_eos::SdkBackend;
    use miapd_eos_sys::AgentEvent;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::UnboundedReceiver;

    const CONFIRM_DEADLINE: Duration = Duration::from_secs(30);
    const POLL_INTERVAL: Duration = Duration::from_millis(500);

    /// Wait until `address` is present (`want_present`) / absent in the
    /// interface's operational state, confirmed by whichever of the
    /// watched-interface event or the `current_addresses` poll fires
    /// first. Returns a human-readable outcome string with latency.
    async fn confirm(
        sdk: &SdkBackend,
        events: &mut UnboundedReceiver<AgentEvent>,
        iface: &DownstreamInterface,
        address: std::net::Ipv6Addr,
        want_present: bool,
    ) -> String {
        let started = Instant::now();
        let addr_str = address.to_string();
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if started.elapsed() > CONFIRM_DEADLINE {
                return format!(
                    "TIMEOUT after {:?} (want_present={want_present})",
                    CONFIRM_DEADLINE
                );
            }
            tokio::select! {
                event = events.recv() => {
                    match event {
                        Some(AgentEvent::IpAddrAdded { intf, addr })
                            if want_present && addr.starts_with(&addr_str) =>
                        {
                            return format!("event IpAddrAdded({intf}, {addr}) after {:?}", started.elapsed());
                        }
                        Some(AgentEvent::IpAddrRemoved { intf, addr })
                            if !want_present && addr.starts_with(&addr_str) =>
                        {
                            return format!("event IpAddrRemoved({intf}, {addr}) after {:?}", started.elapsed());
                        }
                        Some(other) => {
                            eprintln!("[sdkbackend-smoke] (event while waiting: {other:?})");
                        }
                        None => {
                            return "event channel closed".to_string();
                        }
                    }
                }
                _ = poll.tick() => {
                    match sdk.current_addresses(iface).await {
                        Ok(addrs) => {
                            let present = addrs.iter().any(|(a, _)| *a == address);
                            if present == want_present {
                                return format!(
                                    "poll saw present={present} after {:?} (addrs={addrs:?})",
                                    started.elapsed()
                                );
                            }
                        }
                        Err(e) => eprintln!("[sdkbackend-smoke] poll error: {e}"),
                    }
                }
            }
        }
    }

    pub async fn run() {
        let sdk = SdkBackend::new("sdkbackendsmoke");
        let mut events = sdk.take_events().expect("events already taken");

        let interface = sdk
            .agent_option("interface")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let address = sdk
            .agent_option("address")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        eprintln!("[sdkbackend-smoke] option interface={interface:?} address={address:?}");

        if interface.is_empty() || address.is_empty() {
            let _ = sdk
                .status_set("error", "missing 'interface' or 'address' option")
                .await;
            eprintln!("[sdkbackend-smoke] missing required options");
            std::future::pending::<()>().await;
        }

        let iface = DownstreamInterface::new(InterfaceName::new(interface.clone()).unwrap());
        let addr: std::net::Ipv6Addr = address.parse().unwrap();
        let prefix_len = PrefixLen::new(64).unwrap();

        // Diagnostics up front: does the SDK consider the interface
        // usable, and what's our merge mode for it?
        let exists = sdk.interface_exists(&iface).await;
        let merge = sdk.merge_mode(&iface).await;
        eprintln!("[sdkbackend-smoke] intf_exists={exists:?} merge_mode={merge:?}");
        let _ = sdk
            .status_set("diag", &format!("exists={exists:?} merge={merge:?}"))
            .await;

        // Watch the interface so Sysdb tells us when writes actually land.
        if let Err(e) = sdk.watch_interface(&iface, true).await {
            eprintln!("[sdkbackend-smoke] watch_interface failed: {e}");
        }

        // Step 1: add, then confirm via event/poll with deadline.
        let add_result = sdk.add_address(&iface, addr, prefix_len).await;
        eprintln!("[sdkbackend-smoke] add_address -> {add_result:?}");
        let add_confirm = confirm(&sdk, &mut events, &iface, addr, true).await;
        eprintln!("[sdkbackend-smoke] add confirmation: {add_confirm}");
        let _ = sdk
            .status_set("add", &format!("{add_result:?}; confirmed: {add_confirm}"))
            .await;

        // Pause with the address installed so it can be checked
        // externally (`show ipv6 interface <intf>`) before deletion.
        let _ = sdk
            .status_set(
                "progress",
                "address-installed — verify externally, then set `option proceed value go`",
            )
            .await;
        eprintln!("[sdkbackend-smoke] pausing for external verification (set option 'proceed')");
        loop {
            if let Ok(Some(_)) = sdk.agent_option("proceed").await {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        // Step 2: delete, confirm the same way.
        let del_result = sdk.remove_address(&iface, addr, prefix_len).await;
        eprintln!("[sdkbackend-smoke] remove_address -> {del_result:?}");
        let del_confirm = confirm(&sdk, &mut events, &iface, addr, false).await;
        eprintln!("[sdkbackend-smoke] del confirmation: {del_confirm}");
        let _ = sdk
            .status_set("del", &format!("{del_result:?}; confirmed: {del_confirm}"))
            .await;

        let _ = sdk.status_set("progress", "done").await;
        eprintln!("[sdkbackend-smoke] done, idling");
        std::future::pending::<()>().await;
    }
}

#[cfg(feature = "sdk")]
#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter("debug").init();
    smoke::run().await;
}

#[cfg(not(feature = "sdk"))]
fn main() {
    eprintln!(
        "sdkbackend-smoke requires --features sdk and EOS_SDK_DIR; see crates/miapd-eos-sys/README.md"
    );
    std::process::exit(1);
}
