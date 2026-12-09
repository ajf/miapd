//! The daemon root: owns config, wiring, and reconciliation. Turns
//! [`miapd_dhcp::LeaseEvent`]s into `EosControl` calls via
//! [`PrefixPlanner`], persists lease/migration state via [`LeaseStore`],
//! and drives the graceful prefix-change migration.

use crate::config::DaemonConfig;
use miapd_core::config::DownstreamConfig;
use miapd_core::eos_control::{AgentOptionChange, EosControl};
use miapd_core::error::{EosError, PlanError, StoreError};
use miapd_core::lease::{AppliedDownstream, InFlightMigration, Lease};
use miapd_core::lease_store::LeaseStore;
use miapd_core::planner::{ActualInterfaceState, DownstreamPlan, PrefixPlanner};
use miapd_core::types::{
    DelegatedPrefix, DownstreamInterface, DownstreamPrefix, Iaid, LifetimeSeconds,
    PreferredLifetime, PrefixLen, ValidLifetime,
};
use miapd_dhcp::{ClientStateName, LeaseEvent, LeaseSnapshot, ServerResponse};
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio::sync::{mpsc, watch};

/// A single IA_PD — current scope is one upstream, one delegation.
const IAID: Iaid = Iaid::new(1);

const DOWNSTREAM_PREFIX_LEN: PrefixLen = PrefixLen::SLASH64;

/// How long to let a burst of agent-option change events settle before
/// reloading config once — EOS fires `on_agent_option` per option, so an
/// operator pasting a config block produces several in quick succession.
const OPTION_SETTLE: Duration = Duration::from_millis(500);

/// Why [`Daemon::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunExit {
    /// The DHCP event channel closed (the client task is gone —
    /// shutdown, or end of a test).
    EventsClosed,
    /// A client-affecting agent-option changed: the caller must rebuild
    /// the DHCPv6 client and a fresh `Daemon` from reloaded config.
    ReloadRequired,
}

/// The outcome of one runtime agent-option reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadOutcome {
    /// Config unchanged, or invalid and rejected — nothing to do.
    Unchanged,
    /// Downstream/drain changes were applied in place.
    Replanned,
    /// The upstream interface or solicit parameters changed (see
    /// [`RunExit::ReloadRequired`]).
    ClientRestartRequired,
}

