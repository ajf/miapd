//! The daemon root: owns config, wiring, and reconciliation (design brief
//! §5, §9). Turns [`miapd_dhcp::LeaseEvent`]s into `EosControl` calls via
//! [`PrefixPlanner`], persists lease/migration state via [`LeaseStore`],
//! and drives the graceful prefix-change migration (§9).

use crate::config::DaemonConfig;
use miapd_core::config::DownstreamConfig;
use miapd_core::eos_control::EosControl;
use miapd_core::error::{EosError, PlanError, StoreError};
use miapd_core::lease::{InFlightMigration, Lease};
use miapd_core::lease_store::LeaseStore;
use miapd_core::planner::{ActualInterfaceState, DownstreamPlan, PrefixPlanner};
use miapd_core::types::{
    DelegatedPrefix, DownstreamInterface, DownstreamPrefix, Iaid, LifetimeSeconds,
    PreferredLifetime, PrefixLen, ValidLifetime,
};
use miapd_dhcp::{ClientStateName, LeaseEvent, LeaseSnapshot};
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio::sync::{mpsc, watch};

/// A single IA_PD per the design brief's current scope (§18: "current
/// scope is one upstream, one IA_PD").
const IAID: Iaid = Iaid::new(1);

const DOWNSTREAM_PREFIX_LEN: PrefixLen = PrefixLen::SLASH64;

/// The closed set of `show daemon miapd` status fields this daemon
/// publishes (design brief §12: "current state (Bound/Renewing/…),
/// delegated prefix, per-interface assigned /64 + lifetimes, last error,
/// time of last renewal").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusKey {
    /// The DHCPv6 client state machine's position.
    State,
    /// The current delegated prefix and its lifetimes.
    Prefix,
    /// When the lease was last acquired or renewed.
    LastRenewal,
    /// The most recent error (config validation or apply failure).
    LastError,
    /// One entry per configured downstream interface: its /64, the
    /// switch's address, and the advertised lifetimes.
    Downstream(DownstreamInterface),
}

