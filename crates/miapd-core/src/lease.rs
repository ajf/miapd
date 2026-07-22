//! Data persisted across a daemon restart (design brief §11).

use crate::types::{DelegatedPrefix, Duid, Iaid, PreferredLifetime, ValidLifetime};
use std::time::SystemTime;

/// The current DHCPv6 IA_PD lease, as needed to resume without a full
/// re-solicit and to drive startup reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub server_duid: Duid,
    pub iaid: Iaid,
    pub delegated_prefix: DelegatedPrefix,
    pub t1: LeaseTimer,
    pub t2: LeaseTimer,
    pub preferred_lifetime: PreferredLifetime,
    pub valid_lifetime: ValidLifetime,
    pub acquired_at: SystemTime,
}

/// T1/T2 as carried on the IA_PD option: either an explicit number of
/// seconds from acquisition, or `0` meaning "client chooses" (RFC 8415
/// §7.7 / §18.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseTimer {
    Seconds(u32),
    ClientChoice,
}

impl LeaseTimer {
    pub fn from_raw(raw: u32) -> Self {
        if raw == 0 {
            Self::ClientChoice
        } else {
            Self::Seconds(raw)
        }
    }

    pub fn as_raw(self) -> u32 {
        match self {
            Self::Seconds(v) => v,
            Self::ClientChoice => 0,
        }
    }
}

/// One ledger entry recording that the daemon (possibly) installed this
/// prefix + switch address on this interface — written *before* the
/// install so it errs on the side of "installed". Startup reconciliation
/// withdraws entries whose interface has since left the downstream
/// config; without the ledger such config was orphaned in Sysdb (agent
/// config persists there across daemon restarts), and an orphaned
/// address blocks re-installing the same /64 anywhere else (EOS address
/// overlap — confirmed on hardware).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedDownstream {
    pub interface: crate::types::DownstreamInterface,
    pub prefix: crate::types::DownstreamPrefix,
    pub switch_address: std::net::Ipv6Addr,
}

/// An in-progress prefix-change migration for one (interface, old prefix)
/// pair, persisted so a restart mid-migration resumes deterministically
/// rather than re-racing the deprecation window (design brief §9, §11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightMigration {
    pub interface: crate::types::DownstreamInterface,
    pub old_prefix: crate::types::DownstreamPrefix,
    /// The switch's own address in the old /64, captured at migration
    /// start — the interface may since have left the config (runtime
    /// downstream removal), so it can't be recomputed from config at
    /// drain time. `None` only for records persisted before this field
    /// existed.
    pub switch_address: Option<std::net::Ipv6Addr>,
    pub deprecate_deadline: SystemTime,
}
