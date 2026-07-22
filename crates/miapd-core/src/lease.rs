//! Data persisted across a daemon restart.

use crate::types::{
    DelegatedPrefix, Duid, Iaid, LifetimeSeconds, PreferredLifetime, ValidLifetime,
};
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

impl Lease {
    /// This lease as of `now`: T1/T2 and the lifetimes reduced by the
    /// wall-clock time already spent, `acquired_at` moved to `now`.
    /// Returns `None` when the valid lifetime has fully elapsed — the
    /// lease is dead and must not be resumed.
    ///
    /// This exists for restart-resume: deadlines are tracked on the
    /// monotonic clock, which after a reboot is younger than the lease,
    /// so the elapsed time must be folded into the stored durations
    /// rather than backdated into an `Instant`. Timers that already
    /// elapsed clamp to 1 s (not 0 — a zero T1/T2 wire value means
    /// "client chooses", and a zero lifetime means "withdrawn"), so an
    /// overdue renewal fires almost immediately after resume.
    pub fn remaining_at(&self, now: SystemTime) -> Option<Lease> {
        let elapsed: u32 = now
            .duration_since(self.acquired_at)
            .unwrap_or_default()
            .as_secs()
            .try_into()
            .unwrap_or(u32::MAX);

        let remaining_life = |life: LifetimeSeconds| match life {
            LifetimeSeconds::Infinite => Some(LifetimeSeconds::Infinite),
            LifetimeSeconds::Finite(secs) => {
                (secs > elapsed).then(|| LifetimeSeconds::Finite((secs - elapsed).max(1)))
            }
        };
        let remaining_timer = |timer: LeaseTimer| match timer {
            LeaseTimer::ClientChoice => LeaseTimer::ClientChoice,
            LeaseTimer::Seconds(secs) => LeaseTimer::Seconds(secs.saturating_sub(elapsed).max(1)),
        };

        let valid_lifetime = ValidLifetime(remaining_life(self.valid_lifetime.0)?);
        // A preferred lifetime that ran out clamps to 1 s rather than
        // killing the lease — only the valid lifetime decides death.
        let preferred_lifetime = PreferredLifetime(
            remaining_life(self.preferred_lifetime.0).unwrap_or(LifetimeSeconds::Finite(1)),
        );

        Some(Lease {
            server_duid: self.server_duid.clone(),
            iaid: self.iaid,
            delegated_prefix: self.delegated_prefix,
            t1: remaining_timer(self.t1),
            t2: remaining_timer(self.t2),
            preferred_lifetime,
            valid_lifetime,
            acquired_at: now,
        })
    }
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
/// rather than re-racing the deprecation window.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn lease(t1: u32, valid: u32, preferred: u32) -> Lease {
        Lease {
            server_duid: Duid::new(vec![1, 2, 3]),
            iaid: Iaid::new(1),
            delegated_prefix: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
            t1: LeaseTimer::from_raw(t1),
            t2: LeaseTimer::Seconds(valid * 4 / 5),
            preferred_lifetime: PreferredLifetime(LifetimeSeconds::Finite(preferred)),
            valid_lifetime: ValidLifetime(LifetimeSeconds::Finite(valid)),
            acquired_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000),
        }
    }

    #[test]
    fn remaining_mid_life_reduces_everything() {
        let l = lease(1800, 3600, 3000);
        let now = l.acquired_at + Duration::from_secs(600);
        let r = l.remaining_at(now).unwrap();
        assert_eq!(r.t1, LeaseTimer::Seconds(1200));
        assert_eq!(r.valid_lifetime.0, LifetimeSeconds::Finite(3000));
        assert_eq!(r.preferred_lifetime.0, LifetimeSeconds::Finite(2400));
        assert_eq!(r.acquired_at, now);
    }

    #[test]
    fn remaining_past_t1_clamps_timer_to_one_second_not_client_choice() {
        let l = lease(1800, 3600, 3000);
        let now = l.acquired_at + Duration::from_secs(2000);
        let r = l.remaining_at(now).unwrap();
        // 0 on the wire would mean "client chooses" — must not decay
        // into that; the overdue renewal fires ~immediately instead.
        assert_eq!(r.t1, LeaseTimer::Seconds(1));
    }

    #[test]
    fn remaining_expired_valid_lifetime_is_none() {
        let l = lease(1800, 3600, 3000);
        assert!(
            l.remaining_at(l.acquired_at + Duration::from_secs(3600))
                .is_none()
        );
        assert!(
            l.remaining_at(l.acquired_at + Duration::from_secs(999_999))
                .is_none()
        );
    }

    #[test]
    fn remaining_client_choice_t1_stays_client_choice() {
        let l = lease(0, 3600, 3000);
        let r = l
            .remaining_at(l.acquired_at + Duration::from_secs(600))
            .unwrap();
        assert_eq!(r.t1, LeaseTimer::ClientChoice);
    }

    #[test]
    fn remaining_infinite_valid_survives_any_elapsed() {
        let mut l = lease(1800, 3600, 3000);
        l.valid_lifetime = ValidLifetime(LifetimeSeconds::Infinite);
        let r = l
            .remaining_at(l.acquired_at + Duration::from_secs(10_000_000))
            .unwrap();
        assert_eq!(r.valid_lifetime.0, LifetimeSeconds::Infinite);
        // Preferred ran out long ago but only valid decides death.
        assert_eq!(r.preferred_lifetime.0, LifetimeSeconds::Finite(1));
    }

    #[test]
    fn remaining_with_clock_gone_backwards_changes_nothing_but_anchor() {
        let l = lease(1800, 3600, 3000);
        let r = l
            .remaining_at(l.acquired_at - Duration::from_secs(50))
            .unwrap();
        assert_eq!(r.t1, l.t1);
        assert_eq!(r.valid_lifetime, l.valid_lifetime);
    }
}