impl StatusKey {
    pub fn key(&self) -> String {
        match self {
            Self::State => "state".to_string(),
            Self::Prefix => "prefix".to_string(),
            Self::LastRenewal => "last-renewal".to_string(),
            Self::LastError => "last-error".to_string(),
            Self::Downstream(interface) => format!("downstream:{interface}"),
        }
    }
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("EOS control error: {0}")]
    Eos(#[from] EosError),
    #[error("lease store error: {0}")]
    Store(#[from] StoreError),
    #[error("prefix planning error: {0}")]
    Plan(#[from] PlanError),
}

pub struct Daemon<E: EosControl + ?Sized, S: LeaseStore + ?Sized> {
    config: DaemonConfig,
    eos: Arc<E>,
    store: Arc<S>,
}

impl<E: EosControl + ?Sized, S: LeaseStore + ?Sized> Daemon<E, S> {
    pub fn new(config: DaemonConfig, eos: Arc<E>, store: Arc<S>) -> Self {
        Self { config, eos, store }
    }

    fn downstream_config_for(&self, interface: &DownstreamInterface) -> Option<&DownstreamConfig> {
        self.config
            .downstreams
            .iter()
            .find(|d| &d.interface == interface)
    }

    /// Startup reconciliation (§9): diff the persisted lease's desired
    /// state against what's actually configured, and remove anything
    /// stale on a configured interface.
    pub async fn reconcile_startup(&self) -> Result<(), DaemonError> {
        let Some(lease) = self.store.load_lease()? else {
            return Ok(());
        };

        let desired = PrefixPlanner::plan(
            &lease.delegated_prefix,
            &self.config.downstreams,
            lease.valid_lifetime,
            lease.preferred_lifetime,
        )?;

        let mut actual = Vec::with_capacity(self.config.downstreams.len());
        for cfg in &self.config.downstreams {
            let addresses = self.eos.current_addresses(&cfg.interface).await?;
            let nd_prefixes = self.eos.current_nd_prefixes(&cfg.interface).await?;
            actual.push(ActualInterfaceState {
                interface: cfg.interface.clone(),
                addresses,
                nd_prefixes,
            });
        }

        let diff = PrefixPlanner::reconcile(&desired, &actual);
        for plan in &diff.to_apply {
            self.eos
                .add_address(&plan.interface, plan.switch_address, DOWNSTREAM_PREFIX_LEN)
                .await?;
            self.eos
                .set_nd_prefix(
                    &plan.interface,
                    plan.prefix,
                    plan.valid_lifetime,
                    plan.preferred_lifetime,
                )
                .await?;
        }
        for (interface, prefix, address) in &diff.to_remove {
            self.withdraw(interface, *prefix, *address).await?;
        }

        // Resume any migration that was in flight when the daemon last
        // stopped (§11: "a restart mid-migration resumes correctly").
        for migration in self.store.load_migrations()? {
            self.drain_one(&migration).await?;
        }

        Ok(())
    }

    /// React to one DHCPv6 lease event: plan, apply to EOS, persist.
    pub async fn on_lease_event(&self, event: LeaseEvent) -> Result<(), DaemonError> {
        match event {
            LeaseEvent::Acquired(snapshot) | LeaseEvent::Renewed(snapshot) => {
                let plans = self.apply_snapshot(&snapshot).await?;
                self.store
                    .save_lease(&self.lease_from_snapshot(&snapshot))?;
                self.publish_lease_status(&snapshot, &plans).await;
                Ok(())
            }
            LeaseEvent::Changed { old, new } => {
                // §9 ordering is deliberate: install the new prefix first
                // so hosts start seeing it, *then* deprecate the old one.
                let plans = self.apply_snapshot(&new).await?;
                self.begin_migration(old, &new).await?;
                self.store.save_lease(&self.lease_from_snapshot(&new))?;
                self.publish_lease_status(&new, &plans).await;
                Ok(())
            }
            LeaseEvent::Lost => self.withdraw_everything().await,
        }
    }

    /// Publish a status field, logging rather than failing on error —
    /// status visibility must never take the daemon down.
    async fn publish(&self, key: StatusKey, value: &str) {
        if let Err(e) = self.eos.status_set(&key.key(), value).await {
            tracing::warn!(key = %key.key(), error = %e, "status_set failed");
        }
    }

    /// Remove a status field, logging rather than failing on error.
    async fn unpublish(&self, key: StatusKey) {
        if let Err(e) = self.eos.status_del(&key.key()).await {
            tracing::warn!(key = %key.key(), error = %e, "status_del failed");
        }
    }

    /// §12: publish the delegated prefix, the per-interface assignments,
    /// and the time of this acquisition/renewal.
    async fn publish_lease_status(&self, snapshot: &LeaseSnapshot, plans: &[DownstreamPlan]) {
        self.publish(
            StatusKey::Prefix,
            &format!(
                "{} (valid {}, preferred {})",
                snapshot.prefix, snapshot.valid, snapshot.preferred
            ),
        )
        .await;
        self.publish(
            StatusKey::LastRenewal,
            &humantime::format_rfc3339_seconds(SystemTime::now()).to_string(),
        )
        .await;
        for plan in plans {
            self.publish(
                StatusKey::Downstream(plan.interface.clone()),
                &format!(
                    "{} addr {} (valid {}, preferred {})",
                    plan.prefix, plan.switch_address, plan.valid_lifetime, plan.preferred_lifetime
                ),
            )
            .await;
        }
    }

    fn lease_from_snapshot(&self, snapshot: &LeaseSnapshot) -> Lease {
        Lease {
            server_duid: snapshot.server_duid.clone(),
            iaid: IAID,
            delegated_prefix: snapshot.prefix,
            t1: snapshot.t1,
            t2: snapshot.t2,
            preferred_lifetime: snapshot.preferred,
            valid_lifetime: snapshot.valid,
            acquired_at: SystemTime::now(),
        }
    }

    async fn apply_snapshot(
        &self,
        snapshot: &LeaseSnapshot,
    ) -> Result<Vec<DownstreamPlan>, DaemonError> {
        let plans = PrefixPlanner::plan(
            &snapshot.prefix,
            &self.config.downstreams,
            snapshot.valid,
            snapshot.preferred,
        )?;
        for plan in &plans {
            self.eos
                .add_address(&plan.interface, plan.switch_address, DOWNSTREAM_PREFIX_LEN)
                .await?;
            self.eos
                .set_nd_prefix(
                    &plan.interface,
                    plan.prefix,
                    plan.valid_lifetime,
                    plan.preferred_lifetime,
                )
                .await?;
        }
        Ok(plans)
    }

    /// Prefix-change migration (§9): deprecate the old prefix on every
    /// downstream interface (low preferred lifetime, capped valid
    /// lifetime) and persist the drain deadline so a restart resumes it.
    async fn begin_migration(
        &self,
        old: DelegatedPrefix,
        new: &LeaseSnapshot,
    ) -> Result<(), DaemonError> {
        // Lifetimes passed here are placeholders — `begin_migration` only
        // needs `PrefixPlanner` to compute each interface's old /64, not
        // to reuse the old (now-stale) lifetimes.
        let zero = ValidLifetime(LifetimeSeconds::Finite(0));
        let placeholder_preferred = PreferredLifetime(LifetimeSeconds::Finite(0));
        let old_plans =
            PrefixPlanner::plan(&old, &self.config.downstreams, zero, placeholder_preferred)?;
        let new_plans = PrefixPlanner::plan(
            &new.prefix,
            &self.config.downstreams,
            zero,
            placeholder_preferred,
        )?;

        let deprecated_valid = ValidLifetime(LifetimeSeconds::Finite(
            self.config.max_drain.as_duration().as_secs() as u32,
        ));
        let deprecated_preferred = PreferredLifetime(LifetimeSeconds::Finite(0));
        let deadline = SystemTime::now() + self.config.max_drain.as_duration();

        for old_plan in &old_plans {
            // Don't touch a "prefix change" that isn't actually a change
            // for this interface (e.g. an interface whose offset happens
            // to land in a part of the delegation that didn't move).
            let unchanged = new_plans.iter().any(|new_plan| {
                new_plan.interface == old_plan.interface && new_plan.prefix == old_plan.prefix
            });
            if unchanged {
                continue;
            }
            let plan = old_plan;
            self.eos
                .set_nd_prefix(
                    &plan.interface,
                    plan.prefix,
                    deprecated_valid,
                    deprecated_preferred,
                )
                .await?;
            self.store.save_migration(&InFlightMigration {
                interface: plan.interface.clone(),
                old_prefix: plan.prefix,
                deprecate_deadline: deadline,
            })?;
        }
        Ok(())
    }

    /// Withdraw any in-flight migration whose drain deadline has passed.
    pub async fn drain_migrations(&self) -> Result<(), DaemonError> {
        for migration in self.store.load_migrations()? {
            if migration.deprecate_deadline <= SystemTime::now() {
                self.drain_one(&migration).await?;
            }
        }
        Ok(())
    }

    async fn drain_one(&self, migration: &InFlightMigration) -> Result<(), DaemonError> {
        let address = self
            .downstream_config_for(&migration.interface)
            .map(|cfg| migration.old_prefix.host_address(cfg.host_offset));
        self.eos
            .remove_nd_prefix(&migration.interface, migration.old_prefix)
            .await?;
        if let Some(address) = address {
            self.eos
                .remove_address(&migration.interface, address, DOWNSTREAM_PREFIX_LEN)
                .await?;
        }
        self.store
            .clear_migration(&migration.interface, &migration.old_prefix)?;
        Ok(())
    }

    async fn withdraw(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        address: Option<Ipv6Addr>,
    ) -> Result<(), DaemonError> {
        self.eos.remove_nd_prefix(interface, prefix).await?;
        if let Some(address) = address {
            self.eos
                .remove_address(interface, address, DOWNSTREAM_PREFIX_LEN)
                .await?;
        }
        Ok(())
    }

    /// The delegation is gone entirely (§8: 0-lifetime withdrawal, or the
    /// client falling back to Soliciting with nothing bound): tear down
    /// every configured downstream interface and forget the lease.
    async fn withdraw_everything(&self) -> Result<(), DaemonError> {
        let Some(lease) = self.store.load_lease()? else {
            return Ok(());
        };
        let plans = PrefixPlanner::plan(
            &lease.delegated_prefix,
            &self.config.downstreams,
            lease.valid_lifetime,
            lease.preferred_lifetime,
        )?;
        for plan in &plans {
            self.withdraw(&plan.interface, plan.prefix, Some(plan.switch_address))
                .await?;
        }
        self.store.clear_lease()?;
        self.publish(StatusKey::Prefix, "none (lease lost)").await;
        for plan in &plans {
            self.unpublish(StatusKey::Downstream(plan.interface.clone()))
                .await;
        }
        Ok(())
    }

    /// Run forever: apply DHCP lease events as they arrive, publish the
    /// client's state transitions, and periodically check for migrations
    /// whose drain deadline has elapsed. Returns when `dhcp_events`
    /// closes (used in tests; the real daemon's channel never closes).
    pub async fn run(
        self,
        mut dhcp_events: mpsc::Receiver<LeaseEvent>,
        mut state_rx: watch::Receiver<ClientStateName>,
    ) {
        let mut drain_ticker = tokio::time::interval(Duration::from_secs(30));
        let initial_state = *state_rx.borrow_and_update();
        self.publish(StatusKey::State, &initial_state.to_string())
            .await;
        let mut state_alive = true;
        loop {
            tokio::select! {
                event = dhcp_events.recv() => {
                    match event {
                        Some(event) => {
                            if let Err(e) = self.on_lease_event(event).await {
                                tracing::error!(error = %e, "applying DHCPv6 lease event");
                                self.publish(StatusKey::LastError, &e.to_string()).await;
                            }
                        }
                        None => return,
                    }
                }
                changed = state_rx.changed(), if state_alive => {
                    match changed {
                        Ok(()) => {
                            let state = *state_rx.borrow_and_update();
                            self.publish(StatusKey::State, &state.to_string()).await;
                        }
                        // The client task is gone (shutdown); stop
                        // selecting on this branch rather than spinning.
                        Err(_) => state_alive = false,
                    }
                }
                _ = drain_ticker.tick() => {
                    if let Err(e) = self.drain_migrations().await {
                        tracing::error!(error = %e, "draining in-flight migrations");
                        self.publish(StatusKey::LastError, &e.to_string()).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MaxDrainSeconds;
    use miapd_core::eos_control::{EosOp, MockEosControl};
    use miapd_core::lease_store::MockLeaseStore;
    use miapd_core::types::{HostOffset, InterfaceName, PrefixHintLen, PrefixOffset};

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    fn test_config(max_drain_secs: u32) -> DaemonConfig {
        DaemonConfig {
            upstream_interface: miapd_core::types::UpstreamInterface::new(
                InterfaceName::new("Ethernet49").unwrap(),
            ),
            prefix_hint_len: PrefixHintLen::new(56).unwrap(),
            downstreams: vec![DownstreamConfig {
                interface: iface("Ethernet1"),
                prefix_offset: PrefixOffset::new(0),
                host_offset: HostOffset::new(1),
            }],
            max_drain: MaxDrainSeconds::new(max_drain_secs),
            rapid_commit: false,
        }
    }

    fn snapshot(prefix: &str, valid_secs: u32) -> LeaseSnapshot {
        LeaseSnapshot {
            prefix: DelegatedPrefix::new(prefix.parse().unwrap()),
            server_duid: miapd_core::types::Duid::new(vec![9, 9, 9]),
            t1: miapd_core::lease::LeaseTimer::Seconds(900),
            t2: miapd_core::lease::LeaseTimer::Seconds(1440),
            preferred: PreferredLifetime(LifetimeSeconds::Finite(1800)),
            valid: ValidLifetime(LifetimeSeconds::Finite(valid_secs)),
        }
    }

    fn daemon(config: DaemonConfig) -> Daemon<MockEosControl, MockLeaseStore> {
        Daemon::new(
            config,
            Arc::new(MockEosControl::new()),
            Arc::new(MockLeaseStore::default()),
        )
    }

    /// Just the switch-config operations, with status publications
    /// filtered out — for tests asserting apply/withdraw ordering.
    fn config_ops(ops: Vec<EosOp>) -> Vec<EosOp> {
        ops.into_iter()
            .filter(|op| !matches!(op, EosOp::StatusSet { .. } | EosOp::StatusDel { .. }))
            .collect()
    }

    /// The (key, value) pairs published via status_set, in order.
    fn status_sets(ops: Vec<EosOp>) -> Vec<(String, String)> {
        ops.into_iter()
            .filter_map(|op| match op {
                EosOp::StatusSet { key, value } => Some((key, value)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn acquired_applies_desired_state_and_persists_lease() {
        let d = daemon(test_config(3600));
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        let ops = config_ops(d.eos.ops());
        assert!(matches!(ops[0], EosOp::AddAddress { .. }));
        assert!(matches!(ops[1], EosOp::SetNdPrefix { .. }));

        let lease = d.store.load_lease().unwrap().unwrap();
        assert_eq!(
            lease.delegated_prefix.net(),
            "2001:db8:abcd::/56".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn acquired_publishes_prefix_downstreams_and_renewal_time() {
        let d = daemon(test_config(3600));
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        let statuses = status_sets(d.eos.ops());
        let get = |key: &str| {
            statuses
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("status key {key:?} not published"))
        };

        assert_eq!(
            get("prefix"),
            "2001:db8:abcd::/56 (valid 3600s, preferred 1800s)"
        );
        assert_eq!(
            get("downstream:Ethernet1"),
            "2001:db8:abcd::/64 addr 2001:db8:abcd::1 (valid 3600s, preferred 1800s)"
        );
        assert!(!get("last-renewal").is_empty());
    }

    #[tokio::test]
    async fn changed_applies_new_prefix_before_deprecating_old() {
        let d = daemon(test_config(1800));
        // Establish the old lease first, as a real restart-free run would.
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        d.on_lease_event(LeaseEvent::Changed {
            old: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
            new: snapshot("2001:db8:beef::/56", 3600),
        })
        .await
        .unwrap();

        let ops = config_ops(d.eos.ops());
        // The first two ops are from the initial Acquired; migration ops
        // follow, in §9's order: install the new prefix first (hosts
        // start migrating), then deprecate the old.
        let migration_ops = &ops[2..];
        match &migration_ops[0] {
            EosOp::AddAddress { address, .. } => {
                assert_eq!(*address, "2001:db8:beef::1".parse::<Ipv6Addr>().unwrap());
            }
            other => panic!("expected the new address to be installed first, got {other:?}"),
        }
        match &migration_ops[1] {
            EosOp::SetNdPrefix { prefix, .. } => {
                assert_eq!(prefix.net(), "2001:db8:beef::/64".parse().unwrap());
            }
            other => panic!("expected the new nd prefix second, got {other:?}"),
        }
        match &migration_ops[2] {
            EosOp::SetNdPrefix {
                prefix,
                valid,
                preferred,
                ..
            } => {
                assert_eq!(prefix.net(), "2001:db8:abcd::/64".parse().unwrap());
                assert_eq!(preferred.0, LifetimeSeconds::Finite(0));
                assert_eq!(valid.0, LifetimeSeconds::Finite(1800));
            }
            other => panic!("expected the old prefix deprecated last, got {other:?}"),
        }

        let migrations = d.store.load_migrations().unwrap();
        assert_eq!(migrations.len(), 1);
        assert_eq!(
            migrations[0].old_prefix.net(),
            "2001:db8:abcd::/64".parse().unwrap()
        );

        let lease = d.store.load_lease().unwrap().unwrap();
        assert_eq!(
            lease.delegated_prefix.net(),
            "2001:db8:beef::/56".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn drain_migrations_withdraws_past_deadline_and_clears_it() {
        let d = daemon(test_config(1800));
        let old_prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        d.store
            .save_migration(&InFlightMigration {
                interface: iface("Ethernet1"),
                old_prefix,
                deprecate_deadline: SystemTime::now() - Duration::from_secs(1),
            })
            .unwrap();

        d.drain_migrations().await.unwrap();

        let ops = d.eos.ops();
        assert!(matches!(ops[0], EosOp::RemoveNdPrefix { .. }));
        assert!(matches!(ops[1], EosOp::RemoveAddress { .. }));
        assert!(d.store.load_migrations().unwrap().is_empty());
    }

    #[tokio::test]
    async fn drain_migrations_leaves_future_deadlines_alone() {
        let d = daemon(test_config(1800));
        let old_prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        d.store
            .save_migration(&InFlightMigration {
                interface: iface("Ethernet1"),
                old_prefix,
                deprecate_deadline: SystemTime::now() + Duration::from_secs(3600),
            })
            .unwrap();

        d.drain_migrations().await.unwrap();

        assert!(d.eos.ops().is_empty());
        assert_eq!(d.store.load_migrations().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reconcile_startup_removes_stale_prefix_and_applies_desired() {
        let d = daemon(test_config(1800));
        let lease = Lease {
            server_duid: miapd_core::types::Duid::new(vec![9, 9, 9]),
            iaid: Iaid::new(1),
            delegated_prefix: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
            t1: miapd_core::lease::LeaseTimer::Seconds(900),
            t2: miapd_core::lease::LeaseTimer::Seconds(1440),
            preferred_lifetime: PreferredLifetime(LifetimeSeconds::Finite(1800)),
            valid_lifetime: ValidLifetime(LifetimeSeconds::Finite(3600)),
            acquired_at: SystemTime::now(),
        };
        d.store.save_lease(&lease).unwrap();

        // Seed a stale nd-prefix/address left over from a previous run.
        let stale_prefix = DownstreamPrefix::new("2001:db8:dead::/64".parse().unwrap()).unwrap();
        let stale_addr: Ipv6Addr = "2001:db8:dead::1".parse().unwrap();
        d.eos
            .seed_address(iface("Ethernet1"), stale_addr, DOWNSTREAM_PREFIX_LEN);
        d.eos.seed_nd_prefix(
            iface("Ethernet1"),
            stale_prefix,
            ValidLifetime(LifetimeSeconds::Finite(3600)),
            PreferredLifetime(LifetimeSeconds::Finite(1800)),
        );

        d.reconcile_startup().await.unwrap();

        let ops = d.eos.ops();
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::AddAddress { address, .. } if *address == "2001:db8:abcd::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(ops.iter().any(
            |op| matches!(op, EosOp::RemoveNdPrefix { prefix, .. } if *prefix == stale_prefix)
        ));
        assert!(ops.iter().any(
            |op| matches!(op, EosOp::RemoveAddress { address, .. } if *address == stale_addr)
        ));
    }

    #[tokio::test]
    async fn lost_withdraws_everything_and_clears_lease() {
        let d = daemon(test_config(1800));
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        d.on_lease_event(LeaseEvent::Lost).await.unwrap();

        let ops = config_ops(d.eos.ops());
        assert!(matches!(
            ops.last().unwrap(),
            EosOp::RemoveAddress { .. } | EosOp::RemoveNdPrefix { .. }
        ));
        assert!(d.store.load_lease().unwrap().is_none());
    }

    #[tokio::test]
    async fn lost_publishes_no_prefix_and_removes_downstream_keys() {
        let d = daemon(test_config(1800));
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        d.on_lease_event(LeaseEvent::Lost).await.unwrap();

        let statuses = status_sets(d.eos.ops());
        let prefix_values: Vec<&str> = statuses
            .iter()
            .filter(|(k, _)| k == "prefix")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            prefix_values.last().copied(),
            Some("none (lease lost)"),
            "prefix status must reflect the lost lease"
        );

        let deleted: Vec<String> = d
            .eos
            .ops()
            .into_iter()
            .filter_map(|op| match op {
                EosOp::StatusDel { key } => Some(key),
                _ => None,
            })
            .collect();
        assert_eq!(deleted, vec!["downstream:Ethernet1".to_string()]);
    }
}
