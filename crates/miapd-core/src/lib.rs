//! Domain types and the hardware-facing seams (`EosControl`, `LeaseStore`)
//! for `miapd`, the DHCPv6-PD daemon for Arista EOS. See `docs/design.md`
//! in the repo root for the full design brief.

pub mod config;
pub mod eos_control;
pub mod error;
pub mod lease;
pub mod lease_store;
pub mod planner;
pub mod types;

pub use config::DownstreamConfig;
pub use eos_control::{EosControl, EosOp, MockEosControl};
pub use lease::{InFlightMigration, Lease, LeaseTimer};
pub use lease_store::{LeaseStore, MockLeaseStore, SqliteLeaseStore};
pub use planner::{ActualInterfaceState, DownstreamPlan, PrefixPlanner, ReconcileDiff};
