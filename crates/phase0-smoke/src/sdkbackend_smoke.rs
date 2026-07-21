//! Validates `miapd_eos::SdkBackend` itself on real hardware — not just
//! the raw `miapd-eos-sys` bridge (see `main.rs`), but the
//! `tokio::task::spawn_blocking`-based async wrapper built on top of it
//! in `crates/miapd-eos/src/sdk_backend.rs`.
//!
//! Same agent-options as `phase0-smoke`: `interface` (a scratch
//! interface name — **use one that hasn't been repeatedly
//! reconfigured**, see `sdk_backend.rs`'s module doc for why) and
//! `address` (an IPv6 address to add/remove on it).

#[cfg(feature = "sdk")]
mod smoke {
    use miapd_core::types::{DownstreamInterface, InterfaceName, PrefixLen};
    use miapd_eos::SdkBackend;
    use std::time::Duration;

    pub async fn run() {
        // `SdkBackend::new` blocks (briefly) until `on_initialized`
        // fires before returning — no separate wait needed here.
        let sdk = SdkBackend::new("sdkbackendsmoke");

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
                .status_set(
                    "error",
                    "missing 'interface' or 'address' option — set both via the daemon config",
                )
                .await;
            eprintln!(
                "[sdkbackend-smoke] missing required options, see 'show daemon sdkbackendsmoke'"
            );
        } else {
            let iface = DownstreamInterface::new(InterfaceName::new(interface.clone()).unwrap());
            let addr: std::net::Ipv6Addr = address.parse().unwrap();
            let prefix_len = PrefixLen::new(64).unwrap();

            let add_result = sdk.add_address(&iface, addr, prefix_len).await;
            eprintln!("[sdkbackend-smoke] add_address -> {add_result:?}");
            let _ = sdk
                .status_set("add_address", &format!("{add_result:?}"))
                .await;

            tokio::time::sleep(Duration::from_secs(3)).await;
            let after_add = sdk.current_addresses(&iface).await;
            eprintln!("[sdkbackend-smoke] current_addresses after add -> {after_add:?}");

            let remove_result = sdk.remove_address(&iface, addr, prefix_len).await;
            eprintln!("[sdkbackend-smoke] remove_address -> {remove_result:?}");
            let _ = sdk
                .status_set("remove_address", &format!("{remove_result:?}"))
                .await;

            tokio::time::sleep(Duration::from_secs(3)).await;
            let after_del = sdk.current_addresses(&iface).await;
            eprintln!("[sdkbackend-smoke] current_addresses after del -> {after_del:?}");

            let _ = sdk
                .status_set(
                    "phase",
                    &format!("done — after_add={after_add:?} after_del={after_del:?}"),
                )
                .await;
        }

        eprintln!("[sdkbackend-smoke] smoke sequence complete, idling");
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
