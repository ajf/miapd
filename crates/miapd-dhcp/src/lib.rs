//! DHCPv6 IA_PD-only client (RFC 8415), owned state machine over
//! `dhcproto`. See `docs/design.md` §8 in the repo root.

pub mod client;
pub mod duid;
pub mod message;
pub mod retransmit;
pub mod transport;

pub use client::{BoundLease, ClientState, Dhcp6Client, LeaseEvent, LeaseSnapshot, StepOutcome};
pub use message::MessageFactory;
pub use retransmit::{RetransmitParams, RetransmitTimer};
pub use transport::{Dhcp6Transport, MockTransport, UdpTransport};