/// The closed set of `show daemon miapd` status fields this daemon
/// publishes: current state, delegated prefix, per-interface assigned
/// /64 + lifetimes, last error, time of last renewal.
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
    /// What the upstream server said in its most recent Advertise/Reply.
    LastServerResponse,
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
            Self::LastServerResponse => "last-server-response".to_string(),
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

    /// Startup reconciliation: diff the persisted lease's desired
    /// state against what's actually configured, remove anything stale
    /// on a configured interface, and withdraw ledger entries orphaned
    /// on interfaces that left the downstream set while the daemon was
    /// down.
    pub async fn reconcile_startup(&self) -> Result<(), DaemonError> {
        // Orphan sweep first: an orphaned address may be the same /64
        // the desired state wants elsewhere, and EOS rejects the overlap.
        self.withdraw_orphaned_applied().await?;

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
        // Remove stale state before installing: a stale address may be
        // the same /64 the desired state wants on a different interface
        // (e.g. after a crash mid-move), and EOS rejects overlapping
        // addresses across interfaces (eos::address_overlap_error).
        for (interface, prefix, address) in &diff.to_remove {
            self.withdraw(interface, *prefix, *address).await?;
        }
        for plan in &diff.to_apply {
            self.install_plan(plan).await?;
        }
        // Sysdb status doesn't survive a reboot, and a resumed lease
        // emits no lease event until its first renewal.
        self.publish_lease_fields(
            &lease.delegated_prefix,
            lease.valid_lifetime,
            lease.preferred_lifetime,
            lease.acquired_at,
            &desired,
        )
        .await;

        // Resume any migration that was in flight when the daemon last
        // stopped — a restart mid-migration resumes deterministically.
        for migration in self.store.load_migrations()? {
            self.drain_one(&migration).await?;
        }

        Ok(())
    }

    /// Withdraw ledger entries whose interface is no longer a configured
    /// downstream — config changed while the daemon was down, or a
    /// re-plan aborted mid-way. Removals are best-effort (the interface
    /// may have been deleted outright); the entry is cleared regardless
    /// so a permanent failure can't wedge every future startup.
    async fn withdraw_orphaned_applied(&self) -> Result<(), DaemonError> {
        for entry in self.store.load_applied()? {
            if self.downstream_config_for(&entry.interface).is_some() {
                continue;
            }
            tracing::info!(interface = %entry.interface, prefix = %entry.prefix,
                "withdrawing config orphaned on de-configured interface");
            if let Err(e) = self
                .withdraw(&entry.interface, entry.prefix, Some(entry.switch_address))
                .await
            {
                tracing::warn!(interface = %entry.interface, error = %e,
                    "orphan withdrawal failed");
            }
            self.store.clear_applied(&entry.interface, &entry.prefix)?;
            self.unpublish(StatusKey::Downstream(entry.interface.clone()))
                .await;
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
                // Ordering is deliberate: install the new prefix first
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

    /// Publish the DHCPv6 client's state.
    pub async fn publish_state(&self, state: ClientStateName) {
        self.publish(StatusKey::State, &state.to_string()).await;
    }

    /// Publish the delegated prefix, the per-interface assignments,
    /// and the time of this acquisition/renewal.
    async fn publish_lease_status(&self, snapshot: &LeaseSnapshot, plans: &[DownstreamPlan]) {
        self.publish_lease_fields(
            &snapshot.prefix,
            snapshot.valid,
            snapshot.preferred,
            SystemTime::now(),
            plans,
        )
        .await;
    }

    async fn publish_lease_fields(
        &self,
        prefix: &DelegatedPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
        renewed_at: SystemTime,
        plans: &[DownstreamPlan],
    ) {
        self.publish(
            StatusKey::Prefix,
            &format!("{prefix} (valid {valid}, preferred {preferred})"),
        )
        .await;
        self.publish(
            StatusKey::LastRenewal,
            &humantime::format_rfc3339_seconds(renewed_at).to_string(),
        )
        .await;
        self.publish_downstream_plans(plans).await;
    }

    async fn publish_downstream_plans(&self, plans: &[DownstreamPlan]) {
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

    /// Install one planned downstream: the switch address, then the RA
    /// prefix. Both are written as CLI-source config via eAPI —
    /// SDK-written addresses silently lose source arbitration on any
    /// interface carrying CLI IPv6 config (observed live).
    async fn install_plan(&self, plan: &DownstreamPlan) -> Result<(), DaemonError> {
        // Ledger first, so a crash mid-install still leaves the record —
        // it errs on the side of "installed" (withdrawing something never
        // installed is a harmless no-op; the reverse orphans config).
        self.store.record_applied(&AppliedDownstream {
            interface: plan.interface.clone(),
            prefix: plan.prefix,
            switch_address: plan.switch_address,
        })?;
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
        Ok(())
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
            self.install_plan(plan).await?;
        }
        Ok(plans)
    }

    /// Prefix-change migration: deprecate the old prefix on every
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
                switch_address: Some(plan.switch_address),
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

    /// Withdraw one drained migration. Removals are best-effort — the
    /// interface may have been deleted by the operator since the drain
    /// began, and a permanently-failing migration must never wedge the
    /// daemon (a persisted one crashing startup put ProcMgr in a
    /// restart loop on hardware) — so failures are logged and the
    /// record is cleared regardless.
    async fn drain_one(&self, migration: &InFlightMigration) -> Result<(), DaemonError> {
        // Prefer the address captured at migration start — the interface
        // may have left the config since (runtime downstream removal),
        // and its host offset may have changed. The config fallback only
        // serves records persisted before `switch_address` existed.
        let address = migration.switch_address.or_else(|| {
            self.downstream_config_for(&migration.interface)
                .map(|cfg| migration.old_prefix.host_address(cfg.host_offset))
        });
        if let Err(e) = self
            .eos
            .remove_nd_prefix(&migration.interface, migration.old_prefix)
            .await
        {
            tracing::warn!(interface = %migration.interface, prefix = %migration.old_prefix,
                error = %e, "drain: removing nd prefix failed");
        }
        if let Some(address) = address
            && let Err(e) = self
                .eos
                .remove_address(&migration.interface, address, DOWNSTREAM_PREFIX_LEN)
                .await
        {
            tracing::warn!(interface = %migration.interface, %address,
                error = %e, "drain: removing address failed");
        }
        self.store
            .clear_migration(&migration.interface, &migration.old_prefix)?;
        // No-op for a same-interface prefix migration (the ledger already
        // points at the new prefix); clears the entry when the interface
        // itself left the downstream set.
        self.store
            .clear_applied(&migration.interface, &migration.old_prefix)?;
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

    /// The delegation is gone entirely (0-lifetime withdrawal, or the
    /// client falling back to Soliciting with nothing bound): tear down
    /// every configured downstream interface and forget the lease. The
    /// ledger is the authority on what's installed — it also covers
    /// entries a mid-flight re-plan left behind — with the plan-derived
    /// set kept as a fallback for pre-ledger databases.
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
            self.store.clear_applied(&plan.interface, &plan.prefix)?;
        }
        for entry in self.store.load_applied()? {
            if let Err(e) = self
                .withdraw(&entry.interface, entry.prefix, Some(entry.switch_address))
                .await
            {
                tracing::warn!(interface = %entry.interface, error = %e,
                    "withdrawing leftover ledger entry failed");
            }
            self.store.clear_applied(&entry.interface, &entry.prefix)?;
            self.unpublish(StatusKey::Downstream(entry.interface.clone()))
                .await;
        }
        self.store.clear_lease()?;
        self.publish(StatusKey::Prefix, "none (lease lost)").await;
        for plan in &plans {
            self.unpublish(StatusKey::Downstream(plan.interface.clone()))
                .await;
        }
        Ok(())
    }

    /// Re-read and re-validate all agent-options after a change
    /// notification. Invalid config is rejected (published as
    /// `last-error`, old config keeps running); downstream/drain changes
    /// re-plan in place; client-affecting changes are reported for the
    /// caller to rebuild around.
    async fn reload_config(&mut self) -> ReloadOutcome {
        let new_config = match DaemonConfig::load(self.eos.as_ref()).await {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!(error = %e, "rejecting invalid runtime configuration change");
                self.publish(StatusKey::LastError, &format!("configuration error: {e}"))
                    .await;
                return ReloadOutcome::Unchanged;
            }
        };
        if new_config == self.config {
            return ReloadOutcome::Unchanged;
        }
        let restart = self.config.requires_client_restart(&new_config);
        tracing::info!(
            ?new_config,
            restart,
            "applying runtime configuration change"
        );
        // Re-plan downstreams even when a client rebuild follows, so
        // interfaces removed from config still get their drain started.
        match self.replan_downstreams(new_config).await {
            Ok(()) => self.unpublish(StatusKey::LastError).await,
            Err(e) => {
                tracing::error!(error = %e, "re-planning downstreams after config change");
                self.publish(StatusKey::LastError, &e.to_string()).await;
            }
        }
        if restart {
            ReloadOutcome::ClientRestartRequired
        } else {
            ReloadOutcome::Replanned
        }
    }

    /// Runtime downstream re-plan: install newly configured downstreams
    /// from the current lease, and drain removed ones through the
    /// migration machinery (deprecate now, withdraw after the drain
    /// window).
    async fn replan_downstreams(&mut self, new_config: DaemonConfig) -> Result<(), DaemonError> {
        let old_config = std::mem::replace(&mut self.config, new_config);
        let Some(lease) = self.store.load_lease()? else {
            // Nothing installed yet — the next Acquired applies the new
            // downstream set.
            return Ok(());
        };

        let old_plans = PrefixPlanner::plan(
            &lease.delegated_prefix,
            &old_config.downstreams,
            lease.valid_lifetime,
            lease.preferred_lifetime,
        )?;
        let new_plans = PrefixPlanner::plan(
            &lease.delegated_prefix,
            &self.config.downstreams,
            lease.valid_lifetime,
            lease.preferred_lifetime,
        )?;

        // A downstream that *moved* to a different interface (same /64 or
        // same switch address, new home) must be withdrawn from the old
        // interface before the install below — EOS rejects the same
        // address on two interfaces (eos::address_overlap_error, observed
        // on hardware). These get no drain window for the same reason.
        let mut moved = Vec::new();
        for old_plan in &old_plans {
            let moved_elsewhere = new_plans.iter().any(|new_plan| {
                new_plan.interface != old_plan.interface
                    && (new_plan.prefix == old_plan.prefix
                        || new_plan.switch_address == old_plan.switch_address)
            });
            if moved_elsewhere {
                self.withdraw(
                    &old_plan.interface,
                    old_plan.prefix,
                    Some(old_plan.switch_address),
                )
                .await?;
                self.store
                    .clear_applied(&old_plan.interface, &old_plan.prefix)?;
                moved.push(old_plan.clone());
            }
        }

        // Install-first ordering for everything else: additions before
        // removals.
        for plan in &new_plans {
            self.install_plan(plan).await?;
        }

        let deprecated_valid = ValidLifetime(LifetimeSeconds::Finite(
            self.config.max_drain.as_duration().as_secs() as u32,
        ));
        let deprecated_preferred = PreferredLifetime(LifetimeSeconds::Finite(0));
        let deadline = SystemTime::now() + self.config.max_drain.as_duration();
        for old_plan in &old_plans {
            if moved.contains(old_plan) {
                continue;
            }
            let keeps_prefix = new_plans.iter().any(|new_plan| {
                new_plan.interface == old_plan.interface && new_plan.prefix == old_plan.prefix
            });
            if keeps_prefix {
                // Same /64 still wanted; only the switch's own address
                // may have moved (host-offset change) — drop the old one.
                let keeps_address = new_plans.iter().any(|new_plan| {
                    new_plan.interface == old_plan.interface
                        && new_plan.switch_address == old_plan.switch_address
                });
                if !keeps_address {
                    self.eos
                        .remove_address(
                            &old_plan.interface,
                            old_plan.switch_address,
                            DOWNSTREAM_PREFIX_LEN,
                        )
                        .await?;
                }
                continue;
            }
            self.eos
                .set_nd_prefix(
                    &old_plan.interface,
                    old_plan.prefix,
                    deprecated_valid,
                    deprecated_preferred,
                )
                .await?;
            self.store.save_migration(&InFlightMigration {
                interface: old_plan.interface.clone(),
                old_prefix: old_plan.prefix,
                switch_address: Some(old_plan.switch_address),
                deprecate_deadline: deadline,
            })?;
        }

        for old_plan in &old_plans {
            let interface_still_configured = new_plans
                .iter()
                .any(|new_plan| new_plan.interface == old_plan.interface);
            if !interface_still_configured {
                self.unpublish(StatusKey::Downstream(old_plan.interface.clone()))
                    .await;
            }
        }
        self.publish_downstream_plans(&new_plans).await;
        Ok(())
    }

    /// Run forever: apply DHCP lease events as they arrive, publish the
    /// client's state transitions, reload config on agent-option
    /// changes, and periodically check for migrations whose drain
    /// deadline has elapsed. Returns when `dhcp_events` closes or a
    /// client-affecting option changes (see [`RunExit`]).
    pub async fn run(
        mut self,
        mut dhcp_events: mpsc::Receiver<LeaseEvent>,
        mut state_rx: watch::Receiver<ClientStateName>,
        option_changes: &mut mpsc::UnboundedReceiver<AgentOptionChange>,
        mut response_rx: watch::Receiver<Option<ServerResponse>>,
    ) -> RunExit {
        let mut drain_ticker = tokio::time::interval(Duration::from_secs(30));
        let initial_state = *state_rx.borrow_and_update();
        self.publish_state(initial_state).await;
        let mut state_alive = true;
        let mut options_alive = true;
        let mut responses_alive = true;
        loop {
            tokio::select! {
                event = dhcp_events.recv() => {
                    match event {
                        Some(event) => {
                            match self.on_lease_event(event).await {
                                // Deleting unconditionally (not only when
                                // this process published an error) also
                                // heals stale `last-error` values left in
                                // Sysdb by previous instances.
                                Ok(()) => self.unpublish(StatusKey::LastError).await,
                                Err(e) => {
                                    tracing::error!(error = %e, "applying DHCPv6 lease event");
                                    self.publish(StatusKey::LastError, &e.to_string()).await;
                                }
                            }
                        }
                        None => return RunExit::EventsClosed,
                    }
                }
                change = option_changes.recv(), if options_alive => {
                    match change {
                        Some(change) => {
                            tracing::info!(key = %change.key, value = ?change.value, "agent-option changed");
                            // EOS fires one event per option, so a pasted
                            // config block arrives as a burst — let it
                            // settle, then coalesce into a single reload.
                            tokio::time::sleep(OPTION_SETTLE).await;
                            while option_changes.try_recv().is_ok() {}
                            if self.reload_config().await == ReloadOutcome::ClientRestartRequired {
                                return RunExit::ReloadRequired;
                            }
                        }
                        None => options_alive = false,
                    }
                }
                changed = state_rx.changed(), if state_alive => {
                    match changed {
                        Ok(()) => {
                            let state = *state_rx.borrow_and_update();
                            self.publish_state(state).await;
                        }
                        // The client task is gone (shutdown); stop
                        // selecting on this branch rather than spinning.
                        Err(_) => state_alive = false,
                    }
                }
                changed = response_rx.changed(), if responses_alive => {
                    match changed {
                        Ok(()) => {
                            let text = response_rx
                                .borrow_and_update()
                                .as_ref()
                                .map(ServerResponse::to_string);
                            if let Some(text) = text {
                                let stamp = humantime::format_rfc3339_seconds(SystemTime::now());
                                self.publish(
                                    StatusKey::LastServerResponse,
                                    &format!("{text} at {stamp}"),
                                )
                                .await;
                            }
                        }
                        Err(_) => responses_alive = false,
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
        // follow, in migration order: install the new prefix first (hosts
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
                // Legacy record shape: no captured address, so the drain
                // must fall back to computing it from config.
                switch_address: None,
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
                switch_address: Some("2001:db8:abcd::1".parse().unwrap()),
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
    async fn reconcile_startup_publishes_resumed_lease_status() {
        let d = daemon(test_config(1800));
        let acquired_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_778_213);
        d.store
            .save_lease(&Lease {
                server_duid: miapd_core::types::Duid::new(vec![9, 9, 9]),
                iaid: Iaid::new(1),
                delegated_prefix: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
                t1: miapd_core::lease::LeaseTimer::Seconds(900),
                t2: miapd_core::lease::LeaseTimer::Seconds(1440),
                preferred_lifetime: PreferredLifetime(LifetimeSeconds::Finite(1800)),
                valid_lifetime: ValidLifetime(LifetimeSeconds::Finite(3600)),
                acquired_at,
            })
            .unwrap();

        d.reconcile_startup().await.unwrap();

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
        // The lease's own acquisition time, not the restart's.
        assert_eq!(get("last-renewal"), "2026-12-09T01:03:33Z");
    }

    #[tokio::test]
    async fn reconcile_startup_without_lease_publishes_nothing() {
        let d = daemon(test_config(1800));
        d.reconcile_startup().await.unwrap();
        assert!(status_sets(d.eos.ops()).is_empty());
    }

    #[tokio::test]
    async fn install_records_applied_ledger() {
        let d = daemon(test_config(3600));
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();

        let applied = d.store.load_applied().unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].interface, iface("Ethernet1"));
        assert_eq!(
            applied[0].prefix,
            DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap()
        );
        assert_eq!(
            applied[0].switch_address,
            "2001:db8:abcd::1".parse::<Ipv6Addr>().unwrap()
        );
    }

    /// The orphan case observed on hardware: a downstream left the config
    /// while the daemon was down, stranding its agent config in Sysdb —
    /// which then blocks installing the same /64 anywhere else (EOS
    /// address overlap). Startup must withdraw it via the ledger.
    #[tokio::test]
    async fn startup_withdraws_config_orphaned_on_deconfigured_interface() {
        let d = daemon(test_config(3600));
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
        // The ledger says Ethernet9 (not in config) holds the same /64
        // the config now wants on Ethernet1.
        let orphan_prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let orphan_addr: Ipv6Addr = "2001:db8:abcd::1".parse().unwrap();
        d.store
            .record_applied(&AppliedDownstream {
                interface: iface("Ethernet9"),
                prefix: orphan_prefix,
                switch_address: orphan_addr,
            })
            .unwrap();

        d.reconcile_startup().await.unwrap();

        let ops = config_ops(d.eos.ops());
        let orphan_removed_at = ops
            .iter()
            .position(|op| {
                matches!(op, EosOp::RemoveAddress { interface, address, .. }
                if *interface == iface("Ethernet9") && *address == orphan_addr)
            })
            .expect("orphaned address must be withdrawn");
        let install_at = ops
            .iter()
            .position(|op| {
                matches!(op, EosOp::AddAddress { interface, .. }
                if *interface == iface("Ethernet1"))
            })
            .expect("desired state must be installed");
        assert!(
            orphan_removed_at < install_at,
            "the orphan holds the same /64 the config wants elsewhere, \
             so it must be withdrawn before the install"
        );
        assert!(
            d.store
                .load_applied()
                .unwrap()
                .iter()
                .all(|a| a.interface != iface("Ethernet9")),
            "the orphan's ledger entry must be cleared"
        );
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

    /// Seed the mock's agent-options to describe `test_config`, ready to
    /// be mutated by runtime-reload tests.
    fn seed_test_options(eos: &MockEosControl) {
        eos.set_agent_option("upstream-interface", "Ethernet49");
        eos.set_agent_option("prefix-hint-length", "56");
        eos.set_agent_option("downstream", "Ethernet1:0:1");
    }

    #[tokio::test]
    async fn runtime_downstream_addition_is_planned_in_place() {
        let mut d = daemon(test_config(3600));
        seed_test_options(&d.eos);
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();
        let before = d.eos.ops().len();

        d.eos
            .set_agent_option("downstream", "Ethernet1:0:1,Ethernet2:1:beef");
        assert_eq!(d.reload_config().await, ReloadOutcome::Replanned);

        let ops = config_ops(d.eos.ops().split_off(before));
        let new_addr: Ipv6Addr = "2001:db8:abcd:1::beef".parse().unwrap();
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::AddAddress { interface, address, .. }
                if *interface == iface("Ethernet2") && *address == new_addr
        )));
        assert!(
            !ops.iter().any(|op| matches!(
                op,
                EosOp::RemoveAddress { .. } | EosOp::RemoveNdPrefix { .. }
            )),
            "adding a downstream must not remove anything"
        );
        assert!(
            status_sets(d.eos.ops().split_off(before))
                .iter()
                .any(|(k, _)| k == "downstream:Ethernet2")
        );
        assert_eq!(d.config.downstreams.len(), 2);
    }

    #[tokio::test]
    async fn runtime_downstream_removal_deprecates_then_drains() {
        let mut config = test_config(3600);
        config.downstreams.push(DownstreamConfig {
            interface: iface("Ethernet2"),
            prefix_offset: PrefixOffset::new(1),
            host_offset: HostOffset::new(0xbeef),
        });
        let mut d = daemon(config);
        seed_test_options(&d.eos);
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();
        let before = d.eos.ops().len();

        // Options now describe only Ethernet1, with an immediate drain
        // window so the withdrawal can be observed in-test.
        d.eos.set_agent_option("max-drain-seconds", "0");
        assert_eq!(d.reload_config().await, ReloadOutcome::Replanned);

        let old_prefix = DownstreamPrefix::new("2001:db8:abcd:1::/64".parse().unwrap()).unwrap();
        let ops = config_ops(d.eos.ops().split_off(before));
        assert!(
            ops.iter().any(|op| matches!(op,
                EosOp::SetNdPrefix { interface, prefix, preferred, .. }
                    if *interface == iface("Ethernet2")
                        && *prefix == old_prefix
                        && *preferred == PreferredLifetime(LifetimeSeconds::Finite(0))
            )),
            "removed downstream must be deprecated (preferred 0)"
        );
        let migrations = d.store.load_migrations().unwrap();
        assert_eq!(migrations.len(), 1);
        assert_eq!(
            migrations[0].switch_address,
            Some("2001:db8:abcd:1::beef".parse().unwrap())
        );

        // The drain must remove the address even though Ethernet2 is no
        // longer configured — that's what the captured address is for.
        d.drain_migrations().await.unwrap();
        let ops = config_ops(d.eos.ops());
        let old_addr: Ipv6Addr = "2001:db8:abcd:1::beef".parse().unwrap();
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::RemoveNdPrefix { interface, prefix }
                if *interface == iface("Ethernet2") && *prefix == old_prefix
        )));
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::RemoveAddress { interface, address, .. }
                if *interface == iface("Ethernet2") && *address == old_addr
        )));
        assert!(d.store.load_migrations().unwrap().is_empty());

        let deleted: Vec<String> = d
            .eos
            .ops()
            .into_iter()
            .filter_map(|op| match op {
                EosOp::StatusDel { key } => Some(key),
                _ => None,
            })
            .collect();
        // The successful reload also clears any stale last-error.
        assert_eq!(
            deleted,
            vec!["downstream:Ethernet2".to_string(), "last-error".to_string()]
        );
        assert!(
            d.store
                .load_applied()
                .unwrap()
                .iter()
                .all(|a| a.interface != iface("Ethernet2")),
            "a drained removal must also clear its ledger entry"
        );
    }

    /// Moving a downstream to another interface with the same offsets
    /// re-uses the same /64 and address — EOS rejects that as an overlap
    /// unless the old interface is withdrawn *first*, with no drain.
    #[tokio::test]
    async fn runtime_downstream_move_withdraws_old_before_installing_new() {
        let mut d = daemon(test_config(3600));
        seed_test_options(&d.eos);
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();
        let before = d.eos.ops().len();

        // Same prefix/host offsets, different interface.
        d.eos.set_agent_option("downstream", "Ethernet2:0:1");
        assert_eq!(d.reload_config().await, ReloadOutcome::Replanned);

        let ops = config_ops(d.eos.ops().split_off(before));
        let remove_at = ops
            .iter()
            .position(|op| {
                matches!(op, EosOp::RemoveAddress { interface, .. }
                if *interface == iface("Ethernet1"))
            })
            .expect("old interface's address must be removed");
        let add_at = ops
            .iter()
            .position(|op| {
                matches!(op, EosOp::AddAddress { interface, .. }
                if *interface == iface("Ethernet2"))
            })
            .expect("new interface's address must be added");
        assert!(
            remove_at < add_at,
            "the same address may not exist on two interfaces, so the \
             old one must be withdrawn before the new install"
        );
        assert!(
            d.store.load_migrations().unwrap().is_empty(),
            "a moved downstream is withdrawn immediately, not drained"
        );
    }

    #[tokio::test]
    async fn runtime_host_offset_change_swaps_switch_address() {
        let mut d = daemon(test_config(3600));
        seed_test_options(&d.eos);
        d.on_lease_event(LeaseEvent::Acquired(snapshot("2001:db8:abcd::/56", 3600)))
            .await
            .unwrap();
        let before = d.eos.ops().len();

        d.eos.set_agent_option("downstream", "Ethernet1:0:2");
        assert_eq!(d.reload_config().await, ReloadOutcome::Replanned);

        let ops = config_ops(d.eos.ops().split_off(before));
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::AddAddress { address, .. }
                if *address == "2001:db8:abcd::2".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(ops.iter().any(|op| matches!(op,
            EosOp::RemoveAddress { address, .. }
                if *address == "2001:db8:abcd::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(
            !ops.iter()
                .any(|op| matches!(op, EosOp::RemoveNdPrefix { .. })),
            "the /64 didn't change, so its RA prefix must stay"
        );
        assert!(
            d.store.load_migrations().unwrap().is_empty(),
            "same-prefix address swap needs no drain"
        );
    }

    #[tokio::test]
    async fn runtime_upstream_change_requires_client_restart() {
        let mut d = daemon(test_config(3600));
        seed_test_options(&d.eos);

        d.eos.set_agent_option("upstream-interface", "Ethernet50");
        assert_eq!(
            d.reload_config().await,
            ReloadOutcome::ClientRestartRequired
        );
    }

    #[tokio::test]
    async fn invalid_runtime_change_is_rejected_and_published() {
        let mut d = daemon(test_config(3600));
        seed_test_options(&d.eos);

        d.eos
            .set_agent_option("downstream", "not-a-downstream-spec");
        assert_eq!(d.reload_config().await, ReloadOutcome::Unchanged);

        assert_eq!(d.config, test_config(3600), "old config must keep running");
        assert!(
            status_sets(d.eos.ops())
                .iter()
                .any(|(k, v)| k == "last-error" && v.contains("configuration error")),
            "the rejection must be visible in show daemon miapd"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_exits_for_rebuild_on_client_affecting_change() {
        let eos = Arc::new(MockEosControl::new());
        seed_test_options(&eos);
        let mut option_rx = eos.take_option_changes().unwrap();
        let d = Daemon::new(
            test_config(3600),
            eos.clone(),
            Arc::new(MockLeaseStore::default()),
        );

        let (_events_tx, events_rx) = mpsc::channel(4);
        let (_state_tx, state_rx) = watch::channel(ClientStateName::Soliciting);
        let (_response_tx, response_rx) = watch::channel(None);
        eos.change_agent_option("upstream-interface", "Ethernet50");

        let exit = d
            .run(events_rx, state_rx, &mut option_rx, response_rx)
            .await;
        assert_eq!(exit, RunExit::ReloadRequired);
    }
}
