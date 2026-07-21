//! Validates the full `EosControlImpl` — `SdkBackend` (interface
//! addressing, agent option/status) *plus* `EapiBackend` (`ipv6 nd
//! prefix` over the local eAPI unix socket) — on real hardware, through
//! the same `EosControl` trait object the miapd daemon consumes, under
//! miapd's real runtime (default multi-thread tokio).
//!
//! Sequence: read options → add address (SDK) → set nd prefix (eAPI) →
//! read back nd prefixes (eAPI) → pause for external verification →
//! remove both → read back again. Every step's result is published via
//! `status_set` and printed to stderr.
//!
//! Agent-options: `interface`, `address` (as in sdkbackend-smoke), and
//! `proceed` (any value) to trigger the teardown step.

#[cfg(feature = "sdk")]
mod smoke {
    use miapd_core::eos_control::EosControl;
    use miapd_core::types::{
        DownstreamInterface, DownstreamPrefix, InterfaceName, LifetimeSeconds, PreferredLifetime,
        PrefixLen, ValidLifetime,
    };
    use miapd_eos::eapi::UnixSocketTransport;
    use miapd_eos::{EosControlImpl, SdkBackend};
    use std::time::Duration;

    pub async fn run() {
        let sdk = SdkBackend::new("eoscontrolsmoke");
        let eapi = UnixSocketTransport::new("/var/run/command-api.sock");
        let eos: Box<dyn EosControl> = Box::new(EosControlImpl::new(sdk, eapi));

        let interface = eos
            .agent_option("interface")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let address = eos
            .agent_option("address")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        eprintln!("[eoscontrol-smoke] option interface={interface:?} address={address:?}");

        if interface.is_empty() || address.is_empty() {
            let _ = eos
                .status_set("error", "missing 'interface' or 'address' option")
                .await;
            std::future::pending::<()>().await;
        }

        let iface = DownstreamInterface::new(InterfaceName::new(interface.clone()).unwrap());
        let addr: std::net::Ipv6Addr = address.parse().unwrap();
        let prefix_len = PrefixLen::new(64).unwrap();
        // The /64 containing `addr` — what the daemon would advertise.
        let net = ipnet::Ipv6Net::new(addr, 64).unwrap().trunc();
        let prefix = DownstreamPrefix::new(net).unwrap();
        let valid = ValidLifetime(LifetimeSeconds::Finite(3600));
        let preferred = PreferredLifetime(LifetimeSeconds::Finite(1800));

        // SDK half: install the switch address.
        let add = eos.add_address(&iface, addr, prefix_len).await;
        eprintln!("[eoscontrol-smoke] add_address -> {add:?}");
        let _ = eos.status_set("add_address", &format!("{add:?}")).await;

        // eAPI half: install the RA prefix entry.
        let nd_set = eos.set_nd_prefix(&iface, prefix, valid, preferred).await;
        eprintln!("[eoscontrol-smoke] set_nd_prefix -> {nd_set:?}");
        let _ = eos
            .status_set("set_nd_prefix", &format!("{nd_set:?}"))
            .await;

        // eAPI readback (the reconciliation path).
        let nd_read = eos.current_nd_prefixes(&iface).await;
        eprintln!("[eoscontrol-smoke] current_nd_prefixes -> {nd_read:?}");
        let _ = eos.status_set("nd_readback", &format!("{nd_read:?}")).await;

        let _ = eos
            .status_set(
                "progress",
                "installed — verify externally, then set `option proceed value go`",
            )
            .await;
        eprintln!("[eoscontrol-smoke] pausing for external verification");
        loop {
            if let Ok(Some(_)) = eos.agent_option("proceed").await {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        // Teardown: withdraw the nd prefix and the address.
        let nd_del = eos.remove_nd_prefix(&iface, prefix).await;
        eprintln!("[eoscontrol-smoke] remove_nd_prefix -> {nd_del:?}");
        let _ = eos
            .status_set("remove_nd_prefix", &format!("{nd_del:?}"))
            .await;
        let addr_del = eos.remove_address(&iface, addr, prefix_len).await;
        eprintln!("[eoscontrol-smoke] remove_address -> {addr_del:?}");
        let _ = eos
            .status_set("remove_address", &format!("{addr_del:?}"))
            .await;

        let nd_after = eos.current_nd_prefixes(&iface).await;
        eprintln!("[eoscontrol-smoke] nd prefixes after teardown -> {nd_after:?}");
        let _ = eos
            .status_set("nd_after_teardown", &format!("{nd_after:?}"))
            .await;

        let _ = eos.status_set("progress", "done").await;
        eprintln!("[eoscontrol-smoke] done, idling");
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
        "eoscontrol-smoke requires --features sdk and EOS_SDK_DIR; see crates/miapd-eos-sys/README.md"
    );
    std::process::exit(1);
}
