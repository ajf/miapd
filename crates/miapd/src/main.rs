//! `miapd` binary entrypoint: wires config, the DHCPv6 client, and the
//! daemon core together (design brief §5, §17).

mod config;
mod daemon;
mod mac;

use crate::config::DaemonConfig;
use crate::daemon::Daemon;
use anyhow::Context;
use miapd_core::eos_control::EosControl;
use miapd_core::lease_store::{LeaseStore, SqliteLeaseStore};
use miapd_core::types::{Duid, Iaid, UpstreamInterface};
use miapd_dhcp::{Dhcp6Client, Dhcp6Transport, MessageFactory, UdpTransport};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc;

#[cfg(feature = "sdk")]
fn build_eos_control() -> Arc<dyn EosControl> {
    let sdk = miapd_eos::SdkBackend::new("miapd");
    let eapi_transport = miapd_eos::eapi::UnixSocketTransport::new("/var/run/command-api.sock");
    Arc::new(miapd_eos::EosControlImpl::new(sdk, eapi_transport))
}

/// Off-switch/local testing mode (design brief §17): no EOS SDK, so
/// config comes from environment variables instead of `daemon`
/// agent-options, mirroring the same option names from §12.
#[cfg(not(feature = "sdk"))]
fn build_eos_control() -> Arc<dyn EosControl> {
    let mock = miapd_core::eos_control::MockEosControl::new();
    for key in [
        "upstream-interface",
        "prefix-hint-length",
        "downstream",
        "max-drain-seconds",
        "rapid-commit",
    ] {
        let env_key = format!("MIAPD_{}", key.to_uppercase().replace('-', "_"));
        if let Ok(value) = std::env::var(&env_key) {
            mock.set_agent_option(key, value);
        }
    }
    Arc::new(mock)
}

fn open_lease_store() -> anyhow::Result<SqliteLeaseStore> {
    // /mnt/flash is the switch's persistent, writable storage (and where
    // operators expect on-box state to live); /var on EOS is tmpfs-backed
    // and lost on reboot, which would defeat §11's restart-survival goal.
    let path =
        std::env::var("MIAPD_DB_PATH").unwrap_or_else(|_| "/mnt/flash/miapd/miapd.db".to_string());
    if let Some(parent) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating lease store directory {parent:?}"))?;
    }
    SqliteLeaseStore::open(&path).with_context(|| format!("opening lease store at {path:?}"))
}

async fn load_or_generate_duid(
    store: &dyn LeaseStore,
    upstream: &UpstreamInterface,
) -> anyhow::Result<Duid> {
    if let Some(duid) = store.load_duid()? {
        return Ok(duid);
    }
    let mac = mac::read_mac_address(&upstream.name().kernel_name())
        .with_context(|| format!("reading MAC address for upstream interface {upstream}"))?;
    let duid = miapd_dhcp::duid::generate_llt(mac, SystemTime::now());
    store.save_duid(&duid)?;
    Ok(duid)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Default to debug: the daemon runs under EOS ProcMgr where setting
    // RUST_LOG isn't practical, and stderr lands in /var/log/agents/
    // where verbose logs are exactly what you want when looking.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();

    let eos: Arc<dyn EosControl> = build_eos_control();
    let config = DaemonConfig::load(eos.as_ref())
        .await
        .context("loading daemon configuration")?;
    tracing::info!(?config, "loaded configuration");

    let store = Arc::new(open_lease_store()?);

    let duid = load_or_generate_duid(store.as_ref(), &config.upstream_interface).await?;
    let factory = MessageFactory {
        client_duid: duid,
        iaid: Iaid::new(1),
        prefix_hint_len: config.prefix_hint_len,
    };

    let dhcp_client = match store.load_lease()? {
        Some(lease) => {
            tracing::info!(prefix = %lease.delegated_prefix, "resuming persisted lease");
            Dhcp6Client::resume(
                factory,
                miapd_dhcp::BoundLease {
                    server_duid: lease.server_duid,
                    prefix: lease.delegated_prefix,
                    t1: lease.t1,
                    t2: lease.t2,
                    preferred_lifetime: lease.preferred_lifetime,
                    valid_lifetime: lease.valid_lifetime,
                    acquired_at: tokio::time::Instant::now(),
                },
            )
        }
        None => Dhcp6Client::new(factory),
    };

    let transport: Arc<dyn Dhcp6Transport> = Arc::new(
        UdpTransport::bind(&config.upstream_interface).context("binding DHCPv6 UDP transport")?,
    );

    let (events_tx, events_rx) = mpsc::channel(16);
    let dhcp_handle = tokio::spawn(dhcp_client.run(transport, events_tx));

    let daemon = Daemon::new(config, eos, store);
    daemon
        .reconcile_startup()
        .await
        .context("startup reconciliation")?;

    tokio::select! {
        () = daemon.run(events_rx) => {}
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("received shutdown signal, stopping");
        }
    }
    dhcp_handle.abort();

    Ok(())
}
