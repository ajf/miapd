//! `miapd` binary entrypoint: wires config, the DHCPv6 client, and the
//! daemon core together.

mod config;
mod daemon;
mod mac;

use crate::config::DaemonConfig;
use crate::daemon::{Daemon, RunExit};
use anyhow::Context;
use miapd_core::eos_control::EosControl;
use miapd_core::lease::LeaseRemaining;
use miapd_core::lease_store::{LeaseStore, SqliteLeaseStore};
use miapd_core::types::{Duid, Iaid, UpstreamInterface};
use miapd_dhcp::{Dhcp6Client, Dhcp6Transport, MessageFactory, UdpTransport};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{mpsc, watch};

#[cfg(feature = "sdk")]
fn build_eos_control() -> Arc<dyn EosControl> {
    let sdk = miapd_eos::SdkBackend::new("miapd");
    let eapi_transport = miapd_eos::eapi::UnixSocketTransport::new("/var/run/command-api.sock");
    Arc::new(miapd_eos::EosControlImpl::new(sdk, eapi_transport))
}

/// Off-switch/local testing mode: no EOS SDK, so config comes from
/// environment variables instead of `daemon` agent-options, mirroring
/// the same option names.
#[cfg(not(feature = "sdk"))]
fn build_eos_control() -> Arc<dyn EosControl> {
    let mock = miapd_core::eos_control::MockEosControl::new();
    for key in crate::config::OptionKey::ALL {
        let env_key = format!("MIAPD_{}", key.as_str().to_uppercase().replace('-', "_"));
        if let Ok(value) = std::env::var(&env_key) {
            mock.set_agent_option(key.as_str(), value);
        }
    }
    Arc::new(mock)
}

fn open_lease_store() -> anyhow::Result<SqliteLeaseStore> {
    // /mnt/flash is the switch's persistent, writable storage (and where
    // operators expect on-box state to live); /var on EOS is tmpfs-backed
    // and lost on reboot, which would defeat the restart-survival goal.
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
    let duid = Duid::llt(mac, SystemTime::now());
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
    // Claimed once for the process lifetime — each rebuilt daemon below
    // keeps consuming the same stream.
    let mut option_changes = eos
        .take_option_changes()
        .expect("agent-option change stream already claimed");

    let store = Arc::new(open_lease_store()?);

    // Each iteration builds a DHCPv6 client + daemon from freshly loaded
    // config and runs until shutdown or a client-affecting option change
    // (upstream interface, solicit parameters) forces a rebuild —
    // downstream-only changes re-plan inside `Daemon::run` without ever
    // getting here.
    loop {
        let config = match DaemonConfig::load(eos.as_ref()).await {
            Ok(config) => config,
            Err(e) => {
                // Publish validation errors via status_set so
                // `show daemon miapd` shows the misconfig (the status
                // persists across the ProcMgr restart this exit triggers).
                let _ = eos
                    .status_set(
                        &crate::daemon::StatusKey::LastError.key(),
                        &format!("configuration error: {e}"),
                    )
                    .await;
                return Err(e).context("loading daemon configuration");
            }
        };
        tracing::info!(?config, "loaded configuration");

        let duid = load_or_generate_duid(store.as_ref(), &config.upstream_interface).await?;
        let factory = MessageFactory {
            client_duid: duid,
            iaid: Iaid::new(1),
            prefix_hint_len: config.prefix_hint_len,
        };

        // Resume with the lease's *remaining* durations — the stored
        // wall-clock acquisition time is the anchor, since the monotonic
        // clock deadlines run on is younger than the lease after a
        // reboot. A lease whose valid lifetime fully elapsed while the
        // daemon was down is dead: withdraw it (below) and re-solicit.
        let mut lease_expired = false;
        let dhcp_client = match store.load_lease()? {
            Some(lease) => match lease.remaining_at(SystemTime::now()) {
                LeaseRemaining::Alive(remaining) => {
                    tracing::info!(prefix = %remaining.delegated_prefix,
                        "resuming persisted lease with remaining lifetimes");
                    Dhcp6Client::resume(
                        factory,
                        miapd_dhcp::BoundLease {
                            server_duid: remaining.server_duid,
                            prefix: remaining.delegated_prefix,
                            t1: remaining.t1,
                            t2: remaining.t2,
                            preferred_lifetime: remaining.preferred_lifetime,
                            valid_lifetime: remaining.valid_lifetime,
                            acquired_at: tokio::time::Instant::now(),
                        },
                    )
                }
                LeaseRemaining::Expired => {
                    tracing::info!(prefix = %lease.delegated_prefix,
                        "persisted lease expired while down; withdrawing and re-soliciting");
                    lease_expired = true;
                    Dhcp6Client::new(factory)
                }
            },
            None => Dhcp6Client::new(factory),
        };

        let transport: Arc<dyn Dhcp6Transport> = Arc::new(
            UdpTransport::bind(&config.upstream_interface)
                .context("binding DHCPv6 UDP transport")?,
        );

        let (events_tx, events_rx) = mpsc::channel(16);
        let (state_tx, state_rx) = watch::channel(dhcp_client.state.name());
        let (response_tx, response_rx) = watch::channel(None);
        let dhcp_handle =
            tokio::spawn(dhcp_client.run(transport, events_tx, state_tx, response_tx));

        let daemon = Daemon::new(config, eos.clone(), store.clone());
        // Before reconciliation: its eAPI calls can be slow at switch
        // boot, and `show daemon miapd` would show no status meanwhile.
        daemon.publish_state(*state_rx.borrow()).await;
        // Non-fatal: exiting here would put ProcMgr in a restart loop on
        // any persistent Sysdb conflict (observed on hardware), and the
        // next lease event re-applies the desired state anyway.
        match daemon.reconcile_startup().await {
            // Also heals a stale `last-error` left in Sysdb by a
            // previous instance.
            Ok(()) => {
                let _ = eos
                    .status_del(&crate::daemon::StatusKey::LastError.key())
                    .await;
            }
            Err(e) => {
                tracing::error!(error = %e, "startup reconciliation failed; continuing");
                let _ = eos
                    .status_set(
                        &crate::daemon::StatusKey::LastError.key(),
                        &format!("startup reconciliation: {e}"),
                    )
                    .await;
            }
        }
        if lease_expired && let Err(e) = daemon.on_lease_event(miapd_dhcp::LeaseEvent::Lost).await {
            tracing::error!(error = %e, "withdrawing expired lease at startup");
        }

        let exit = tokio::select! {
            exit = daemon.run(events_rx, state_rx, &mut option_changes, response_rx) => exit,
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received shutdown signal, stopping");
                dhcp_handle.abort();
                return Ok(());
            }
        };
        // Make sure the old client (and its UDP socket, bound to the old
        // upstream) is fully gone before building the next one.
        dhcp_handle.abort();
        let _ = dhcp_handle.await;
        match exit {
            RunExit::ReloadRequired => {
                tracing::info!("client-affecting option changed; rebuilding DHCPv6 client");
            }
            RunExit::EventsClosed => return Ok(()),
        }
    }
}
